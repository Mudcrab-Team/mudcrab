# Bevy changes carried by Mudcrab

Mudcrab builds on Bevy 0.19.0. When Bevy has not released a fix that Mudcrab needs, Mudcrab
carries the change in a vendored copy of the crate, wired in through `[patch.crates-io]` in the
root `Cargo.toml`. A carried change is temporary. Replace it with Bevy's own version when Bevy
releases one. Each vendored crate has a `README.mudcrab.md` with its source hash and details.

To add an entry: vendor each published crate unchanged in one commit, apply the change in the next
commit, add a `// mudcrab:` comment at each touched spot, and fill in a row below.

## Every carried patch and its commit

The commits are the squash merges on `main`, so each pull request is one commit there. In pull
requests #801 and #802 the unchanged vendored crate was the first commit and the patch the next, so
the pull request's own commit list shows the patch alone. Pull request #433 (`bevy_image`) added the
crate and the `zstd` change in one commit: compare it with the published crate to see the change.

| Patch | Crate | Pull request | Commit on `main` |
|---|---|---|---|
| bevy#26504, morph descriptor wait and `layer_count` bound | `bevy_pbr` | #801 | `40e0dd22` |
| Mudcrab's own `prev_weight_at` bound (not in bevy#26504) | `bevy_pbr` | #801 | `40e0dd22` |
| bevy#26095, stale GPU bin-unpacking jobs and bind groups | `bevy_pbr`, `bevy_render` | #802 | `d0d908d3` |
| bevy#26588, GPU clustering staging-buffer leak | `bevy_pbr` | #802 | `d0d908d3` |
| `zstd` requirement widened to `0.14.3` (Mudcrab-only) | `bevy_image` | #433 | `67e75c65` |
| bevy#26295 / bevy#26777, return load error on UASTC without compressed formats or short slices | `bevy_image` | #1198 (this PR) | not on `main` yet |
| Bounds-checked RGB8 expansion (Mudcrab-only) | `bevy_image` | this PR | not on `main` yet |
| Retail point-light falloff (Mudcrab-only, #955) | `bevy_pbr` | #955 (this change) | not on `main` yet |
| Original dirty-tree marking fix (superseded by bevy#25419) | `bevy_transform` | #1111 | `d7bd5b041` |
| bevy#25419, send orphaned entity IDs only to the dirty-bit consumer | `bevy_transform` | this PR | not on `main` yet |
| bevy#26151, asynchronous Metal pipeline compilation on macOS | `bevy_render` | revived from #528 | not on `main` yet |

Upstream states below are as of the date in the table.

| Crate | Change | Upstream | Upstream state | Applied | Files | Mudcrab additions | Removal rule |
|---|---|---|---|---|---|---|---|
| `bevy_pbr` | Do not give a morphed mesh the missing-descriptor index `u32::MAX`; bound the `layer_count` read | [bevy#26504](https://github.com/bevyengine/bevy/pull/26504), fixes [bevy#25966](https://github.com/bevyengine/bevy/issues/25966) | **Open**, not merged, 2026-11-18 | PR head `f9a00902b05f4583828f55b4c9d905d3f7e187a2` (3 commits). The Rust hunks apply unchanged to 0.19.0. The shader hunk is ported by hand from `morph.wesl` to `morph.wgsl`. | `src/render/morph.rs`, `src/render/mesh.rs`, `src/render/morph.wgsl` | A `mudcrab:` marker comment in `layer_count`; and the `prev_weight_at` bound (own addition, in the second commit) | Drop the patch when a Bevy release contains #26504 or an equivalent. If Bevy merges a different change, use Bevy's. Keep the `prev_weight_at` bound only if Bevy does not fix that read. |
| `bevy_pbr`, `bevy_render` | Clear stale GPU bin-unpacking jobs and bind groups every frame, so a skipped view (such as a shadow view of a light that left the view) cannot write work items into other jobs' ranges. Fixes flicker and wrong materials on macOS with shadow-casting point and spot lights | [bevy#26095](https://github.com/bevyengine/bevy/pull/26095), fixes [bevy#25595](https://github.com/bevyengine/bevy/issues/25595) | **Open**, not merged, 2026-11-18 | PR head `4c1641e4628ecc79e9a86f32e5e285280221f8a4`. Both hunks are ported by hand: the PR targets Bevy `main`, which has separate bin-unpacking and uniform-allocation resources, and 0.19.0 has only `BinUnpackingBuffers` and `BinUnpackingBindGroups` | `bevy_render/src/batching/gpu_preprocessing.rs`, `bevy_pbr/src/render/gpu_preprocess.rs` | `mudcrab:` marker comments at the touched spots; the port to the 0.19.0 types | Drop the patch when a Bevy release contains #26095 or an equivalent. If Bevy lands a different change, use Bevy's. |
| `bevy_render` | Enable asynchronous pipeline compilation on macOS Metal while keeping explicit synchronous requests and other macOS backends synchronous | [bevy#26151](https://github.com/bevyengine/bevy/issues/26151) | **Open** issue, no upstream PR on Bevy `main`, 2026-11-28 | Ported from draft PR #528 onto `vendor/bevy_render` | `bevy_render/src/render_resource/pipeline_cache.rs`, `bevy_render/src/lib.rs` | `mudcrab:` marker comments; `PipelineCache::effective_pipeline_sync` Metal-only gate (verified in CI by `vendored_bevy_patches::macos_metal_pipeline_sync_selection_runs_in_ci`); `crates/engine/Cargo.toml` enables `wgpu` `std` on macOS for thread-local error scopes | Drop this patch when an upstream Bevy release provides and validates asynchronous Metal pipeline compilation. |
| `bevy_pbr` | Remove a write-only list that leaked one staging buffer handle per view per frame with GPU clustering on | [bevy#26588](https://github.com/bevyengine/bevy/pull/26588), fixes [bevy#26283](https://github.com/bevyengine/bevy/issues/26283) | **Open**, not merged, 2026-11-18 | PR head `88ce16beee7c77fa3d340809bfb34bceffecea70`; the hunk applies unchanged to 0.19.0 | `bevy_pbr/src/cluster/gpu.rs` | A `mudcrab:` marker comment. Mudcrab turns GPU clustering off on Metal (`crates/engine/src/renderer_init.rs`) and keeps Bevy's default (on) on other backends, so this fix matters on Vulkan and DX12 only. Not exercised by the macOS validation run | Drop the patch when a Bevy release contains #26588 or an equivalent. |
| `bevy_pbr` | Add `FogFalloff::PowerRamp`, a power ramp capped by max between two colours, for the weather record's exterior fog (#891). Not a Bevy change: Bevy has no power-ramp fog | none (Mudcrab-only addition) | n/a | not applicable | `src/fog.rs`, `src/render/fog.rs`, `src/render/fog.wgsl`, `src/render/mesh_view_types.wgsl`, `src/render/pbr_functions.wgsl` | `mudcrab:` marker comments; fog mode 5; the near colour travels in `bi` | Drop it only if Mudcrab draws its exterior fog another way. A Bevy release does not replace it. |
| `bevy_pbr` | Add `FogFalloff::PowerRampBlended` (fog mode 6): the same ramp and uniform as `PowerRamp`, but `main_pass_post_lighting_processing` skips the shader fog of a draw in the opaque or alpha-mask pass that does not read the view transmission texture, and `power_ramp_fog` scales `fog_rgb` by `0.8333333` (`1 / FramebufferRange`, #1091). The `skyrim` profile fogs opaque draws in one full-screen pass (`crates/engine/src/retail_fog.rs`, #891). Water, effects and other blended draws keep their shader fog, and grass skips it in its own shader. Not a Bevy change | none (Mudcrab-only addition) | n/a | not applicable | `src/fog.rs`, `src/render/fog.rs`, `src/render/fog.wgsl`, `src/render/mesh_view_types.wgsl`, `src/render/pbr_functions.wgsl` | `mudcrab:` marker comments; fog mode 6; `fogged_by_opaque_composite`; `POWER_RAMP_BLENDED_OUTPUT_SCALE` | Drop it only if Mudcrab fogs its blended draws another way. A Bevy release does not replace it. |
| `bevy_pbr` | Add `RetailPointFalloff`, a marker that gives a point light Skyrim's attenuation `1 - saturate(d / range)^2` in place of Bevy's `window(d) / d^2`, for the placed `LIGH` lights (#955). Not a Bevy change: Bevy has no such mode | none (Mudcrab-only addition) | n/a | not applicable | `src/render/light.rs`, `src/render/mesh_view_types.wgsl`, `src/render/pbr_lighting.wgsl` | `mudcrab:` marker comments; `PointLightFlags::RETAIL_FALLOFF` (bit 6); `getRetailDistanceAttenuation` | Drop it only if Mudcrab shades its point lights another way. A Bevy release does not replace it |
| `bevy_pbr` | Add `DirectionalAmbientCube`, retail's directional ambient (#1010). The `skyrim` profile sets it, and the PBR ambient term then reads `mean + slopes . N` in Creation axes (the object LOD shader's map) instead of one flat colour. The diffuse part is `albedo * ambient` with no `EnvBRDFApprox` scale (Bevy's scale is about 0.4524 at roughness 1; retail adds the ambient raw). The specular ambient part is unchanged. Not a Bevy change: Bevy has one ambient colour per view | none (Mudcrab-only addition) | n/a | not applicable | `src/directional_ambient_cube.rs`, `src/lib.rs`, `src/render/light.rs`, `src/render/mesh_view_types.wgsl`, `src/render/pbr_ambient.wgsl` | `mudcrab:` marker comments; new `GpuLights` fields `ambient_slope_x/y/z` and `ambient_directional`. With the resource disabled (the default, and the `mudcrab` profile) every shader output is the original expression | Drop it only if Mudcrab lights the near scene another way. A Bevy release does not replace it. |
| `bevy_pbr` | Add `RetailSurface`, retail's near `Lighting` path (#1010, SPEC-1). A `StandardMaterial` with `retail_surface` set (the `skyrim` profile) takes a unitless light sum, retail's attenuation, specular and output tail, in place of Bevy's Burley and GGX lobes, `EnvBRDFApprox`, exposure and shader fog; a back face keeps its normal, and the normal map's alpha is the specular mask; a blended surface with an alpha test also discards at its authored cutoff in prepass/shadow passes. Not a Bevy change: Bevy has no way to shade a surface with another game's equations | none (Mudcrab-only addition) | n/a | not applicable | `src/retail_surface.rs`, `src/lib.rs`, `src/pbr_material.rs`, `src/render/pbr_retail.wgsl`, `src/render/pbr_types.wgsl`, `src/render/pbr_fragment.wgsl`, `src/render/pbr_functions.wgsl`, `src/render/pbr_prepass_functions.wgsl` | `mudcrab:` marker comments; material flag bits 20–24; the uniform field `retail_specular`; `PbrInput::retail_specular_mask`; `SKYRIM_FIRST_STAGE` in `retail_blend_selector`; `RETAIL_ALPHA_TEST` in `prepass_alpha_discard`. With `retail_surface` `None` (the default, and the `mudcrab` profile) every shader output is the original expression | Drop it only if Mudcrab draws retail surfaces another way. A Bevy release does not replace it. |
| `bevy_pbr` | Add `MaterialExtension::instance_alpha_mode`, so one extension can leave some of its materials in the base material's render phase (#1010, SPEC-1 section 9.3). The `skyrim` profile draws lit decals (both unblended and blended) before the fog composite with it. Not a Bevy change: Bevy reads one alpha mode per extension type | none (Mudcrab-only addition) | n/a | not applicable | `src/extended_material.rs` | `mudcrab:` marker comments. The default returns `alpha_mode()`, so every other extension is unchanged | Drop it only if Mudcrab draws those decals another way, or a Bevy release lets a material extension choose its alpha mode per material. |
| `bevy_pbr` | Preserve fragment alpha on Skyrim blended draws (SPEC-2 §4.2 sorted draws and SPEC-1 §9.3 first-stage blended decals). A draw can blend even when the base material has the opaque or mask alpha mode. | none (Mudcrab-only addition) | n/a | not applicable | `src/render/pbr_functions.wgsl` | `SKYRIM_SORTED_ALPHA` and `SKYRIM_FIRST_STAGE`, set by the engine's blend specialization | Drop it only if the Skyrim blend paths supply fragment alpha another way. |
| `bevy_pbr` | Retail sun shadow distance fade: `fetch_directional_shadow` returns `mix(1.0, shadow, 1 - (d/S)^16)` with `d` the distance from the view and `S` the last cascade's far bound (the effective shadow range). Bevy ends the shadow abruptly at the last cascade. `RF-LIGHT-GPU-020` | none (Mudcrab-only retail parity) | n/a | Mudcrab's own hunk, written for 0.19.0 | `src/render/shadows.wgsl` | `mudcrab:` marker in `fetch_directional_shadow`; the whole hunk | Keep it while Mudcrab wants the retail fade; port it to `shadows.wesl` when Bevy moves the file (0.20). `vendored_shadow_shader` fails CI if a re-vendor drops it |
| `bevy_pbr` | `apply_fog_with_receiver` gates the directional in-scattering shadow lookup on `receives_shadow` (`MESH_FLAGS_SHADOW_RECEIVER_BIT`), keeping 5-arg `apply_fog` for custom callers (`grass.wgsl`), so a fogged slope of a mesh that does not receive shadows (LOD land and objects) keeps full visibility for that term only while fog colour and density stay unchanged. `RF-SHADER-013` | none (Mudcrab-only; reported on #794 review) | n/a | Mudcrab's own hunk, written for 0.19.0 | `src/render/pbr_functions.wgsl` | `mudcrab:` markers at the parameter, the sample, the 5-arg wrapper and the call; the whole hunk | Drop it if Bevy adds a receiver check to the fog shadow. `vendored_shadow_shader` fails CI if a re-vendor drops it |
| `bevy_transform` | Send orphaned entity IDs only to the dirty-bit consumer. Stale IDs in the ancestor traversal could hide a new subtree that reused an entity index. | [bevy#25419](https://github.com/bevyengine/bevy/pull/25419), fixes [bevy#25416](https://github.com/bevyengine/bevy/issues/25416) | Merged 2026-10-18, milestone 0.20.1 | Backport of `c38fa547bf`, including `did_propagate_after_entity_index_reuse` | `src/systems.rs` | `mudcrab:` marker comments | Drop when Mudcrab uses Bevy >= 0.20.1. See [`bevy_transform/README.mudcrab.md`](bevy_transform/README.mudcrab.md). |
| `bevy_image` | Widen the `zstd` requirement to `0.14.3` for four RustSec advisories | none (Mudcrab-only manifest change) | n/a | see [`bevy_image/README.mudcrab.md`](bevy_image/README.mudcrab.md) | `Cargo.toml` | the whole change | Drop it when the Bevy image release Mudcrab uses accepts the fixed Zstd dependencies. |
| `bevy_image` | Return a load error instead of panicking when loading UASTC KTX2 with `CompressedImageFormats::NONE`, size source slices in 4×4 (16-byte) UASTC blocks, and bounds-check level slices before transcoding | [bevy#26295](https://github.com/bevyengine/bevy/issues/26295), [bevy#26777](https://github.com/bevyengine/bevy/issues/26777) | **Open** upstream issues, 2026-12-12 | Mudcrab's own patch in `vendor/bevy_image/src/ktx2.rs` | `src/ktx2.rs` | `mudcrab:` marker comments; `crates/engine/tests/native_ktx2_loads_in_bevy.rs` tests UASTC loading with `CompressedImageFormats::NONE` and short slices | Drop the patch when an upstream Bevy release fixes UASTC loading with `CompressedImageFormats::NONE` and short-slice bounds checking. |
| `bevy_image` | Check each RGB8 level holds the pixels its header declares before expanding it to RGBA8, and include the depth of 3D textures | none reported | n/a | Mudcrab's own patch, written for 0.19.0 | `src/ktx2.rs` | `mudcrab:` marker comment; `crates/engine/tests/native_ktx2_loads_in_bevy.rs` tests RGB8 expansion, truncated levels and oversized headers | Drop it when an upstream Bevy release bounds the RGB8 expansion. |

## Checking a carried change

Two failure classes have a runtime check: the morph page fault (bevy#26504) and the flicker with
shadow-casting point lights (bevy#26095). `crates/engine/src/vendored_morph_shader.rs` and
`crates/engine/src/vendored_bevy_patches.rs` fail CI if a re-vendor drops a hunk. They do not
replace the runtime check below.

The out-of-bounds read does not fault on every run, so a plain run proves nothing. Use Metal
shader validation in a hidden window and count `Invalid Metal usage` lines. Bevy 0.19.0 without
the morph fix gave 20 in 5 minutes on a release build. The target is 0. Needs a converted pack with
streamed actors, and a closed-loop route JSON around the start cell.

```sh
MTL_SHADER_VALIDATION=1 MTL_SHADER_VALIDATION_REPORT_TO_STDERR=1 MTL_SHADER_VALIDATION_FAIL_MODE=allow \
RUST_LOG=info,wgpu_hal=warn,wgpu_core=warn,naga=warn \
  python3 scripts/workspace.py cargo run --locked --bin engine -- \
  --assets <pack with actors> --worldspace 60 --grid-x 6 --grid-y -12 --stream-radius 2 \
  --always-active --hidden-window --no-render-diagnostics --route <closed-loop route.json> \
  --benchmark-duration 300 --benchmark-vsync --benchmark-output <bench.json> > <run.log> 2>&1
grep -c "Invalid Metal usage" <run.log>
```

Add `--release` for a faithful comparison. Do not set `MTL_DEBUG_LAYER=1`: it writes about 700 MB
of warnings per minute. The engine reads Point-light shadows from `settings.json`, not from a flag.
For the flicker class (bevy#26095), run the same command (lights are on by default; `--no-lights` turns them off) and a `settings.json`
that has `"point_lights": true` and `"point_light_shadows": true`, kept in a scratch `HOME`
so a personal settings file stays untouched. A run with no error lines is evidence, not proof:
a hidden run without validation did not fault even before the fix.

The retail Lighting path (#1010) has GPU pixel checks, `retail_lighting_gpu_tests.rs`: the worked
examples of the near-lighting specification, read back from an offscreen half-float target. They
are ignored by default. Run them with
`MUDCRAB_RETAIL_PIXEL=1 python3 scripts/workspace.py cargo test --locked -p engine --lib -- --ignored retail_pixel --test-threads=1`.
They need a GPU adapter and open no window.

The directional ambient (#1010) has a one-pixel GPU check, `ambient_pixel_tests.rs`: a white plane in
an ambient-only scene. It pins the flat ambient at Bevy's 0.4524 diffuse scale (the `mudcrab` path),
and the cube at the raw retail ambient. It is ignored by default. Run it with
`MUDCRAB_AMBIENT_PIXEL=1 python3 scripts/workspace.py cargo test --locked -p engine --lib -- --ignored ambient_pixel`.
It needs a GPU adapter and opens no window.

## Not carried yet

Bevy and wgpu changes that fix problems Mudcrab has hit, and that are not carried yet: bevy#26246
(wrong materials for the first frames), bevy#25739 (crash when `MeshMorphWeights` is missing),
bevy#26418 (bind group caching, performance) and the wgpu Metal command-buffer work (wgpu#10506,
#10570, #10875), which needs wgpu 30 and so waits for the Bevy 0.20 upgrade. Add a row above when
one is carried.
