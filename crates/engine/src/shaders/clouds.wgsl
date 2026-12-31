// One cloud layer of the sky: a shape of `clouds.nif` with the weather's texture, colour and alpha.
// The layer is not fogged and not lit. The formulas are SPEC-4 sections 8.2 and 9.1:
// https://github.com/Mudcrab-Team/skyrim_decomp/blob/main/findings/spec-sky-weather-retail-facts.md
// Retail writes `k x (r C13 + g C14 + b C15) x texture + k x SkyScale`. A cloud shape only uses the
// first row, so the vertex red weighs the layer colour, and the vertex alpha is the authored edge
// fade. Don't clamp the alpha to 1. Retail doesn't, and vanilla storms really do go up to 1.4.

#import bevy_pbr::{
    mesh_functions::{get_world_from_local, mesh_position_local_to_world},
    mesh_view_bindings::globals,
    view_transformations::position_world_to_clip,
}

struct CloudUniform {
    // The layer colour as record bytes / 255, and the layer alpha.
    colour: vec4<f32>,
    // xy: texture offset at shader clock zero. z: `k` under `skyrim`, the linear brightness scale otherwise.
    // w: the light added to every sky pixel, `k x SkyScale`. The player's brightness does not
    // scale it, as on the dome.
    params: vec4<f32>,
    // x: 1 for the `skyrim` pixel on raw record bytes. yz: scroll speed, texture units per second.
    retail: vec4<f32>,
}

@group(#{MATERIAL_BIND_GROUP}) @binding(0) var<uniform> cloud: CloudUniform;
@group(#{MATERIAL_BIND_GROUP}) @binding(1) var cloud_texture: texture_2d<f32>;
@group(#{MATERIAL_BIND_GROUP}) @binding(2) var cloud_sampler: sampler;

struct Vertex {
    @builtin(instance_index) instance_index: u32,
    @location(0) position: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) colour: vec4<f32>,
}

struct CloudVertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    // The vertex red and alpha.
    @location(1) weights: vec2<f32>,
}

@vertex
fn vertex(vertex: Vertex) -> CloudVertexOutput {
    let world_from_local = get_world_from_local(vertex.instance_index);
    let world_position = mesh_position_local_to_world(world_from_local, vec4<f32>(vertex.position, 1.0));
    let clip = position_world_to_clip(world_position.xyz);
    var out: CloudVertexOutput;
    // On the far plane, like the dome (sky.wgsl).
    out.clip_position = vec4<f32>(clip.xy, 0.0, clip.w);
    // Only the fraction matters, and a small number keeps the UV precise after hours of play.
    out.uv = vertex.uv + fract(cloud.params.xy + cloud.retail.yz * globals.time);
    out.weights = vec2<f32>(vertex.colour.r, vertex.colour.a);
    return out;
}

fn srgb_to_linear(colour: vec3<f32>) -> vec3<f32> {
    let low = colour / 12.92;
    let high = pow((colour + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
    return select(high, low, colour <= vec3<f32>(0.04045));
}

@fragment
fn fragment(in: CloudVertexOutput) -> @location(0) vec4<f32> {
    let texel = textureSample(cloud_texture, cloud_sampler, in.uv);
    let colour = in.weights.x * cloud.colour.rgb * texel.rgb;
    let alpha = in.weights.y * cloud.colour.a * texel.a;
    if cloud.retail.x > 0.5 {
        return vec4<f32>(cloud.params.z * colour + vec3<f32>(cloud.params.w), alpha);
    }
    // Same as the dome: mix the raw bytes first, then convert for the linear target.
    return vec4<f32>(srgb_to_linear(colour) * cloud.params.z, alpha); // colour-space: mudcrab profile only
}
