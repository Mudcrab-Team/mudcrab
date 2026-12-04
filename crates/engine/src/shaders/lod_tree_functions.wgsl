// Helpers shared between the distant tree LOD forward and prepass shaders.
// Spec #901: DistantTree alpha test (cutout 128/255) and 4x4 Bayer screen-space stipple fade.
// STAND-IN(#1213): 128/255 alpha cutout cutoff and 4x4 ordered Bayer stipple mask replace
// unverified retail DistantTree alpha-test and transition stipple parameters.
#define_import_path engine::lod_tree

#import bevy_pbr::{
    pbr_bindings,
    pbr_types::STANDARD_MATERIAL_FLAGS_BASE_COLOR_TEXTURE_BIT,
    mesh_view_bindings::view,
}

// 4x4 ordered Bayer threshold normalized to (m + 0.5) / 16.0 in (0.0, 1.0).
// A vertex fade of <= 0.0 discards every pixel; a fade >= 1.0 keeps every pixel.
fn tree_bayer_threshold(pixel: vec2<u32>) -> f32 {
    let cell = pixel & vec2<u32>(3u, 3u);
    let idx = cell.y * 4u + cell.x;
    let m = array<f32, 16>(
         0.0,  8.0,  2.0, 10.0,
        12.0,  4.0, 14.0,  6.0,
         3.0, 11.0,  1.0,  9.0,
        15.0,  7.0, 13.0,  5.0,
    );
    return (m[idx] + 0.5) / 16.0;
}

fn tree_stipple_discard(pixel_xy: vec2<f32>, fade: f32) {
    if fade <= 0.0 || (fade < 1.0 && fade < tree_bayer_threshold(vec2<u32>(pixel_xy))) {
        discard;
    }
}

fn tree_atlas_texel(mesh_uv: vec2<f32>) -> vec4<f32> {
    if (pbr_bindings::material.flags & STANDARD_MATERIAL_FLAGS_BASE_COLOR_TEXTURE_BIT) == 0u {
        return vec4<f32>(1.0);
    }
    let uv = (pbr_bindings::material.uv_transform * vec3<f32>(mesh_uv, 1.0)).xy;
    return textureSampleBias(
        pbr_bindings::base_color_texture,
        pbr_bindings::base_color_sampler,
        uv,
        view.mip_bias,
    );
}
