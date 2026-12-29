# ADR-0016: Modular engine systems and internal APIs

- **Status:** Accepted in part (Taylor, 2026-12-04). Accepted: the system and API concept of
  section 1, the five crate layers and direction rules of section 2, the state classes of section
  9, and the phase 3 crates `script-api` and `scripting`. Still proposed: every other crate in the
  crate list (including all entries marked *p*), the owner choices that wait for review, and the
  Papyrus bindings, events, condition facts, and forms and records contracts. Each proposed part
  is reviewed when its system is extracted. The save contract was approved on 2026-12-01.
- **Date:** 2026-12-01. Script runtime decision and contract designs added 2026-12-02. Accepted
  in part 2026-12-04.
- **Related:** #890 (feature providers and the grass pilot), #1140 (split `engine` for build
  time), #851 (split `config.rs`), [ADR-0015](0015-retail-rule-quirk-defect.md).
- **Migration plan:** [modular-migration.md](../specs/engine/modular-migration.md).

## Context

The `engine` crate is one library with 208,794 lines in `crates/engine/src`. `lib.rs` declares
102 top-level modules: 91 non-test modules and 11 `#[cfg(test)]` modules. The crate has 2,718
`#[test]` functions. A change to any file recompiles the whole crate and relinks its test
binary. Any module can name any other module's items through `crate::...`, and many do.

Facts from `main` at `1d49297fe`. Lines and tests include test code. The two coupling columns
count non-test code only (survey `coupling_top_edges.csv`). Commits are
`git rev-list --no-merges --count --since=2026-10-02T00:00:00Z 1d49297fe -- <paths>`.

| Module (paths) | Lines | Tests | Commits since 2026-10-02 | Other modules it names | Modules that name it |
|---|---:|---:|---:|---:|---:|
| `streaming` (`streaming.rs`, `streaming/`) | 38,852 | 420 | 111 | 35 | 29 |
| `physics` | 16,208 | 242 | 40 | 12 | 13 |
| `world` | 15,678 | 211 | 64 | 15 | 41 |
| `room_culling` | 10,155 | 155 | 102 | 3 | 6 |
| `config` | 6,915 | 138 | 96 | 9 | 36 |
| `app` | 6,797 | 81 | 111 | 56 | 5 |
| grass (`grass*.rs`, `grass/`) | 9,673 | 112 | 8 | 8 | 6 |
| Papyrus core (`papyrus_host.rs`, `papyrus_runtime.rs`) | 4,766 | 55 | 5 | 1 | 1 |

Observed problems:

1. **One large cycle.** 74 of the 91 non-test modules form one strongly connected component.
   Five back-edges point up into `app` (for example `streaming` calls `app::sun_rotation`).
   Without those five edges the component has 59 modules. Pairs that name each other include
   `streaming` and `world` (84 and 8 non-test references), `streaming` and `render` (27 and
   6), and `streaming` and `physics`. Outside tests, `streaming` names 10 `physics` items (19
   references) and `physics` names 3 `streaming` items (6 references). Cargo forbids cycles
   between crates, so these modules cannot become crates as they are.
2. **Field reaches.** The survey found 848 places where one module reads or writes a field of
   another module's struct (a lower bound). 267 are `EngineConfig` fields and 194 are
   `StreamingMetrics` fields.
3. **Many writers.** Resources that streaming owns have other writers today. `ActiveSpace` and
   `RenderOrigin` are written by `door_crossing::switch_space`, `shots.rs:718-719` and
   `scene_placement_probe.rs:86`. `StreamingMetrics` is written by `app.rs` (five systems),
   `physics.rs` (two systems) and `terrain_merge/mod.rs:643`.
4. **Systems reach into each other.** `streaming.rs` reads `config.grass`, calls
   `terrain_merge::mesh::cell_to_grid` and builds `grass::GrassTerrain` (lines 1596-1679). In
   the other direction, `settings.rs` and `app.rs` know grass settings and the grass cache
   (#890), and grass reads `EngineConfig` and `shots::{ShotsRun, SettleCounts}`.
5. **One config struct.** `EngineConfig` has 128 public fields and is named in 63 files. Every
   new flag edits `config.rs` in about six places (#851).
6. **Conflicts.** Open PRs #1166, #1167 and #1168 all edit `streaming.rs`. #1168 adds about
   1,340 lines there. The three PRs also overlap in `streaming/requests.rs`,
   `streaming/runtime.rs`, `streaming/lod.rs`, `streaming/runtime_tests.rs` and
   `streaming_trace.rs`. `streaming.rs` alone has 14,986 lines that mix the cell window, cell
   spawn, collision derivation, asset readiness, validation and water materials.
7. **Little is Bevy-free.** About 32 files (about 13,000 lines with tests) contain no `bevy`,
   `rapier` or `wgpu` text. Only 3,869 non-test lines have no direct **and** no transitive Bevy dependency (survey
   tier A, for example `papyrus_runtime`, `frame_budget`, `streaming/control.rs`).
   `papyrus_host` uses Bevy only for four `bevy::log` macro calls.

The goal (Taylor, 2026-12-01): a highly modular Mudcrab. Logic lives in separate crates.
Systems talk through internal APIs, not through each other's internals.

## Decision

### 1. A system and its public API

A **system** is one domain with one owner module tree (later one crate), for example
streaming, grass, physics or Papyrus. Each system has a public `api` module. Only items that
the `api` module re-exports are public to other systems.

The API may expose these things:

| Item | Use | Example |
|---|---|---|
| One Bevy `Plugin` | Installs the system. | `StreamingPlugin`, `GrassPlugin` |
| `SystemSet` enums | Ordering points for other systems. | `StreamingSet::Publish` |
| Published components and resources | State that the owner writes and others only read. | `CommittedSurface`, `RenderOrigin`, `ActiveSpace` |
| Messages (`#[derive(Message)]`) | Notices from the owner, and requests to the owner that can wait for the owner's next run. | `CellCommitted`, `CellRetired` |
| Commands (`impl Command`) | Requests that must apply in the same frame. | `SwitchSpace` |
| Observer events (`#[derive(EntityEvent)]`) | Per-entity notices that must run when they happen. Streaming uses observers today (`WorldInstanceReady`). | scene-ready notices |
| Request resources | Retained requests, one entry per requester. | `CoverageRequests`, `LoadingHolds` |
| Render-world types | Types the owner extracts to `RenderApp`. Only the owner adds render-world systems for them. | grass instance buffers |
| Plain data types and pure functions | Values carried by the items above. | `CellKey` |
| Port traits | Data a system needs from outside, implemented by the app or a test. | `papyrus_host::FormSource` (exists today) |

Rules:

- **One writer.** Each published component and resource has one writing system: its owner.
  Other systems read it, send a message or command, or add their entry to a request resource.
- Published types keep their fields private and offer read accessors. Their constructors are
  private to the owner. This stops a foreign `*res = other` overwrite. It does not stop a
  foreign `ResMut<T>` or `Query<&mut T>`, so the ratchet checks those (section 5).
- Tests in other systems build published state through test constructors in the owner's
  `test-support` module or crate, not through struct literals.
- A system must not name another system's private module, private type or `pub(crate)`
  function. Today `streaming` calling `terrain_merge::mesh::cell_to_grid` is an example of a
  forbidden call.
- A system must not read another system's settings. Grass must not widen terrain radii by
  editing streaming config. It adds an entry to `CoverageRequests`, and streaming decides.
- Traits are not the default API. Use a trait only for a port or a feature provider
  (section 6). Ordinary cross-system calls use the ECS items above.

Today's foreign writers move to owner requests:

| Foreign write today | Replacement |
|---|---|
| `door_crossing::switch_space`, `shots.rs:718-719`, `scene_placement_probe.rs:86` write `ActiveSpace` and `RenderOrigin` | A `SwitchSpace { space, origin, camera_space }` command from the streaming API. It applies at the same point in the frame as today's exclusive `switch_space`. |
| `app.rs` (5 systems), `physics.rs` (2), `terrain_merge/mod.rs:643` write `StreamingMetrics` | Each system keeps its own counters resource. The L3 metrics tool reads all of them and builds the report. |
| `physics::WalkSpawnHold` read by streaming to hold `LoadingPhase` | Physics adds an entry to the streaming `LoadingHolds` request resource. |

Sketch of the streaming API and of what grass may call. This is a proposal, not compiled code.

```rust
// crates/engine/src/streaming/api.rs (later: crate `streaming`, module `api`)
pub use super::{ActiveSpace, RenderOrigin, StreamingPlugin};
pub use world_data::CellKey;

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamingSet { Request, Commit, Publish, OriginShifted }

/// The settled terrain surface of a committed exterior cell, on the cell root.
#[derive(Component)]
pub struct CommittedSurface { key: CellKey, heights: Arc<[f32]>, normals: Arc<[[f32; 3]]> }
impl CommittedSurface {
    pub fn key(&self) -> CellKey { self.key }
    pub fn heights(&self) -> &[f32] { &self.heights }
    pub fn normals(&self) -> &[[f32; 3]] { &self.normals }
}

#[derive(Message, Clone, Copy)] pub struct CellCommitted { pub key: CellKey, pub root: Entity }
#[derive(Message, Clone, Copy)] pub struct CellRetired { pub key: CellKey }
#[derive(Message, Clone, Copy)] pub struct OriginShifted { pub displacement: DVec3 }
#[derive(Message)] pub struct ModelReady { pub entity: Entity, pub collision: CollisionDescriptor }

/// Retained, one entry per consumer. Streaming reads the union.
#[derive(Resource, Default)]
pub struct CoverageRequests { /* consumer id -> (surface: bool, terrain_radius_cells: u32) */ }
impl CoverageRequests { pub fn set(&mut self, consumer: &'static str, surface: bool, radius: u32) { /* ... */ } }
```

`CoverageRequests` is a resource, not a message, because Bevy clears messages after two frames
and a consumer can change its range at runtime. Each consumer writes only its own entry. The
ratchet allows that one write. Today terrain radii are fixed at startup, so a changed entry
applies at the next start until streaming supports a live change.

`StreamingSet::Commit` inserts `CommittedSurface` with `Commands`. The streaming plugin chains
`(Commit, Publish)`. Bevy inserts an automatic sync point between ordered systems when the
first one has `Commands`, so a consumer that runs `.after(StreamingSet::Publish)` sees the
component in the same frame. A test must prove this.

```rust
// Grass, after the change: it reads only the streaming API.
use streaming::api::{CellRetired, CommittedSurface, RenderOrigin, StreamingSet};

fn queue_new_cells(cells: Query<(Entity, &CommittedSurface), Added<CommittedSurface>>) { /* ... */ }
fn drop_retired(mut retired: MessageReader<CellRetired>) { /* ... */ }

app.add_systems(Update, (queue_new_cells, drop_retired).after(StreamingSet::Publish));
```

Rejected:

- Trait objects for every system interface: they hide ECS access from the scheduler and add
  dispatch without a benefit over components and messages.
- Free access with code review only: the current state; review did not stop the couplings
  above.
- One global message bus type: it would be a new god type that every system edits.

### 2. Crate layout target

Five layers. A crate may depend only on crates in its own layer or lower layers, and never in a
cycle. The five layers, the direction rules, and the phase 3 crates (`script-api`, `scripting`)
were accepted on 2026-12-04. Every other crate in the target list stays **proposed**. Only
`shared`, `retail-rules`, `engine`, `converter`, `launcher`, `mo2` and `dummy-content` exist
today. The last four are not engine runtime layers and are not in the tables.

**The crate list and the tables below are not final (except the accepted layers, direction rules,
and phase 3 crates).** They are generated from the architecture manifest
(`tools/architecture_manifest/architecture.toml`, merged in #1220): one file that holds the
crates, their dependencies, the state owners and the contract owners. A checker
(`tools/architecture_manifest/check_manifest.py`) tests that file in CI
([section 10](#10-formal-checks)). The tables use the retail subsystem map and the contract
designs of section 9. The map had one independent review, and its corrections are applied. An
entry marked *p* waits for review. In the Status column, `existing` is a crate on `main`,
`extract` is a crate that takes code out of `engine`, and `new` is a crate for new code.

<!-- crate tables: generated from the architecture manifest. Do not edit by hand. -->

#### Crate layers

| Layer | Crates | Bevy |
|---|---|---|
| L0 data and rules | `shared`, `retail-rules`, `config-core`, `grass-rules`, `script-api`, `scripting`, `condition-rules`, `save-format`, `save-importer`, `forms-rules`, `world-state-rules`, `sky-rules` *p*, `audio-rules` *p*, `physics-rules` *p*, `effects-rules` *p*, `doors-rules` *p*, `inventory-rules` *p*, `animation-rules` *p*, `actor-rules` *p*, `magic-rules` *p*, `ai-rules` *p*, `quests-rules` *p*, `ui-rules` *p* | No |
| L1 foundation | `diagnostics`, `save-core`, `host-api`, `forms`, `world-data`, `collision`, `render-core` *p*, `script-registry` *p*, `conditions` *p*, `test-support` | Yes |
| L2 systems | `world-state`, `materials` *p*, `audio`, `script-host`, `sky`, `streaming`, `effects` *p*, `physics`, `room-culling`, `grass`, `render`, `inventory` *p*, `animation` *p*, `actors`, `doors` *p*, `magic` *p*, `ai` *p*, `quests` *p*, `ui` *p* | Yes |
| L3 tools | `shots`, `capture`, `metrics`, `bug-report`, `console`, `save-orchestrator` | Yes |
| L4 app | `engine` | Yes |

#### Crates

| Crate | Layer | Bevy-free | Status | Contents |
|---|---|---|---|---|
| `shared` | L0 | yes | existing | Converter-to-engine contracts, form identity types, decoded condition lists and the function table. |
| `retail-rules` | L0 | yes | existing | Pure retail rules. |
| `config-core` | L0 | yes | extract | Config sections, flag specs, INI values. |
| `grass-rules` | L0 | yes | extract | Pure grass placement rules. |
| `script-api` | L0 | yes | new | Value-only, WIT-shaped script host ports, tickets, event envelopes and their saved record types. |
| `scripting` | L0 | yes | new | Pure-Rust Papyrus VM, its scheduler and its saved record types. |
| `condition-rules` | L0 | yes | new | Pure condition evaluation over a fact port. |
| `save-format` | L0 | yes | new | Save container, plugin table, on-disk form key encoding, system ids, hashing. |
| `save-importer` | L0 | yes | new | Imports retail saves one way, into L0 record types only. |
| `forms-rules` | L0 | yes | new | Saved record types of `forms`: created ids and directory, 32-bit view bindings, base-form overlays. |
| `world-state-rules` | L0 | yes | new | Saved record types of `world-state`. |
| `sky-rules` *p* | L0 | yes | new | Pure sky rules and saved record types. |
| `audio-rules` *p* | L0 | yes | new | Saved record types of `audio`. |
| `physics-rules` *p* | L0 | yes | new | Saved record types of `physics` (player control flags, camera, projectiles and hazards). |
| `effects-rules` *p* | L0 | yes | new | Saved record types of temporary effects. |
| `doors-rules` *p* | L0 | yes | new | Saved record types of `doors` (fast travel). |
| `inventory-rules` *p* | L0 | yes | new | Pure inventory rules and saved record types. |
| `animation-rules` *p* | L0 | yes | new | Saved record types of `animation`. |
| `actor-rules` *p* | L0 | yes | new | Actor value formulas and saved record types of `actors`. |
| `magic-rules` *p* | L0 | yes | new | Pure magic rules and saved record types. |
| `ai-rules` *p* | L0 | yes | new | Pure AI rules and saved record types. |
| `quests-rules` *p* | L0 | yes | new | Pure quest rules and saved record types. |
| `ui-rules` *p* | L0 | yes | new | Saved record types of `ui`. |
| `diagnostics` | L1 | no | extract | Profiler counters only. |
| `save-core` | L1 | no | new | SaveContributor, registry, load contexts, save requests and save-allowed holds. |
| `host-api` | L1 | no | extract | Console and settings registries. |
| `forms` | L1 | no | new | Record store, shared record aspects, reference index, created-form allocator, 32-bit view pool, base-form overlays and globals. |
| `world-data` | L1 | no | extract | Cells, worldspaces, reference tables, database, caches, catalogs. |
| `collision` | L1 | no | extract | Collider construction, no ECS systems. |
| `render-core` *p* | L1 | no | extract | Shared render registration and types. |
| `script-registry` *p* | L1 | no | new | Native registry, script event inbox, completion inbox, subscriptions, script sets. |
| `conditions` *p* | L1 | no | new | Fact provider port, registry, evaluation entry points, unknown report. |
| `test-support` | L1 | no | extract | Shared test app and builders. Dev-dependency only. |
| `world-state` | L2 | no | new | Persistent reference state, game clock, locations, encounter zones, pause holds. |
| `materials` *p* | L2 | no | extract | Surface, water and light types. |
| `audio` | L2 | no | new | Sound and music. |
| `script-host` | L2 | no | new | Runs the VM, script clocks and timers, engine-level natives, VM save state. |
| `sky` | L2 | no | extract | Climate, weather, ambient, sun, fog values, image space modifiers, sky objects. |
| `streaming` | L2 | no | extract | Cell residency, spawn and retire, level of detail, terrain. |
| `effects` *p* | L2 | no | new | Temporary effects: effect shaders, visual effects, impact effects and decals. `render` draws them. |
| `physics` | L2 | no | extract | Physics world, character controller, player control flags, camera control, projectiles and hazards. |
| `room-culling` | L2 | no | extract | Interior room and portal visibility. |
| `grass` | L2 | no | extract | Grass providers, placement and drawing. |
| `render` | L2 | no | extract | Frame, HDR, shadows, fog pass, composite. |
| `inventory` *p* | L2 | no | new | Item containers and inventory changes. |
| `animation` *p* | L2 | no | new | Animation graphs and animation events. |
| `actors` | L2 | no | extract | Actor core, life state, actor values, factions, equipment, process tier. |
| `doors` *p* | L2 | no | extract | Door activation, crossing and fast travel. |
| `magic` *p* | L2 | no | new | Spells, active effects, perks, created magic items. |
| `ai` *p* | L2 | no | new | Packages, combat, detection, crime. |
| `quests` *p* | L2 | no | new | Quests, aliases, scenes, dialogue, story manager. |
| `ui` *p* | L2 | no | new | Menus and HUD. |
| `shots` | L3 | no | extract | Shot capture runs and the settle counts that other capture tools read. |
| `capture` | L3 | no | extract | Frame capture and its natives. |
| `metrics` | L3 | no | extract | Reports from per-system counters. |
| `bug-report` | L3 | no | extract | Bug report bundle. |
| `console` | L3 | no | extract | Developer console. |
| `save-orchestrator` | L3 | no | new | Save and load I/O. Names no L2 crate. |
| `engine` | L4 | no | existing | Binary, app wiring, command line. |

#### L2 direction table

A crate may name only the `api` of the L2 crates in its row. Every row may also name the L0 and L1 crates that its duties need.

| L2 crate | May name |
|---|---|
| `world-state` | no other L2 crate |
| `materials` | no other L2 crate |
| `audio` | `world-state` |
| `script-host` | `world-state` |
| `sky` | `world-state`, `materials`, `audio` |
| `streaming` | `world-state`, `materials`, `audio`, `sky` |
| `effects` | `world-state`, `streaming` |
| `physics` | `world-state`, `streaming`, `effects` |
| `room-culling` | `streaming` |
| `grass` | `world-state`, `materials`, `sky`, `streaming` |
| `render` | `world-state`, `materials`, `sky`, `streaming`, `room-culling`, `effects` |
| `inventory` | `world-state`, `streaming` |
| `animation` | `world-state`, `audio`, `streaming` |
| `actors` | `world-state`, `materials`, `audio`, `sky`, `streaming`, `physics`, `effects`, `inventory`, `animation` |
| `doors` | `world-state`, `audio`, `sky`, `streaming`, `physics`, `actors` |
| `magic` | `world-state`, `materials`, `audio`, `sky`, `streaming`, `physics`, `effects`, `inventory`, `animation`, `actors` |
| `ai` | `world-state`, `streaming`, `physics`, `inventory`, `actors`, `doors`, `magic` |
| `quests` | `world-state`, `audio`, `streaming`, `inventory`, `actors`, `doors`, `magic`, `ai` |
| `ui` | every other L2 crate except `script-host` |


#### Ownership decisions behind the tables

Decided in the design review of 2026-12-02. All of them stay proposed until accepted.

- `forms` is an L1 crate: the record store, the form directory, the created-form allocator, the
  32-bit view pool and the base-form overlays, including globals. `world-data` (cells,
  worldspaces, reference tables) depends on it.
- `world-state` keeps persistent reference state, locations, encounter zones, the game clock and
  pause.
- The registry crates `script-registry` and `conditions` depend on neither `forms` nor
  `world-data`. `forms` registers its natives, facts and delete event through them. A small spike
  must show that the registries need no record reads. This is **unverified**.
- `quests` observes the events of lower systems and builds story events itself.
- The list of temporary effects (decals, effect shaders, visual effects) sits below `actors`, and
  `render` reads it. The crate name `effects` is a proposal.
- Worn and equipped flags are part of `inventory`. `actors` owns the equip action.
- `magic` may name `animation`. This rests on type declarations in community headers. The
  runtime behaviour is **unverified**.
- `doors` asks for a lock's key through the `actors` API.
- `shared`, `world-data`, `collision`, `forms` and `world-state` carry a line-count ratchet
  (section 3).

#### Owner choices that wait for review

These choices fill gaps that no approved document covers. They are proposals (*p*). The retail
behaviour behind each one is **unverified**.

| Subject | Proposed owner |
|---|---|
| Flight and hazard state of projectiles and hazards, camera state, camera control, `Weapon.Fire` | `physics` |
| Hit application and the hit event | `actors` |
| Fast travel, its natives, its enable flag and its end event | `doors` |
| `Utility.SetINI*` natives | `script-host` registers them. They send a request to `host-api`, and the system that declared the setting applies it. |
| The light level that detection reads | `actors`, as derived state from sky and placed light data, not from the rendered frame. `actors` may name `sky`. |
| Script-only data of a script extension | `script-registry`. Extension data that is gameplay state belongs to the system that owns that state. |

Direction rules:

- A lower layer never names a higher layer.
- `world` names 15 other modules today: `actors`, `streaming`, `movement_speeds`,
  `room_culling`, `sun`, `retail_hdr`, `object_materials`, `lights`, `retail_lighting`,
  `retail_fog`, `extensions`, `sky`, `visual_profile`, `actor_skin_tone` and `door_crossing`.
  Most of these edges come from `world/environment/` and the actor catalog. `world-data` takes
  only the data access part. `world/environment/` moves up to L2 (with sky and lighting), and
  the remaining edges become plain data or ports.
- An L2 system names another L2 system only through its `api` module, and only in the
  direction of the table above. Physics is above streaming (section 7).
- L3 tools may read every API. No system may name an L3 tool. Today room culling tests call
  `shots` and `app` helpers, and `grass_render` names `shots`. Those helpers move to
  `test-support` or to the tool.
- Rejected: one crate per current module (102 crates, slow to link, no clear owners). One
  `features` crate (#890 option b): it recompiles all systems for one change. Keep all in
  `engine` with the ratchet only (#890 option c): it fixes coupling but gives no build gain.

Crate names have no `mudcrab-` prefix (Taylor, 2026-12-01). A crate gets a prefix only if it is
ever published.

### 3. Where shared types live

- `shared` keeps only the converter-to-engine data contracts: cache formats, schema versions,
  database row types, form identity types, decoded condition lists and runtime sources (today
  the Luau Papyrus runtime, while that code remains). It stays Bevy-free. A type enters `shared`
  only if the converter and the engine both use it.
- A system's API types live in that system's crate, in its `api` module. Consumers depend on
  that crate.
- If two L2 systems need each other's API, the boundary config fixes one direction. If both
  directions are truly needed, the shared part moves down to an L1 crate (for example
  `collision`) or into a small `*-api` crate with types only. This is the exception.
- `world-data` holds only world data access. It does not hold rendering, lighting, sky or
  environment state.
- Against a new god crate: every crate has a named owner in the boundary config. A type moves
  into a common crate (`shared`, `world-data`, `collision`, `forms`, `world-state`) only when two
  or more systems use it and the owner agrees. The ratchet reports the line count of each common crate, and growth
  above the baseline needs a reviewer's approval in the PR.
- Rejected: a `*-api` crate for every system (doubles the crate count for no gain where no
  cycle exists). Put all API types in `shared` (it becomes the god crate and pulls Bevy into
  the converter).

### 4. Config and settings

Each system owns its configuration. `EngineConfig` stops holding every field.

```rust
// In the grass crate. The struct, its defaults, its flags and its INI keys live together.
#[derive(Resource, Clone, Debug)]
pub struct GrassConfig { pub enabled: bool, pub radius_cells: u32, /* ... */ }

impl ConfigSection for GrassConfig {
    const NAME: &'static str = "grass";
    fn flags() -> &'static [FlagSpec] { &[/* "--grass", "--grass-radius", ... */] }
    fn ini_keys() -> &'static [IniKey] { &[/* the [Grass] keys that config/grass_ini.rs reads today */] }
    fn parse(args: &mut ArgCursor, ini: &IniValues) -> Result<Self, ConfigError> { /* ... */ }
}

// In the app (L4): one line per system, no per-field code.
let mut registry = ConfigRegistry::from_env()?;
let grass: GrassConfig = registry.section()?;
app.insert_resource(grass).add_plugins(GrassPlugin);
```

- `ConfigSection`, `FlagSpec`, `IniKey`, `ArgCursor`, `ConfigRegistry` and the usage-text
  builder live in `config-core` (L0, no Bevy). The trait runs once at startup, so its cost does
  not matter.
- **INI import.** `skyrim_ini.rs` reads `Skyrim.ini` once into plain `IniValues` (in
  `config-core`). Each section reads its own keys from `IniValues`. Today `skyrim_ini.rs` writes
  into `EngineConfig`, `settings`, `sun` and `retail_hdr` types. Those writes move into the
  owning sections.
- **Duplicate flags.** `ConfigRegistry` rejects two sections that declare the same flag or INI
  key. A unit test in `engine` builds the registry from every section.
- **Tools.** `tools/flag_inventory/` and the test that checks script options
  (`config::tests::the_scripts_only_pass_options_the_parser_accepts`) read the registry's flag
  list instead of `config.rs` text. Each move updates them in the same PR.
- Saved, user-changeable settings follow the same pattern. Each system registers its own
  `SettingSpec` rows (the type exists in `settings.rs` today) with an app extension, for
  example `app.register_settings::<GrassSettings>()`.
- Cross-system influence is a request resource, not a shared field. Grass sets its
  `CoverageRequests` entry. Streaming widens the radius and owns the rollback.
- Step on the way (#851): first split `EngineConfig` into per-area structs that stay in
  `config/` (`config.grass: GrassConfig`). Then move each struct to its system when that
  system is extracted.
- Defaults stay Skyrim's values. A section never invents a default for retail data.
- Rejected: keep `EngineConfig` and split only the file (#851 alone): files split but every
  system still depends on every field. A dynamic key-value store: it loses type checks.

### 5. Boundary enforcement

1. **A Python ratchet** in `tools/boundary_ratchet/` (merged in #1171, live in CI). It follows
   the existing ratchets (`unwrap_ratchet`, `defaults_ratchet` and others): a `config.json`, a
   committed `baseline.json`, a `--base` check that rejects a raised baseline, and a unit test
   suite.
   - `tools/boundary_ratchet/config.json` is currently hand-written for 22 current systems
     (20 `engine` module groups plus `shared` and `retail-rules`) and is the truth for the CI
     ratchet. The manifest generator writes `tools/architecture_manifest/generated/boundary-config.json`
     for the 59 target crates, without module paths, `api` items or Rust type names yet, so the
     two files do not agree. Issue #1219 tracks generating `tools/boundary_ratchet/config.json`
     from `architecture.toml` once the manifest holds those mappings.
   - **Name rule.** The scanner resolves `crate::`, `super::`, `self::` and `<crate>::` paths
     (in `use` and `pub use` statements, grouped `use` lists, and inline paths) to their target
     module before counting cross-system edges. A `super::` or `self::` path that reaches another
     system is counted like `crate::...`; only paths that resolve inside the same system are
     ignored. A glob import (`use crate::x::*`) counts as access to all of `x`. A `pub use` of a
     non-API item outside the `api` module counts as an edge to the original module, so a
     re-export cannot hide a private reach.
   - **Write rule.** The scanner counts writes to another system's published types:
     `ResMut<T>`, `Query<&mut T>`, `resource_mut::<T>`, `get_mut::<T>`, `insert_resource(T`,
     `remove_resource::<T>` and `insert(T` or `remove::<T>` on entities. An entry in
     `config.json` allows a named exception, such as a consumer's own `CoverageRequests` entry.
     Code under `#[cfg(test)]` and in `test-support` is exempt from the write rule only.
   - The baseline stores one count per (from system, to system, item, rule) edge. A new edge
     or a higher count fails CI. A lower count must lower the baseline in the same PR.
2. **After extraction, Cargo enforces names.** A missing dependency or a private item is a
   compile error. **Cargo cannot enforce the write rule.** Any crate that can name a public
   `Component` or `Resource` can declare `ResMut<T>` or `Query<&mut T>`. The ratchet keeps the
   write rule for as long as the engine exists. It also checks the layer direction between
   crates and checks each L0 crate's `Cargo.toml` directly for `bevy`, `bevy_*`, `rapier*`,
   `wgpu` and `wgpu_*`. (`architecture.toml` lists `bevy`, `bevy_*`, `bevy_rapier3d`, `rapier3d`,
   `wgpu` and `naga` instead; #1219 tracks reconciling the two lists.) Because this check reads
   direct `Cargo.toml` entries only, it does not catch a transitive dependency pulled in by an
   external crate.
3. Whether to require a resolved dependency-graph check (`cargo metadata` or `cargo-deny`
   `[bans]`) for L0 crates before phase 3 waits for Taylor's decision. In this proposal, adding
   `cargo-deny` with a `[bans]` rule is deferred unless the `Cargo.toml` check misses cases in
   practice. The repository has no `cargo-deny` setup today.

Rejected: `cargo-deny` alone (it sees crates, not modules or ECS writes). `cargo modules` (it
needs a full analysis build per CI run, and it has no baseline mode). A custom `syn` scanner
(it is more exact, but a new Rust tool needs a build in the CI gate; the Python scan matches
the existing ratchets and runs in seconds).

### 6. Feature providers

A feature provider (#890) is a selectable implementation of one system, for example the
`skyrim` grass provider, a later Mudcrab authored-grass backend, or a grass mod detected from
the load order.

```rust
// L2 system crate. The id is open, so detected mod providers need no rebuild.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum ProviderId { Skyrim, Builtin(&'static str), Mod(ModProviderKey) }

/// The owner's registry: available providers, unavailable ones with a reason, and the active one.
#[derive(Resource, Clone, ExtractResource)]
pub struct GrassProviders { active: ProviderId, /* available, unavailable-with-reason ... */ }

// L0 rules crate: hot loops are generic, so the compiler resolves the calls at compile time.
pub trait PlacementRules { fn density(&self, layer: &GrassLayer, x: f32, y: f32) -> f32; }
pub fn place<R: PlacementRules>(rules: &R, cell: &GrassCell, out: &mut Vec<Placement>) { /* ... */ }
```

- **How a provider plugs in.** Each provider is a Bevy plugin that the grass system
  registers. Built-in providers register at build time. Mod providers register at startup from
  the pack's tables (#890 steps 8-10) and use the built-in backend with different inputs.
- **Main-world gating.** The provider's `Update` and `PostUpdate` systems have a run condition
  on the active id. An inactive provider reads no messages and sees no `Added` changes.
- **Render-world gating.** `GrassProviders` is extracted with `ExtractResourcePlugin`. Each
  provider spawns its own marker components, and its extraction queries only those markers.
  An inactive provider has no entities, so it extracts and draws nothing. Its `Render`
  systems also check the extracted id before they prepare resources.
- **Live switch.** A `SwitchProvider` message goes to the owner. The owner despawns the old
  provider's entities, drops its render-world resources, and activates the new provider. The
  new provider then scans every resident `CommittedSurface`. It must not rely on `Added` or
  on messages from frames when it was inactive. #890 step 7 tests this for leaks and
  determinism.
- **Parity stays the default.** The default active id of every system is `Skyrim`. Parity
  gates (retail facts, reference shots, golden hashes, proofs) bind to that id. A non-parity
  provider lists its divergences with the ADR-0015 kinds before it can register. Providers are
  chosen per system. They do not follow a global visual profile.
- **Dispatch cost.** Run conditions cost one comparison per system per frame. A `dyn` call is
  allowed at most once per cell or per frame. Per-instance, per-vertex and per-texel loops use
  generics. This is an estimate from call counts. It is unverified until #890 step 5 measures
  it against the grass budgets.
- Rejected: `Box<dyn GrassProvider>` called per instance (dynamic dispatch in the hot loop). A
  closed provider enum (it cannot list detected mod providers). Cargo features per provider (a
  user cannot switch without a rebuild, and CI must build each combination).

### 7. Migration order

The phases, gains, risks and gates are in
[modular-migration.md](../specs/engine/modular-migration.md). Phases 0, 1 and 2 do not depend
on the crate tables of section 2 or on the contracts of section 9. They move no system across a
crate boundary and fix no final crate list. Phase 3 (`script-api` and `scripting`) was accepted
on 2026-12-04. Phase 4 and later phases wait until the tables for their crates, which use the
reviewed retail subsystem map, are accepted.

Timing: on 2026-12-01, Taylor decided the plan is not tied to a release or a release freeze, and
scheduled phase 2 to wait for #1166, #1167 and #1168 to be decided (merged or closed). On
2026-12-04, Taylor set the active order: phase 1 runs now, phases 2 and 5 step 1 run together
after retail LOD is on by default (#716), and phase 3 lands before the Rust Papyrus VM lane
starts. Whether the #716 gate replaces or combines with waiting on #1166, #1167 and #1168 awaits
Taylor's clarification. Summary:

0. Remove the five back-edges into `app`. **Done** (merged in #1170, 2026-12-03; SCC reduced
   from 74 to 59 modules).
1. Boundary ratchet with a baseline, architecture manifest and checker, and the build-time
   baseline (no code moves). **In progress** (#1171 and #1220 merged; #1219 and #1227 remain).
2. Split `streaming.rs` into submodules by concern. Scheduled with phase 5 step 1 after retail
   LOD is on by default (#716); clarification on the earlier #1166/#1167/#1168 gate stays open.
3. First new crates: `script-api` and `scripting`, Bevy-free, for the pure-Rust Papyrus VM
   (section 9). No Luau code moves. **Accepted** (2026-12-04); lands before the Rust Papyrus VM
   lane starts.
4. Streaming API module; grass leaves `streaming.rs` (#890 step 3); foreign writers move to
   requests.
5. Per-area config structs (#851), then `config-core`.
6. `forms`, `world-data`, `collision` and `test-support` crates. This is the precondition for
   every L2 crate.
7. L2 system crates in the order their owners next touch them; streaming last.
8. Thin `engine`: the binary, app wiring and L3 tools.
9. Save foundation (`save-format`, `save-core`, the orchestrator, wide form ids, the `.ess`
   importer). It does not wait for phases 2 to 8 (section 9, save contract).

**First new crates: the script crates, not streaming.** The lead's hypothesis was streaming. The
evidence rejects streaming as the first crate:

- Outside tests, `streaming` names 35 other modules. It is in the large cycle with `physics`,
  `world` and `render`. It cannot be a crate until those are below it.
- The conflicts of #1166, #1167 and #1168 are inside streaming's own files. A crate move does
  not separate them. A submodule split (phase 2) reduces them. It does not remove them,
  because the three PRs also share existing submodules.

`script-api` and `scripting` come first:

- They hold new code for the pure-Rust Papyrus VM (section 9). Phase 3 moves no Luau code. The
  Luau host stays in `engine` until its removal is certain.
- A new crate causes no move conflict with open PRs.
- They prove the plumbing for a new engine crate: workspace, CI paths, guards and the ratchet.
- They give no build gain for existing engine code, because no code leaves `engine` (estimate).
  Mudcrab already has Bevy-free crates (`shared`, `retail-rules`, `mo2`), so they do not prove
  the Bevy `api` pattern either. Phases 4, 6 and 7 do.

**Physics above streaming.** Today streaming names physics (spawning clutter, rebasing Rapier
bodies, collision groups, `WalkSpawnHold`, `PlayerControlsSystems`). The reversal keeps today's
timing:

| Edge today | After the reversal | Timing requirement |
|---|---|---|
| `update_render_origin` calls `physics::rebase_rapier_bodies` in the same system | Streaming sends `OriginShifted`. Physics rebases in `StreamingSet::OriginShifted`, in the same `Update` frame. | Rapier bodies and transforms must agree before `PostUpdate` and the next `FixedUpdate`. A test checks this. A one-frame delay is not allowed: Rapier would be one cell (4,096 units) off. |
| Terrain colliders built in streaming; #1168 builds them on `AsyncComputeTaskPool` | Collider construction moves to the L1 `collision` crate. Streaming keeps calling it inside its off-thread task. Physics owns bodies and groups. | #1168's off-thread build must not regress. A move of terrain collider building to physics on `CellCommitted` is rejected. |
| `track_asset_readiness` attaches static model colliders and spawns `DynamicClutter` once a model's scene is ready (`WorldInstanceReady`) | At the same point, streaming sends a `ModelReady` message with the collision descriptor. Physics attaches the colliders and spawns clutter in a system ordered right after it. | Same frame as today. A test checks that no ready model goes one frame without its collider. |
| Streaming reads `WalkSpawnHold::is_active()` | Physics sets its entry in `LoadingHolds`. | Same frame as today. |
| `StreamingSystems.after(PlayerControlsSystems)` | The app orders `PlayerControlsSystems` before `StreamingSet::Request`. | Same order as today. |

During live exterior traversal, `WalkSpawnHold` is not active. Physics therefore handles
`CellCommitted` in the same `Update` frame, after `StreamingSet::Publish`. This adds no frame
of delay to terrain collision relative to today. A test checks it.

Rules for every move: do a large move between merge waves, not while open PRs in that area
wait. Move a system when its owner next touches it. A move changes no behaviour. Golden outputs and the test count stay the same.

### 8. Risks, costs and when to stop

- **Conflict cost of the moves.** Every move conflicts with every open PR in that area. Do a
  move between merge waves, with the area owner's agreement.
- **Paths and package names in CI and tools.** Each extraction must update these in the same
  PR:
  - 32 files in `tools/` and `scripts/` and 4 lines of `run_tests.yml` name `crates/engine/src`.
  - `crates/engine/tests/sqlite_null_guard.rs` scans only `crates/engine/src`. A phase that
    moves a SQLite reader into another crate (phase 6: `forms`, `world-data`) must add that
    crate, or the guard silently stops guarding the reader.
  - `crates/engine/build.rs` watches only `crates/engine/src` and `crates/shared/src` for
    untracked files. It also emits `rerun-if-changed` for every tracked file, so it reruns on
    edits in any extracted crate.
  - `run_tests.yml` names engine test paths (`world::database::inventory_tests::...`,
    `-p engine --test grass_performance`, `grass::generation::tests::...`).
  - `pr_title.yml` has a fixed scope list. New crate names need scopes.
  - `shader_validation.rs` names `crates/engine/src/shaders/*.wgsl` and
    `streaming/lod_object.wgsl`.
- **Order changes.** Turning a direct call into a message, command or observer can move work
  in the frame. Section 7 lists the timing rule for each physics and streaming edge. Every
  such change needs an explicit set ordering and a test.
- **Bevy 0.20 (E3).** More crates means more `Cargo.toml` files to edit in the upgrade. Keep
  Bevy in `[workspace.dependencies]` only.
- **Link time.** More crates add link steps. A crate split improves incremental builds only
  when the edited crate has few dependents and the top `engine` crate is small. Phases 0 to 6
  give little build gain for streaming or grass changes, because those modules stay in
  `engine`. This is an estimate.
- **Build times are unverified.** The survey's build timing section was pending when this ADR
  was written. Recording the phase 1 baseline in a quiet window remains open in #1227 (the
  2026-12-04 attempt ran alongside concurrent builds and yielded no valid baseline).
- **Stop or change course if:**
  - the boundary baseline does not fall over two milestones, or
  - after the first L2 crate extraction, an incremental `cargo test -p <that crate>` after a
    one-line change is not at least 25% faster than the phase 1 baseline for the same change
    in `cargo test -p engine` (Taylor accepted this threshold on 2026-12-01), or
  - the grass pilot (#890) ends without a second provider. Then keep the layers and the
    ratchet, and drop the provider registry.

### 9. Cross-cutting contracts

This ADR so far is grounded in Mudcrab's code only. Skyrim's engine also has contracts that cut
across every system. A system API that ignores them will need a second redesign. Every system
must support these five contracts:

| Contract | What a system must supply | Related work |
|---|---|---|
| **Save games** | A `SaveContributor` implementation for its persistent state, written as the cumulative difference from plugin defaults, plus the script VM state that refers to it. Load must restore the state without the original session. **Approved:** see [Save contract](#save-contract). | Milestones A3 (world state and change records) and A4 (save and load); #1174 |
| **Papyrus script bindings** | The native functions and properties that scripts call on its forms, through one binding registry, not through direct calls into the system. **Proposed:** see [Papyrus script bindings contract](#papyrus-script-bindings-contract). | Milestones A1 and A5; `papyrus_host::FormSource` today |
| **Condition facts** | The facts that condition functions read (for example an actor value or a quest stage), through the fact-provider interface. **Proposed:** see [Condition facts contract](#condition-facts-contract). | #580, milestone A2 |
| **Events** | The game events that it sends and that scripts and other systems receive (for example activation, cell load, hit). **Proposed:** see [Events contract](#events-contract). | Milestones A1 and A5 |
| **Forms and records** | Read access to its base records by form id, and the rules for references, overrides and load order. **Proposed:** see [Forms and records contract](#forms-and-records-contract). | `shared` and the world database today |

**Rule (decided now): every component and resource has one state class.**

| Class | Meaning | Save and load |
|---|---|---|
| Persistent | Game state that a save must keep (for example a reference's enable state or position change, a quest stage). | Saved as a delta against the base record. |
| Derived | State rebuilt from persistent state and base records (for example a committed surface, colliders, render buffers). | Not saved. Rebuilt after load. |
| Transient | Frame-local or session-local state (for example metrics, debug toggles, pending tasks). | Not saved. Reset on load. |

- The owner states the class in the type's doc comment. The boundary ratchet (section 5) can
  later check that every published `Component` and `Resource` names a class.
- The class decides the save duty. A system's `SaveContributor` writes exactly its persistent
  state. Derived state is rebuilt in `finish_load` or after the `SaveLoaded` notice. Transient
  state is reset in `revert`. A persistent item that no `SaveContributor` writes is a defect.
  The data that a save keeps for a missing plugin or extension provider is not such a defect: the
  save orchestrator owns it and writes it back.
- A persistent type must have a delta form against its base record. A type that cannot be
  classified is a design defect in its system.

**Status of the designs.** Taylor approved the save contract on 2026-12-01. The other four
contracts are recorded below at decision level. They are **proposed**, Taylor has not approved
them, and none is implemented.

Decided points:

- **Retail saves** (Taylor, 2026-12-01): Mudcrab loads a retail save through a one-way import
  into Mudcrab's own save format. Mudcrab does not write retail saves.
- **Script runtime** (Taylor, 2026-12-02): Mudcrab ports and upgrades the retail Papyrus VM in
  pure Rust, grounded in facts from decompilation. Lua and Luau are no longer the plan. Their
  code stays in the tree until its removal is certain. Wasm is a later port target. It is not a
  requirement now, but the host ports stay value-only and shaped for a Wasm interface (WIT).
  The scheduler work of #576 targets the Rust VM.
- **Save store** (Taylor, 2026-12-01): one self-contained `.mudsave` file per save (see below).

#### Save contract

Decided by Taylor on 2026-12-01. The full design study is in the shared evidence store (task
label `modular-arch-20261201`, save design revision 9). This subsection records only the
decisions. On 2026-12-02 the design review added rules for gaps that model checks found
(section 10). Each added rule is marked **(added)**. The added rules are proposed.

**Retail grounding.** In retail Skyrim, one save coordinator calls into every stateful domain
(references, actors, quests, cells, locations, sky, audio, UI, the script VM, created objects).
Each domain saves, loads, finishes loading and reverts its own state. The changed state is
stored as change records against the plugin records. Mudcrab keeps that split: one
coordinator and one serializer per system. Mudcrab does not copy retail's file format or its
form id limits.

**Layers.**

| Layer | Crate | Contents |
|---|---|---|
| L0 | `save-format` | Bevy-free container: archive framing, header, chunk index, playthrough plugin table, the on-disk namespace of wide form keys, hashing. The `.ess` importer and command-line tools share it. The identity type itself lives in `shared` **(added)**. |
| L1 | `save-core` | The `SaveContributor` trait, the save registry, save and load contexts, prepared-load values, system dependencies and schema version bounds. |
| L2 | each system | Implements `SaveContributor` and registers it in its plugin. Keeps a persistent change log that does not depend on cell residency, so a retired cell keeps its changes. A system must not rely only on Bevy `Changed<T>` on entities that can despawn. |
| L3/L4 | save orchestrator | Owns all file I/O, the save and load fences, the clean-chunk cache, preflight and the load phases. Chunk contents stay opaque to it. |

```rust
// save-core (L1). A sketch, not compiled code.
pub trait SaveContributor: Send + Sync + 'static {
    const SYSTEM: SystemId;
    fn depends_on(&self) -> &'static [SystemId];          // load order; revert runs in reverse
    fn schema_version(&self) -> SchemaVersion;
    fn check_save(&self) -> bool;                          // dirty since the last durable save?
    fn snapshot(&mut self, cx: &mut SaveContext) -> SnapshotEpoch; // O(1) swap at the barrier
    fn saved(&mut self, durable: SnapshotEpoch);           // a save with this barrier is durable
    fn decode(&self, buckets: &[BucketSlice], cx: &DecodeContext) -> Result<Decoded, LoadError>; // no side effects
    fn revert(&mut self, cx: &mut LoadContext);
    fn init_load(&mut self, decoded: Decoded, cx: &mut LoadContext) -> PreparedLoad;
    fn load(&mut self, prepared: PreparedLoad, cx: &mut LoadContext);
    fn finish_load(&mut self, cx: &mut LoadContext);
    fn after_load(&mut self, cx: &mut LoadContext);
}
```

**Container.**

- One self-contained `.mudsave` file per save, named `<kind>_<seq>_<uuid>.mudsave`. It is a ZIP
  archive with stored (uncompressed) entries. Each system compresses its own chunk payloads.
- Entry order: a JSON header first (for the load menu), then a screenshot, then one chunk entry
  per `(system, plugin)` pair. Each chunk entry starts with an index of its buckets, with a
  schema version and hashes per bucket.
- A save holds the **cumulative difference from plugin defaults**. It never holds unchanged
  plugin data, and it never depends on an earlier save. Cell resets bound its growth.
- Rotation follows Skyrim: autosaves and quicksaves rotate with Skyrim's slot counts. **Manual
  saves are never pruned.**
- Writes are atomic: write a temporary file, sync it, rename it, sync the directory, and only
  then remove rotated files.

**Load phases.** The orchestrator runs these phases in order:

1. `preflight`: read-only. Validate the header and the plugin list, check schema versions and
   hashes, and decode every chunk without side effects **(added)**. Nothing in the live world
   changes yet.
2. `revert`: every system, in reverse dependency order, before any system loads. Before it, a
   save writer that is in progress finishes or reports its failure. Other asynchronous tasks
   stop, and results of the old session are discarded. The load also drops the clean-chunk cache,
   or seeds it from the loaded file, before the first new save **(added)**.
3. `init_load`: in dependency order. Remap form keys and allocate created objects from the
   decoded chunks.
4. `load`: in dependency order. Apply the prepared state. The single-writer rule applies.
5. `finish_load`: in dependency order. Resolve links between systems. A step that reads the
   finished output of another system declares that dependency.
6. `after_load` **(added)**: after every `finish_load`. The script VM restores here, after the
   clock and the forms. Timers rebase on the saved clock, and script bindings and waiting calls
   are reconciled.

Then the orchestrator sends `SaveLoaded` once, so that systems rebuild derived state
**(added)**.

**Script bindings during a load (added).** Loading forms can ask for script bindings. These
requests are deferred. After the VM restore, a saved instance of the same host and script is
reused, its saved variables win, and its queued initialisation is dropped. Other bindings stay.
This follows retail (static analysis, **unverified**). Retail reverts and loads form by form.
Mudcrab keeps its own order, revert of everything first, so that no form holds data of two
sessions.

**What the barrier covers (added).**

- A change stays dirty until a save whose barrier includes it is durable. The orchestrator tells
  each contributor the last durable barrier (`saved`).
- The barrier includes completions of script calls that are still buffered, and updates of
  one-shot subscriptions.
- The ticket counter of script calls is saved. At a load, each waiting stack matches exactly one
  of: a queued call, an owner claim, or a saved completion that was not yet delivered. A saved
  completion counts.
- The schedule-run counter of the event order is saved.
- A write or reset of a slot removes the unresolved entry that the slot kept for a missing
  plugin. The model checks the write case only. Retail behaviour here is **unverified**.

**Placement of loaded references (added).** `world-state` is the one writer of the placement
record. A system that moves a loaded reference writes only the engine transform. `world-state`
folds the transform into the record before a cell retires the entity, and immediately before the
save barrier, with no pose writer between the fold and the barrier. Each record has a placement
generation. A move request raises it, and a fold with an old generation is discarded. A load
despawns the old entities. The cost of the barrier fold is **unverified**.

A **missing plugin** produces a warning, and the load continues. The chunks of that plugin are
kept verbatim and written back into later saves, so they return if the plugin returns. The save
orchestrator owns this data **(added)**. A created form has no plugin: it belongs to a reserved
runtime owner in the chunk key, and `forms` saves it **(added)**.

**Form identity: no arbitrary limits.** Internal persistent form ids are wide (for example a
64-bit runtime id), so created forms have no 24-bit ceiling. Today `shared`'s `FormKey` caps the
local id at 24 bits, and the engine uses raw `u32` form ids. Both must change before saves
can be independent of load order. A 32-bit id exists only as a reusable view pool for
Papyrus `GetFormID` and other numeric script interfaces. A view that was handed to a script is
saved **(added)**; see [Forms and records contract](#forms-and-records-contract).

**Integrity.**

- A hash mismatch on a chunk that still decodes produces a warning. The load continues, and the
  save carries a persistent `modified_or_damaged` flag into later saves and bug reports.
- Only an undecodable or missing chunk stops a load. The stop happens before the live world
  changes, and the error names the `(system, plugin)` chunk.

**Save pause target.** No frame goes over its budget during a save. On the main thread, the
save barrier only swaps change-log buffers and collects cached chunk bytes. All encoding,
compression, hashing and disk I/O run off the main thread. The target for the barrier is well
under 1 ms, so it fits inside the frame budget with the rest of the frame. This target is
**unverified** until an implementation is measured.

**Schema migration** across versions is a follow-up: #1174. Until it lands, a save outside the
supported schema range fails safely in `preflight`.

**Retail import.** A Bevy-free `save-importer` crate (L0) translates a retail `.ess` save
one way into a new `.mudsave` and writes an import report that lists what it could not import.
It never changes the original file. Mudcrab never writes `.ess` files. Which script VM state
can be imported depends on how much of the retail save layout is verified. Some script blocks of
that layout are **unverified**.

#### Forms and records contract

Proposed. Not yet approved.

**Retail grounding.** In retail Skyrim, every record and every placed reference is a form with a
32-bit id, a type and a list of source files. A reference points to a base form. Plugins take a
full or a light load-order slot. Forms created at runtime use the `FF` id range. Saves store what
changed against the plugin records, including changes to base forms such as globals and form
lists. Sources: CommonLibSSE-NG headers and the
[UESP save format pages](https://en.uesp.net/wiki/Skyrim_Mod:Save_File_Format). Mudcrab keeps
these results. It does not keep the 32-bit id as identity.

**Identity.**

- `FormId` is the one internal identity: 64 bits, in two namespaces. An *authored* id is today's
  `FormKey` (plugin table id plus the 24-bit local id from the source file). A *created* id is a
  tagged counter with no 24-bit limit. Zero is null.
- The identity type lives in `shared`. `save-format` owns its on-disk encoding and the plugin
  table of a save.
- Load order is not part of identity. It decides winning records and 32-bit views. Light plugins
  affect only source width checks and the 32-bit view.
- Numeric ids have meaning only with their plugin table. Packs, saves, text forms and tools use
  plugin names or carry the table.
- A Bevy `Entity` is never identity and is never persisted.

**Layers.**

| Layer | Crate | Contents |
|---|---|---|
| L0 | `shared` | Identity types, plugin table, 32-bit view math, record types and payload contract. |
| L0 | `forms-rules` | Saved record types of `forms`. |
| L1 | `forms` | Record store, shared record aspects, reference index, created-form allocator, 32-bit view pool, generic base-form overlays. |
| L1 | `world-data` | Cells, worldspaces and reference tables. Depends on `forms`. |
| L2 | `world-state` | Persistent state of references. |
| L2 | each system | Its typed record views, per-reference state, created definitions and overlays. |

**Overrides.** The converter resolves overrides with rules per record type. A pack holds one
winner per id. The engine does not resolve again. The store reports the owning plugin and the
winning plugin. Source links are resolved offline against the master list of the containing
plugin. Runtime code never remaps a source value.

**Record access.**

- Only the L1 data crates read the record tables of a pack.
- Each typed view has one owning system. Aspects that many record types share (for example
  keywords, name, value, model, attached scripts) live in `forms`.
- A missing field is absent. A record that does not decode is a reported error. A view never
  invents a default.
- The record type is an open value. Owners register their views and attach their state to new
  references. There is no central enum or `match` over all form types.

**References.** A reference has its own `FormId`, a placement and a base id that can change at
runtime. `forms` owns the index from `FormId` to live entity. Reference state is readable by id
when the reference is not loaded. Per-reference data is split into state per system, and each
part has one owner.

**Created forms.** `forms` allocates created ids from a saved counter and never reuses one along
a save lineage. `forms` is the runtime owner of created forms in a save. The creating system owns
the definition. An object that retail saves gets a `FormId`. This includes projectiles and
hazards, which retail saves as references
([UESP change flags](https://en.uesp.net/wiki/Skyrim_Mod:ChangeFlags)).

**Base form changes.** The record store is immutable. A runtime change to a base form is a
persistent overlay with one owner per record type and part. `forms` owns form flags, globals and
form lists. `world-state` owns the game clock and writes the calendar globals by request. If a
part can have an overlay, the raw record view marks the field as authored, and the owner's API
gives the effective value.

**32-bit views.** A 32-bit id exists only at numeric interfaces such as Papyrus `GetFormID`.
Inside Skyrim's plugin limits, authored forms have exactly Skyrim's id. Created forms appear in
the `FF` range. Views for plugins beyond the limits come from a pool. A view that was handed to a
script is saved, so a stored integer stays valid. A slot is reused only after its form is
destroyed. If no slot is free, the call fails with a reported error. The pool replaces the
beyond-limit error that [form-key.md](../specs/shared/form-key.md) describes for the current
code. The Papyrus VM holds typed handles and reaches forms through value-only host ports.

**Save deltas.** Persistent state is a delta of changed parts against the winning record. A new
winner takes the delta. Save buckets belong to the plugin that owns the id. Created forms belong
to a reserved runtime owner. Data that refers to a missing plugin, a changed record type or a
deleted record is kept unchanged and reported.

**Before the `u32` ids go.** The engine still uses `u32` form ids. Before any change to a pack
writer for #542, its owner must be settled, and the invalidated asset kinds must be listed.

#### Papyrus script bindings contract

Proposed. Not yet approved. The runtime decision above is approved; this contract is not.

**Retail grounding.** In retail Skyrim, game code binds native functions to the script VM by
class and function name. The VM refers to game objects only through handles. A native has two
independent properties: it can run inline in the VM, or it waits for the game side; and it can be
latent, which suspends the calling stack until a later result. The player can save while a latent
call waits. Script extenders add natives to the same VM. Sources: CommonLibSSE-NG headers, and
Papyrus VM facts from static analysis that are
[not yet reviewed](https://github.com/Mudcrab-Team/skyrim_decomp/pull/1552). No fact here was
confirmed at runtime; treat the details as **unverified**. Mudcrab keeps this shape. It does not
keep one central file that implements every native.

**Layers.**

| Layer | Crate | Contents |
|---|---|---|
| L0 | `script-api` | Bevy-free values, handles, native declarations, host calls, tickets and the host ports, with their saved record types. |
| L0 | `scripting` | The pure-Rust Papyrus VM, its scheduler and its saved record types. It knows no game system. |
| L1 | `script-registry` | Native registry, script event inbox, completion inbox, subscriptions and script system sets. |
| L2 | `script-host` | Owns the VM instance, script clocks and timers, engine-level natives and VM save state. |
| L2 | each system | Registers its natives, raises its events and saves its pending latent work. |

Of the script crates, gameplay systems name only `script-registry` and `script-api`.
`script-host` names no gameplay system other than `world-state`.

**Rules.**

- The owner of the state registers the native. This includes extension natives, which carry a
  provider id. A duplicate (class, function) key is a startup error.
- A declaration states the signature, sync class, latent flag, provider and status.
- Both call properties follow retail, per native. An `Immediate` native runs inside the VM run.
  It can write the state of its owner, and `Run` has exclusive access to that state. Retail runs
  some writing natives inline, for example `ObjectReference.AddItem`, `GlobalVariable.SetValue`
  and `ReferenceAlias.ForceRefTo` (static analysis, **unverified**).
- A `Synced` native runs at the host call point of the script frame. A latent native starts work
  and finishes later. `Synced` and latent calls never resume the stack inside the VM run that
  made them. Until a sync class is known, the native is `Synced` and marked unverified.
- A fact that a native handler raises for another system goes into a retained queue, because the
  consumer might already have run in this frame.
- Only values cross the boundary: primitives, strings, arrays and handles built on save-stable
  form ids. No ECS entity, reference or closure crosses. The ports keep a shape that a later Wasm
  interface (WIT) can express.
- A native on a reference that is not loaded answers from base records and the owner's change
  log.
- A handler writes only its owner's state. It never calls the VM, and it never assumes that
  script state is unchanged since the call started.
- Locks and scheduling are internal to the VM. A stack locks only the object of its top frame,
  and a call to another object releases the caller first. There is one exception: a stack that
  waits for a target that is not yet initialised keeps its lock. A queued member native keeps
  the lock of its target. These follow retail (static analysis, **unverified**). A discarded
  stack releases its locks and leaves every wait queue.
- Each waiting call has a ticket that resolves at most once. Losing a ticket is a defect. The VM
  reports a discarded stack to the owner.
- After a load, a waiting stack that no owner claims stays blocked and is reported. Nothing
  supplies a result for it. "Blocked" is derived at each load and is not saved, so the stack can
  resume when its provider returns. Retail removes a stack that cannot resume (static analysis,
  **unverified**); Mudcrab keeps it, because the provider can return. Every update also reports
  each stack that waits behind a blocked lock holder.
- Array arguments are read when the handler runs, and writes return to the VM.
- A failure never stops the engine. Unbound and partial natives are logged and counted. A partial
  native links an issue. No native invents data.
- Native DLLs are not loaded. Which extension providers come first, and when Mudcrab reports a
  script extender version, belong to the mod support plan after version 1.0.0.
- Calls from systems into scripts (for example quest fragments) use the same queue as events,
  with a saved completion key when the caller needs the result.

```rust
// A sketch, not compiled code.
pub enum SyncClass { Immediate, Synced }  // latent is a separate flag
pub enum HostReply { Return(ScriptValue, Vec<ArrayWrite>), Pending(CallTicket), Failed(NativeFault) }
pub trait HostPort {
    fn immediate(&mut self, call: HostCall) -> HostReply;  // Pending only for a latent native
    fn queue(&mut self, call: HostCall) -> CallTicket;     // every Synced call
}
```

**Script frame.** Gameplay sets raise events. Then come `ScriptSet::Deliver` (events,
completions, due timers), `ScriptSet::Run` (the VM) and `ScriptSet::HostCalls` (queued `Synced`
calls in order). The exact placement follows retail facts once they are verified.

**Two retail faults.** Both come from static analysis and were not reproduced (**unverified**).

- *Lock cycle during initialisation.* A script calls an object that is not yet initialised and
  keeps its own lock. The initialisation event of that object calls back. Neither stack moves.
  Mudcrab ports the behaviour, detects the cycle and reports it. A change that releases the lock
  is a defect fix behind the provider rules, and it is off by default. This differs from the
  [ADR-0015](0015-retail-rule-quirk-defect.md) default, which fixes a defect in every profile.
  The case is not yet reproduced.
- *Zero-interval repeating game-time update.* A very short repeating game-time update gets an
  interval of zero, and retail then never leaves its update loop. Mudcrab raises the interval of
  a **repeating** entry to one time unit. A single registration keeps the zero interval and fires
  at the next update. This is a defect fix under [ADR-0015](0015-retail-rule-quirk-defect.md).
  The implementation adds the registry row that ADR-0015 requires.

**Save.** `script-host` saves VM state and timers. `script-registry` saves queued calls, pending
events, completions, subscriptions, the ticket counter and the schedule-run counter. Each system
saves the data of the latent work that it started, with its ticket. The barrier falls between
script sets, never inside a VM run or a host call. The VM restores in `after_load`
([Save contract](#save-contract)).

**Open until verified.** The sync class and latent flag of each native, scheduler details,
completion edge cases, the layout of a saved suspended stack, and how fragments are invoked.

#### Events contract

Proposed. Not yet approved.

**Retail grounding.** Retail engine events are typed sources that call their sinks synchronously.
The script VM is one large sink: it turns engine events into script events, and the save stores
the queued script work. Scripts also register for timers, line of sight, animation, sleep,
statistics, menu and inventory events, and those registrations are saved. Story events enter a
separate saved queue. Sources: CommonLibSSE-NG headers and the
[UESP save format pages](https://en.uesp.net/wiki/Skyrim_Mod:Save_File_Format). Details that
those sources do not show are **unverified**. Mudcrab keeps typed events and queued script
delivery, without a central event source.

**Rules.**

- The system that changes the state raises the event once, as a typed value in its own API, and
  also raises its script form. There is no global event enum or bus. Bevy dispatches between
  systems. `script-registry` owns the script event inbox, and `script-host` delivers to the VM.
- Choose delivery by timing:
  - a direct owner API or a `Command` when the emitter needs the reaction at once, or a veto;
  - an observer for a reaction per entity before later systems;
  - a message for an ordered consumer, only when a gameplay set raises it and the consumer runs
    later in the same frame, before any point where a save can occur;
  - a retained queue when the consumer does not run each frame, when the fact must survive a
    save, or when a script native raised it.
- A script handler never runs inside the sender.
- Script events have one order of entry into the VM queue: schedule run, emit phase, fixed system
  rank, then raise index. The schedule-run counter is saved. An event that an observer raises
  takes the key of its cause plus a sub-index. Otherwise the reaction runs in a later phase. The
  contract does not promise the order in which handlers start.
- The script budget delays events and does not drop them.
- An event addresses a script handle. A system that adds receivers (for example quest aliases or
  magic effects) registers a relay.
- `script-registry` holds all event subscriptions. `script-host` holds update timers. Each kind
  of subscription declares when it ends. The use of a one-shot subscription and the append of its
  event are one step for the save barrier. Revert and load never end a subscription or raise a
  notice.
- Animation events reach engine consumers in the same frame, and reach scripts only through a
  matching subscription.
- Story events: `quests` observes the typed events of lower systems, builds the story events and
  keeps them in its own saved queue. A payload type goes into `script-api` only when a script
  receives it.
- Events come from gameplay actions, not from components that appear. A load replays no past
  event. An event that retail raises again after a load or a cell attach is raised explicitly;
  which events those are is **unverified**. "Initialisation event sent" is persistent.
- Messages and observer events are transient. A fact that matters at the save barrier must be in
  persistent state or in a retained queue.

**Save.** Pending script events, subscriptions and the story queue are persistent. Records of a
missing plugin or provider are kept verbatim.

#### Condition facts contract

Proposed. Not yet approved.

**Retail grounding.** Retail condition lists are shared by quests, dialogue, scenes, packages,
perks, magic, crafting and other records. Each item names a function, two parameters, a
comparison, flags (OR, aliases, global value, package data, swap of subject and target) and a
selector for the object to run on. Functions return a number, and together they read almost every
subsystem. Sources: CommonLibSSE-NG headers and
[xEdit record definitions](https://github.com/TES5Edit/TES5Edit). The grouping order of OR and
AND is known to us only from community reports and is **unverified**. The contract does not
treat it as a fact: grouping is one pure rule that can change without a change to a provider.

**Layers.**

| Layer | Crate | Contents |
|---|---|---|
| L0 | `shared` | Decoded condition lists and the one function table with parameter types. |
| L0 | `condition-rules` | Pure evaluation, tested with fake facts, without Bevy. |
| L1 | `conditions` | The fact provider port, registry, entry points, context and the report of unknown facts. It names no record crate. |
| L2 | each system | Registers providers for the facts that it owns, and calls the evaluator for its own lists. `forms` registers its facts the same way. |

```rust
// A sketch, not compiled code.
pub trait FactProvider: 'static {
    const SYSTEM: SystemId;
    const FUNCTIONS: &'static [ConditionFunction];
    type Reads: FactReads + 'static; // a sealed subset of Bevy's read-only system parameters
    fn fact(query: &FactQuery<'_>, reads: &SystemParamItem<'_, '_, Self::Reads>) -> Outcome;
}

pub enum Verdict { True, False, Unknown }
```

**Ownership.** Each function has exactly one owner or is listed as having none. The manifest
holds the table, and a check fails on a function with no entry. The evaluator resolves aliases,
package data, event data and global values before it calls a provider. It reads them through
ports that the owners implement. The perk entry-point functions (names that start with `EP`)
belong to the evaluator, which answers from the typed payload of the calling record. A provider
uses the same accessor as the script native or console command that reports the same fact.

**Context.** Subject, target, quest, story event, package data, a typed payload from the calling
record, and a random source. Subjects are form ids, so a reference that is not loaded can be a
subject. The caller fills the context and documents it with a retail source.

**Read-only.** A provider has no state of its own. Its reads must satisfy a sealed `FactReads`
trait: shared resources and read-only queries only. Bevy's `ReadOnlySystemParam` alone is not
enough, because it also admits deferred commands and local state. A provider sends nothing,
queues nothing and runs no script code. The boundary ratchet rejects interior mutability in
provider modules. Script variable functions read VM state without running or locking a script.
That the sealed trait works as described is **unverified** until a spike.

**Callers.** Every host of a condition list calls the same evaluator with its own context. A
script extension that evaluates a list reaches it through a value-only host port. Tools evaluate
with fake facts and without Bevy.

**Unknown facts.** A missing provider, a parameter that cannot be resolved or an unverified
retail case gives *Unknown*, never zero. Lists combine with three-value logic. When a verdict is
Unknown, the caller does not take the gated action, and the case is reported. No such case is
silent. Each code path that depends on it carries a stand-in marker with a tracking issue until
the retail behaviour is verified. Retail has no Unknown verdict (**unverified**); Unknown only
marks a gap in Mudcrab. A test mode fails on any unknown.

**Consistency.** One call sees one world state. It sees what owners published before the caller in
the schedule, so a caller is ordered after the publish sets that it needs. A host does not take
fact state out of the world while it evaluates. A caller that must see its own change applies it
and calls again. A verdict is not reused in a later frame unless the caller keeps it as its own
state. No evaluation runs while a load is in progress.

**Cost.** Dispatch is one indirect call per condition item. (The dispatch rule of section 6 is
about feature providers, not fact providers.) The first implementation evaluates with exclusive
access and offers batches. Caching across calls and parallel evaluation wait for measurements.
All costs are **unverified**.

**State classes.** Condition lists are derived. The registry and reports are transient.

**First step (#580).** A report that counts the condition functions that the records of a pack
use, and lists those without a provider. It converts nothing.

### 10. Formal checks

Two sets of checks support this ADR. **Both check models, not code.** Neither is evidence about
retail behaviour, which stays **unverified** by them. The architecture manifest and its checker
merged in #1220 (`tools/architecture_manifest/`) and run in CI (`architecture_manifest` job in
`.github/workflows/run_tests.yml`, required by `tests_pass`). The TLA+ models remain outside the
repository and outside CI.

**Architecture manifest checker.** The checker enumerates every entry of
`tools/architecture_manifest/architecture.toml` and defines 19 invariants. They include: the
crate graph is acyclic; a dependency never points to a higher layer; L2 edges follow the
direction table; no L0 crate depends on Bevy; only `script-host` reaches the VM below L3; each
state item has one writer and one state class; each persistent item has exactly one save
contributor; the save load order is acyclic; the retail save importer writes only L0 types and
covers the 30 retail global data types; each native, event family and condition function has one
owner or is listed without one; and each recorded decision that has a graph form still rejects
the shape that it rejected. A pass proves these properties of the manifest. It does not prove
that the code matches the manifest, that an owner choice matches retail, or that a declared list
of reads is complete.

Current state on `main` (after #1220): `test_check_manifest.py` runs **62** tests (including
seeded violations), and CI runs `check_manifest.py --public-only` and
`generate_tables.py --check`. Under `--public-only`, 15 invariants pass in full, 3 run in part
(`I1`, `I12`, `I13`), and 1 is skipped (`I15`), because `papyrus_natives.csv`,
`event_sources.csv` and `ownership.toml` stay private outside the repository
(`tools/architecture_manifest/README.md`). Whether keeping those three lists private with
`--public-only` in CI is the permanent policy waits for Taylor's confirmation. The earlier
2026-12-02 local run with all three private lists checked all 19 invariants. The manifest holds
59 runtime crates, 97 state items (48 persistent) and 16 save contributors. It has no open
conflict between design documents. 2 of 686 script natives and 31 of 402 condition functions
have no owner yet. All 66 event families have a raiser.

**TLA+ models.** The TLC model checker explored abstract models of the protocols between
systems. Each model also has runs with a weaker rule, which must fail, and runs that show that
the bounds reach the interesting states.

| Subject | What it checks | Bounds |
|---|---|---|
| Save barrier, background writer, phased load, missing plugins | No change is lost or applied twice, live or in a durable file. | Up to 3 systems, 2 plugins, 3 changes, 3 saves, 2 loads (not all at once). |
| Retail load order against the Mudcrab phases | Each difference that the invariants can see. | One load from any old session and any save of a small set: 2 forms, 1 global, a clock, script instances and 1 timer. |
| Placement of a loaded reference | When the live pose folds into the saved record. | 1 reference, 3 positions, 4 moves, 2 saves, 2 loads. |
| Script frame | Locks, tickets, completions, discard, save and load. | 3 stacks, run budget 3, slice 2, up to 2 saves and 2 loads, 1 discard (not all at once). |
| Script scheduler with the retail static rules | Lock rules, lock cycles, stacks across a save. | 2 stacks, slice 2, up to 2 saves and 2 loads, 1 provider that can be missing. |
| Events | No loss or replay, order of entry, one-shot use, facts read by other systems, also facts that a native raises while it writes. | Up to 4 events, 4 schedule runs, 2 saves and 2 loads. |
| Clocks and the zero-interval update | The retail loop against three fixes. | 2 calendar units, queue bound 3, 1 save. |

Result on 2026-12-02: all 219 runs gave their expected result, including the runs that must
fail. After the design review, the event model changed to add writes by inline natives and the
retained queue for facts that natives raise. Its 29 runs were repeated with the same bounds, and
34 runs for the zero-interval clamp, the placement fold and the load order were repeated without
a model change. The other 156 results come from earlier runs of unchanged models on the same
day. A passing run proves the abstract model inside its bounds. It does not prove Rust code.
Some retail inputs of the models come from static analysis that is not yet reviewed. One larger
event space did not finish in 30 minutes and was split into smaller ones. One long-wait check of
the clock model runs without a save, because with a save it did not finish. Process crashes,
disk rename and rotation, schema versions, the retail importer, the created-form allocator, the
view pool and the conditions are not modelled.

## Consequences

- New cross-system access goes through `api` modules. The boundary ratchet (#1171) blocks new
  private edges and new foreign writes.
- Systems become crates one at a time, when their owners next touch them. No phase is a
  repository-wide rewrite.
- Every component and resource has a state class: persistent, derived or transient. Each L2
  system that owns persistent state implements `SaveContributor`.
- The crate list stays proposed, except the phase 3 crates. Each other crate is reviewed when its
  system is extracted. Phases 0 to 2 do not wait for it.
- New script runtime work targets the pure-Rust Papyrus VM.
- Each system owns its config, settings and providers. `EngineConfig` shrinks phase by phase.
- Build-time gains appear late. The first phases buy fewer conflicts and enforced boundaries.
- `docs/specs/engine/architecture.md` lists the crates on `main` and records ADR-0016's partial
  acceptance (with the crate list beyond phase 3 still proposed).
