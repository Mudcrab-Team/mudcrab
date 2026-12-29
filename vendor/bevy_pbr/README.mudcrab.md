# Vendored `bevy_pbr` 0.19.0, with bevyengine/bevy#26504, #26095 and #26588

Source: the published [`bevy_pbr` 0.19.0 crate](https://crates.io/crates/bevy_pbr/0.19.0),
SHA-256 `38ebc777de2d7f45888c68e8e04949bfb8a40aee62f700283fc340f525e67f52`. Upstream provenance is
kept in `.cargo_vcs_info.json` (Bevy commit `c6f634ca9f406d68ba5109d921247b654cb42c10`,
`crates/bevy_pbr`), and the unmodified published manifest is `Cargo.toml.orig`. The manifest, both
license files (`MIT OR Apache-2.0`) and `README.md` are unchanged. The crate's own lockfile and its
`.cargo-ok` marker are omitted, so Mudcrab's root `Cargo.lock` controls resolution.

The first commit that added this directory is identical to the published crate, except that it
omits the crate's own `Cargo.lock` and `.cargo-ok` marker. To see every Mudcrab change, download the
published crate (`https://static.crates.io/crates/bevy_pbr/bevy_pbr-0.19.0.crate`), unpack it and run
`diff -r` against this directory. `grep -rn "mudcrab:" src` lists the touched spots.
The ledger of all carried Bevy changes is [`../BEVY_PATCHES.md`](../BEVY_PATCHES.md).

## Why

Mudcrab's NPC bodies have a morph target. A visible morphed mesh whose morph descriptor is not
ready gets the missing-descriptor index `u32::MAX` in its GPU mesh uniform. The shader then reads
`morph_descriptors[u32::MAX]` about 80 GiB past a 100-byte buffer. On Metal this is a `BIF0` GPU page
fault (`bevyengine/bevy#25966`). The uniform is not rewritten while the instance does not change,
so a still actor also keeps the base shape.

## Carried changes

| Change | Where it comes from | Files |
|---|---|---|
| Store the mesh asset id in `MorphWeightsInfo`; record entities whose descriptor is pending; make the mesh instance builder return `None` (so the instance is extracted again) until the descriptor exists | `bevyengine/bevy#26504`, applied unchanged to 0.19.0 | `src/render/morph.rs`, `src/render/mesh.rs` |
| `layer_count` returns 0 for a descriptor index outside `morph_descriptors` | `bevyengine/bevy#26504`, ported by hand: the PR edits `morph.wesl` on Bevy `main`, and 0.19.0 has `morph.wgsl`. The comment carries a marker that Mudcrab's engine-side guard recognises. | `src/render/morph.wgsl` |
| `prev_weight_at` falls back to the current weight when its offset or index is outside `prev_morph_weights` | **Mudcrab's own addition, not in the PR.** The no-previous-weights offset is `!0`; weight 0 would read index `u32::MAX`. Reached only with motion vectors. | `src/render/morph.wgsl`, comment in `src/render/morph.rs` |
| Clear the bin-unpacking bind groups at the start of `prepare_preprocess_bind_groups` | `bevyengine/bevy#26095` (bevy_render half: see `../bevy_render/README.mudcrab.md`), ported by hand to 0.19.0's `BinUnpackingBindGroups` | `src/render/gpu_preprocess.rs` |
| Remove the write-only `metadata_staging_pending_buffers` list (a GPU clustering leak) | `bevyengine/bevy#26588`, applied unchanged. Mudcrab turns GPU clustering off on Metal, so it matters on Vulkan and DX12 only | `src/cluster/gpu.rs` |
| Add `FogFalloff::PowerRamp` (fog mode 5): `s = saturate((d - start) / (end - start))`, intensity `min(s^power, max)` with max in the fog colour's alpha, and a fog colour that runs from a near colour (`bi`) to the far colour by the intensity. It draws the weather record's exterior fog (#891) | **Mudcrab's own addition, not a Bevy change** | `src/fog.rs`, `src/render/fog.rs`, `src/render/fog.wgsl`, `src/render/mesh_view_types.wgsl`, `src/render/pbr_functions.wgsl` |
| Add `FogFalloff::PowerRampBlended` (fog mode 6): the same ramp and uniform as mode 5, except that `main_pass_post_lighting_processing` does not fog a draw in the opaque or alpha-mask pass whose `specular_transmission` is 0, and `power_ramp_fog` multiplies `fog_rgb` by `0.8333333` (`1 / FramebufferRange`, #1091). The `skyrim` profile fogs those draws in one full-screen pass (`crates/engine/src/retail_fog.rs`, #891) | **Mudcrab's own addition, not a Bevy change** | `src/fog.rs`, `src/render/fog.rs`, `src/render/fog.wgsl`, `src/render/mesh_view_types.wgsl`, `src/render/pbr_functions.wgsl` |
| Add `RetailPointFalloff`, a marker component for a `PointLight`. The light gets the `RETAIL_FALLOFF` flag (bit 6 of the clustered light flags) and the shader attenuates it by `saturate(1 - d^2 / range^2)`, Skyrim's falloff, instead of `window(d) / d^2`. There is no `1 / d^2`, so `color x intensity / (4 pi^2)` is the radiance that an albedo-1 surface facing the light receives at its centre. Spot lights ignore the marker (#955) | **Mudcrab's own addition, not a Bevy change** | `src/render/light.rs`, `src/render/mesh_view_types.wgsl`, `src/render/pbr_lighting.wgsl` |
| Add `DirectionalAmbientCube`: retail's directional ambient. With it enabled, the ambient term is `mean + slopes . N` per pixel normal (Creation axes, the object LOD shader's map) and its diffuse part is `albedo * ambient`, with no `EnvBRDFApprox` scale. With it disabled (the default) the shader is the original | **Mudcrab's own addition, not a Bevy change** | `src/directional_ambient_cube.rs`, `src/lib.rs`, `src/render/light.rs`, `src/render/mesh_view_types.wgsl`, `src/render/pbr_ambient.wgsl` |

| Add `RetailSurface`: retail's near `Lighting` path for a `StandardMaterial` that sets `retail_surface` (`render/pbr_retail.wgsl`). Unitless light sum, retail attenuation, specular and output tail; no Bevy light model, exposure or shader fog; no back-face normal flip; `SKYRIM_FIRST_STAGE` keeps blended decals in stage 1 (`T = 0`) and `RETAIL_ALPHA_TEST` discards at the authored cutoff in `prepass_alpha_discard`. `None` (the default) is the original | **Mudcrab's own addition, not a Bevy change** | `src/retail_surface.rs`, `src/lib.rs`, `src/pbr_material.rs`, `src/render/pbr_retail.wgsl`, `src/render/pbr_types.wgsl`, `src/render/pbr_fragment.wgsl`, `src/render/pbr_functions.wgsl`, `src/render/pbr_prepass_functions.wgsl` |
| Add `MaterialExtension::instance_alpha_mode`: the alpha mode of one extended material, for an extension that picks the render phase per material. The default returns `alpha_mode()` | **Mudcrab's own addition, not a Bevy change** | `src/extended_material.rs` |
| Retail sun shadow distance fade: `fetch_directional_shadow` returns `mix(1.0, shadow, 1 - (d/S)^16)`, `S` = the last cascade's far bound | **Mudcrab-only** (`RF-LIGHT-GPU-020`), not in Bevy | `src/render/shadows.wgsl` |
| `apply_fog_with_receiver` gates the fog sun-shadow lookup on `MESH_FLAGS_SHADOW_RECEIVER_BIT` (`apply_fog` 5-arg wrapper stays for `grass.wgsl`) | **Mudcrab-only** (`RF-SHADER-013`, reported on the #794 review), not in Bevy | `src/render/pbr_functions.wgsl` |

Every Mudcrab comment starts with `mudcrab:`, so `grep -rn "mudcrab:" src` lists the touched spots.

## Updating or removing this copy

Drop this directory and the `bevy_pbr` entry in the root `[patch.crates-io]` only when **every** carried change is gone. The three upstream fixes below can leave on their own, but the Mudcrab-only hunks (including the retail sun shadow fade in `src/render/shadows.wgsl`, the receiver-only fog shadow in `src/render/pbr_functions.wgsl`, the `prev_weight_at` bound, power ramp fog, retail point-light falloff, directional ambient and the retail lighting path) are not in Bevy: keep them, or port them to the new Bevy source, before this copy is removed. Each hunk's own removal condition is in the "Removal rule" column of [`../BEVY_PATCHES.md`](../BEVY_PATCHES.md). The upstream part: drop the matching hunks when a Bevy release
that Mudcrab uses contains `bevyengine/bevy#26504`, `#26095` and `#26588`, or equivalent fixes (each can go on their own). If Bevy lands a different
change, take Bevy's version. Keep the `prev_weight_at` bound only if Bevy does not fix that read.
After any change run `cargo test --locked -p engine` and the Metal shader-validation run in
`vendor/BEVY_PATCHES.md`, and confirm it reports 0 out-of-bounds reads.
