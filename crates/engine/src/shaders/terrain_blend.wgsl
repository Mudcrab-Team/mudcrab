#define_import_path engine::terrain_blend

// Noise equation: https://github.com/Mudcrab-Team/skyrim_decomp/pull/946, G02.
fn noise_multiplier(base: vec3<f32>, red: f32) -> f32 {
    let a = clamp((0.55 * dot(base, vec3<f32>(1.0)) - 0.4) * 1.666667, 0.0, 1.0);
    let h = a * a * (3.0 - 2.0 * a);
    let mixed_red = red + (0.37 - red) * (0.8 * h);
    return 0.37 + 0.833333 * mixed_red;
}

// Target 0 alpha of retail's near landscape with the distant blend, `Bd.a md s cb2[3].z vc.a`,
// where the landscape's property alpha `cb2[3].z` is one. Without the blend the alpha is 0
// (SPEC-1 section 9.2, [near-lighting.md](../../../../docs/specs/engine/near-lighting.md)).
fn retail_land_alpha(distant_alpha: f32, multiplier: f32, s: f32, vertex_alpha: f32) -> f32 {
    return distant_alpha * multiplier * s * vertex_alpha;
}

// Sample at three times the block UV and use the non-projected 0.8h weight
// (https://github.com/Mudcrab-Team/skyrim_decomp/pull/946, G02; RF-S9-A1-2 and RF-S9-A1-3).
// The noise is sampled with wrap addressing, linear filtering and mip 0 (RF-S9-A1-5).
fn noisy_land_colour(
    base: vec3<f32>, noise: texture_2d<f32>, noise_sampler: sampler, uv: vec2<f32>,
) -> vec3<f32> {
    let red = textureSampleLevel(noise, noise_sampler, 3.0 * uv, 0.0).r;
    return base * noise_multiplier(base, red);
}

// The lit normal of a LOD land pixel: `2 rgb - 1` of the block normal map, not normalized
// (https://github.com/Mudcrab-Team/skyrim_decomp/pull/946, G04; RF-S9-A1-6). The chunk map holds
// the retail channels moved into the tangent frame (east, north, up), so red is retail red, green
// is retail blue and blue is retail green.
fn lod_block_normal(
    sample_rgb: vec3<f32>, tangent: vec3<f32>, bitangent: vec3<f32>, normal: vec3<f32>,
) -> vec3<f32> {
    let n = 2.0 * sample_rgb - 1.0;
    return n.x * tangent + n.y * bitangent + n.z * normal;
}

struct NearTerrainBlendSettings {
    // Cell-local centre in land XY. The atlas offset and scale use cell-wide UVs.
    centre: vec4<f32>,
    atlas: vec4<f32>,
}

// G02 of https://github.com/Mudcrab-Team/skyrim_decomp/pull/947.
// The vertex weight is interpolated before applying the pixel gate.
fn terrain_blend_ramp(distance: f32) -> f32 {
    return 1.0 - clamp((9625.599609375 - distance) * 0.0003756009682547301, 0.0, 1.0);
}

fn terrain_blend_weight(ramp: f32, gate: f32) -> f32 {
    return ramp * gate;
}

fn terrain_atlas_uv(cell_uv: vec2<f32>, atlas: vec4<f32>) -> vec2<f32> {
    let uv = atlas.xy + cell_uv * atlas.z;
    return vec2<f32>(uv.x, 1.0 - uv.y);
}

struct TerrainLodSettings {
    // xy = loaded-grid rectangle centre in render-origin Creation XY.
    // zw = half extents minus 15.0 (negative when no lowering rectangle is active).
    overlap_rect: vec4<f32>,
    // x > 0.5 when land noise is active; y = base local drop (230.0);
    // z = chunk tier width scale in cells (4.0, 8.0, or 16.0).
    flags: vec4<f32>,
}

// Retail near-to-LOD overlap: lower LOD land vertices strictly inside the loaded-grid
// rectangle by `width * (230.0 + pre_drop_transformed_z / 1e9)` along Creation +Z (Bevy +Y).
fn lod_land_drop(
    creation_xy: vec2<f32>,
    transformed_z: f32,
    overlap_rect: vec4<f32>,
    drop_amount: f32,
    width_scale: f32,
) -> f32 {
    let delta = abs(creation_xy - overlap_rect.xy);
    let inside = delta.x < overlap_rect.z && delta.y < overlap_rect.w;
    return select(0.0, width_scale * (drop_amount + transformed_z * 1e-9), inside);
}

// Beyond 70,000 units, bias LOD clip Z slightly farther away (`+0.5 * saturate((clipZ - 70000) * 0.0001)`).
// `clip.w` (the view depth in Bevy's infinite reverse-Z) approximates retail's forward-Z pre-divide
// `clipZ`, which is about 12 units lower at 70,000, so this ramp starts that much early. Bevy depth
// precision runs in the opposite direction (0 is far), so subtract `bias` from `clip.z`.
fn lod_clip_z_bias(clip_z: f32, clip_w: f32) -> f32 {
    let bias = 0.5 * clamp((clip_w - 70000.0) * 0.0001, 0.0, 1.0);
    return max(clip_z - bias, 0.0);
}
