//! Runtime header-only KTX2 and GLB embedded-KTX2 cost correction.
//!
//! Existing converted packs carry a `streaming-costs.json` generated before
//! block-compressed texture sizing was fixed. Reading only the bounded KTX2
//! header (and GLB JSON header for embedded LOD atlases) lets the engine apply
//! block-compressed byte sizes in place without rebuilding the pack.

use serde_json::Value;
use shared::streaming_costs::{ByteEstimate, EstimateQuality};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

const MAX_GLB_JSON_BYTES: u64 = 16 * 1024 * 1024;
const MAX_KTX2_DFD_BYTES: u64 = 4096;

#[derive(Clone, Copy)]
struct TexelLayout {
    block_width: u32,
    block_height: u32,
    block_bytes: u64,
    legacy_texel_bytes: u64,
}

/// Inspect one standalone `.ktx2` file header and compute block-compressed CPU+GPU memory costs.
///
/// Returns `Ok(None)` when the format is unknown/unrecognized so the caller keeps the catalog's
/// conservative fallback.
pub(super) fn inspect_ktx2_cost(path: &Path) -> std::io::Result<Option<ByteEstimate>> {
    let mut file = File::open(path)?;
    let file_bytes = file.metadata()?.len();
    let Some((estimate, _)) = inspect_ktx2_region(&mut file, 0, file_bytes)? else {
        return Ok(None);
    };
    Ok(Some(estimate))
}

/// Adjust a `SceneGeometry` catalog estimate whose notes include embedded KTX2 images by replacing
/// the legacy 4 B/texel expansion with actual block-compressed KTX2 sizes.
pub(super) fn adjust_embedded_ktx2_scene_cost(
    path: &Path,
    existing: &ByteEstimate,
) -> std::io::Result<Option<ByteEstimate>> {
    let mut file = File::open(path)?;
    let file_bytes = file.metadata()?.len();
    let mut header = [0_u8; 20];
    if file.read_exact(&mut header).is_err() {
        return Ok(None);
    }
    if &header[0..4] != b"glTF"
        || u32::from_le_bytes([header[4], header[5], header[6], header[7]]) != 2
    {
        return Ok(None);
    }
    let json_len = u64::from(u32::from_le_bytes([
        header[12], header[13], header[14], header[15],
    ]));
    if &header[16..20] != b"JSON" || json_len == 0 || json_len > MAX_GLB_JSON_BYTES {
        return Ok(None);
    }
    let Ok(json_len_usize) = usize::try_from(json_len) else {
        return Ok(None);
    };
    let mut json_bytes = vec![0_u8; json_len_usize];
    file.read_exact(&mut json_bytes)?;
    let Ok(document) = serde_json::from_slice::<Value>(&json_bytes) else {
        return Ok(None);
    };
    let Some(bin_chunk_offset) = 20_u64.checked_add(json_len) else {
        return Ok(None);
    };
    if bin_chunk_offset
        .checked_add(8)
        .is_none_or(|end| end > file_bytes)
    {
        return Ok(None);
    }
    let mut bin_header = [0_u8; 8];
    file.read_exact(&mut bin_header)?;
    if &bin_header[4..8] != b"BIN\0" {
        return Ok(None);
    }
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
        let Some(view_idx) = image.get("bufferView").and_then(Value::as_u64) else {
            continue;
        };
        let Ok(view_index) = usize::try_from(view_idx) else {
            continue;
        };
        let Some(view) = views.get(view_index) else {
            continue;
        };
        if view.get("buffer").and_then(Value::as_u64) != Some(0) {
            continue;
        }
        let view_offset = view.get("byteOffset").and_then(Value::as_u64).unwrap_or(0);
        let Some(view_len) = view.get("byteLength").and_then(Value::as_u64) else {
            continue;
        };
        let Some(offset) = binary_offset.checked_add(view_offset) else {
            continue;
        };
        if offset
            .checked_add(view_len)
            .is_none_or(|end| end > file_bytes)
        {
            continue;
        }
        let Some((corrected, legacy)) = inspect_ktx2_region(&mut file, offset, view_len)? else {
            continue;
        };
        resident_savings = resident_savings.saturating_add(
            legacy
                .resident_bytes
                .saturating_sub(corrected.resident_bytes),
        );
        transient_savings = transient_savings.saturating_add(
            legacy
                .peak_transient_bytes
                .saturating_sub(corrected.peak_transient_bytes),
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

/// Returns `Some((corrected, legacy_4bpt))` for a valid KTX2 payload in `file[offset..offset+region_len]`.
fn inspect_ktx2_region(
    file: &mut File,
    offset: u64,
    region_len: u64,
) -> std::io::Result<Option<(ByteEstimate, ByteEstimate)>> {
    if region_len < ktx2::Header::LENGTH as u64 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut header_bytes = [0_u8; ktx2::Header::LENGTH];
    file.read_exact(&mut header_bytes)?;
    let Ok(header) = ktx2::Header::from_bytes(&header_bytes) else {
        return Ok(None);
    };
    if header.pixel_width == 0 || header.face_count == 0 {
        return Ok(None);
    }
    if header
        .supercompression_scheme
        .is_some_and(|scheme| !matches!(scheme.value(), 1..=3))
    {
        return Ok(None);
    }
    let stored_levels = header.level_count.max(1);
    let max_dim = header
        .pixel_width
        .max(header.pixel_height.max(1))
        .max(header.pixel_depth.max(1));
    let complete_levels = (u32::BITS - max_dim.leading_zeros()).max(1);
    if stored_levels > complete_levels {
        return Ok(None);
    }
    let Some(index_len) = u64::from(stored_levels).checked_mul(ktx2::LevelIndex::LENGTH as u64)
    else {
        return Ok(None);
    };
    let Some(index_end) = (ktx2::Header::LENGTH as u64).checked_add(index_len) else {
        return Ok(None);
    };
    if index_end > region_len {
        return Ok(None);
    }
    let mut max_decompressed_level = 0_u64;
    for _ in 0..stored_levels {
        let mut level_bytes = [0_u8; ktx2::LevelIndex::LENGTH];
        file.read_exact(&mut level_bytes)?;
        let level = ktx2::LevelIndex::from_bytes(&level_bytes);
        max_decompressed_level = max_decompressed_level.max(level.uncompressed_byte_length);
    }
    let raw_format = header.format.map_or(0, |format| format.value());
    let Some(layout) = (if raw_format == 0 {
        universal_layout(file, &header, offset)?
    } else {
        vulkan_layout(raw_format)
    }) else {
        return Ok(None);
    };

    let cost_levels = if header.level_count == 0 {
        complete_levels
    } else {
        header.level_count
    };
    let arrays_and_faces =
        u64::from(header.layer_count.max(1)).checked_mul(u64::from(header.face_count));
    let Some(arrays_and_faces) = arrays_and_faces else {
        return Ok(None);
    };

    let mut compressed_bytes = 0_u64;
    let mut legacy_expanded_bytes = 0_u64;
    for level in 0..cost_levels {
        let width = (header.pixel_width >> level).max(1);
        let height = (header.pixel_height.max(1) >> level).max(1);
        let depth = u64::from((header.pixel_depth.max(1) >> level).max(1));
        let blocks_x = u64::from(width.div_ceil(layout.block_width));
        let blocks_y = u64::from(height.div_ceil(layout.block_height));
        let Some(level_bytes) = blocks_x
            .checked_mul(blocks_y)
            .and_then(|blocks| blocks.checked_mul(depth))
            .and_then(|voxels| voxels.checked_mul(arrays_and_faces))
            .and_then(|slices| slices.checked_mul(layout.block_bytes))
        else {
            return Ok(None);
        };
        let Some(next_compressed) = compressed_bytes.checked_add(level_bytes) else {
            return Ok(None);
        };
        compressed_bytes = next_compressed;

        let Some(legacy_level) = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|px| px.checked_mul(depth))
            .and_then(|vx| vx.checked_mul(arrays_and_faces))
            .and_then(|sl| sl.checked_mul(layout.legacy_texel_bytes))
        else {
            return Ok(None);
        };
        let Some(next_legacy) = legacy_expanded_bytes.checked_add(legacy_level) else {
            return Ok(None);
        };
        legacy_expanded_bytes = next_legacy;
    }

    let Some(resident) = compressed_bytes
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(4096))
    else {
        return Ok(None);
    };
    let Some(transient) = region_len
        .checked_add(compressed_bytes)
        .and_then(|bytes| bytes.checked_add(max_decompressed_level))
    else {
        return Ok(None);
    };
    let corrected = ByteEstimate {
        resident_bytes: resident,
        peak_transient_bytes: transient,
        quality: EstimateQuality::Conservative,
        notes: vec![
            "Block-compressed CPU+GPU mip chain (CPU copy + GPU texture) and decode/upload headroom"
                .to_owned(),
        ],
    };

    let legacy_resident = legacy_expanded_bytes.saturating_mul(2).saturating_add(4096);
    let legacy_transient = region_len
        .saturating_add(legacy_expanded_bytes.saturating_mul(2))
        .saturating_add(max_decompressed_level);
    let legacy = ByteEstimate::conservative(legacy_resident, legacy_transient, "Legacy 4 B/texel");
    Ok(Some((corrected, legacy)))
}

fn vulkan_layout(raw_format: u32) -> Option<TexelLayout> {
    match raw_format {
        // BC1 (0.5 B/texel = 8 B / 4x4 block), BC4 (0.5 B/texel), ETC2 RGB/A1, EAC R11.
        131..=134 | 139..=140 | 147..=150 | 153..=154 => Some(TexelLayout {
            block_width: 4,
            block_height: 4,
            block_bytes: 8,
            legacy_texel_bytes: 4,
        }),
        // BC2, BC3, BC5, BC7, ETC2 RGBA8, EAC RG11 (1.0 B/texel = 16 B / 4x4 block).
        135..=138 | 141..=142 | 145..=146 | 151..=152 | 155..=156 => Some(TexelLayout {
            block_width: 4,
            block_height: 4,
            block_bytes: 16,
            legacy_texel_bytes: 4,
        }),
        // BC6H (16 B / 4x4 block natively on BC-capable GPUs; converter charged 8 B/texel).
        143..=144 => Some(TexelLayout {
            block_width: 4,
            block_height: 4,
            block_bytes: 16,
            legacy_texel_bytes: 8,
        }),
        // ASTC LDR/HDR 16 B per block.
        157..=184 => {
            let (bw, bh) = match raw_format {
                157 | 158 => (4, 4),
                159 | 160 => (5, 4),
                161 | 162 => (5, 5),
                163 | 164 => (6, 5),
                165 | 166 => (6, 6),
                167 | 168 => (8, 5),
                169 | 170 => (8, 6),
                171 | 172 => (8, 8),
                173 | 174 => (10, 5),
                175 | 176 => (10, 6),
                177 | 178 => (10, 8),
                179 | 180 => (10, 10),
                181 | 182 => (12, 10),
                183 | 184 => (12, 12),
                _ => return None,
            };
            Some(TexelLayout {
                block_width: bw,
                block_height: bh,
                block_bytes: 16,
                legacy_texel_bytes: 4,
            })
        }
        // Uncompressed formats: preserve conservative 4/8/16/32 B/texel tiers.
        1..=70 | 122..=127 => Some(TexelLayout {
            block_width: 1,
            block_height: 1,
            block_bytes: 4,
            legacy_texel_bytes: 4,
        }),
        71..=97 | 128..=130 => Some(TexelLayout {
            block_width: 1,
            block_height: 1,
            block_bytes: 8,
            legacy_texel_bytes: 8,
        }),
        98..=109 => Some(TexelLayout {
            block_width: 1,
            block_height: 1,
            block_bytes: 16,
            legacy_texel_bytes: 16,
        }),
        110..=121 => Some(TexelLayout {
            block_width: 1,
            block_height: 1,
            block_bytes: 32,
            legacy_texel_bytes: 32,
        }),
        _ => None,
    }
}

fn universal_layout(
    file: &mut File,
    header: &ktx2::Header,
    region_offset: u64,
) -> std::io::Result<Option<TexelLayout>> {
    let length = u64::from(header.index.dfd_byte_length);
    if !(28..=MAX_KTX2_DFD_BYTES).contains(&length) {
        return Ok(None);
    }
    let Some(dfd_offset) = region_offset.checked_add(u64::from(header.index.dfd_byte_offset))
    else {
        return Ok(None);
    };
    let Ok(length_usize) = usize::try_from(length) else {
        return Ok(None);
    };
    file.seek(SeekFrom::Start(dfd_offset))?;
    let mut descriptor = vec![0_u8; length_usize];
    file.read_exact(&mut descriptor)?;
    let total_size = u64::from(u32::from_le_bytes([
        descriptor[0],
        descriptor[1],
        descriptor[2],
        descriptor[3],
    ]));
    if total_size != length
        || descriptor[4..8] != [0; 4]
        || u16::from_le_bytes([descriptor[8], descriptor[9]]) != 2
    {
        return Ok(None);
    }
    let block_length = usize::from(u16::from_le_bytes([descriptor[10], descriptor[11]]));
    if block_length < 24 || block_length + 4 > descriptor.len() {
        return Ok(None);
    }
    let basic_bytes = &descriptor[12..4 + block_length];
    if basic_bytes[4..8].contains(&u8::MAX) {
        return Ok(None);
    }
    let Ok(basic) = ktx2::dfd::Basic::parse(basic_bytes) else {
        return Ok(None);
    };
    let ldr = !basic.sample_information.is_empty()
        && basic.sample_information.iter().all(|sample| {
            !sample.channel_type_qualifiers.intersects(
                ktx2::dfd::ChannelTypeQualifiers::FLOAT
                    | ktx2::dfd::ChannelTypeQualifiers::EXPONENT,
            )
        });
    if !ldr {
        return Ok(None);
    }
    match basic.color_model {
        Some(ktx2::ColorModel::ETC1S) => Ok(Some(TexelLayout {
            block_width: 4,
            block_height: 4,
            block_bytes: 8,
            legacy_texel_bytes: 4,
        })),
        Some(ktx2::ColorModel::UASTC) => {
            // Match `vendor/bevy_image/src/ktx2.rs`: UASTC `channel_type == 4` (`Rrr`) transcodes
            // to BC4 (8 B / 4x4 block); other channel layouts transcode to BC5/BC7/ASTC4x4 (16 B).
            let block_bytes = if basic.sample_information[0].channel_type == 4 {
                8
            } else {
                16
            };
            Ok(Some(TexelLayout {
                block_width: 4,
                block_height: 4,
                block_bytes,
                legacy_texel_bytes: 4,
            }))
        }
        _ => Ok(None),
    }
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
        levels: u32,
        dfd: Option<&[u8]>,
    ) -> Vec<u8> {
        let level_count = levels.max(1);
        let dfd_bytes = dfd.unwrap_or(&[]);
        let dfd_offset = if dfd_bytes.is_empty() {
            0
        } else {
            80 + level_count * 24
        };
        let header = ktx2::Header {
            format,
            type_size: 1,
            pixel_width: width,
            pixel_height: height,
            pixel_depth: 0,
            layer_count: 0,
            face_count: 1,
            level_count: levels,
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
        let data_start = 80 + u64::from(level_count) * 24 + dfd_bytes.len() as u64;
        for level in 0..level_count {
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
        bytes.resize(bytes.len() + level_count as usize * 16, 0);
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
        // 1024x1024 * 0.5 B/texel = 512 KiB per copy; 2 copies + 4 KiB = 1 MiB + 4 KiB.
        assert_eq!(bc1.resident_bytes, 512 * 1024 * 2 + 4096);

        let bc7_path = dir.path().join("bc7.ktx2");
        fs::write(
            &bc7_path,
            write_ktx2_bytes(Some(ktx2::Format::BC7_UNORM_BLOCK), 1024, 1024, 1, None),
        )
        .unwrap();
        let bc7 = inspect_ktx2_cost(&bc7_path).unwrap().unwrap();
        // 1024x1024 * 1 B/texel = 1 MiB per copy; 2 copies + 4 KiB = 2 MiB + 4 KiB.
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
        binary.extend_from_slice(&ktx2_bytes);
        let doc = json!({
            "asset": {"version": "2.0"},
            "buffers": [{"byteLength": binary.len()}],
            "bufferViews": [
                {"buffer": 0, "byteLength": 36},
                {"buffer": 0, "byteOffset": 36, "byteLength": ktx2_bytes.len()}
            ],
            "images": [{"bufferView": 1, "mimeType": "image/ktx2"}]
        });
        let mut json_vec = serde_json::to_vec(&doc).unwrap();
        while !json_vec.len().is_multiple_of(4) {
            json_vec.push(b' ');
        }
        let mut glb = b"glTF".to_vec();
        glb.extend_from_slice(&2_u32.to_le_bytes());
        glb.extend_from_slice(&((20 + json_vec.len() + 8 + binary.len()) as u32).to_le_bytes());
        glb.extend_from_slice(&(json_vec.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&json_vec);
        glb.extend_from_slice(&(binary.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&binary);

        let glb_path = dir.path().join("chunk.glb");
        fs::write(&glb_path, &glb).unwrap();

        let geometry_base = 64 * 1024_u64;
        let legacy_ktx2_res = 1024 * 1024 * 4 * 2 + 4096;
        let legacy_ktx2_trans = ktx2_bytes.len() as u64 + 1024 * 1024 * 4 * 2 + 16;
        let catalog_est = ByteEstimate::conservative(
            geometry_base + legacy_ktx2_res,
            geometry_base + legacy_ktx2_trans,
            "Embedded KTX2 image allocations are included in this scene resource",
        );
        let adjusted = adjust_embedded_ktx2_scene_cost(&glb_path, &catalog_est)
            .unwrap()
            .unwrap();
        assert_eq!(
            adjusted.resident_bytes,
            geometry_base + 512 * 1024 * 2 + 4096
        );
    }
}
