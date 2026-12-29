# LOD chunk compiler

Offline compiler turning `references` + `statics` + cell cache into
spatial LOD chunks. Uses canonical paths, an immutable input boundary,
staged outputs, a validated build identity, content-hash invalidation, and
schema-versioned manifests. The runtime holds a shared sibling lock while it
reads an asset directory. Conversion takes a nonblocking exclusive lock before
reading the prior package and holds it through publication; an active reader
rejects the build before conversion work. Symlinked output directories are
rejected. An interrupted swap restores only a destination-owned, verified
backup. The sibling publication record seals manifests and generated files;
ambiguous legacy backups require manual recovery. Cleanup validates the new
package before deleting its owned predecessor. Validation errors identify file,
block, and shape.

CLI `--no-lod` skips this compiler in both normal conversion and metadata rebuilds.
It publishes full-detail terrain/world data with empty LOD tables and no LOD manifest
or generated chunks. Default conversion builds LOD and reuses unchanged chunks only
when current input fingerprints and prior payloads verify. See [pipeline operation and recovery](pipeline.md#7-command-line-progress-interruption-and-resuming)
for same-output locking, read-only installations and unowned backups.

New CLI runs and `PipelineConfig::new` use GPU encoding for generated terrain
atlases. `--lod-encoder cpu` selects CPU encoding. Ordinary source textures use
the independent `--texture-encoder` setting, which still defaults to CPU.
Deserializing a legacy config without `lod_texture_encoder` preserves CPU LOD
encoding rather than changing its output recipe.

The implemented compiler produces terrain LOD. Object source selection below
describes Phase 2 work; the optional cluster experiment in
[hybrid object LOD](../engine/hybrid-object-lod.md) is a proposed extension,
not an implemented output or a new default.

## Retail terrain import (the default source)

Terrain LOD chunks come from the game's own files by default
(`PipelineConfig::terrain_lod_source = retail`, CLI `--terrain-lod retail`). The importer reads
the `.btr` meshes, the colour map and the normal map of each block of levels 4, 8, 16 and 32
(`lod::retail_terrain`, `lod::retail_terrain_source`). Each block becomes the chunk of the same
tier and anchor. The `land` mesh is cut along the quadrant boundaries so the runtime keeps its
per-quadrant handoff. A cut interpolates the retail positions and UVs along retail edges. A
quadrant that no retail triangle reaches gets no node. A level-32 block is the exception: it is
drawn whole, so its chunk is one `terrain_block` node with one uncut mesh (importer revision 3;
the cut would turn one block into 4,096 primitives). Source:
<https://github.com/Mudcrab-Team/skyrim_decomp/pull/822> (static, reviewed; unverified live).

- The `.btr` vertex holds position and UV0 only. The importer computes no normal from geometry.
  The chunk carries a constant reference frame (`NORMAL` up, `TANGENT` east) so the engine applies
  the normal map as a model-space normal. `N = 2 * ((R, B, G) - 0.5)` becomes east = red,
  north = blue, up = green in the stored map.
- Both maps are stored as their first mip only: the finding gives MaxLOD 0 for both samplers.
- Missing, unreadable or ambiguous files are counted by class (`missing_mesh`,
  `missing_colour_map`, `missing_normal_map`, `unreadable_mesh`, `compile_failed`,
  `invalid_chunk`, `ambiguous`) and reported as LOD warnings. Level 32 blocks are counted as
  `no_runtime_tier`. A world with no retail files gets no terrain LOD and a warning. Nothing is
  generated in its place.
- Water planes under `.btr` `WATER` nodes are imported into the same chunk GLB using material
  `lod_water_retail`: width-4 segmented `BSSubIndexTriShape` slots emit per-cell
  `water_cell_<x>_<y>` nodes (`i = 4 * dx + dy`), and wider or unsegmented shapes emit a whole
  `water_block` node (#1236).
- `lod-manifest.json` records `terrain_lod_source`, `retail_terrain_import_version` and
  `retail_terrain_inputs` (a hash over each chunk's three input files and the importer revision).
  Retail chunks are recompiled on every conversion; there is no reuse proof for them yet.
- `converter derive-terrain-lod <clone> --registry <packs.json> --clone-of <pack> --data <Data>`
  replaces the terrain chunks of an APFS clone of a registered pack, without a conversion. It
  verifies every archive it reads against the pack manifest and writes `terrain-lod-receipt.json`.
- `--terrain-lod self-built` selects the old height-built compiler. It invents geometry, colour
  and normals, so it is not the default. Fixtures use it because they ship no retail files.
- Not done and unverified: the retail lighting, noise and near-terrain overlap rules from the
  finding, and the nine compiled distance settings. The engine lights these chunks with its
  ordinary material.

## Inputs

- `references` (placement, rotation, scale, `radius_override`), `statics`
  (model path, bounds), exterior R-tree, cell cache terrain.
- Per-worldspace LOD origins (new `worldspaces` columns; required by
  GEOM-02, missing today): use a valid `lodsettings/<worldspace>.lod`
  sidecar or an explicit origin for a custom world. Otherwise skip that
  world's LOD with an actionable error; never assume an origin of zero.
  Resolve sidecars from the staged, canonical VFS after archive extraction
  and loose overrides. Skyrim's 16-byte layout is two little-endian `i16`
  origins followed by `i32` stride, minimum level, and maximum level, per
  [xEdit's reader](https://github.com/TES5Edit/TES5Edit/blob/dev/wbLOD.pas#L453).
  These fields are not width/height. Native tiers and source-cell coverage
  remain independent of Skyrim's stride and level range.
- Reference header flags and enable-state columns (new; `XESP` parent +
  inversion flags), extracted at convert time so eligibility and runtime
  queries do not depend on per-query blob parsing.
- Rule set: explicit record rule, then component/type default, then
  omit-with-reason. Every decision records winner, rule, model, and
  fallback reason (ARCH-02, RULE-03).

## Selection

Per-tier source choice: a landmark may reuse its full GLB at tier 4 while
clutter drops out before tier 16 (GEOM-03). Authored `_lod` NIF variants
match by convention where present. The vendor parser reads
`BSLODTriShape.lod_sizes` and `BSSubIndexTriShape` segment data, but the
current exporter passes only each block's base `BSTriShape` to the generic
mesh path. Those per-level counts and segment ranges are lost. Preserve and
validate them before using these blocks as tier-specific sources. Missing
source means omit-with-reason, never silent near-match substitution (RULE-05).
Verified automatically generated conventional LOD and cluster hierarchies are
also candidate sources under the hybrid experiment. Missing an authored
variant does not imply missing source geometry. Generate both candidates
from the same resolved primitive and preserve its source GLB as the usable
fallback; reject invalid derived data with a reason. This does not authorize
an unreviewed full-detail substitution in distant batches.
The first static pass admits only verified, unconditionally enabled fixed
`STAT` references. `statics` is a model catalog, not an eligibility flag;
unknown, initially disabled, XESP-controlled, movable, animated, and
unresolved large-reference cases are omitted with reasons until a validated
individual proxy or handoff route exists.

## Chunk build

- Transform in double precision, then emit chunk-local coordinates;
  transform normals and winding with the shape transform (GEOM-04).
- Emit a stable node per source cell in each GLB chunk, with independently
  hideable terrain and object groups. Partition batches beneath each group by
  rendering compatibility (material family, alpha mode, overlay identity),
  not by texture filename (MAT-02).
- UVs outside 0-1 fall back to direct textures; never clamp repeating
  UVs without a preserving conversion (MAT-04).
- Strip collision and scene-graph extras from static output; animation
  and effect assets take the proxy path instead (GEOM-07).
- Destructive optimizations (dedup, hidden-face removal) are individually
  disablable; hidden-face removal uses a tolerance and conservative test
  (GEOM-08/09). Terrain may hide triangles only with the same
  conservatism; bridges and caves are never deleted on terrain say-so.
- Chunks whose references all sit in unreachable space may be pruned only
  against a reachable-viewpoint set, with a no-pruning reference mode
  for comparison (GEOM-10).

## Outputs

Chunk payloads are GLB files with the database holding a spatial index,
per ADR-0010: chunk key `(world, tier, anchor)`, bounds, batch list,
content hashes, and manifest references, plus an R-tree over world bounds
for range queries. Each chunk ships conservative bounds, a material batch
list, source-cell/group node identity for handoff (GEOM-05), and a manifest entry:
content hashes of inputs, rule set, settings, and compiler version
(BUILD-01/02). DB, manifest, and chunk records share one build identity;
publish only after every referenced payload validates. The `lod` reshape
ships with a world DB version bump.

The combined implementation uses converter schema 27 and world schema 9. World schema 5
belongs to grass data; LOD tables were introduced in schema 6. Only verified current
producer 27 meshes may be reused during normal conversion. Producer 26 combined corrected TXST
columns, texture semantics and one-byte XESP flags and left GLBs unchanged from the compatible
producer 24; producer 27 adds collision shapes and layers to the GLB collision data, so no earlier
producer's meshes remain reusable.
Producer 23 was shared by
the source-surface exporter before and after rigid-body dynamics changed the GLB payload;
its number cannot prove the current mesh contract. All earlier producers (12–24 and 26)
regenerate GLBs and textures, retaining only verified scripts/archive ingestion.
Numeric ordering grants no reuse. Separate #194/#196 candidates both used 25/8
for different contracts; the combined producer allocates 26/9 and rejects those
ambiguous candidate identities for asset or metadata reuse.
Configuration proof includes encoder selection and GPU quality, while batch size only
changes scheduling. Metadata-only retained bytes preserve explicit original producer,
configuration, manifest and output hashes; their retained textures and meshes are not certified as
current-producer bytes. A subsequent normal conversion regenerates every earlier-producer
texture and GLB.
Grass-only schema-5 worlds remain readable without LOD tables.

When combining these branches, resolve the cache and metadata gates deliberately:
the numeric ordering alone does not prove that a lighting mesh is compatible
with the LOD branch. Every independent output-contract change must allocate a fresh
producer/database identity and resolve explicit compatibility gates; update runtime,
launcher, manifests and capture gates together. Existing
native evidence below describes its original producer and is historical.
Main's converter schema 16 identifies collision-aware assets; retained assets
keep their producer schema/configuration during metadata-only rebuilds.

GLB vertex and accessor bounds are chunk-local, relative to the chunk root.
Database bounds and R-tree XY bounds are world-space Creation units: translate
the chunk-local X/Y extent by `(origin + anchor * tier_side_cells) * 4096`; Z
is unchanged. Never index chunk-local coordinates as world-space bounds.

### Object LOD chunks

The converter imports `.bto` blocks at levels 16, 8 and 4.
For each block, `crates/converter/src/lod/objects.rs` writes one object chunk GLB beside the
terrain chunk of the same key (`lod/<world>/<tier>/objects_<x>_<y>.glb`).

- **Geometry.** The stored shape transform is applied and the block origin is subtracted, so the
  chunk is chunk-local like terrain chunks (the root node carries the Creation-to-glTF rotation).
  One `objects` group holds one mesh node per piece. A level-8 or level-16 shape is one
  `object_batch_<n>` piece. At level 4 a shape has up to 16 segments, one per cell of the 4 x 4
  block, and becomes one `object_cell_<x>_<y>_<n>` piece per non-empty segment, tagged with its cell
  so the engine can hide the pieces of cells it has loaded in full detail. Segment `i` covers cell
  `(block_x + i / 4, block_y + i % 4)` (for a width-4 node `i = 4 * dx + dy`; ordinals restart per
  shape; empty slots keep their index). **Verified in the retail loader** (static reading, reviewed:
  skyrim_decomp#816). Only a width-4 node is split per cell: level-8 and level-16 shapes are whole
  shapes, and a level-4 shape with one segment is tagged as slot 0. The compiler checks the stored
  index ranges for alignment, bounds, and complete coverage. Our geometry check (mean vertex of a
  segment within 0.75 cell of its cell) fits 6,706 of 6,708 Tamriel multi-segment slots; the research's own test
  gave 6,698. A misfit is geometry that reaches beyond its cell (an inference). The derive receipt
  keeps the count. A width-4 shape with a true `BSDistantObjectLargeRefExtraData` Boolean adds
  `_large` to its piece names. The engine can then hide those pieces in cells whose large-reference
  promotion deadline has passed. See [reviewed retail facts, G04](https://github.com/Mudcrab-Team/skyrim_decomp/pull/821/files).
  A block with no geometry, a shape with
  several segments outside level 4, a level-4 shape with more than 16 segments, large-reference data
  at level 16, unreadable input, missing UVs, or a non-finite vertex causes the block to be omitted
  and counted. Normal and color streams are included when the shape stores them.
- **Atlas name.** The retail object atlas has one of two names under `textures/terrain/<world>/objects/`:
  `<world>.objects.dds` or `<world>objectslod.dds`. Evidence: in the installed game data (the base game,
  Dawnguard, Dragonborn and two Creation Club archives), every one of the 14 worlds with object blocks
  has exactly one of the two. The texture set inside the `.bto` blocks that name an objects atlas names
  that same file. The 12 base-game, Dawnguard and Dragonborn worlds use the first name. The Creation
  Club worlds `ccbgssse067deadlandsworld` and `cckrtsse001qnworld` use the second. The `.lod` settings
  files hold cell and level numbers only, and no name. The converter accepts both names and refuses a
  world that has both. A world with blocks and neither file is skipped with the reason class
  `missing_atlas` in the full conversion, and refused by `derive-object-lod`. The skip is in the
  report and the log, with the absent paths and the near matches the game data does hold. No stand-in
  atlas is made, so the world has no object LOD rows. An atlas that exists but is damaged still fails.
  Every report of an absent retail file lists near matches (same folder, same world name, or the same
  file name in another case), or says "no near matches in N archives".
- **Atlas (format 3).** The retail object atlas (see Atlas name)
  goes through the existing texture stage once per worldspace as sRGB KTX2 and is written to
  `lod/<world>/objects_atlas.opensky-srgb.ktx2`. Every chunk of the worldspace references it with the image URI
  `../objects_atlas.opensky-srgb.ktx2` (relative to the chunk file, so it is the same file for every tier). The
  file has a row in the additive table `lod_object_atlases` (path and SHA-256) and an entry in the
  `object_atlases` field of `lod-manifest.json`. `OBJECT_COMPILER_VERSION` is 6. A chunk that embeds
  the atlas (format 2, from an earlier derive) is still valid and still loads.
- **Normal atlas.** The importer preserves the packed BTO basis and writes the optional normal atlas
  as linear KTX2 with authored mips at `lod/<world>/objects_normal_atlas.opensky-linear.ktx2`.
  The normal atlas uses the same lookup as the diffuse atlas, with `_n` before `.dds`.
  The `object_normal_atlases` field in `lod-manifest.json` records the path and SHA-256. A world with compiled chunks and no normal atlas reports `missing_normal_atlas`.
  The engine's object LOD material uses the normal atlas and the BTO basis for diffuse lighting
  (skyrim_decomp#948). The lighting terms are in `lod-architecture.md`.
- **Material (reviewed static research, skyrim_decomp#675; not match evidence).** Alpha mask at
  128/255 with no blending. The grouped draw uses runtime flags unavailable in the BTO reader
  (finding B3). Mudcrab uses back-face culling for all imported shapes. Winding and vertex colours
  are kept as stored.
  STAND-IN(#911): back-face culling for unavailable runtime grouped-draw flags.
- **Validation.** `validate_object_glb` checks container lengths, buffer view and accessor ranges,
  vertex formats, finite data, every triangle index, the material and any embedded KTX2.
  `validate_artifacts` also runs `validate_object_lod_package`.
- **Producers.** Object LOD is built in three places, all through
  `crates/converter/src/lod/object_stage.rs`, which reads the files and compiles the chunks:
  - The LOD stage of a normal conversion and of a metadata rebuild (`--reuse-assets`) runs
    `build_object_lod` after the terrain stage, for every worldspace that has terrain LOD. It reads the
    `.bto` blocks and the atlas from the Skyrim `Data` folder (loose files, then archives) and does not
    use the ingestion selection, so no NIF, texture or script output changes and an existing pack
    gains object LOD from a rebuild without reconverting anything. A world with no level-16 block is a
    notice; a skipped block is a line in the LOD warnings (they do not make the run incomplete);
    a world with blocks but no atlas file under either name is skipped with `missing_atlas` (a LOD
    warning with the absent paths and near matches), while an atlas that exists but cannot be read
    or is damaged fails the stage. An MO2 selection builds none (a warning
    says so), because the blocks are read from the Data folder. The chunks are recomputed on each run
    (seconds); they are not reused by their input proofs yet.
  - `converter derive-object-lod <clone> --registry <packs.json> --clone-of <pack> --data <Skyrim Data>
    [--worldspace <EditorID>] [--force]` adds object LOD to an APFS clone of a registered pack without
    a conversion: it verifies that every archive it reads is the one the pack was converted from
    (manifest hash), writes the chunks, the rows, the manifest fields and
    `object-lod-overlay-receipt.json`, and reports every skipped block with its reason. It refuses a
    registered pack, a clone that does not match the registry, a pack that already has object chunks
    (unless `--force`) and a pack without terrain LOD. It also refuses linked databases and output
    paths. The derive stages and checks files before publishing. A failed publish restores the
    previous generation and rolls back the database.

### Proposed object sidecars

Keep the terrain GLB and spatial-index contract. The hybrid experiment adds
an optional, independently versioned cluster sidecar beside a model GLB.
Resolved world data and model GLBs remain authoritative; sidecars are derived
render data. Their presence cannot change reference eligibility, world
residency, gameplay ownership, or terrain compilation.

The sidecar contract must identify source GLB bytes, consumed material and
texture inputs, primitive/attribute layout, compiler and meshoptimizer
revision, settings, hierarchy/error convention, payload version and output
checksum. Preserve stable source primitive/material identities, index and
attribute mappings, conservative geometry and error bounds, group replacement
links, and a complete fallback cut. Grouped simplification may recluster its
output; validators cannot assume every cluster has an independent tree
parent. Validate complete group replacement without overlap or missing
coverage, valid indices, finite errors, acyclic links, and preserved locked
borders. Conservative bounds do not prove silhouette or material quality.

Review the serialized ABI before runtime consumption: integer widths,
endianness, alignment, lengths, allocation limits, and unknown-version
handling need independent golden fixtures and malformed-payload checks.
Do not serialize meshoptimizer's in-memory demo structures as an implicit
stable format. Actual filenames, version values, and any database migration
are assigned in the implementation change; this proposal allocates none.

Bill's approximately 128-triangle clusters and grouped halving are starting
parameters, not compatibility requirements. Compare them with generated
conventional LOD at matched quality using the same source inputs. Record
conversion time, cache reuse, payload size, memory, attributes, border behavior,
and silhouette/material error. His small converter spike and linear estimates
are research evidence, not measurements of this compiler stage.

Integrate optional outputs into the existing immutable-input, hash, staging,
lock, and publication boundary. Missing, stale, corrupt, or unsupported
sidecars must leave verified source/conventional rendering available and
record why the cluster route is unavailable. A build requesting sidecars
cannot report that category complete after invalid output; its strict/error
policy must be explicit. Reuse requires exact consumed-input, algorithm,
settings, format, and output proof. Removing inputs or disabling generation
removes owned obsolete sidecars. Identical clean and incremental experiments
must agree without changing retained model bytes or producer provenance.

## Incremental builds

Reference moves propagate to every affected tier, world copy, and variant
(BUILD-03). Atlas pixel changes avoid remeshing only when UV layout and
material contracts are unchanged (BUILD-02). Partial builds must equal
clean builds semantically or be marked unsafe (BUILD-04); a dry-run impact
report precedes expensive regeneration (BUILD-05).
Resumes reconstruct the effective VFS and regenerate the world database,
cell cache, integration report, origins, chunk index and build identity. Chunk payloads
may be reused from the prior published package, held under the existing asset lock.
`lod-manifest.json` records an explicit terrain compiler revision and per-chunk input
fingerprints. Fingerprints cover cell IDs/grids, exact height/VCLR/layer/opacity data,
winning diffuse paths and DDS hashes, origin, tier, tiling and producer identity.
Reuse also checks the old index against current source-derived bounds/cells and
verifies the payload hash and GLB/KTX2 structure. Missing legacy proof, damaged
payloads or changed consumed inputs rebuild the affected chunks. Unrelated plugin
edits can preserve payloads, while the final identity still includes current ordered
plugin hashes and settings. `--invalidate-cache` also bypasses LOD reuse.

Every stage reads and validates one aligned cell-cache snapshot. Diffuse images
share decoded authored mips and prepared tier images across worlds and FormIDs;
source bytes are rechecked before publication. Chunks prepare geometry and
atlas pixels in parallel, then encode one bounded batch of atlases. Each supplied mip is encoded
once; a bounded atlas-local cache encodes identical 4x4 RGBA blocks once using
the same upstream UASTC level-2 routine and transcode hints. The KTX2 writer is
shared with the GPU path, and the level table uses the encoded base metadata.
The default GPU path submits those same authored RGBA mips to the GPU UASTC
encoder. The explicit CPU recipe preserves the existing fingerprints; the GPU
recipe adds its encoder version and quality. GPU fallback chunks remain valid
published payloads but omit reusable input proof, so a later GPU run retries
them. Explicit CPU selection produces the CPU recipe and its reuse proof
instead. Changing the LOD encoder does not invalidate ordinary meshes or textures.
GLB assembly runs in parallel after atlas encoding, followed by serialized
database publication.
The terrain compiler revision changes when this output recipe changes. Only one
CPU-worker-sized batch of payloads is retained at a time. World indexing is
transactional: a later content failure removes earlier batch payloads and rolls
back that whole world. Cancellation, source mutation and publication/database
errors remain fatal. Progress messages expose chunk counts within a world, and
`PipelineReport.lod_cache_hits` records verified reuse (default zero in old reports).

Journal-verified ordinary assets remain reusable; omitted worlds/chunks and removed
settings cannot survive in staged metadata or payloads. Compiler revisions belong
to LOD build/fingerprint identity; ordinary producer 24 bytes retain their provenance.

## Regression invariants

- LOD-V1: installed Tamriel bytes decode to origin `(-96, -96)`, stride
  `256`, levels `4..32`; fixture writer tests use independent expected bytes.
- LOD-V2: archive-only settings compile LOD; case normalization matches the
  VFS; loose settings override archives; malformed winning settings skip
  LOD without falling back to a lower-priority origin.
- LOD-V3: resumed output after an origin change equals a clean build's chunk
  keys/hashes; removing the winning sidecar removes old chunks, R-tree rows,
  payloads, and manifest. Full-detail conversion remains usable.
- LOD-V4: `--reuse-assets DIR` requires complete source producer 15, 16, 19 through 24, 26 or 27;
  retained bytes match manifest hashes; source DB plugin order/checksums
  match originals before rebuild. New disjoint output only; source unchanged.
  Retained meshes/textures/scripts reflect source package, not later Data
  asset replacements. Normal conversion required to refresh those assets.
  Rebuild schema-7 headers/enable state, cache, origins, chunks, R-tree,
  manifests and integration report; never default missing metadata or copy
  stale generated outputs. `metadata-rebuild.json` retains source schema,
  manifest/configuration hash and copied asset hashes. Fresh archive/loose
  settings resolution; no VFS/archive-cache inheritance.
  Supported `derived_outputs` proofs retain composed bodies and generated gait
  clips with their original recipe/input identity and final output size/hash.
  No raw VFS is required to copy proven derived bytes. Missing, unreadable or invalid
  individual derived proofs/files and unproven strays are omitted locally with
  one counted, bounded notice, leaving verified neighboring assets unchanged.
  Derived copy/hash failures follow the same omission path; failed partial-copy
  cleanup is counted in that notice without aborting the rebuild.
  Historical unproven derived bytes are never promoted into producer proofs;
  normal conversion regenerates these optional outputs.
- LOD-V5: pruned GLB manifest/journal hashes and sizes describe final bytes.
  Legacy pre-prune hash accepted only with matching raw NIF hash, exact
  regenerated original hash/size, exact recorded prune set, and exact
  retained post-prune hash/size. Record replay provenance; reject other edits.
  Published packs omit raw `vfs/` sources; legacy replay without raw NIFs
  fails with an actionable normal-conversion instruction before publication.
- LOD-V6: normalize XESP parent FormIDs with owning plugin/master load order,
  including ESL index; preserve inversion flags and reference header flags.
- LOD-V7: metadata-only migration preserves the original mesh cache contract
  in `retained_mesh_schema_version`, including repeated rebuilds. Normal
  conversion regenerates incompatible retained GLBs and all old textures;
  unchanged scripts remain reuse candidates (no earlier producer's GLBs, since producer 27 changed
  the GLB collision data). Runtime metadata schema is independent.
  Preserve the exact source manifest beside the derived provenance report;
  rebuilding metadata does not assert a newer asset producer.
  Markerless metadata-only sources cannot become GLB cache hits and are
  rejected by metadata reuse; recover from verified original assets or an
  independently audited provenance migration, never infer a current producer.
  Preserve `retained_asset_configuration_hash` independently of rebuilt
  metadata settings. Explicit reuse accepts the historical schema-15 fixed-Zstd-6 configuration or native schema-16 projection
  with fixed `texture_zstd_level=6` only when every other setting matches;
  normal conversion regenerates schema-12–24 and schema-26 meshes (producer-24 meshes were
  compatible with producer 26 only). Equal schema
  numbers do not establish equal producer contracts. Repeated rebuilds keep
  the original retained configuration hash and verify it again. Missing
  producer configuration in metadata-only output rejects metadata reuse and
  normal-conversion cache reuse; recover from verified original assets.
- LOD-V8: resumed conversion after source removal equals a clean build's
  asset paths, bytes, manifest entries and texture-prune decisions. Remove
  obsolete staged GLB/KTX2/Luau files and metadata-only provenance before
  rebuilding; file existence alone is not current-input provenance. Preserve
  current-input outputs matching staging journal source/schema/configuration
  and bytes; prune orphaned paths only after reconstructing effective VFS.
  Remove invalid staged outputs before reconversion; source read/conversion
  failure cannot publish stale GLB/KTX2/Luau bytes outside the new manifest.
  Failed removal aborts publication even without fail-fast.
- LOD-V9: terrain LOD carries baked diffuse albedo from winning LAND
  BTXT/ATXT/VTXT layers and current canonical DDS inputs. Match near terrain's
  shared `LAND_TEXTURE_REPEATS_PER_CELL` (24), ordered six-layer limit, bilinear opacity grids,
  normalized overlay sum, raw-texel diffuse blending (`byte / 255.0`), and raw `LAND.VCLR`
  tint (`SPEC-1 §1`).
  Bake tint once; embedded linear (`DataLinear`) KTX2 atlas, mip chain and padded quadrant UVs
  belong to payload checksum (this causes self-built LOD chunks under the legacy `mudcrab` visual
  profile to sample `linear(diffuse * VCLR)` instead of `linear(diffuse) * VCLR`, accepted as
  tracked in `#1199` because the `mudcrab` profile is planned for removal). Missing/invalid material inputs skip world's
  LOD with explicit diagnostic, never substitute invented ground colors.
  Metadata-only rebuild resolves current archived/loose terrain DDS inputs;
  retained texture source hashes must agree before baking.
  Layerless source quadrants retain neutral diffuse with source VCLR,
  matching near terrain; they differ from unresolved referenced materials.
- LOD-V10: every LOD quadrant preserves all 17 source height samples per
  boundary, independent of tier; adjacent full/LOD and LOD/LOD source edges
  coincide when source heights coincide. Shared compiler/runtime constants
  require 65 vertices and 192 indices: 64 perimeter samples plus center.
  Nonlinear edge fixtures verify source equality and tier/cell agreement.
- LOD-V11: padded atlas sampling cannot include neighboring tiles or unused
  atlas space at any emitted mip. With two-pixel gutters and fixed GLB UVs,
  emit levels 0..2 only, from linear aligned box downsampling. Smaller
  globally generated mips violate tile isolation; distant aliasing remains
  a visual acceptance concern, not proof of full normal/material parity.

## Bug history

Historical LOD-only consolidation gate: schema-20 outputs distinguished LOD from main's schema-16
collision producer; existing schema-3/4 databases remain full-detail-only and
cannot advertise LOD. Current-schema databases require LOD tables. A world
without compiled chunks does not require an invented LOD origin. Regression
tests cover these cases in `engine::world::database`.

id|date|cause|fix
LOD-B1|2026-09-29|four-i32 parser and matching fixture invented width/height|LOD-V1
LOD-B2|2026-09-29|settings lookup bypassed archive VFS and loose normalization|LOD-V2
LOD-B3|2026-09-29|resume reopened generated DB and retained removed VFS inputs|LOD-V3
LOD-B4|2026-09-29|GLB texture pruning occurred after manifest/journal hash capture|LOD-V5
LOD-B5|2026-09-29|eight-byte XESP skipped four-byte-only FormID remapper|LOD-V6
LOD-B6|2026-09-29|metadata-only migration promoted retained schema-15 GLBs into schema-16 cache hits|LOD-V7
LOD-B7|2026-09-30|removed DDS left a staged KTX2 that suppressed GLB reference pruning|LOD-V8
LOD-B8|2026-09-30|markerless metadata-only schema-16 output implied a current mesh producer|LOD-V7
LOD-B9|2026-09-30|terrain LOD treated VCLR tint as albedo and omitted LAND texture layers; native radius-0 capture showed white terrain|LOD-V9
LOD-B10|2026-09-30|resume orphan cleanup deleted journal-verified current assets before their reuse check|LOD-V8
LOD-B11|2026-09-30|native schema-16 config included Zstd settings absent in LOD producer; metadata-only relabel risked losing original asset config|LOD-V7
LOD-B12|2026-09-30|changed malformed source could leave its old staged output published outside the manifest|LOD-V8
LOD-B13|2026-09-30|coarse quadrant edges omitted intermediate full terrain heights and opened visible cracks|LOD-V10
LOD-B14|2026-09-30|globally generated atlas mips outgrew tile gutters and could sample adjacent or unused tiles|LOD-V11
LOD-B15|2026-12-02|self-built terrain LOD baked sRGB-decoded diffuse multiplied by raw VCLR tint and re-encoded sRGB while `skyrim` loaded chunk albedo as UNORM (#1090)|LOD-V9, LOD-V11

### Per-worldspace terrain LOD coverage (#688)

`converter reconcile` reports per-worldspace terrain LOD coverage in `ReconcileReport::terrain_coverage` (`worldspaces`, `LAND` cells, `lod_origin_present`, `chunk_count`, `disposition`, and `reason`). On the registered Skyrim SE + CC pack (`52` worldspaces, `4,673` terrain LOD chunks):

- **Covered (`14` worldspaces, `51,257` `LAND` cells)**: the `14` worlds shipping retail `lodsettings/<world>.lod` and `meshes/terrain/<world>/` blocks (`DLC2SolstheimWorld`, `Tamriel`, `Sovngarde`, `DLC01SoulCairn`, `DLC01FalmerValley`, `SkuldafnWorld`, `JaphetsFollyWorld`, `MarkarthWorld`, `Blackreach`, `DLC2ApocryphaWorld`, `DLC1HunterHQWorld`, `DeepwoodRedoubtWorld`, `ccBGSSSE067DeadlandsWorld`, `ccKRTSSE001QNWorld`).
- **Acceptable gaps (`32` worldspaces)**:
  - `4` worlds with `0` `LAND` cells (`no_land_cells`): `WhiterunDragonsreachWorld`, `FXLightWorldSpace`, `KatariahWorld`, `LabyrinthianMazeWorld`.
  - `28` enclosed/cave/test worlds (`no_lodsettings_small_world`, `725` `LAND` cells): applied to chunkless worlds with `LAND` cells, no pack `lod_origin`, no retail `lodsettings/<world>.lod`, `WRLD.PNAM` bit `0x02` (`Use LOD Data`) unset, and `WRLD.DATA` flag bit `0x01` (`Small World`) set (`acceptable_gap` here is a Mudcrab project heuristic rather than verified retail proof that `Small World` suppresses distant views; `unverified` in SPEC-8). In the observed Skyrim SE + CC pack audit, these `28` worlds also ship no `.btr` terrain blocks (including `TestSnow`, `FallowstoneCaveWorldEnd`, `BluePalaceWingWorld`, `ccBGSSSE031BlackboneIsle`, `AlftandWorld`).
- **Flagged review gaps (`5` worldspaces, `43` `LAND` cells)**:
  - `SolitudeWorld` (`21`), `RiftenWorld` (`12`), `WhiterunWorld` (`7`), `WindhelmWorld` (`2`), and `WindhelmPitWorldspace` (`1`): each sets `WRLD.PNAM` bit `0x02` (`Use LOD Data`) with a non-zero `parent_world` (and also sets `Small World`), has no `lodsettings/<world>.lod` or `.btr` blocks, and stays `review_gap` (`no_lodsettings_uses_parent_lod`) while parent-world terrain LOD inheritance remains open (`#1038`).
- **Unexplained gap (`1` worldspace, `337` `LAND` cells)**:
  - `DLC01Boneyard` (`0x0200528D`, `337` `LAND` cells, `no_lodsettings_missing`): `WRLD.DATA` does not set `Small World` (`data_flags = 2`), `parent_flags = 4` sets only `Use Map Data` (`0x04`) with `Use LOD Data` (`0x02`) unset and `parent_world = Tamriel`, and archives ship no `lodsettings/dlc01boneyard.lod` and no `meshes/terrain/dlc01boneyard/` blocks; why no terrain LOD origin or `.btr` exists remains open for triage (`#1204`).

An input that cannot be read is reported as unknown, never as zero or covered, and the other audit categories still run:

- A failed `LAND` or worldspace flag query leaves those values unknown (`land_cells_unknown`, `worldspace_flags_unknown`).
- Without a `lod_chunks` table, a chunk count is `0` only if `lod-manifest.json` is absent or declares no terrain chunk. Otherwise it is unknown (`lod_chunks_unreadable`).
- A world is `covered` only if its chunk rows and files pass the path, origin and hash checks and the manifest can be read. If not, the row count stays, the disposition is `unexplained_gap`, and its `LAND` cells count as unknown.
- A chunk that the manifest lists without a row gives `terrain_manifest_row_missing`. A world with no row at all then has an unknown count.
- A `.btr` with an unrecognised name leaves retail mesh presence unknown (`retail_terrain_mesh_unrecognised`).

## Owned blocking compilation

Terrain compilation runs on Tokio's blocking pool with owned configuration,
paths, plugin proofs and report state. The async caller can drain progress or
request cancellation on a current-thread runtime during a world transaction.
Normal conversion retains its runtime output and repair leases in the worker;
metadata rebuild retains both its source read lease and destination write lease.
Dropping the caller signals cancellation without releasing those leases while
the worker still runs. Cancellation also interrupts a full progress-channel
wait. Transactions still check cancellation between bounded batches, roll back
an unfinished world, and refuse publication of an interrupted or mixed-input
build. The worker may finish its current batch before it stops; cancellation
does not terminate an in-flight GPU dispatch or Rayon task.
