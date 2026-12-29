// Helpers shared between the distant tree LOD forward and prepass shaders (#901). The retail rows
// named here are RF-S9-B3 in docs/research/lod-brightness-spec9.md.
#define_import_path engine::lod_tree

#import bevy_pbr::{
    pbr_bindings,
    pbr_types::STANDARD_MATERIAL_FLAGS_BASE_COLOR_TEXTURE_BIT,
    mesh_view_bindings::view,
}

// RF-S9-B3-13 and B3-14: the screen-door table, indexed by 4 * (x & 3) + (y & 3). It is the
// standard 4 x 4 Bayer order with the axes exchanged, and two end values.
fn tree_stipple_threshold(pixel: vec2<u32>) -> f32 {
    let cell = pixel & vec2<u32>(3u, 3u);
    let t = array<f32, 16>(
          1.0 / 255.0,  8.0 / 15.0,  2.0 / 15.0, 10.0 / 15.0,
         12.0 / 15.0,   4.0 / 15.0, 14.0 / 15.0,  6.0 / 15.0,
          3.0 / 15.0,  11.0 / 15.0,  1.0 / 15.0,  9.0 / 15.0,
        254.0 / 255.0,  7.0 / 15.0, 13.0 / 15.0,  5.0 / 15.0,
    );
    return t[cell.x * 4u + cell.y];
}

// RF-S9-B3-13: a pixel is discarded when F + T - 1 < 0. F = 1 keeps every pixel and F = 0 none.
fn tree_stipple_discard(pixel_xy: vec2<f32>, fade: f32) {
    if fade + tree_stipple_threshold(vec2<u32>(pixel_xy)) - 1.0 < 0.0 {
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
