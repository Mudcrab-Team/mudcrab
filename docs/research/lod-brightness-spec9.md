# SPEC-9: LOD brightness, tree LOD rows

> AI-assisted text (Claude Code, Mudcrab lead lane).

Static findings for Skyrim Special Edition build `sse-steam-1-7-104`, dated 2026-12-04, restated in
our own words. Transfer status: **UNREVIEWED**. No game launch, live trace or frame capture was run.
Only the rows that Mudcrab code cites are here. The row IDs are the IDs of the source document.

"Confirmed" means a second reader confirmed the claim independently of its author. Both readers
were models of one family.

## B3: tree LOD

| ID | Fact | Confidence |
|---|---|---|
| RF-S9-B3-1 | While the full reference's cell is loaded (cell state byte 7), the billboard fade is `F = 1 − t`, where `t` is the fade of the full reference's root fade node. The billboard is hidden when `F ≤ 0`. | high |
| RF-S9-B3-2 | `fFadeInTime:LOD` is compiled to 1.2 s. The step cap is 0.1. No shipped or installed settings file that was checked sets it. | high |
| RF-S9-B3-3 | The full tree's fade node adds `min(dt / 1.2, 0.1)` on each visible call, up to 1. That `dt` is the frame time is inferred. | high for the rule |
| RF-S9-B3-4 | This fade route has no fade-down. The compiled 2.0 s fade-out time belongs to another route. | high for the route read |
| RF-S9-B3-5, B3-6 | Tree node classes ramp. A tree with a plain fade-node root would jump to a complete fade (inferred). Which meshes the tree records use was not read. | high for the chain; low to medium for the jump |
| RF-S9-B3-10 | In any other cell state the refresh writes `F = 1` at once. No billboard ramp on return was seen. | medium |
| RF-S9-B3-13, B3-14 | The depth-variant pixel shader discards a pixel when `F + T − 1 < 0`. `T` is the table below. | high |
| RF-S9-B3-16 | The colour pixel shaders do not stipple. | high |
| RF-S9-B3-17, B3-18 | The depth prepass draws the tree group, and the colour stage draws it with depth test equal. That the stipple reaches colour this way is inferred. | high for the code paths |
| RF-S9-B3-20, B3-22 | Alpha below `trunc(128 × propertyAlpha) / 255` is discarded; an equal value passes. At property alpha 1 the reference is 128/255. | high |
| RF-S9-B3-23 | The live property alpha was not established. | unverified |
| RF-S9-B3-25 | The atlas uses clamp addressing. The filter was not established. | high for clamp; low for the filter |
| RF-S9-B3-26, B3-27 | Colour is `atlas.rgb × (s × sunDiffuse + ambient)` with `s = −sunDirection.z` and alpha 1. The two colours come from the `WTHR.NAM0` sunlight and ambient rows. | high (B3-27: earlier review, not re-read) |
| RF-S9-B3-28 | The tree shader has no `SunlightScale`, light fade, directional ambient, point lights, vertex colour, normal, fog or output limiter. | high |
| RF-S9-B3-29 | `s` is not clamped. On the ordinary exterior branch the sun is above the horizon at every hour. | high |
| RF-S9-B3-31 | The opaque fog and occlusion composite covers tree pixels (inferred, capture-only). | medium to high |

The day-part and weather mix of the sun colour, with bytes over 255 and no sRGB decode, is row
RF-S9-B2-13.

### Stipple table

Index `4 × (pixelX & 3) + (pixelY & 3)`.

| `pixelX & 3` \ `pixelY & 3` | 0 | 1 | 2 | 3 |
|---|---:|---:|---:|---:|
| 0 | 1/255 | 8/15 | 2/15 | 10/15 |
| 1 | 12/15 | 4/15 | 14/15 | 6/15 |
| 2 | 3/15 | 11/15 | 1/15 | 9/15 |
| 3 | 254/255 | 7/15 | 13/15 | 5/15 |

Pixels kept in each 4 × 4 block:

| `F` | 0 | 0.004 | 0.25 | 0.5 | 0.75 | 1 |
|---|---:|---:|---:|---:|---:|---:|
| Kept of 16 | 0 | 1 | 4 | 8 | 12 | 16 |

## Not established

- Visible calls per frame per tree node. STAND-IN(#1215): Mudcrab takes one fade step per rendered frame.
- The tree atlas filter and mips. STAND-IN(#1215): Mudcrab filters linearly with 16x anisotropy.
- What the billboard does when the full tree unloads, beyond the static reading in RF-S9-B3-10.
