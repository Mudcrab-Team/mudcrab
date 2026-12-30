//! Native-block KTX2 from the converter must load through Bevy's KTX2 image
//! path with the expected GPU format, not just parse in the `ktx2` crate.

use bevy::image::{CompressedImageFormats, Image};
use bevy::render::render_resource::TextureFormat;
use converter::texture::{TextureConverter, TextureEncoding};
use ddsfile::{AlphaMode, D3D10ResourceDimension, Dds, DxgiFormat, NewDxgiParams};

fn bc3_fixture() -> Vec<u8> {
    let mut dds = Dds::new_dxgi(NewDxgiParams {
        height: 8,
        width: 8,
        depth: None,
        format: DxgiFormat::BC3_UNorm,
        mipmap_levels: Some(2),
        array_layers: None,
        caps2: None,
        is_cubemap: false,
        resource_dimension: D3D10ResourceDimension::Texture2D,
        alpha_mode: AlphaMode::Straight,
    })
    .unwrap();
    for (index, byte) in dds.data.iter_mut().enumerate() {
        *byte = (index * 13 + 1) as u8;
    }
    let mut bytes = Vec::new();
    dds.write(&mut bytes).unwrap();
    bytes
}

#[test]
fn native_bc3_loads_as_bc3_without_transcoding() {
    let dds = bc3_fixture();
    let ktx = TextureConverter::convert_uncompressed(&dds, TextureEncoding::ColorSrgb).unwrap();
    let image: Image = bevy::image::ktx2_buffer_to_image(&ktx, CompressedImageFormats::all(), true)
        .expect("Bevy must load native-block KTX2");
    assert_eq!(
        image.texture_descriptor.format,
        TextureFormat::Bc3RgbaUnormSrgb
    );
    assert_eq!(image.texture_descriptor.size.width, 8);
    assert_eq!(image.texture_descriptor.size.height, 8);
    assert_eq!(image.texture_descriptor.mip_level_count, 2);
}

#[test]
fn zstd_supercompressed_bc3_loads_as_bc3() {
    let dds = bc3_fixture();
    // Default conversion supercompresses each mip level; Bevy's zstd_c
    // decode path must restore the native blocks behind the same format.
    let ktx = TextureConverter::convert(&dds, TextureEncoding::ColorSrgb).unwrap();
    let reader = ktx2::Reader::new(&ktx).unwrap();
    assert_eq!(
        reader.header().supercompression_scheme,
        Some(ktx2::SupercompressionScheme::Zstandard)
    );
    let image: Image = bevy::image::ktx2_buffer_to_image(&ktx, CompressedImageFormats::all(), true)
        .expect("Bevy must decode Zstandard supercompression");
    assert_eq!(
        image.texture_descriptor.format,
        TextureFormat::Bc3RgbaUnormSrgb
    );
    assert_eq!(image.texture_descriptor.mip_level_count, 2);
    let plain = TextureConverter::convert_uncompressed(&dds, TextureEncoding::ColorSrgb).unwrap();
    let plain_image: Image =
        bevy::image::ktx2_buffer_to_image(&plain, CompressedImageFormats::all(), true).unwrap();
    assert_eq!(image.data, plain_image.data);
}

fn uastc_8x8_ktx2(channel_type: u32, level_bytes_len: usize) -> Vec<u8> {
    let dfd_words: [u32; 11] = [
        4 + 40,                     // dfdTotalSize
        0,                          // vendorId 0 | descriptorType 0
        2 | (40 << 16),             // versionNumber 2 | blockSize
        166 | (1 << 8) | (1 << 16), // UASTC | BT709 | linear
        3 | (3 << 8),               // 4x4 texel block
        16,                         // bytesPlane0
        0,                          // bytesPlane4..7
        (127 << 16) | (channel_type << 24),
        0,
        0,
        u32::MAX,
    ];
    let dfd: Vec<u8> = dfd_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let header_len = 80usize;
    let level_index_len = 24usize;
    let dfd_offset = header_len + level_index_len;
    let data_offset = (dfd_offset + dfd.len() + 15) & !15;
    let mut out = vec![0u8; data_offset + level_bytes_len];
    out[..12].copy_from_slice(b"\xABKTX 20\xBB\r\n\x1A\n");
    out[16..20].copy_from_slice(&1u32.to_le_bytes()); // typeSize
    out[20..24].copy_from_slice(&8u32.to_le_bytes()); // width
    out[24..28].copy_from_slice(&8u32.to_le_bytes()); // height
    out[36..40].copy_from_slice(&1u32.to_le_bytes()); // faceCount
    out[40..44].copy_from_slice(&1u32.to_le_bytes()); // levelCount
    out[48..52].copy_from_slice(&(dfd_offset as u32).to_le_bytes());
    out[52..56].copy_from_slice(&(dfd.len() as u32).to_le_bytes());
    out[header_len..header_len + 8].copy_from_slice(&(data_offset as u64).to_le_bytes());
    out[header_len + 8..header_len + 16].copy_from_slice(&(level_bytes_len as u64).to_le_bytes());
    out[header_len + 16..header_len + 24].copy_from_slice(&(level_bytes_len as u64).to_le_bytes());
    out[dfd_offset..dfd_offset + dfd.len()].copy_from_slice(&dfd);
    out
}

#[test]
fn uastc_without_compressed_formats_returns_error_instead_of_panicking() {
    let ktx = uastc_8x8_ktx2(3, 64);
    let result = bevy::image::ktx2_buffer_to_image(&ktx, CompressedImageFormats::NONE, false);
    assert!(matches!(
        result,
        Err(bevy::image::TextureError::FormatRequiresTranscodingError(_))
    ));
}

#[test]
fn uastc_truncated_level_returns_error_instead_of_panicking() {
    let ktx = uastc_8x8_ktx2(3, 16);
    let result = bevy::image::ktx2_buffer_to_image(&ktx, CompressedImageFormats::BC, false);
    assert!(matches!(
        result,
        Err(bevy::image::TextureError::SuperDecompressionError(_))
    ));
}

#[test]
fn uastc_single_channel_bc4_checks_16_byte_source_blocks_and_outputs_8_byte_target_blocks() {
    // Target BC4 is 4 * 8 = 32 bytes for 8x8, while UASTC source blocks remain 4 * 16 = 64 bytes.
    let too_short_for_source = uastc_8x8_ktx2(4, 32);
    let short_result =
        bevy::image::ktx2_buffer_to_image(&too_short_for_source, CompressedImageFormats::BC, false);
    assert!(matches!(
        short_result,
        Err(bevy::image::TextureError::SuperDecompressionError(_))
    ));

    let full_source = uastc_8x8_ktx2(4, 64);
    let image = bevy::image::ktx2_buffer_to_image(&full_source, CompressedImageFormats::BC, false)
        .expect("64-byte UASTC source should transcode to 32-byte BC4");
    assert_eq!(image.texture_descriptor.format, TextureFormat::Bc4RUnorm);
    assert_eq!(image.data.as_ref().map(Vec::len), Some(32));
}

/// A linear RGB8 KTX2 with one mip level, described by its data format descriptor.
fn rgb8_ktx2(width: u32, height: u32, depth: u32, level: &[u8]) -> Vec<u8> {
    rgb8_mip_ktx2(width, height, depth, &[level])
}

/// A linear RGB8 KTX2 with the given mip levels, largest first.
fn rgb8_mip_ktx2(width: u32, height: u32, depth: u32, levels: &[&[u8]]) -> Vec<u8> {
    let mut dfd_words: Vec<u32> = vec![
        4 + 72,                   // dfdTotalSize
        0,                        // vendorId 0 | descriptorType 0
        2 | (72 << 16),           // versionNumber 2 | blockSize
        1 | (1 << 8) | (1 << 16), // RGBSDA | BT709 | linear
        0,                        // 1x1 texel block
        3,                        // bytesPlane0
        0,                        // bytesPlane4..7
    ];
    for channel in 0..3u32 {
        dfd_words.extend([(channel * 8) | (7 << 16) | (channel << 24), 0, 0, 255]);
    }
    let dfd: Vec<u8> = dfd_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let header_len = 80usize;
    let dfd_offset = header_len + 24 * levels.len();
    let data_offset = (dfd_offset + dfd.len() + 15) & !15;
    let mut out = vec![0u8; data_offset];
    out[..12].copy_from_slice(b"\xABKTX 20\xBB\r\n\x1A\n");
    for (offset, value) in [
        (16, 1), // typeSize
        (20, width),
        (24, height),
        (28, depth),
        (36, 1), // faceCount
        (40, levels.len() as u32),
        (48, dfd_offset as u32),
        (52, dfd.len() as u32),
    ] {
        out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    out[dfd_offset..dfd_offset + dfd.len()].copy_from_slice(&dfd);
    for (index, level) in levels.iter().enumerate() {
        let entry = header_len + 24 * index;
        let offset = (out.len() as u64).to_le_bytes();
        let length = (level.len() as u64).to_le_bytes();
        out[entry..entry + 8].copy_from_slice(&offset);
        out[entry + 8..entry + 16].copy_from_slice(&length);
        out[entry + 16..entry + 24].copy_from_slice(&length);
        out.extend_from_slice(level);
    }
    out
}

fn load_rgb8(ktx: &[u8]) -> Result<Image, bevy::image::TextureError> {
    bevy::image::ktx2_buffer_to_image(ktx, CompressedImageFormats::NONE, false)
}

#[test]
fn rgb8_expands_to_opaque_rgba8() {
    let image = load_rgb8(&rgb8_ktx2(2, 1, 0, &[1, 2, 3, 4, 5, 6])).unwrap();
    assert_eq!(image.texture_descriptor.format, TextureFormat::Rgba8Unorm);
    assert_eq!(image.data, Some(vec![1, 2, 3, 255, 4, 5, 6, 255]));
}

#[test]
fn rgb8_volume_expands_every_depth_slice() {
    let image = load_rgb8(&rgb8_ktx2(1, 1, 2, &[1, 2, 3, 4, 5, 6])).unwrap();
    assert_eq!(image.texture_descriptor.size.depth_or_array_layers, 2);
    assert_eq!(image.data, Some(vec![1, 2, 3, 255, 4, 5, 6, 255]));
}

#[test]
fn rgb8_truncated_level_returns_error_instead_of_panicking() {
    let result = load_rgb8(&rgb8_ktx2(4, 4, 0, &[0; 47]));
    assert!(matches!(
        result,
        Err(bevy::image::TextureError::InvalidData(_))
    ));
}

#[test]
fn rgb8_oversized_header_returns_error_without_allocating_for_it() {
    for size in [1 << 20, u32::MAX] {
        let result = load_rgb8(&rgb8_ktx2(size, size, size, &[0; 3]));
        assert!(matches!(
            result,
            Err(bevy::image::TextureError::InvalidData(_))
        ));
    }
}

#[test]
fn rgb8_volume_mips_shrink_in_every_dimension() {
    let top: Vec<u8> = (0..24).collect();
    let image = load_rgb8(&rgb8_mip_ktx2(2, 2, 2, &[&top, &[90, 91, 92]])).unwrap();
    assert_eq!(image.texture_descriptor.mip_level_count, 2);
    let expected: Vec<u8> = top
        .chunks(3)
        .chain([&[90u8, 91, 92][..]])
        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
        .collect();
    assert_eq!(image.data, Some(expected));
}

#[test]
fn rgb8_short_later_mip_returns_error() {
    let result = load_rgb8(&rgb8_mip_ktx2(2, 2, 2, &[&[0; 24], &[0; 2]]));
    assert!(matches!(
        result,
        Err(bevy::image::TextureError::InvalidData(_))
    ));
}
