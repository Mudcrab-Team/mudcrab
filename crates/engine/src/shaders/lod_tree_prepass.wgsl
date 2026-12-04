// Prepass fragment shader for DistantTree LOD billboards (#901).
// Mirrors both the atlas alpha cutout (128/255) and the 4x4 Bayer stipple fade from `lod_tree.wgsl`
// so prepass depth matches the forward pass and `retail_fog.rs` composites opaque tree pixels.
#import bevy_pbr::{
    pbr_bindings,
    pbr_functions,
    pbr_prepass_functions,
    pbr_types,
    prepass_io,
}
#import engine::lod_tree::{tree_atlas_texel, tree_stipple_discard}

fn tree_prepass_discard(in: prepass_io::VertexOutput) {
#ifdef VERTEX_COLORS
    tree_stipple_discard(in.position.xy, in.color.a);
#endif
#ifdef MAY_DISCARD
    let alpha_mode = pbr_bindings::material.flags & pbr_types::STANDARD_MATERIAL_FLAGS_ALPHA_MODE_RESERVED_BITS;
    if alpha_mode == pbr_types::STANDARD_MATERIAL_FLAGS_ALPHA_MODE_MASK {
        var texel = vec4<f32>(1.0);
#ifdef VERTEX_UVS_B
#ifdef STANDARD_MATERIAL_BASE_COLOR_UV_B
        texel = tree_atlas_texel(in.uv_b);
#else ifdef VERTEX_UVS_A
        texel = tree_atlas_texel(in.uv);
#endif
#else ifdef VERTEX_UVS_A
        texel = tree_atlas_texel(in.uv);
#endif
        if texel.a < pbr_bindings::material.alpha_cutoff {
            discard;
        }
    }
#endif
}

#ifdef PREPASS_FRAGMENT
@fragment
fn fragment(in: prepass_io::VertexOutput) -> prepass_io::FragmentOutput {
#ifdef VISIBILITY_RANGE_DITHER
    pbr_functions::visibility_range_dither(in.position, in.visibility_range_dither);
#endif
    tree_prepass_discard(in);
    var out: prepass_io::FragmentOutput;
#ifdef UNCLIPPED_DEPTH_ORTHO_EMULATION
    out.frag_depth = in.unclipped_depth;
#endif
#ifdef NORMAL_PREPASS
    out.normal = vec4<f32>(in.world_normal * 0.5 + vec3<f32>(0.5), 1.0);
#endif
#ifdef MOTION_VECTOR_PREPASS
    out.motion_vector = pbr_prepass_functions::calculate_motion_vector(in.world_position, in.previous_world_position);
#endif
    return out;
}
#else
@fragment
fn fragment(in: prepass_io::VertexOutput) {
    tree_prepass_discard(in);
}
#endif
