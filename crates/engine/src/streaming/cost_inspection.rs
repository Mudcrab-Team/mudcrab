//! Runtime header-only KTX2 and GLB embedded-KTX2 cost correction.
//!
//! Existing converted packs carry a `streaming-costs.json` generated before
//! block-compressed texture sizing was shared. Off-main-thread startup tasks
//! inspect standalone KTX2 headers and embedded GLB `image/ktx2` buffer views
//! via [`shared::streaming_costs::inspect_ktx2_region`] without rebuilding packs.

use color_eyre::{
    Result,
    eyre::{WrapErr, ensure, eyre},
};
use serde_json::Value;
use shared::streaming_costs::{ByteEstimate, EstimateQuality, inspect_ktx2_region};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

const MAX_GLB_JSON_BYTES: u64 = 16 * 1024 * 1024;

/// Inspect one standalone `.ktx2` file header and compute block-compressed CPU+GPU costs.
///
/// Returns `Ok(None)` when the format already matches uncompressed sizing (`4/8/16/32` B/texel)
/// and `Err` on I/O, malformed KTX2 structure, or unsupported formats so callers can count and log
/// failures without silent fallback.
pub(super) fn inspect_ktx2_cost(path: &Path) -> Result<Option<ByteEstimate>> {
    let mut file = File::open(path).wrap_err_with(|| format!("open {}", path.display()))?;
    let file_bytes = file.metadata()?.len();
    let inspected = inspect_ktx2_region(&mut file, file_bytes)?;
    if inspected.estimate.quality == EstimateQuality::Unknown {
        return Err(eyre!(
            "KTX2 texture {} has unsupported format/supercompression for cost correction",
            path.display()
        ));
    }
    if inspected.estimate.resident_bytes == inspected.expanded_rgba_resident_bytes
        && inspected.estimate.peak_transient_bytes == inspected.expanded_rgba_peak_transient_bytes
    {
        return Ok(None);
    }
    Ok(Some(inspected.estimate))
}

/// Adjust a `SceneGeometry` catalog estimate whose notes include embedded KTX2 images by
/// replacing the previous expanded-RGBA texel charge with block-compressed KTX2 sizes.
pub(super) fn adjust_embedded_ktx2_scene_cost(
    path: &Path,
    existing: &ByteEstimate,
) -> Result<Option<ByteEstimate>> {
    let mut file = File::open(path).wrap_err_with(|| format!("open {}", path.display()))?;
    let file_bytes = file.metadata()?.len();
    let mut header = [0_u8; 20];
    file.read_exact(&mut header)
        .wrap_err_with(|| format!("truncated glTF header in {}", path.display()))?;
    ensure!(
        &header[0..4] == b"glTF"
            && u32::from_le_bytes([header[4], header[5], header[6], header[7]]) == 2,
        "unsupported glTF header in {}",
        path.display()
    );
    let json_len = u64::from(u32::from_le_bytes([
        header[12], header[13], header[14], header[15],
    ]));
    ensure!(
        &header[16..20] == b"JSON" && json_len > 0 && json_len <= MAX_GLB_JSON_BYTES,
        "invalid glTF JSON chunk in {}",
        path.display()
    );
    let mut json_bytes = vec![0_u8; usize::try_from(json_len)?];
    file.read_exact(&mut json_bytes)
        .wrap_err_with(|| format!("truncated glTF JSON in {}", path.display()))?;
    let document: Value = serde_json::from_slice(&json_bytes)
        .wrap_err_with(|| format!("invalid glTF JSON in {}", path.display()))?;
    let bin_chunk_offset = 20_u64
        .checked_add(json_len)
        .ok_or_else(|| eyre!("glTF JSON length overflows u64"))?;
    ensure!(
        bin_chunk_offset
            .checked_add(8)
            .is_some_and(|end| end <= file_bytes),
        "truncated glTF BIN header in {}",
        path.display()
    );
    let mut bin_header = [0_u8; 8];
    file.read_exact(&mut bin_header)?;
    ensure!(
        &bin_header[4..8] == b"BIN\0",
        "missing glTF BIN chunk in {}",
        path.display()
    );
    let binary_offset = bin_chunk_offset + 8;
    let Some(images) = document.get("images").and_then(Value::as_array) else {
        return Ok(None);
    };
    let Some(views) = document.get("bufferViews").and_then(Value::as_array) else {
        return Ok(None);
    };

    let mut resident_savings = 0_u64;
    let mut transient_savings = 0_u64;
    let mut adjusted_any = false;
    for image in images {
        if image.get("mimeType").and_then(Value::as_str) != Some("image/ktx2") {
            continue;
        }
        let view_idx = image
            .get("bufferView")
            .and_then(Value::as_u64)
            .ok_or_else(|| eyre!("embedded KTX2 missing bufferView in {}", path.display()))?;
        let view = views.get(usize::try_from(view_idx)?).ok_or_else(|| {
            eyre!(
                "embedded KTX2 bufferView out of range in {}",
                path.display()
            )
        })?;
        ensure!(
            view.get("buffer").and_then(Value::as_u64) == Some(0),
            "embedded KTX2 uses non-zero GLB buffer in {}",
            path.display()
        );
        let view_offset = view.get("byteOffset").and_then(Value::as_u64).unwrap_or(0);
        let view_len = view
            .get("byteLength")
            .and_then(Value::as_u64)
            .ok_or_else(|| eyre!("embedded KTX2 missing byteLength in {}", path.display()))?;
        let offset = binary_offset
            .checked_add(view_offset)
            .ok_or_else(|| eyre!("embedded KTX2 offset overflows u64 in {}", path.display()))?;
        ensure!(
            offset
                .checked_add(view_len)
                .is_some_and(|end| end <= file_bytes),
            "embedded KTX2 region exceeds file bounds in {}",
            path.display()
        );
        file.seek(SeekFrom::Start(offset))?;
        let inspected = inspect_ktx2_region(&mut file, view_len)?;
        ensure!(
            inspected.estimate.quality != EstimateQuality::Unknown,
            "embedded KTX2 in {} has unsupported format",
            path.display()
        );
        resident_savings = resident_savings.saturating_add(
            inspected
                .expanded_rgba_resident_bytes
                .saturating_sub(inspected.estimate.resident_bytes),
        );
        transient_savings = transient_savings.saturating_add(
            inspected
                .expanded_rgba_peak_transient_bytes
                .saturating_sub(inspected.estimate.peak_transient_bytes),
        );
        adjusted_any = true;
    }
    if !adjusted_any {
        return Ok(None);
    }
    let mut updated = existing.clone();
    updated.resident_bytes = updated.resident_bytes.saturating_sub(resident_savings);
    updated.peak_transient_bytes = updated
        .peak_transient_bytes
        .saturating_sub(transient_savings);
    updated
        .notes
        .push("Embedded KTX2 allocations adjusted to block-compressed byte sizes".to_owned());
    Ok(Some(updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn write_ktx2_bytes(
        format: Option<ktx2::Format>,
        width: u32,
        height: u32,
        level_count: u32,
        dfd: Option<&[u8]>,
    ) -> Vec<u8> {
        let levels = level_count.max(1);
        let dfd_bytes = dfd.unwrap_or(&[]);
        let dfd_offset = if dfd_bytes.is_empty() {
            0
        } else {
            80 + u32::from(level_count != 0) * (levels * 24)
        };
        let header = ktx2::Header {
            format,
            type_size: 1,
            pixel_width: width,
            pixel_height: height,
            pixel_depth: 0,
            layer_count: 0,
            face_count: 1,
            level_count,
            supercompression_scheme: None,
            index: ktx2::Index {
                dfd_byte_offset: dfd_offset,
                dfd_byte_length: dfd_bytes.len() as u32,
                kvd_byte_offset: 0,
                kvd_byte_length: 0,
                sgd_byte_offset: 0,
                sgd_byte_length: 0,
            },
        };
        let mut bytes = header.as_bytes().to_vec();
        let data_start = 80 + u64::from(levels) * 24 + dfd_bytes.len() as u64;
        for level in 0..levels {
            bytes.extend_from_slice(
                &ktx2::LevelIndex {
                    byte_offset: data_start + u64::from(level) * 16,
                    byte_length: 16,
                    uncompressed_byte_length: 16,
                }
                .as_bytes(),
            );
        }
        bytes.extend_from_slice(dfd_bytes);
        bytes.resize(bytes.len() + levels as usize * 16, 0);
        bytes
    }

    fn uastc_dfd(channel_type: u8) -> Vec<u8> {
        let (mut basic, _) = ktx2::dfd::Basic::from_format(ktx2::Format::BC7_UNORM_BLOCK).unwrap();
        basic.color_model = Some(ktx2::ColorModel::UASTC);
        basic.sample_information[0].channel_type = channel_type;
        let block = ktx2::dfd::Block::Basic(basic).to_vec();
        let mut descriptor = ((block.len() + 4) as u32).to_le_bytes().to_vec();
        descriptor.extend_from_slice(&block);
        descriptor
    }

    #[test]
    fn bc1_and_bc7_ktx2_use_exact_block_compressed_bytes_per_texel() {
        let dir = tempfile::tempdir().unwrap();
        let bc1_path = dir.path().join("bc1.ktx2");
        fs::write(
            &bc1_path,
            write_ktx2_bytes(Some(ktx2::Format::BC1_RGBA_SRGB_BLOCK), 1024, 1024, 1, None),
        )
        .unwrap();
        let bc1 = inspect_ktx2_cost(&bc1_path).unwrap().unwrap();
        assert_eq!(bc1.resident_bytes, 512 * 1024 * 2 + 4096);

        let bc7_path = dir.path().join("bc7.ktx2");
        fs::write(
            &bc7_path,
            write_ktx2_bytes(Some(ktx2::Format::BC7_UNORM_BLOCK), 1024, 1024, 1, None),
        )
        .unwrap();
        let bc7 = inspect_ktx2_cost(&bc7_path).unwrap().unwrap();
        assert_eq!(bc7.resident_bytes, 1024 * 1024 * 2 + 4096);
    }

    #[test]
    fn universal_uastc_uses_block_compressed_transcode_size() {
        let dir = tempfile::tempdir().unwrap();
        let rgba_path = dir.path().join("uastc_rgba.ktx2");
        fs::write(
            &rgba_path,
            write_ktx2_bytes(None, 512, 512, 1, Some(&uastc_dfd(3))),
        )
        .unwrap();
        let rgba = inspect_ktx2_cost(&rgba_path).unwrap().unwrap();
        assert_eq!(rgba.resident_bytes, 512 * 512 * 2 + 4096);

        let r_path = dir.path().join("uastc_r.ktx2");
        fs::write(
            &r_path,
            write_ktx2_bytes(None, 512, 512, 1, Some(&uastc_dfd(4))),
        )
        .unwrap();
        let single = inspect_ktx2_cost(&r_path).unwrap().unwrap();
        assert_eq!(single.resident_bytes, (512 * 512 / 2) * 2 + 4096);
    }

    #[test]
    fn embedded_ktx2_in_glb_reduces_inflated_4bpt_estimate() {
        let dir = tempfile::tempdir().unwrap();
        let ktx2_bytes = write_ktx2_bytes(
            Some(ktx2::Format::BC1_RGBA_UNORM_BLOCK),
            1024,
            1024,
            1,
            None,
        );
        let mut binary = vec![0_u8; 36];
        let ktx2_offset = binary.len();
        binary.extend_from_slice(&ktx2_bytes);
        let document = json!({
            "asset": { "version": "2.0" },
            "buffers": [{ "byteLength": binary.len() }],
            "bufferViews": [
                { "buffer": 0, "byteOffset": 0, "byteLength": 36 },
                { "buffer": 0, "byteOffset": ktx2_offset, "byteLength": ktx2_bytes.len() }
            ],
            "images": [{ "bufferView": 1, "mimeType": "image/ktx2" }]
        });
        let mut json_bytes = serde_json::to_vec(&document).unwrap();
        while !json_bytes.len().is_multiple_of(4) {
            json_bytes.push(b' ');
        }
        let total_len = 20 + json_bytes.len() + 8 + binary.len();
        let mut glb = Vec::with_capacity(total_len);
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2_u32.to_le_bytes());
        glb.extend_from_slice(&(total_len as u32).to_le_bytes());
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&json_bytes);
        glb.extend_from_slice(&(binary.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&binary);
        let glb_path = dir.path().join("lod.glb");
        fs::write(&glb_path, glb).unwrap();

        let original_resident = 1024 * 1024 * 4 * 2 + 4096 + 100_000;
        let original = ByteEstimate::conservative(original_resident, original_resident, "test");
        let adjusted = adjust_embedded_ktx2_scene_cost(&glb_path, &original)
            .unwrap()
            .unwrap();
        assert_eq!(adjusted.resident_bytes, 512 * 1024 * 2 + 4096 + 100_000);
    }

    #[test]
    fn corrupt_ktx2_or_glb_returns_error_for_failure_tracking() {
        let dir = tempfile::tempdir().unwrap();
        let bad_ktx2 = dir.path().join("bad.ktx2");
        fs::write(&bad_ktx2, b"not-ktx2").unwrap();
        assert!(inspect_ktx2_cost(&bad_ktx2).is_err());

        let bad_glb = dir.path().join("bad.glb");
        fs::write(&bad_glb, b"not-glb-header-at-all").unwrap();
        let existing = ByteEstimate::conservative(100_000, 100_000, "test");
        assert!(adjust_embedded_ktx2_scene_cost(&bad_glb, &existing).is_err());
    }
}
