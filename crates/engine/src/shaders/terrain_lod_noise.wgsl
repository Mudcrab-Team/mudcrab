#import engine::terrain_blend::{TerrainLodSettings, lod_clip_z_bias, lod_land_drop, noisy_land_colour}

#import bevy_pbr::{
    forward_io::{Vertex, VertexOutput, FragmentOutput},
    mesh_bindings::mesh,
    mesh_functions,
    pbr_types::STANDARD_MATERIAL_FLAGS_UNLIT_BIT,
    pbr_fragment::pbr_input_from_standard_material,
    pbr_functions::{alpha_discard, apply_pbr_lighting, main_pass_post_lighting_processing},
    view_transformations::position_world_to_clip,
}

@group(#{MATERIAL_BIND_GROUP}) @binding(100) var land_noise: texture_2d<f32>;
@group(#{MATERIAL_BIND_GROUP}) @binding(101) var land_noise_sampler: sampler;
@group(#{MATERIAL_BIND_GROUP}) @binding(102) var<uniform> lod_settings: TerrainLodSettings;
// The loaded-grid rectangle that all LOD land shares: centre XY, then half extents minus 15.
@group(#{MATERIAL_BIND_GROUP}) @binding(103) var<storage, read> lod_overlap_rect: vec4<f32>;

@vertex
fn vertex(in: Vertex) -> VertexOutput {
    var out: VertexOutput;
    let world_from_local = mesh_functions::get_world_from_local(in.instance_index);
#ifdef VERTEX_NORMALS
    out.world_normal = mesh_functions::mesh_normal_local_to_world(in.normal, in.instance_index);
#endif
#ifdef VERTEX_POSITIONS
    out.world_position = mesh_functions::mesh_position_local_to_world(world_from_local, vec4<f32>(in.position, 1.0));
    let drop = lod_land_drop(
        vec2<f32>(out.world_position.x, -out.world_position.z),
        out.world_position.y,
        lod_overlap_rect,
        lod_settings.flags.y,
        lod_settings.flags.z,
    );
    out.world_position.y -= drop;
    var clip = position_world_to_clip(out.world_position.xyz);
    clip.z = lod_clip_z_bias(clip.z, clip.w);
    out.position = clip;
#endif
#ifdef VERTEX_UVS_A
    out.uv = in.uv;
#endif
#ifdef VERTEX_UVS_B
    out.uv_b = in.uv_b;
#endif
#ifdef VERTEX_TANGENTS
    out.world_tangent = mesh_functions::mesh_tangent_local_to_world(world_from_local, in.tangent, in.instance_index);
#endif
#ifdef VERTEX_COLORS
    out.color = in.color;
#endif
#ifdef VERTEX_OUTPUT_INSTANCE_INDEX
    out.instance_index = in.instance_index;
#endif
#ifdef VISIBILITY_RANGE_DITHER
    out.visibility_range_dither = mesh_functions::get_visibility_range_dither_level(in.instance_index, world_from_local[3]);
#endif
    return out;
}

// Ordinary exterior terrain LOD uses the non-projected key 12000005.
// Key selection: https://github.com/Mudcrab-Team/skyrim_decomp/pull/947, G01.
@fragment
fn fragment(in: VertexOutput, @builtin(front_facing) is_front: bool) -> FragmentOutput {
    var input = pbr_input_from_standard_material(in, is_front);
    if lod_settings.flags.x > 0.5 {
#ifdef VERTEX_UVS_A
#ifdef STANDARD_MATERIAL_BASE_COLOR_UV_B
        let base_uv = (input.material.uv_transform * vec3<f32>(in.uv_b, 1.0)).xy;
#else
        let base_uv = (input.material.uv_transform * vec3<f32>(in.uv, 1.0)).xy;
#endif
        let base = input.material.base_color;
        input.material.base_color = vec4<f32>(noisy_land_colour(base.rgb, land_noise, land_noise_sampler, base_uv), base.a);
#endif
    }
    input.material.base_color = alpha_discard(input.material, input.material.base_color);
    var out: FragmentOutput;
    if (input.material.flags & STANDARD_MATERIAL_FLAGS_UNLIT_BIT) == 0u {
        out.color = apply_pbr_lighting(input);
    } else {
        out.color = input.material.base_color;
    }
    out.color = main_pass_post_lighting_processing(input, out.color);
    return out;
}
