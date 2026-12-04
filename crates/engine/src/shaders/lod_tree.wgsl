// Retail DistantTree LOD billboard shader (#901).
//
// Crossed upright quads sample `<world>treelod.dds` (converted to `trees_atlas.opensky-srgb.ktx2`),
// alpha-tested at 128/255, stipple-faded across near loaded trees via a 4x4 Bayer screen-space
// mask in vertex alpha, and lit with raw sunlight diffuse * clamp(sun_toward.y, 0, 1) + ambient.
#import bevy_pbr::{
    forward_io::{VertexOutput, FragmentOutput},
    mesh_view_bindings as view_bindings,
    pbr_fragment::pbr_input_from_standard_material,
    pbr_functions::{alpha_discard, main_pass_post_lighting_processing},
    retail::retail_output,
}
#import engine::lod_tree::tree_stipple_discard

struct TreeLighting {
    sun_direction: vec4<f32>,
    sun_diffuse: vec4<f32>,
    ambient: vec4<f32>,
    // `x` is 1.0 under the `skyrim` visual profile (raw retail terms) and 0.0 under `mudcrab`.
    profile: vec4<f32>,
}

@group(#{MATERIAL_BIND_GROUP}) @binding(100) var<uniform> tree_lighting: TreeLighting;

// Retail DistantTree lighting: clamp(sun_toward.y, 0, 1) * raw_sun_diffuse + raw_ambient,
// without SunlightScale, pass light fade, or shader k (applied by the retail fog composite).
fn tree_lit(
    atlas_rgb: vec3<f32>,
    sun_toward: vec3<f32>,
    sun_diffuse: vec3<f32>,
    ambient: vec3<f32>,
) -> vec3<f32> {
    let sun = clamp(sun_toward.y, 0.0, 1.0) * sun_diffuse;
    return atlas_rgb * (sun + ambient);
}

@fragment
fn fragment(in: VertexOutput, @builtin(front_facing) is_front: bool) -> FragmentOutput {
    let retail = tree_lighting.profile.x > 0.5;
    var mesh = in;
#ifdef VERTEX_COLORS
    tree_stipple_discard(in.position.xy, in.color.a);
    // Keep vertex alpha out of alpha_discard so stipple fade controls dither, not cutout.
    mesh.color = vec4<f32>(in.color.rgb, 1.0);
#endif
    let input = pbr_input_from_standard_material(mesh, is_front);
    let diffuse = alpha_discard(input.material, input.material.base_color);

    var color = vec3<f32>(0.0);
    if retail {
        color = tree_lit(
            diffuse.rgb,
            tree_lighting.sun_direction.xyz,
            tree_lighting.sun_diffuse.rgb,
            tree_lighting.ambient.rgb,
        );
        color = retail_output(
            input.material.flags,
            in.world_position.xyz,
            color,
            vec3<f32>(0.0),
            false,
        );
    } else {
        var light = tree_lighting.ambient.rgb;
        for (var i = 0u; i < view_bindings::lights.n_directional_lights; i += 1u) {
            let sun = view_bindings::lights.directional_lights[i];
            light += clamp(sun.direction_to_light.y, 0.0, 1.0) * sun.color.rgb / 3.14159265;
        }
        color = diffuse.rgb * light * view_bindings::view.exposure;
    }

    var out: FragmentOutput;
    out.color = main_pass_post_lighting_processing(input, vec4<f32>(color, diffuse.a));
    return out;
}
