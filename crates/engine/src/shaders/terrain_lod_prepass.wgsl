#import engine::terrain_blend::{TerrainLodSettings, lod_clip_z_bias, lod_land_drop}

#import bevy_pbr::{
    mesh_bindings::mesh,
    mesh_functions,
    prepass_io::{Vertex, VertexOutput},
    view_transformations::position_world_to_clip,
}
#ifdef MOTION_VECTOR_PREPASS
#import bevy_pbr::prepass_bindings
#endif

@group(#{MATERIAL_BIND_GROUP}) @binding(102) var<uniform> lod_settings: TerrainLodSettings;
// The loaded-grid rectangle that all LOD land shares: centre XY, then half extents minus 15.
@group(#{MATERIAL_BIND_GROUP}) @binding(103) var<storage, read> lod_overlap_rect: vec4<f32>;

@vertex
fn vertex(in: Vertex) -> VertexOutput {
    var out: VertexOutput;
    let world_from_local = mesh_functions::get_world_from_local(in.instance_index);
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
#ifdef UNCLIPPED_DEPTH_ORTHO_EMULATION
    out.unclipped_depth = clip.z;
    clip.z = min(clip.z, 1.0);
#else
    clip.z = lod_clip_z_bias(clip.z, clip.w);
#endif
    out.position = clip;

#ifdef VERTEX_UVS_A
    out.uv = in.uv;
#endif
#ifdef VERTEX_UVS_B
    out.uv_b = in.uv_b;
#endif

#ifdef NORMAL_PREPASS_OR_DEFERRED_PREPASS
#ifdef VERTEX_NORMALS
    out.world_normal = mesh_functions::mesh_normal_local_to_world(in.normal, in.instance_index);
#endif
#ifdef VERTEX_TANGENTS
    out.world_tangent = mesh_functions::mesh_tangent_local_to_world(world_from_local, in.tangent, in.instance_index);
#endif
#endif

#ifdef VERTEX_COLORS
    out.color = in.color;
#endif

#ifdef MOTION_VECTOR_PREPASS
    let prev_model = mesh_functions::get_previous_world_from_local(in.instance_index);
    out.previous_world_position = mesh_functions::mesh_position_local_to_world(
        prev_model,
        vec4<f32>(in.position, 1.0),
    );
    out.previous_world_position.y -= drop;
#endif

#ifdef VERTEX_OUTPUT_INSTANCE_INDEX
    out.instance_index = in.instance_index;
#endif

#ifdef VISIBILITY_RANGE_DITHER
    out.visibility_range_dither = mesh_functions::get_visibility_range_dither_level(
        in.instance_index,
        world_from_local[3],
    );
#endif
    return out;
}
