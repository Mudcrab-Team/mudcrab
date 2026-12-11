# Engine LOD architecture

Native LOD for the Bevy runtime. Current terrain LOD geometry joins
`WORLD_LAYER`, so it appears in the water reflection pass by design
(`render.rs`, `REFLECTION_VIEW_LAYERS`); reflection cost is budgeted.

## Hybrid object direction

[Bill's proposal](https://github.com/Mudcrab-Team/mudcrab/issues/203) and
[Taylor's agreement](https://github.com/Mudcrab-Team/mudcrab/issues/203#issuecomment-6086560142)
add a cluster-LOD experiment within native LOD. The direction is
meshoptimizer-based cluster selection with indirect draws, alongside authored
and automatically generated conventional LOD. It does not select Bevy's
experimental meshlet renderer.

Keep four responsibilities separate: world residency decides which source
objects are available; eligibility and state decide which may render;
geometry detail chooses a representation; draw submission sends its visible
work to the backend. Cluster detail must reuse native streaming, validation,
per-object identity, and drawable handoff. It cannot become another world or
gameplay-state owner. Terrain, small meshes, trees, and unsupported material
families keep dedicated routes; spatial HLOD remains a later option for
reducing settlement batches.

The [hybrid object LOD contract](hybrid-object-lod.md) records proposed payload,
capability, fallback, and acceptance choices. Those choices require review;
the agreement authorizes prototyping, not a finished renderer or a default
change. Reflections proceed independently through SSR with planar fallback,
then SSR with probes and the planar camera disabled, each with its own gates.

## Tier model

Fixed spatial tiers past the full-detail grid: 4-, 8-, 16- and 32-cell blocks
(`side_cells` 4/8/16/32, DynDOLOD GEOM-01). Only terrain imported from the retail files has the
32-cell tier. Self-built terrain, object LOD and tree LOD stop earlier. Block size, mesh source, distance
policy, and variant stay separate dimensions (ARCH-03). Per-worldspace LOD
origins anchor chunks; floor division rounds toward negative infinity so a
position just west of zero lands in cell -1 (GEOM-02). `worldspaces` needs
origin columns in world database schema 6.

Terrain selection remains tier-based. The proposed object experiment selects
detail by projected geometric error inside the residency policy; it does not
replace the terrain tiers, chunk index, or full-detail grid. Block size,
object draw range, and a cluster's error threshold remain independent.

## Streaming integration

`plan_cells`/`collect_cells` key on single cells with generation-guarded
stale discard and a default of one commit per frame
(`max_cell_commits_per_frame`, tunable in `EngineConfig`). Chunks get a parallel key space
`(world, tier, anchor)` sharing the same commit budget and epoch handling,
so fast travel cannot strand half-loaded chunks. Unload uses hysteresis:
drop a tier only when the camera leaves tier range plus a margin ring, so
boundary oscillation does not thrash loads.
Each tier queries, admits, retains and unloads at its own reach plus two
cells. With the default reach of 17/33/92/92 cells that is 19/35/94/94 cells for
tiers 4/8/16/32. Coarse tiers retain inner coverage for fallback while finer data is
pending or unavailable.

## Distance configuration (Skyrim INI parity)

Tier reach and the full-detail grid use Skyrim's own setting names, so values a
player, mod manager or LOD generator writes for Skyrim carry over unchanged.
`--ini <path>` reads a `Skyrim.ini`/`SkyrimPrefs.ini`-format file; files apply
in the order given, later files override earlier ones key by key, and explicit
command-line options override every file wherever they appear
(`crates/engine/src/skyrim_ini.rs`).

| Section | Key | Effect |
|---|---|---|
| `[General]` | `uGridsToLoad` | full-detail grid: `stream_radius = (uGridsToLoad - 1) / 2`; odd values only |
| `[TerrainManager]` | `fSplitDistanceMult` | terrain split rule (below) |
| `[TerrainManager]` | `fBlockMaximumDistance` | object LOD outer cut; terrain view reach, times `fSplitDistanceMult` (stand-in below) |
| `[Display]` | `bEnableLandFade` | land fade of the lowering rectangle (below); compiled default 1 |
| `[LOD]` | `fFadeInTime` | seconds of that fade; compiled default 1.2 |
| `[TerrainManager]` | `fBlockLevel0Distance` | object LOD split from level 8 to level 4 |
| `[TerrainManager]` | `fBlockLevel1Distance` | object LOD split from level 16 to level 8 |

The same reader honours the `[Grass]` keys listed with their defaults and effects
in [Runtime grass](grass.md#skyrim-ini-settings).

Terrain follows retail's block rule (RF-LOD-001, RF-LOD-003, RF-LOD-011). A
block of `level` cells is replaced by its four children while the planar
distance from the camera to the block's box is under `fSplitDistanceMult` x
`level` x 2,048 x sqrt(2) units: 34,756 / 69,512 / 139,023 units at levels 8 /
16 / 32 with the default 1.5. The blocks are the aligned `level`-cell blocks
that start at the worldspace LOD origin. Wider nodes always split. A level-32,
level-16 or level-8 block that is not split draws its own tier, and otherwise
tier 4 draws (SPEC-9 rows RF-S9-A3-2 and RF-S9-A3-3, unreviewed transfer). A block
that touches the whole `uGridsToLoad` square around the camera's cell always
splits (row RF-S9-A3-5, unreviewed transfer). The edges are block-aligned steps, not circles, so where a tier
ends depends on where the camera is inside its block. For example, put the camera
at the centre of the cell that starts an aligned block (origin 0 or -96). East of
it, tier 4 covers cells 0 to 15 and tier 8 covers cells 16 to 31. West of it,
tier 4 stops at cell -8 and tier 8 at cell -32. A pack that holds no level-32 chunk near the camera,
such as a pack converted before this tier existed, draws tier 16 wherever level 32 would draw.
STAND-IN(#1231): retail also reads a cell visibility bitset (SPEC-9 row RF-S9-A3-6, unreviewed transfer); Mudcrab permits every block.

Terrain blocks replace each other as whole blocks (SPEC-9 row RF-S9-A3-9, unreviewed transfer).
The retail time between the attach of a replacement and the removal of the old block is not
known, so the rule below is Mudcrab's own and stays simple. It has three parts, all in
`update_terrain_lod_visibility` and `plan_lod_chunks`, and one property test
(`the_handoff_rule_keeps_its_invariant`) covers the first two.

1. **Replace whole, only when every child is ready.** A block that was drawing is replaced by its
   children only in a pass where every child chunk that the pack lists is ready and the query for
   the child tier has answered. A tier counts as answered only after a query of the current
   generation returned. A query that is in flight, failed and waits for a retry, was never
   submitted (requests paused, queue refused), or was cleared by a camera move has not answered,
   so the parent stays. A query that failed for good keeps the parent as well: the children are
   never learned, and the whole block is better than a gap.
2. **Resolve the chain in one pass.** A block that stays whole is called held. A candidate is held
   when it drew whole in the last selection (it was the wanted block and it drew), or when it
   succeeds such a block: every ancestor between
   them splits and is not held itself. The walk goes from the widest block down and decides each
   block once, so a chain 32, 16, 8 settles in one pass and the next pass finds the same answer.
   A parent that became ready over finer terrain that already draws is not held, and neither is a
   parent that only stands in over a sibling that is still loading (a partial fallback). "Drew"
   reads the last applied selection, which includes quadrants drawn by a finalized batch and the quadrants
   of a level-32 chunk in the quadrant layout.
3. **Unload only what no longer draws.** A resident chunk stays while it is inside its tier's
   unload radius or the last selection draws it, so a replacement is attached before the old
   chunk goes, and a quadrant that a ready parent omits keeps its finer chunk. A chunk that
   failed and draws nothing is dropped beyond its radius and is not retried. Level 16 queries and
   keeps chunks out to the full view reach, even where level 32 is the widest tier: a cell whose
   level-32 block cannot draw has no other surface, so its fallback must be in range.

A quadrant that the children omit is filled by the ready coarser patch of the same cell, as the
per-quadrant selection does everywhere: it takes the finest ready tier at least as coarse as the
wanted tier, and the later passes with the same inputs give the same answer. A whole level-32 block
cannot fill one quadrant, so after it splits, a quadrant that its children omit stays empty. Whether
retail fills such a quadrant is unverified (#1248).
STAND-IN(#1248): the handoff rule is not the retail rule. Narrowing the level-16 reach to the
cells where a level-32 block draws is a possible saving; it is not done because it needs a
per-block query.

A whole level-32 block counts as an available tier only while it draws. A block that has
split gives up its availability, so the finer tiers answer for their own quadrants.

Terrain draws out to `fBlockMaximumDistance` x
`fSplitDistanceMult` (375,000 units, 92 cells), measured from the centre of the camera's cell.
STAND-IN(#1232): retail terrain selection reads no maximum distance (SPEC-9 row RF-S9-A3-8, unreviewed transfer) and its projection limits the view.

Near-to-LOD overlap uses retail's vertex-shader lowering rule: LOD land vertices stay in the
drawn scene and drop inside the loaded near-terrain rectangle minus 15 units, while distant LOD
beyond 70,000 units receives retail's clip-depth bias. Tier selection evaluates continuous
planar camera coordinates (`update_terrain_lod_visibility`). Each frame it repeats the split
tests that decided the current selection. It refreshes when one of them has another answer, or
when the camera enters another cell.
So a tier changes in the frame that the camera crosses its split distance (#1205). Retail instead
refreshes part of its tree on every update (RF-S9-A7-6, unreviewed transfer).

Only LOD land gets the lowering and the clip-depth bias. Object LOD and tree LOD get neither, and
the bias changes clip Z only, not clip W. Retail draws object and tree LOD before LOD land in the same
pass with no hardware depth bias, so the land bias alone puts land behind object LOD where the two
overlap (static, two independent reads; unverified in game). Water, near water included, gets the
same clip-depth bias and no lowering (SPEC-9 row RF-S9-A2-4, unreviewed transfer). LOD water is not
drawn yet.

The level-32 land mesh of a block leaves out deep submerged terrain that the level-16 meshes keep.
On the Tamriel pack, every level-16 triangle outside the level-32 coverage of the checked blocks
lies below the sea plane, except a flat patch of about 540 triangles in one block (probably a lake
bed, unverified). The whole-block level-32 tier counts as available for every quadrant of its
block, so the level-16 sea floor under it stays hidden, as the finer tiers do under any block that
draws. Until LOD water is drawn (#1236), such areas show the background. This is a missing feature
and not a stand-in: nothing is drawn in place of the water. The water shapes of the same blocks
are the retail cover for these areas (#1236, unreviewed transfer).

All LOD land materials bind one storage buffer that holds the rectangle. A change writes that
buffer only. It does not modify a material, because Mudcrab would then prepare every LOD land
material and specialize every entity that draws with one again.

Two `PostUpdate` passes own the rectangle. The pass before the asset events removes lost cells and
applies a render-origin rebase, so both reach the render world in their own frame. The pass after
`CheckVisibility` adds cells. An added cell can reach the render world one frame later, which only
delays the lowering.

The rectangle follows SPEC-9 rows RF-S9-A7-1 to RF-S9-A7-3 (unreviewed transfer). It is the whole
loaded grid. On each edge, one probe reads the boundary cell on the centre row or column. When that
cell has near land with a fade value below 1, the edge moves in by one cell. A missing cell, a cell
without land and a cell whose land is wholly hidden leave their edge in place. With `bEnableLandFade`
on, a value starts at 0 and each frame adds `min(frame time / fFadeInTime, 0.1)`. Mudcrab keeps one
value per cell and does not blend the near land in.
STAND-IN(#1224): the retail qualifying quadrant, the two direct-set conditions and the draw of a fading cell are not known (unverified).

Mudcrab also limits the rectangle to cells that its streaming allows. A cell is
allowed if its near terrain is ready, or if it is proven to have no near land: it is resident
without terrain and without a `LAND` record, or the database has no `CELL` record for its grid
square. A cell whose `LAND` record the pack omitted (#1210), a cell whose load failed in any other
way, and a cell that is not loaded yet keep their LOD land up. The engine logs each of these loads
(#1208, #1210).
STAND-IN(#1223): the retail rule knows no cell that is still loading, so this limit is a Mudcrab choice.

The query and keep radius of a tier is its parent's split distance plus the
parent's cells, or the reach of the `uGridsToLoad` forced split when that is
larger. The widest tier and level 16 reach the view reach: 17 / 33 / 92 / 92 cells at the
defaults, and 17 / 33 / 92 cells without level-32 chunks
(`TerrainLodDistances::reach_cells`).

Child worldspaces whose `WRLD PNAM` bit `0x02` (`Use LOD Data`) is set inherit
their `parent_world` terrain and object LOD chunks and grid origin via
`EnvironmentCatalog::worldspace_lod` (`lod_data_worldspace`). A missing parent
or inheritance cycle logs once and disables LOD for that worldspace.

### LOD water at run time

Retail `.btr` `WATER` shapes compiled into terrain chunks (`water_cell_<x>_<y>` for segmented
width-4 water, `water_block` for wider blocks) are tagged with `LodWaterSurface` and swapped to
`WaterMaterial` (`WaterExtension::for_lod`) on `WATER_LAYER` without shadows or depth prepass.

- `[Water]` INI flags (all default `1`, RF-S9-A4-2, RF-S9-A4-4): `bUseWater` gates LOD water
  drawing, `bUseWaterReflections` gates planar reflections, and `bUseCubeMapReflections` gates sky
  dome reflections.
- **Vertex & fragment (RF-S9-A4-7, RF-S9-A4-8):** `water.wgsl` applies `lod_clip_z_bias` with no
  land lowering drop and skips `bed_depth` and `refracted_scene`.
- **Segment filter (RF-S9-A4-12, RF-S9-A4-13, Rule 11):** On width-4 water inside the `uGridsToLoad`
  square, a cell segment is hidden when full-detail water (`FlatWaterBody`) is attached for that
  cell; missing cells and cells outside `uGridsToLoad` keep their segment. Wider blocks are culled
  only as whole shapes by block tier selection. `uLargeRefLODGridSize` is never consulted.

STAND-IN(#1236): LOD water renders opaque without blending (`AlphaMode::Opaque`,
`specular_transmission: 0.0`) until RF-S9-A4-11 (unverified transfer) is captured, uses near-water
default colours and normal factors until LOD water constants are captured, and maps retail cell
attach states 6/7 (RF-S9-A4-12, unverified transfer) to resident `FlatWaterBody`.

### Object LOD at run time

The converter publishes object chunks (retail `.bto` imports) as separate files listed in the
additive table `lod_object_chunks`, with its own R-tree and the same row contract as terrain
chunks. A pack without the table has no object LOD and the engine does nothing for it. The
object path (`streaming/lod_objects.rs`) works as follows.

- **Rule (RF-LOD-004, RF-LOD-005, RF-LOD-006).** A block is dropped when its box distance is at or beyond
  `fBlockMaximumDistance`, checked at every visited block and never scaled. Otherwise a level-16
  block splits under `fBlockLevel1Distance` x sqrt(NAMA) and a level-8 block under
  `fBlockLevel0Distance` x sqrt(NAMA), or whenever its closed cell-edge rectangle overlaps
  `[camera_cell - floor(uLargeRefLODGridSize / 2), + uLargeRefLODGridSize]` on both axes
  (counting boundary contact, while exterior LOD draws and `uLargeRefLODGridSize > 0`).
  `NAMA` is read from the active worldspace's `WRLD NAMA` (falling back to `1.0` when absent or
  invalid; retail uses `0.25` for Whiterun, Markarth, Windhelm and Alftand), while block selection
  follows `WRLD PNAM` bit `0x02` to the parent worldspace when set.
- **Tiers (RF-LOD-004).** The engine measures squared XY distance from the continuous camera
  position to the block rectangle. It uses strict comparisons at the default distances of 60,000,
  90,000 and 250,000 world units (the Ultra preset, #949). Movement within a cell can change the selected tier.
- **Hand-over.** An outgoing chunk stays visible while any selected replacement in its block is
  waiting for budget or loading. The replacements stay hidden until the same pass that retires the
  outgoing chunk. If a replacement stalls or fails, the outgoing chunk retires at the deadline
  and any available replacements draw. Retail fade and hysteresis are unverified (skyrim_decomp#675).
- **Loaded cells.** A tier-4 chunk carries cell-tagged pieces (`object_cell_<x>_<y>_<n>`, with
  `LodObjectCell`). A piece stays visible until its cell's full-detail models are ready, then stays
  hidden until the full-detail cell unloads.
- **Large references.** The `WRLD.RNAM` importer requires exact equality of the header and
  placement keys. The reviewed default widths are 5 and 9. The per-cell promotion path
  skips fixed-center worldspaces and resolves full references. A retail demotion branch has a
  cap of one cell by default. The marked tier-4 filter uses a strict deadline comparison
  after a 2,000 ms delay. See [reviewed retail facts, G01–G04](https://github.com/Mudcrab-Team/skyrim_decomp/pull/821/files).
  The engine keeps marked LOD when projected membership or model readiness is incomplete.
  STAND-IN(#913): Mudcrab sweeps the outer ring around the camera's cell and uses the configured
  width (11 by default) across profiles. It uses Bevy virtual time and switches ownership when a replacement can draw.
  Same-worldspace moves share the demotion cap, with cells retired in sorted order and
  admission bounded by one large window.
- **Shared atlas.** When the worldspace has a row in `lod_object_atlases`, its chunks reference one
  KTX2 file (`lod/<world>/objects_atlas.opensky-srgb.ktx2`). The engine hash-checks it like a chunk, loads it
  once and keeps the handle, so every chunk shares the image. A chunk that embeds its atlas (an
  earlier pack) loads as before.
- **Normal atlas material.** Compiler 6 preserves the BTO vertex basis and lists the optional linear
  atlas and its hash in `lod-manifest.json`. After the normal image loads, the object material uses
  signed RGB with blue as Z and transforms the result through the vertex basis for diffuse lighting.
  Both slots use clamp addressing and 16× anisotropy (skyrim_decomp#948). Older chunks and chunks
  with a missing atlas, failed load, or missing basis retain the standard material.
- **Object LOD lighting (#946, skyrim_decomp#1003).** The lighting depends on the visual profile
  (`visual-profiles.md`). Under `skyrim` the shader uses the retail terms on raw values:
  `(sun + ambient) × diffuse × vertex colour`. Ambient is the weather directional ambient mean plus
  the dot of the model-space normal with the three rows. The rows come from the creation-axis
  slopes, mapped to runtime axes (X, Z, −Y) and rotated into model space with the transpose of the
  normalised world columns. Sun is the saturated dot of the model-space normal and the rotated
  to-sun vector, times the weather sunlight colour and the image-space sunlight scale. The mesh
  has no point lights, no emission and no vertex-colour multiplier for technique 13 (white). The
  normal is model space: the atlas basis is not rotated into the world. There is no exposure, no
  engine illuminance and no cast shadow. Haze comes from the retail fog composite, so the
  material stays in the opaque or alpha-mask pass without transmission. A world without the
  default weather or climate timing is black and logged once. Under `mudcrab` the material keeps
  the earlier terms: the engine ambient illuminance, the view exposure and the Bevy sun. The
  near objects of both profiles use the engine light path (#1010).
- **Fail closed.** The rows are validated (canonical path, SHA-256, bounds, build identity) and
  every file of every tier, and the shared atlas, is hash-checked, one IO-pool task per file. A bad row, a missing file
  or a wrong hash logs one error and turns object LOD off for the pack. No chunk is skipped on its
  own, and the failure stays through worldspace changes until the pack changes.
- **Order and limits.** The system runs inside the commit window: after `plan_lod_chunks`,
  `collect_cells` and `collect_lod_chunks`, before
  `finish_streaming_commit_budget` and before `update_render_origin`, so a root spawned in the
  frame the origin shifts is rebased in that frame (it carries
  `LodChunkGridOrigin`, like a terrain chunk). Spawns follow `cell_requests_allowed` and the
  commit budget. They do not use the scene-request admission, which is for terrain's streaming
  controls: an object chunk is one asset-server load, bounded by the commit budget.
- **Doors.** The verified rows are kept while the worldspace is unchanged, so an interior visit
  drops the roots but does not read or hash the rows again.
- **Not yet.** Fade and scene-name validation of object chunk GLBs remain unimplemented.

### Tree LOD at run time

The converter publishes retail tree LOD (`.lst`, `.btt`, and atlas) as additive world-database
tables `lod_tree_chunks` and `lod_tree_atlases` (`crates/converter/src/lod/trees.rs`, `#901`). A
pack without those tables has no tree LOD. The runtime path (`streaming/lod_trees.rs`,
`streaming/lod_tree_material.rs`) works as follows:

- **Selection.** Only 4-cell (`LodTier::Tier4`) blocks load. A block loads while the planar squared
  distance from the continuous camera XY position to its box is strictly below
  `fTreeLoadDistance` squared (`75,000` default; `[TerrainManager]` in `Skyrim.ini`).
- **Geometry and atlas.** Each tree instance expands into two crossed upright quads (`8` vertices,
  `12` indices) rotated around the vertical axis without billboarding toward the camera, sampling
  its UV sub-rectangle from the worldspace's shared `trees_atlas.opensky-srgb.ktx2` atlas.
- **Fade.** A billboard draws `F = 1 − t`, where `t` is the fade-in of the attached full tree:
  `t` rises by `min(dt / 1.2, 0.1)` per rendered frame from 0 to 1. A billboard without a full tree
  has `F = 1` at once, with no return ramp. Rows RF-S9-B3-1 to B3-10 of
  [SPEC-9](../../research/lod-brightness-spec9.md). STAND-IN(#1215): one fade step per rendered
  frame, and an initially disabled reference hides its billboard at once. The full tree itself does
  not fade in yet (`#1217`).
- **Stipple and alpha.** `shaders/lod_tree.wgsl` and `lod_tree_prepass.wgsl` discard a pixel when
  `F + T − 1 < 0` (the 4 × 4 table of RF-S9-B3-13 and B3-14) and keep alpha at `128 / 255` and
  above (RF-S9-B3-20, B3-22). The atlas clamps. STAND-IN(#1215): linear filtering with 16x
  anisotropy. STAND-IN(#1216): the colour pass repeats the stipple instead of testing equal depth.
- **Lighting.** Under `skyrim` the colour is `atlas × (s × sun + ambient)` with the raw
  `WTHR.NAM0` sunlight and ambient colours and `s` the unclamped height of the direction toward the
  sun. It takes no `SunlightScale`, directional ambient, shader fog or output limiter
  (RF-S9-B3-26 to B3-29); the opaque fog composite fogs it.
  STAND-IN(#946): the single exterior weather, with no transitions.
  A weather that lacks a sunlight colour, ambient colour or `DALC` block in any day part is not
  mixed in part. STAND-IN(#1007): the trees then take the near objects' fixed day light, and each
  missing value is logged once per world. A world without a sun direction takes no sun and is
  logged once.
- **Fail closed.** Chunk files and the shared atlas pass SHA-256 checks before admission; missing or
  corrupted payloads log once and disable tree LOD cleanly for the pack. Transient I/O and query
  errors retry up to three times with capped backoff before disabling cleanly.

Terrain chunks cut from retail `.btr` blocks (see the
[LOD compiler](../converters/lod-compiler.md#retail-terrain-import-the-default-source)) use the
same quadrant nodes and handoff. A quadrant mesh may have any vertex count and no vertex
colours, and a source cell may have one to four quadrants (the retail mesh does not cover the
edge of a worldspace). The material carries the colour map and a normal map applied against a
constant reference frame.

A level-32 chunk is the exception: it holds one `terrain_block` node with one mesh, the retail
triangles uncut, and no source-cell, group or quadrant nodes. A level-32 block is drawn whole or
not at all, so it has no part to hide or to hand off. The engine marks the node with
`TerrainBlockCoverage`, never batches it, and draws it while its block is the wanted tier at the
cell of the block nearest the camera. A ready block counts as the level-32 tier for every quadrant
under it, so a finer quadrant under a drawn block hides. A block that holds a land-hide quadrant is
not an available tier: the finer tiers stand in. The forced split of the loaded-grid square keeps
such a block from being the wanted tier. A pack made before the whole-block layout may hold
level-32 chunks of the quadrant layout, and the engine still reads them. The cut layout cost
128,644 mesh primitives for Tamriel alone; the whole-block layout has 36 (#1239).

Under the `skyrim` profile, LOD land is shaded by retail's LOD land rules (static reading,
https://github.com/Mudcrab-Team/skyrim_decomp/pull/946 G02 to G05; SPEC-9 rows RF-S9-A1-1 to
RF-S9-A1-9, transfer unreviewed; visual parity is unverified):

- The block diffuse is multiplied by the noise factor `m = 0.37 + 0.833333 x lerp(noise, 0.37,
  0.8 h)`. The noise is `textures/terrain/noise` at three times the block UV, with wrap, linear
  filtering and mip 0.
- The block diffuse and normal are read at mip 0 with clamp and linear filtering. The normal is
  `2 rgb - 1` and is not normalized.
- The vertex colour is white. There is no sun shadow mask and no specular. The sun, directional
  ambient, fog and first output stage are those of the other retail `Lighting` surfaces.
- No setting scales the noise or the LOD land colour.

Which point lights reach LOD land in retail play is unverified. The map-overlay keys are not
drawn.

Defaults are the Ultra preset's `[TerrainManager]` values from the game's `Ultra.ini`
(#949): `fBlockLevel0Distance` 60000, `fBlockLevel1Distance` 90000, `fBlockMaximumDistance`
250000, `fSplitDistanceMult` 1.5 and `fTreeLoadDistance` 75000. The High preset (35000, 70000,
250000, 1.5) was the default before #949. `--ini` overrides each key. The retail terrain rule
uses only `fSplitDistanceMult` (and the view reach stand-in); the two block distances drive object LOD.
`[General] uLargeRefLODGridSize` sets the width of the large-reference grid: 11 by default (an odd
number from 1 to 31; the compiled default 9 was the earlier fixed width). Other Ultra defaults
with no consumer yet: `[LOD] fLODFadeOutMultObjects` 30, `fLODFadeOutMultActors` 15,
`fLODFadeOutMultItems` 10, and `[Display] fMeshLODLevel1FadeDist` and `fMeshLODLevel2FadeDist`
999999. The initial terrain slice was measured and
accepted at a 4/8/16-cell reach under the earlier rule (block distances times
`fSplitDistanceMult`, compared by Chebyshev cell distance). The
[`cb617fc0` candidate](../../research/lod-rc-20261002.md) was approved visually
at the Skyrim defaults under that earlier rule (12/25/91 cells); performance at
that reach was deferred and has not been measured. The retail terrain rule above
replaced it, so `--ini` values no longer reproduce those runs.
The camera far plane follows the largest configured reach.

Terrain selection does not read the large-reference grid flag 0x8000 of object LOD: retail terrain
tests the `uGridsToLoad` overlap flag instead, and RF-LOD-006 is wrong for terrain (SPEC-9 rows
RF-S9-A6-1 and RF-S9-A6-2, unreviewed transfer).

Not yet honoured: `fTreeLoadDistance` (Phase 3), the `[LOD]` fade-out multipliers, the mesh LOD
fade distances, and the Skyrim quality presets themselves. The engine does not search for the user's
`My Games` INI files; a launcher or script passes them explicitly.

Handoff: each GLB chunk has a stable source-cell node with separately
hideable terrain and object groups, and compatible material batches beneath
each group. A terrain group hands over to another LOD tier only when that tier
has passed scene/dependency validation and is ready to present. Near terrain
does not hide LOD land: the vertex shader lowers it inside the rectangle of
ready near terrain, and only `XCLC` land-hide flags hide a LOD quadrant. An
object group hides its LOD only when the matching full cell is ready to present;
`CellStatus::Resident` alone is insufficient. Phase 2
must settle how a group with mixed-ready or failed near models transitions
without holes or duplicates. Bounds are conservative and include every
emitted component, tested across chunk and world boundaries (GEOM-05/06,
RUN-07).

Failure policy: keep metadata for transient chunk I/O errors; queue at most
three retries after 1/2/4 seconds, within shared commit budget and current
generation. Missing payloads, hash mismatches and invalid scene content remain
terminal. Existing ready coarser data remains eligible for handoff. Bevy 0.19
`AssetServer::load` restarts an observed failed asset synchronously; avoid
polling cached failure from asynchronous `reload` as a new attempt.
Synthetic-clock scheduling and file hash fixtures cover classification,
duplicate-queue prevention and retry bounds. End-to-end reader fault injection
and target-hardware recovery captures remain acceptance work.

Screenshot readiness waits for queued loads and retries and rejects current
unrecovered chunk/query failures. Successful recovery does not block a PNG.
The smoke-capture scripts still require zero cumulative LOD failures: they
certify a fault-free run, not recovery. Recovery acceptance needs a separate fault-injection
protocol that records the failure, verifies bounded retries and eventual
drawable coverage, and does not erase the cumulative diagnostics.

The shared commit cap is unchanged. Pending LOD work reserves one commit
when the cap exceeds one; at cap one, near cells and LOD alternate priority.
Cell crossings retain immutable queued chunk metadata only if it belongs to
the current worldspace and remains in range. Old query responses are still
discarded by generation. Only transient SQLite busy/locked/IO failures retry
at most three times after 1/2/4 seconds in the same generation. Invalid
metadata is terminal and remains fail-closed; persistent failures remain visible in
cumulative diagnostics and the unrecovered gauge.

## Camera, shadows, fog

Camera far is currently `CELL_SIZE * (stream_radius + 2) * 2` (`app.rs`),
32,768 units at the default radius 2. Once terrain LOD chunks arrive it
extends to cover the largest configured tier reach (`streaming/lod.rs`). The sun shadow range is `[Display] fShadowDistance`
(default 10000, from Ultra), limited by the drawn grid where that is smaller. LOD range must be set together with the far plane and fog; distant
shadow coverage needs its own quality and cost decision. `SkyrimClear` fog
reaches its maximum amount of 0.85 at 53,289 units (`sky.rs`), so it does not
make geometry beyond that distance invisible. See the
[Phase 0 evidence](../../research/lod-phase0-evidence.md).

## Render path

- Current terrain LOD meshes render with the same GPU preprocessing, indirect draw, and
  HZB path as full geometry; the existing proof bridge (`render.rs`)
  covers them without special cases.
- Object cluster selection and its indirect command path are proposed work,
  separate from that existing bridge. Probe adapter capabilities; provide a
  bounded Metal path without GPU draw-count support. Buffer overflow must
  preserve a complete coarse representation, never silently omit geometry.
- Billboards get a dedicated material (see `billboard-generation.md`).
- Dynamic proxies are ordinary entities with distance/state systems (see
  `lod-runtime-proxies.md`), spatially bucketed, never full-scene scanned
  per frame (RUN-05).

## Delivery plan

The initial terrain slice is implemented and delivered for scoped human
testing. The latest [Fiji handoff](../../research/lod-rc-20261002.md) records
source, asset validation and human sign-off at the Skyrim-default reach; its
performance was deliberately not measured. The
[earlier handoff](../../research/lod-rc-20260930.md) records scripted captures
and unchanged performance gates at the 4/8/16-cell reach. Terrain quality
remains coarse; performance at the new reach, moving-camera, recovery, and
long-session acceptance remain open. Launcher reporting is implemented separately from that candidate.

The table below describes full phase acceptance, not implementation status.
A green build or completed task list does not open its dependents; each gate
needs recorded evidence and review. The
[Phase 0 evidence](../../research/lod-phase0-evidence.md) is historical research
context; its pre-implementation schema/metadata inventory is superseded by
the [consolidation report](../../research/lod-consolidation-20260930.md).
Skyrim-compatible asset output remains outside this plan.

| Phase | Capability | Depends on | Acceptance gate |
|-------|------------|------------|-----------------|
| 0 | Approved policies and baseline protocol | None | Remaining handoff failure policy, input/publication mechanics, and measurement protocol resolved; no behavior change |
| 1 | Generation-safe terrain LOD slice | Phase 0 accepted | Two-cell handoff fixture, terrain ring captures, schema/build validation, and measured budgets pass |
| 2 | Eligible static objects with authored or generated conventional LOD; opt-in cluster comparison | Phase 1 shared contracts accepted | Classification, identity, omission trace, rebuild equivalence, drawable handoff, and matched-quality category budgets pass |
| 3 | Object-route tree billboards | Phase 2 accepted | Atlas/mip coverage and matched foliage captures pass |
| 4 | Dynamic proxies and glow | Phase 2 accepted | Enable-state, epoch, and approved animation tests pass |
| 5 | Integrated quality and performance proof | Phases 3 and 4 accepted | Repeated target-hardware campaign and signed visual review pass |

Phase 0 settles contracts that would otherwise invalidate the DB and renderer
work in Phase 1. Phase 1 proves generation identity and handoff before objects
multiply the content and state cases. Phase 3 reuses Phase 2's object selection,
provenance, and handoff path. Phase 4 handles references Phase 2 deliberately
omits, but does not depend on Phase 3's atlas. Phase 5 tests their combined cost
and appearance.

### Phase 0: finish the approved contracts

The following policy choices are approved. The initial slice implements
terrain node identity, settings resolution, build identity, asset locks, and
reference-state metadata. Object-group readiness, complete recovery proof,
and broader visual acceptance remain later gates:

- Keep ADR-0010's file-backed GLB and R-tree direction. Use a stable
  source-cell node with separately hideable terrain and object groups,
  batching compatible materials below each group. Identify nodes without
  relying on traversal order. Define terrain/object group readiness and
  failure handoff using a two-cell,
  two-material fixture; a resident root is not enough.
- Publish only while the engine is stopped for v1. Build from an immutable
  input boundary, carry one build identity across DB, manifest, and chunks,
  validate the complete staged set, and preserve the last-good output on
  failure. Live asset replacement is out of scope. Specify how the offline
  boundary is enforced and how interruption/rollback are recovered before
  changing the world DB schema.
- Use a valid `lodsettings/<worldspace>.lod` as the origin source for installed
  worlds. Custom worlds may provide an explicit per-worldspace origin. If
  neither is valid, skip that world's LOD with an actionable error; never
  silently assume zero. Use floor division for negative chunk coordinates.
- Start object compilation with verified, unconditionally enabled fixed
  references, initially a narrow `STAT` class. Extract reference header flags
  and XESP parent/inversion so initially disabled or enable-dependent records
  are omitted with reasons, not baked into static chunks.
- Determine visible range from projected error, camera far, weather, and
  measured cost. Keep distant-shadow coverage independent of camera far;
  measure main and reflection passes separately. Fog's 0.85 cap is not a
  visibility cutoff. Use scripted matched captures and target-hardware
  profiling to set numerical budgets rather than inventing them here.

Gate: document the remaining failure/recovery mechanics, stable node identity,
and measurement protocol; review the two-cell fixture design. No runtime
behavior changes in Phase 0. Phase 1 stays closed until these are accepted.

### Phase 1: prove terrain and shared streaming

Build the offline input/publication contract, versioned chunk metadata and
R-tree, validated GLB payload path, and epoch-safe streaming. Compile a coarse
terrain ring from the cell cache beyond the full-detail unload ring. Preserve
negative-grid anchoring, conservative bounds, and a declared seam/skirt policy.
A handoff to a nearer LOD tier must hide only the covered source cell, and only
when that tier is drawable. Full terrain does not hide LOD land: the vertex shader
lowers it inside the overlap rectangle. Both must recover on failed or cancelled
loads.

Gate: the two-cell fixture proves independent visibility through load, failure,
unload, teleport, and tier transitions, with no persistent hole or duplicate.
Fresh scripted terrain captures show no unacceptable seams. DB, manifest, and
GLB identity checks reject missing or mixed generations; interrupted builds
leave the last valid output usable. Record matched frame P95/P99, load latency,
memory, primitive count, main/reflection GPU cost where available, and near
shadow quality against the Phase 0 baseline. Do not treat unavailable GPU
counters as zero. Static objects and billboards remain out of scope.

Capture invariants:

- LOD-CV1: capture output is new and outside the package after path
  canonicalization. A rejected output request writes no package files.
- LOD-CV2: handoff capture validates a typed commit/dirty flag, exact binary
  and metadata checksums, passing integration, and the expected schema-6
  DB/manifest build identity before launch. Both runs require parseable,
  passing benchmark reports, ready screenshots, and zero failed/pending
  streaming work. An engine exit code alone is insufficient evidence.
- LOD-CV3: reused enriched GLBs preserve their original bytes. Each installed
  GLB must match the verified baseline after removing only the first scene's
  `openSkyrimCollision` addition and its newly empty extras container. Other
  assets match exactly. Record both raw identities and the comparison method;
  this comparison does not establish collision correctness or authored
  collision support in the runtime.
- LOD-CV4: camera movement inside one cell that changes no recorded split test, with unchanged
  radius and LOD coverage/readiness, leaves selected LOD patches and cached
  visibility metrics unchanged without rebuilding coverage maps. A changed split
  test, a camera cell change, LOD readiness changes, `XCLC` land-hide changes and patch/component
  removal outside near terrain recompute selection with the existing fallback and
  handoff rules. After every frame, the shown tiers match the selection at that
  frame's camera. Near-terrain readiness moves only the lowering rectangle.
  Origin rebasing alone does not change absolute coverage.

Capture bug history:

LOD-CB1|2026-09-29|new capture output could be nested inside the package|LOD-CV1
LOD-CB2|2026-09-29|engine could exit successfully without writing benchmark JSON|LOD-CV2
LOD-CB3|2026-09-29|Fiji GLB enrichment lacked a complete mutation/provenance audit|LOD-CV3
LOD-CB4|2026-09-30|every frame rebuilt terrain coverage maps and scanned all LOD patches twice; native visibility mean cost about 6 ms|LOD-CV4

### Phase 2: compile static objects conservatively

Use the authoritative base record type, reference header flags, XESP state,
model behavior, and bounds for eligibility; `statics` is a model catalog, not
an allowlist. Start with verified fixed `STAT` references. Omit unknown,
initially disabled, enable-dependent, movable, animated, and unresolved
large-reference cases with a recorded reason until their later route exists.
Preserve authored LOD shape metadata before using those NIF blocks as tier
sources. Admit validated automatically generated conventional LODs as an
additional source, then compare eligible opaque primitives with cluster
hierarchies from identical resolved inputs. Missing authored variants alone
must not prevent that experiment; unsupported or invalid derived data keeps
the verified source route with an explicit diagnostic. Missing source assets
remain omissions, never silent substitutions.

Compile compatible material batches within the Phase 0 visibility unit, and
retain provenance and a missing-reference inspector. Retain each object's
identity beneath batching. A moved, disabled, selected, or material-swapped
object must leave derived batches without duplicating its gameplay state;
the mutation escape path proposed in
[#185](https://github.com/Mudcrab-Team/mudcrab/issues/185) needs its own proof.
Mixed-ready object groups cannot hide all distant objects because only some
near replacements are drawable. The [hybrid contract](hybrid-object-lod.md)
defines the experiment's cut, fallback, and staged acceptance requirements.

Vanilla object LOD (`.bto`, readable through the `BSMultiBoundNode` and
`BSSubIndexTriShape` reader support) may serve as a validation reference, not a
source. Comparisons are advisory and per worldspace: a load order that changes
a worldspace's winning references, statics or LOD models makes vanilla a stale
reference, so that worldspace's comparison is skipped and reported as such, and
a configuration option disables or overrides the reference set for modded
installs. A mismatch never fails a build whose inputs differ from vanilla.

Gate: representative state, movement, large-reference, negative-grid, and
boundary fixtures show no baked stale object or lasting overlap. Partial and
clean builds from identical inputs are semantically equal; source moves
invalidate every affected tier. Record per-tier/category geometry, texture,
draw, memory, and main/reflection pass costs. Unsupported dynamics stay
omitted; Phase 4 owns their proxy route.

### Phase 3: add tree billboards

Compile object-route tree billboards and a bounded per-worldspace atlas; test
tilt/fall transforms, alpha and mip coverage, and atlas invalidation. Keep
unsupported grass LOD and Skyrim `.LST`/`.BTT` output deferred. Gate: scripted
matched near/far foliage captures retain the accepted palette (ADR-0009),
while atlas, overdraw, memory, and frame budgets hold on target hardware.

### Phase 4: add dynamic proxies

Implement state-following individual proxies for an approved set of enable
parents, glow/window overlays, and animations. Keep scripts, collision, AI,
inventory, and unapproved movement in the full runtime. Gate: both XESP
inversion states, parent errors/cycles, load/fast-travel epochs, save/reload,
and full/proxy handoff pass without stale visuals or duplicated gameplay
effects. Phase 3 foliage is not a prerequisite for this independent route.

### Phase 5: prove the combined result

Run matched, repeated target-hardware campaigns for near-field baseline,
terrain only, static objects, trees, and dynamic effects. Retain raw captures,
camera paths, settings, hardware/build IDs, profiler bundles, and per-tier
quality/performance comparisons. Gate: declared budgets and visual tolerances
pass, handoff sequences have no persistent holes or duplicates, and a signed
review accepts fresh scripted vista captures. No visual-readiness claim rests
on CI alone.
