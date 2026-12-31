# NIF to glTF 2.0 / GLB Transformation Specification

This document details the technical specification for converting Bethesda NetImmerse (`.nif`) 3D mesh files into modern, GPU-ready **glTF 2.0 (`.glb`)** binary files.

---

## 1. Overview & Objectives

- **Input:** Skyrim `.nif` file (NiHeader, BSTriShape / BSDynamicTriShape / NiTriShape, BSLightingShaderProperty).
- **Output:** Standalone glTF 2.0 binary file (`.glb`).
- **Goal:** Convert legacy proprietary 3D geometry into standard PBR-compatible glTF primitives that render zero-copy inside Bevy.

---

## 2. Block Mapping Reference Table

| Skyrim NIF Block Type                            | glTF 2.0 Equivalent     | Conversion Logic                                                                  |
| :----------------------------------------------- | :---------------------- | :-------------------------------------------------------------------------------- |
| **`NiHeader`**                                   | `asset` metadata        | Copy generator & version tags                                                     |
| **`NiNode` / `BSFadeNode`**                      | `nodes`                 | Convert local transform matrix (`translation`, `rotation` quaternion, `scale`); the root block's is dropped (below) |
| **`BSTriShape` / `BSDynamicTriShape` / `NiTriShape`** | `meshes` + `primitives` | Extract vertex positions, normals, UVs, tangents, and index buffers; `NiTriShape` is static geometry only (§7.2) |
| **`BSLightingShaderProperty`**                   | `materials`             | Map Bethesda shader flags to glTF PBR Metallic Roughness properties               |
| **`BSShaderTextureSet`**                         | `textures` + `images`   | Map Skyrim texture slots (`_d.dds`, `_n.dds`, `_s.dds`) to glTF URIs/KTX2 handles |
| **`NiSkinInstance` / `BSDismemberSkinInstance`** | `skins`                 | Map bone indices (`JOINTS_0`) and vertex weights (`WEIGHTS_0`); see §7             |

`BSMultiBoundNode`, `BSOrderedNode`, `NiBillboardNode` and `BSValueNode` are `NiNode`s with a few
trailing fields, and convert like `NiNode`: their transform and children join the scene, and the
extra fields are read but not exported. A billboard keeps its authored orientation instead of
turning to face the camera. Before these node types were parsed, shapes under them lost every
parent transform and sat at the scene root (#288): a forge's glow, flames and quench water
floated about 170 units away from the forge.
There is no converter schema bump: conversions made before this change keep their cached GLBs
until they are reconverted.

Inspection uses an iterative, memoized walk over every scene-node component. It reports the
longest finite chain even beyond the conversion limit, along with declared-block parse failures
and bounded conversion-refusal reasons. A cycle has no finite depth: its reported depth is zero
and its refusal reason identifies the loop. `nif-audit` retains these measurements and lists
refused files separately from unreadable files, including when conversion is not requested.
If material inspection also fails for an already refused scene/skin input, its structural
diagnostics remain available. A bounded refusal reason marks the material counters unavailable
(zero). Material-only failures retain the existing inspection error result.

Mesh export, skeleton loading and collision entry points enforce one shared limit of 256 parsed
scene nodes and refuse cycles or undecodable declared skin instances. Geometry and other
non-node blocks contribute zero to depth. The bound protects recursive model validation,
collision parent transforms and GLB bounds. Tests actually export and bound geometry below
256 nodes and walk the deepest collision target on default worker stacks; Windows measurements
also exercise the executable main and default std/Rayon stacks with the geometry leaf and
export wrapper. This is an engineering policy: deeper modded assets are recorded as failed
models while the normal pipeline continues publishing usable neighbors. Block order and the
collision block-to-glTF-node mapping are preserved throughout the accepted scene.

**Drawable bounds.** A static `BSTriShape` can supply `meshes[i].extras.mudcrabDrawableSphere`.
Its `center` is an array of three numbers in the same local coordinates as the exported vertex
positions. Its `radius` is a positive number in the same units. The converter writes the
source sphere when it is finite and encloses every position of the corresponding nonempty mesh.
The engine transforms this bound for authored portal culling and uses the mesh box when the
extra is absent. The model-level `mudcrabRoomSphere` separately determines room ownership.

**Cloud layer number.** Each shape of `meshes/sky/clouds.nif` is one cloud layer, and its place
among the root's geometry children is the layer number (skyrim_decomp SPEC-4 section 8.2). The
converter writes that number, counted from 0, to
`meshes[i].primitives[0].extras.openSkyrim.skyChildIndex` on every shape with a
`BSSkyShaderProperty`, in any NIF. The engine can't count the converted meshes instead, because some
shapes never reach the GLB:

- Children are counted by their header type, so a shape the parser rejects still takes up a number.
  `mesh::is_declared_geometry_block` is the list of geometry types. Nodes don't count.
- A hidden shape gets no number, because the engine draws every shape that has one. It still counts
  towards the shapes after it.
- A shape that isn't a direct child of the root, or that the root lists more than once, gets no
  number and a warning that says which. How Skyrim numbers those is unverified.

The number isn't capped here. SPEC-4 gives the original 32 layers at most, and the engine skips
anything past that.

**Root transform.** A placed reference replaces its model root's local transform with its own, so
the root block's authored translation, rotation and scale never apply in game. The static scene
writes the root node (block 0) with an identity transform, and collision shapes start from an
identity root as well. Evidence: `clutter/counterset/countercornerin01.nif` has a 90 degree root
rotation. In the Riverwood Trader (`RiverwoodRiverwoodTrader`) it meets `CounterStraight01` and
`CounterLeft01` edge to edge only without that rotation. `dlc01/lod/soulcairn/sc_spire04_lod.nif`
(90 degree root) matches the footprint of `sc_spire04.nif` (identity root) to within 18 units only
without it, against 106 units with it. About 740 of the 18,862 meshes in `Skyrim - Meshes0.bsa`
author a root rotation, 391 of them under `architecture/`. Bone nodes read from a separate
skeleton NIF are unchanged. The rule is keyed on block 0 alone, not on the file extension: a
distant-LOD file (`.btr`, `.BTO`) that reaches this conversion gets the same identity root and
the same collision frame as a `.nif`. Placement is the consumer's job either way — a reference
supplies the transform for a placed static, and a LOD tile is placed from worldspace grid
coordinates with the LOD origin and stride — so a root transform carried into the GLB would be
applied on top of that placement instead of being replaced by it.

---

## 3. Detailed Data Extraction Steps

```
┌──────────────────────┐
│  Skyrim NIF File     │
└──────────┬───────────┘
           │
           ▼ (Binary Reader / nom)
┌─────────────────────────────────────────────────────────────────────────────┐
│ 1. Extract Geometry Buffers (BSTriShape)                                    │
│    - Positions:  Vec3<f32>  ➔ glTF Accessor "POSITION"                     │
│    - UV Map:     Vec2<f32>  ➔ glTF Accessor "TEXCOORD_0"                   │
│    - Normals:    Vec3<f32>  ➔ glTF Accessor "NORMAL"                       │
│    - Tangents:   Vec4<f32>  ➔ glTF Accessor "TANGENT"                      │
│    - Indices:    u16 / u32  ➔ glTF Accessor "ELEMENT_ARRAY_BUFFER"         │
└──────────────────────────┬──────────────────────────────────────────────────┘
                           │
                           ▼
┌─────────────────────────────────────────────────────────────────────────────┐
│ 2. Map Material & Textures (BSLightingShaderProperty)                       │
│    - Slot 0 (Diffuse)       ➔ baseColorTexture                             │
│    - Slot 1 (Normal Map)    ➔ normalTexture                                │
│    - Slot 2 (Subsurface/Env)➔ metallicRoughnessTexture                     │
│    - Alpha Flags            ➔ alphaMode ("OPAQUE" / "MASK" / "BLEND")      │
└──────────────────────────┬──────────────────────────────────────────────────┘
                           │
                           ▼
┌─────────────────────────────────────────────────────────────────────────────┐
│ 3. Build & Write glTF 2.0 Binary (.glb)                                     │
│    - Write JSON Chunk (Nodes, Meshes, Materials, Accessors, Views)          │
│    - Write BIN Chunk  (Interleaved Vertex & Index Buffers)                  │
└─────────────────────────────────────────────────────────────────────────────┘
```

---

## 4. Material Parameter Conversion Matrix

Before glTF publication, Mudcrab builds a validated material contract for every reachable shape.
The contract follows the shape's explicit shader, texture-set and alpha-property block references;
block order and filename suffixes are not used to associate or classify materials. Unsupported
properties are recorded as explicit exclusions, while invalid references and non-finite values fail
conversion with the source file, shape block and shader block in the diagnostic.

| Skyrim Shader Feature    | Skyrim Flag / Value                           | glTF PBR Property                                                                                       |
| :----------------------- | :-------------------------------------------- | :------------------------------------------------------------------------------------------------------ |
| **Base Color**           | Diffuse texture (`Slot 0`) + material alpha   | `pbrMetallicRoughness.baseColorTexture` + `baseColorFactor`, interpreted by glTF as sRGB color + alpha |
| **Normal Map**           | Normal texture (`Slot 1`)                     | `normalTexture`, interpreted by glTF as linear data                                                     |
| **Roughness / Specular** | Glossiness value + specular texture (`Slot 7`)| `roughnessFactor = 1.0 - clamp(glossiness / 100.0)` + `KHR_materials_specular`                          |
| **Metallic Factor**      | No validated metalness input in the SSE IR    | Fixed to `0.0`; environment mapping is not misclassified as metalness                                   |
| **Emissive / Glow**      | Glow map (`Slot 2`) or emissive color/strength| `emissiveTexture`, `emissiveFactor` and `KHR_materials_emissive_strength`                               |
| **Two-Sided Rendering**  | `SLSF2_Double_Sided` flag                     | `doubleSided: true` only when the flag is set                                                            |
| **Alpha Transparency**   | `NiAlphaProperty` and alpha-related flags     | `alphaMode: "MASK"` with normalized threshold, or `"BLEND"`                                           |

Height/detail, environment, environment-mask, inner-layer and greyscale slots remain in the
`OPEN_SKYRIM_material` extension because core glTF has no equivalent Skyrim shader semantics.
The extension also records premultiplied-alpha and screen-door-alpha requirements. Texture URIs
always target the canonical KTX2 hierarchy; the semantic DDS-to-KTX2 encoding itself is closed by
the following conversion stage. Once that stage has published the hierarchy, the pipeline prunes
from every GLB the texture URIs whose source texture is absent from the installed game data -
including a base-color URI - together with every core or `OPEN_SKYRIM_material` slot that referenced
them, so a NIF naming a texture Bethesda never shipped still publishes and renders with its
remaining maps. The dropped paths are recorded per mesh under `pruned_texture_references` in
`conversion-manifest.json` and do not make the conversion incomplete.

---

## 5. Rust Implementation (`mesh_tools` Builder Architecture)

We use the **`mesh_tools`** crate (`GltfBuilder`), which provides an incredibly clean, ergonomic API for assembling vertices, normals, UVs, and PBR materials into binary `.glb` files.

```rust
use mesh_tools::GltfBuilder;

pub struct NifToGltfConverter;

impl NifToGltfConverter {
    /// Converts a parsed Skyrim NIF structure into a binary GLB file
    pub fn convert_and_export(nif: &SkyrimNif, output_path: &str) -> Result<(), Box<dyn std::error::Error>> {
        let mut builder = GltfBuilder::new();

        // 1. Create PBR Material
        let material = builder.add_pbr_material(
            Some("SkyrimMaterial".to_string()),
            Some([1.0, 1.0, 1.0, 1.0]), // Base Color (RGBA)
            Some(nif.material.roughness),
            Some(nif.material.metallic),
        );

        // 2. Add Mesh Primitives (Positions, Normals, UVs, Indices)
        let mesh_index = builder.add_custom_mesh(
            Some("SkyrimMesh".to_string()),
            &nif.positions, // Vec<[f32; 3]>
            &nif.normals,   // Vec<[f32; 3]>
            &nif.uvs,       // Vec<[f32; 2]>
            &nif.indices,   // Vec<u32>
            Some(material),
        );

        // 3. Create Scene Node with Transform
        let node_index = builder.add_node(
            Some("RootNode".to_string()),
            Some(mesh_index),
            Some(nif.translation), // [x, y, z]
            Some(nif.rotation),    // Quaternion [x, y, z, w]
            Some(nif.scale),       // [sx, sy, sz]
        );

        builder.add_scene(
            Some("SkyrimScene".to_string()),
            Some(vec![node_index]),
        );

        // 4. Export binary GLB directly to disk
        builder.export_glb(output_path)?;

        Ok(())
    }
}
```

## 6. Collision extras and rigid-body dynamics

Scene extras carry `mudcrabCollision` (`shared::collision::CollisionAsset`): the authored
collision `shapes`, the `skipped` blocks, and, since version 2, a `bodies` array (#104 phase a).
A version 1 asset has no `bodies`; readers treat every shape in it as fixed and ignore body
fields they do not know.

Each `bhkCollisionObject` whose rigid body (`bhkRigidBody` or `bhkRigidBodyT`) yields shapes
produces one `CollisionBody`:

| Field | Source (byte offset in the Skyrim SE body block) | Conversion |
| --- | --- | --- |
| `node`, `target` | the collision object's target `NiNode` | glTF node index and NIF node name |
| `shapes` | the shapes extracted for this body | indices into `shapes` |
| `havok.collision_layer` | havok filter layer (4) | raw |
| `havok.motion_system`, `deactivator_type`, `quality_type` | 224, 225, 227 | raw (`hkMotionType`, `hkDeactivatorType`, `hkQualityType`) |
| `mass` | 180 | unchanged (kg) |
| `inertia` | `hkMatrix3`, three rows of four floats (116) | R I R^T for the shapes' transform, x 70^2, then the Creation-to-runtime basis |
| `center_of_mass` | `Vector4` (164) | x 70, same transform as the shapes, then the runtime basis |
| `linear_damping`, `angular_damping` | 184, 188 | unchanged |
| `friction`, `restitution` | 200, 208 | unchanged |
| `max_linear_velocity` | 212 | x 70 |
| `max_angular_velocity` | 216 | unchanged (rad/s) |

Shapes are read from the body's shape block, through `bhkMoppBvTreeShape`,
`bhkTransformShape`/`bhkConvexTransformShape` and `bhkListShape` wrappers, and map onto
`shared::collision::CollisionShape`:

| NIF block | Shape | Conversion |
| --- | --- | --- |
| `bhkCompressedMeshShape` | `Mesh` | decompressed vertices and triangles |
| `bhkNiTriStripsShape` | `Mesh` | strip data as triangles |
| `bhkBoxShape` | `Hull` | the eight transformed half-extent corners (16) |
| `bhkConvexVerticesShape` | `Hull` | vertices from 36 |
| `bhkCylinderShape` | `Hull` | two 16-point rings around the A-B axis (A @16, B @32), radius @48 |
| `bhkCapsuleShape` | `Capsule` | A @16 and B @32, radius max(Radius 1 @28, Radius 2 @44) |
| `bhkSphereShape` | `Capsule` | zero-length capsule (a = b = the shape origin), radius @4 |
| `bhkMultiSphereShape` | `Capsule` per sphere | count @16 (1..=8), `NiBound {centre, radius}` from @20 |

Points are Havok units scaled by 70 before the Creation-to-runtime basis; radii are scaled by
70 and the transform scale, like the capsule arm. A sphere or multi-sphere under a non-uniform
or sheared transform has no single radius and is skipped. A degenerate cylinder (A = B, radius
below or equal to zero, non-finite), an out-of-range multi-sphere count and any malformed or
unsupported shape land in `skipped` instead of becoming collision.

Only bodies on physical Skyrim layers are read (`SkyrimLayer` in nif.xml): 0 UNIDENTIFIED,
1 STATIC, 2 ANIMSTATIC, 3 TRANSPARENT, 4 CLUTTER, 5 WEAPON, 9 TREES, 10 PROPS, 13 TERRAIN,
17 GROUND, 26 TRANSPARENT_SMALL, 27 INVISIBLE_WALL, 28 TRANSPARENT_SMALL_ANIM, 31 STAIRHELPER
and 35 COLLISIONBOX. Layer 15 NONCOLLIDABLE (harvestable flora and other nonphysical objects)
is dropped silently; layer 12 TRIGGER is skipped with the reason "trigger volume (layer 12) is
not physical"; every other layer is reported as unsupported.

`kind` is `dynamic` when the motion system is a simulated one (dynamic, sphere or box inertia,
plain or stabilized, thin box: 1, 2, 3, 4, 5, 8), the quality type is a moving one (debris,
moving, critical, bullet: 3, 4, 5, 6) and the mass is finite and above zero; `keyframed` for
`MO_SYS_KEYFRAMED` (6) with mass 0; otherwise `fixed`. `convex` is true when every shape of the
body is a box, capsule or hull (a compressed or strip mesh makes it false).

The `node` index and `target` name are checked against the GLB that is actually written, not the
source NIF's static node list (skeletal and effect NIFs lay their nodes out differently). A body
is kept only when `target` is non-empty and the written GLB can place it at a node. When the
GLB's nodes start in the same order as the NIF's static scene, which the index was predicted
from, the body keeps the predicted `node` when that node has the target name. A mixed skinned
and static export can still shift the index, so when it does not name the target, a target name
that appears exactly once is rebound to its real index. When the order is not kept (a reordered
export, or `annotate` on a GLB built elsewhere), the predicted index is not trusted at all and
the name must appear exactly once; the body's `node` is then rebound to that node's real index.
An absent name and a repeated name are both skipped, because neither can say which node the body
was authored against. The shapes already carry the baked node and body transforms, so the index
only binds the body to its glTF node name; the engine reads it only for the fixed-container
check (`node != 0`).

The rebound `node` value changes the glTF extras. Mesh contract `collision-body-node-rebind`
(#879) records this change; it changes the `nif` proof only.

A body on an unsupported layer, a trigger, a non-colliding body (a `HavokFilter` with the
"No Collision" flag, or a collision response of 2 RESPONSE_REPORTING or 3 RESPONSE_NONE, in
either of the two copies a body stores) or a body whose target node cannot be resolved is listed
in `skipped` and contributes no collision. A body whose shapes cannot all be read is listed in
`skipped`; the shapes it did read stay as fixed collision. A body whose dynamics cannot be read,
or whose glTF node fails the check above, is listed in `skipped` but its shapes stay as fixed
collision.

A cylinder's 16-point rings are inscribed in the true circle (about 2% inside at the chord
midpoints); like the box and hull arms, the Havok convex radius (a thin shell) is not added.

Collision coverage (sphere, multi-sphere and cylinder shapes) moved the converter to schema 27:
schema 24 and 26 outputs keep their verified scripts and archive ingestion and regenerate GLBs, textures
and world data, so no cached GLB keeps the older collision extras.

The render parser leaves Havok blocks (`bhk*` and `hkPackedNiTriStripsData`) unparsed, and this
reader decodes their raw bytes. They appear in the inspection's `fallback_blocks`, but they never
block the primitive `mudcrabGeometryIndex` tag ([object materials](../engine/object-materials.md)):
no Havok type derives from `NiAVObject`, so collision cannot change the scene's geometry count. Any
other unparsed block type still refuses the tag. Mesh contract
`object-texture-swap-geometry-index-v2` (#723) records this change; it changes the `nif` proof only.

### 6.1 Non-finite UVs

A few retail shapes store a NaN or infinite half-float UV in one vertex (the Whiterun guard house wall
`WRGuardHouse01:48` has one in 1,095 vertices). The reader used to remove the whole `TEXCOORD_0`
attribute for such a shape. Bevy 0.19 skips the base-colour sample of a mesh without UVs, so the
surface drew its flat base colour.
It now replaces each non-finite component with zero, keeps the attribute and logs the count.
This is an engineering guard, not a retail rule: the retail look of the triangles around such a vertex
was not traced (no row in the retail registry), and zero is only the neutral value. Whether retail
treats such a vertex as a rule is unverified. Those triangles can show a stretched strip of texture;
the rest of the mapping is intact.
Mesh contract `non-finite-uv-repair-v1` records this change; it changes the `nif` proof only, so a
normal conversion rebuilds meshes an earlier converter wrote. 21 meshes of the retail game change.

## 7. Skinning support boundary

### 7.1 Supported

- **Legacy skin instances:** `NiSkinInstance` and `BSDismemberSkinInstance`. Joint names come from
  `instance.bones` (block references resolved to `NiNode` names); inverse bind matrices come from
  the referenced `NiSkinData`, one per joint in the same order. Per-vertex joints and weights come
  from the shape's vertex buffer, or from the skin partition when the buffer carries none.
- **`BSSkin::Instance`** (Fallout 4) behaviour is unchanged. It does not occur in Skyrim meshes.
- **Geometry:** `BSTriShape` and `BSDynamicTriShape`. A dynamic shape keeps its live positions in
  the trailing dynamic `Vec4` array while `data_size` is zero; UVs, triangles and per-vertex
  weights come from the referenced `NiSkinPartition`. Missing vertex channels are filled from the
  partition channel by channel, not all-or-nothing.
- **Partition layouts:** both the SSE layout (inline vertex buffer plus per-partition records) and
  the legacy Bethesda layout. Multi-partition blocks are merged into one bone palette, and a
  partition whose palette differs is remapped into the merged one. The concatenated vertex map
  ties each weight row to its shape vertex, including when the row count equals the vertex count
  (the map can be a permutation) and when partitions repeat shared vertices. Rows are read in
  shape-vertex order only when the partition has no map.
- Bone indices in a shared vertex buffer (the shape's, or the partition's SSE copy) address the
  skin instance's bone list directly. Only the per-partition `bone_indices` rows are palette-local
  and are remapped through `bone_palette`. Only influences with a non-zero weight are validated,
  and weights are normalised to sum to 1.
- Inverse binds come from each `NiSkinData` bone transform as translation · rotation · scale.
- A skeleton that repeats a node name keeps the first occurrence; a skin that binds a repeated
  name is rejected, because either copy could be the bone it was authored against.
- Each skinned shape becomes one `SkeletalMesh` that records its source block, so material and
  vertex-colour contracts associate by block instead of by shape-type enumeration order.
- Mixed rigs keep unskinned shapes as rigid nodes in the same GLB. Their local transforms and
  static ancestor hierarchy follow the ordinary static export path; successfully skinned shapes
  keep their existing bone bindings. Both collections share the runtime-coordinate scene root.
  Skin indices address the skin array independently of the static-first mesh array.

### 7.2 Rejected

- `BSDismember` body-part flags are retained for diagnostics only; they do not split meshes.
- Legacy `NiTriShape` / `NiTriShapeData` geometry is not skinned (no such file exists in the
  Skyrim SE actor meshes).
- `BSSubIndexTriShape` skinning is not handled (same dataset: no such block).

### 7.3 Skin recovery and failure contract

Standalone mesh conversion keeps usable geometry when a parsed legacy skin cannot bind. A zero total
weight, invalid influence or unresolved skin joint makes only that shape rigid, at the same node
transform and ancestor transforms as an ordinary static export. Good sibling skins remain skinned.
One warning per affected shape names the NIF, shape name/block and the first skin failure; it is
not repeated for every bad vertex. Geometry can also remain static for a supported shape type
whose skinning is unsupported, such as `BSLODTriShape`.

Finite negative influences in **[-0.00001, 0)** are clamped to zero before summing and normalizing
the remaining weights. The absolute `1e-5` tolerance is one thousandth of one percent of a unit
weight and includes the observed retail half-float residue `-0.0000038146973`. It is a narrow
rounding approximation, not permission to accept larger negative influences. Clamped zero slots
ignore their unused joint indices; a nonpositive/nonfinite remaining total or a more negative
influence uses the static fallback. A repaired shape emits one clamping warning.

A rig that some indexed skeleton covers at 50% or more, while no skeleton covers it fully and no
path candidate covers it at 50%, remains unresolved. The resolver does not guess between partial
matches or relabel it self-contained: its skin-bearing shapes export as rigid geometry with a
coverage warning per shape. Explicitly supplied skeletons likewise fall back per shape when they
cannot resolve that shape's joints. Repair uses the same recovery path as normal conversion.

Skin declaration comes from the header's per-block types, including instances the parser could
not decode. An unparsable `NiSkinInstance`, `BSDismemberSkinInstance` or `BSSkin::Instance`
refuses the whole model before export. Its binding references cannot establish a usable rig;
this conservative asset-level policy also drops usable sibling shapes in that NIF, including
when the bad instance is unreferenced. Inspection keeps the parse diagnostics for that file. Parsed-skin
binding recovery above remains per shape. The refusal names the source, type and count, up to
eight failure offsets and the omitted count. A normal conversion that builds
the model omits the refused model, retains other usable assets and records the failure in the
report and manifest with incomplete status.

The auxiliary tools follow the same per-model validation boundary. `collision-annotate`
processes usable neighbors, removes each failed output copy, and writes
`collision-annotation-report.json` in its new output root before returning an incomplete exit
status. `asset-closure-convert` validates the current NIF before reusing an old GLB, removes a
refused output and records its failed result in the requested report. Output cleanup failures
are reported explicitly; collision annotation stops if it cannot remove an invalid output copy.

Other parsing failures, unusable geometry/scene data, ambiguous bound skeleton names (§7.1), and declared
skins without any usable geometry still fail; recovery does not invent vertices or an empty skin.
Strict animated actor composition continues to require bindable skin data and uses no rigid
substitute; its shared weight normalizer uses the same rounding tolerance. Every actual skin-bound GLB primitive still requires valid skin indices, `JOINTS_0`
and `WEIGHTS_0`.

The mesh settings contract appends `skin-static-fallback` after the contracts that existed then in
`MESH_OUTPUT_CONTRACTS` (the list ended with `nif-root-transform-ignored`). Normal caches
rebuild older same-producer meshes, and metadata retention rejects an older or missing mesh proof
until normal conversion regenerates it. Texture/script producer identities are unchanged.

The scene-depth bound, the cycle check and the unparsable-skin refusal append no contract name,
so the `nif` proof is unchanged. Vanilla and Creation Club output is unchanged by them. A GLB
already published from a third-party NIF deeper than 64 nodes, or with an undecodable skin
instance, stays in its pack. A normal conversion with an unchanged source hash and settings
reuses it from the cache, so it stays until a forced rebuild or a change to the source or
settings.

Unresolved skeleton resolution also enters the source proof, so adding or removing a partial
skeleton cannot warm-reuse the opposite self-contained/skinned or unresolved/rigid output.

Other approximations with their own follow-ups: a rig no skeleton covers at 50% converts
self-contained from its own hierarchy (FX meshes skinned to their own controller bones are the
retail case), and a skeleton only a RACE record identifies (for example Alduin) is chosen by joint
coverage instead, which can pick a near-identical rig.
