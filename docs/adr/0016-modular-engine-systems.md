# ADR-0016: Modular engine systems and internal APIs

- **Status:** Proposed. This ADR stays Proposed until measured build timings are recorded (phase 1
  of the migration plan).
- **Date:** 2026-12-01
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
cycle. The target is **proposed**. Only `shared`, `retail-rules`, `engine`, `converter`,
`launcher`, `mo2` and `dummy-content` exist today.

**The crate list and the layer table below are not final.** They come from Mudcrab's code
only. They stay open to change until the retail subsystem map (section 9) is reviewed. That map
can add systems (for example save and load, conditions, actor values) and can move a system
to another layer.

| Layer | Crates (proposed names) | Bevy |
|---|---|---|
| L0 data and rules | `shared`, `retail-rules` (both exist), `scripting` (Papyrus core: `mlua`, `rusqlite`), `config-core`, `grass-rules`, later other `*-rules`, `save-format` (save container, plugin table, form key namespace, hashing), `save-importer` (one-way `.ess` import) | No. CI enforces this. Other dependencies are allowed. |
| L1 foundation | `world-data` (cell keys, world components, database, caches, catalogs), `collision` (Rapier collider construction, no ECS systems), `diagnostics` (profiler counters only), `test-support` (shared test app and published-state builders; dev-dependency only), `save-core` (`SaveContributor`, save registry, save and load contexts) | Yes |
| L2 systems | `streaming`, `physics`, `grass`, `room-culling`, `sky`, render backends | Yes |
| L3 tools | shots, capture, metrics, bug report, console, save orchestrator (save and load I/O) | Yes |
| L4 app | `engine` (binary, `app.rs` wiring, command line) | Yes |

Crate names have no `mudcrab-` prefix (Taylor, 2026-12-01). A crate gets a prefix only if it is
ever published.

Direction rules:

- A lower layer never names a higher layer.
- `world` names 15 other modules today: `actors`, `streaming`, `movement_speeds`,
  `room_culling`, `sun`, `retail_hdr`, `object_materials`, `lights`, `retail_lighting`,
  `retail_fog`, `extensions`, `sky`, `visual_profile`, `actor_skin_tone` and `door_crossing`.
  Most of these edges come from `world/environment/` and the actor catalog. `world-data` takes
  only the data access part. `world/environment/` moves up to L2 (with sky and lighting), and
  the remaining edges become plain data or ports.
- An L2 system names another L2 system only through its `api` module, and only in the
  direction that the boundary config allows. Physics is above streaming (section 7).
- L3 tools may read every API. No system may name an L3 tool. Today room culling tests call
  `shots` and `app` helpers, and `grass_render` names `shots`. Those helpers move to
  `test-support` or to the tool.
- Rejected: one crate per current module (102 crates, slow to link, no clear owners). One
  `features` crate (#890 option b): it recompiles all systems for one change. Keep all in
  `engine` with the ratchet only (#890 option c): it fixes coupling but gives no build gain.

### 3. Where shared types live

- `shared` keeps only the converter-to-engine data contracts: cache formats, schema versions,
  database row types and runtime sources such as the Luau Papyrus runtime. It stays Bevy-free.
  A type enters `shared` only if the converter and the engine both use it.
- A system's API types live in that system's crate, in its `api` module. Consumers depend on
  that crate.
- If two L2 systems need each other's API, the boundary config fixes one direction. If both
  directions are truly needed, the shared part moves down to an L1 crate (for example
  `collision`) or into a small `*-api` crate with types only. This is the exception.
- `world-data` holds only world data access. It does not hold rendering, lighting, sky or
  environment state.
- Against a new god crate: every crate has a named owner in the boundary config. A type moves
  into a common crate (`shared`, `world-data`, `collision`) only when two or more systems use it
  and the owner agrees. The ratchet reports the line count of each common crate, and growth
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

1. **A Python ratchet** in `tools/boundary_ratchet/`. It follows the existing ratchets
   (`unwrap_ratchet`, `defaults_ratchet` and others): a `config.json`, a committed
   `baseline.json`, a `--base` check that rejects a raised baseline, and a unit test suite.
   - `config.json` maps each system to its paths (module paths now, crate paths later), its
     `api` items, its layer, its owner and the systems it may name.
   - **Name rule.** The scanner counts `crate::<module>` paths (and, after extraction,
     `<crate>::` paths) per file, with grouped `use` lists expanded. `super::` and `self::`
     paths stay inside one module and are ignored. A glob import (`use crate::x::*`) counts as
     access to all of `x`. A `pub use` of a non-API item outside the `api` module counts as an
     edge to the original module, so a re-export cannot hide a private reach.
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
   crates and that L0 crates name no Bevy, Rapier or wgpu dependency in `Cargo.toml`.
3. Add `cargo-deny` with a `[bans]` rule only if the `Cargo.toml` check misses cases in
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
on the retail subsystem map or on the cross-cutting contracts (section 9). They move no system
across a crate boundary and fix no final crate list, so they can start before the map is
reviewed. Phase 3 and later phases wait for that review.

Timing (Taylor, 2026-12-01): the plan is not tied to a release or a release freeze. Phases 0
and 1 start now, as small separate PRs. Phase 2 waits only until the open streaming PRs #1166,
#1167 and #1168 are decided (merged or closed). Summary:

0. Remove the five back-edges into `app`.
1. Boundary ratchet with a baseline, and the build-time baseline (no code moves).
2. Split `streaming.rs` into submodules by concern, after #1166, #1167 and #1168 are decided.
3. First crate extraction: the Papyrus core to a Bevy-free `scripting` crate. This also waits
   for the script runtime decision (section 9).
4. Streaming API module; grass leaves `streaming.rs` (#890 step 3); foreign writers move to
   requests.
5. Per-area config structs (#851), then `config-core`.
6. `world-data` and `test-support` crates. This is the precondition for every L2 crate.
7. L2 system crates in the order their owners next touch them; streaming last.
8. Thin `engine`: the binary, app wiring and L3 tools.
9. Save foundation (`save-format`, `save-core`, the orchestrator, wide form ids, the `.ess`
   importer). It does not wait for phases 2 to 8 (section 9, save contract).

**First extraction: Papyrus core, not streaming.** The lead's hypothesis was streaming. The
evidence rejects streaming as the first crate:

- Outside tests, `streaming` names 35 other modules. It is in the large cycle with `physics`,
  `world` and `render`. It cannot be a crate until those are below it.
- The conflicts of #1166, #1167 and #1168 are inside streaming's own files. A crate move does
  not separate them. A submodule split (phase 2) reduces them. It does not remove them,
  because the three PRs also share existing submodules.

The Papyrus core is the best first crate:

- Outside the pair, it names one engine item: `world::enable_state::INITIALLY_DISABLED`, a
  re-export from `shared`. One module names it: `papyrus_plugin`, the Bevy adapter that stays
  in `engine`.
- Its only Bevy use is four `bevy::log` macro calls, which become `tracing` calls. Bevy logs
  through `tracing`, so the output does not change.
- It already has a port trait (`FormSource`) and a test fake (`MemoryForms`).
- Script runtime work (milestone A1) will grow it once the runtime decision (section 9) is
  made. A move before that growth is cheaper than a move after it. If the decision replaces
  the Luau host, the crate boundary and its port trait still apply to the new runtime.
- Its gain is small: about 2% of engine lines and 55 tests. Mudcrab already has Bevy-free
  crates (`shared`, `retail-rules`, `mo2`), so this move does not prove the Bevy `api` pattern.
  It proves the plumbing for taking a crate out of `engine`: workspace, CI paths, guards and
  the ratchet. Phases 4, 6 and 7 prove the Bevy API pattern.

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
  - `crates/engine/tests/sqlite_null_guard.rs` scans only `crates/engine/src`. Phase 3 must add
    `crates/scripting/src`, or the guard silently stops guarding the Papyrus SQLite reader.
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
  was written. Phase 1 records the baseline.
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
| **Save games** | A `SaveContributor` implementation for its persistent state, written as the cumulative difference from plugin defaults, plus the script VM state that refers to it. Load must restore the state without the original session. **Designed:** see [Save contract](#save-contract). | Milestones A3 (world state and change records) and A4 (save and load); #1174 |
| **Papyrus script bindings** | The native functions and properties that scripts call on its forms, through one binding registry, not through direct calls into the system. | Milestones A1 and A5; `papyrus_host::FormSource` today |
| **Condition facts** | The facts that condition functions read (for example an actor value or a quest stage), through the fact-provider interface. | #580, milestone A2 |
| **Events** | The game events that it sends and that scripts and other systems receive (for example activation, cell load, hit). | Milestones A1 and A5 |
| **Forms and records** | Read access to its base records by form id, and the rules for references, overrides and load order. | `shared` and the world database today |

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
- A persistent type must have a delta form against its base record. A type that cannot be
  classified is a design defect in its system.

**Pending.** The designs of four contracts (Papyrus script bindings, condition facts, events,
and forms and records) are not part of this ADR. The final crate list and layers (section 2)
also wait for the review of the retail subsystem map. Those designs get their own ADRs. The
save contract is designed (Taylor approved it on 2026-12-01). The next subsection records it
at decision level.

Decided and open points (Taylor, 2026-12-01):

- **Retail saves:** decided. Mudcrab loads a retail save through a one-way import into
  Mudcrab's own save format. Mudcrab does not write retail saves.
- **Script runtime:** open, under study. The choice is between the Luau runtime and a Papyrus
  VM whose state can be saved. No Luau runtime work proceeds until this is decided.
- **Save store:** decided. One self-contained `.mudsave` file per save (see below).

#### Save contract

Decided by Taylor on 2026-12-01. The full design study is in the shared evidence store (task
label `modular-arch-20261201`, save design revision 9). This subsection records only the
decisions.

**Retail grounding.** In retail Skyrim, one save coordinator calls into every stateful domain
(references, actors, quests, cells, locations, sky, audio, UI, the script VM, created objects).
Each domain saves, loads, finishes loading and reverts its own state. The changed state is
stored as change records against the plugin records. Mudcrab keeps that split: one
coordinator and one serializer per system. Mudcrab does not copy retail's file format or its
form id limits.

**Layers.**

| Layer | Crate | Contents |
|---|---|---|
| L0 | `save-format` | Bevy-free container: archive framing, header, chunk index, playthrough plugin table, the wide form key namespace, hashing. The `.ess` importer and command-line tools share it. |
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
    fn revert(&mut self, cx: &mut LoadContext);
    fn init_load(&mut self, buckets: &[BucketSlice], cx: &mut LoadContext) -> Result<PreparedLoad, LoadError>;
    fn load(&mut self, prepared: PreparedLoad, cx: &mut LoadContext);
    fn finish_load(&mut self, cx: &mut LoadContext);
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
   hashes. Nothing in the live world changes yet.
2. `revert`: in reverse dependency order, after all in-flight asynchronous tasks stop.
3. `init_load`: in dependency order. Decode each bucket once, remap form keys, allocate
   created objects.
4. `load`: in dependency order. Apply the prepared state. The single-writer rule applies.
5. `finish_load`: in dependency order. Resolve links between systems, then send `SaveLoaded`
   so that systems rebuild derived state.

A **missing plugin** produces a warning, and the load continues. The chunks of that plugin are
kept verbatim and written back into later saves, so they return if the plugin returns.

**Form identity: no arbitrary limits.** Internal persistent form ids are wide (for example a
64-bit runtime id), so created forms have no 24-bit ceiling. Today `shared`'s `FormKey` caps the
local id at 24 bits, and the engine uses raw `u32` form ids. Both must change before saves
can be independent of load order. A 32-bit id exists only as a reusable view pool for
Papyrus `GetFormID` and other numeric script interfaces.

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
can be imported depends on the open script runtime decision.

## Consequences

- New cross-system access goes through `api` modules. The ratchet blocks new private edges and
  new foreign writes from the day it lands.
- Systems become crates one at a time, when their owners next touch them. No phase is a
  repository-wide rewrite.
- Every component and resource has a state class: persistent, derived or transient. Each L2
  system that owns persistent state implements `SaveContributor`.
- The crate list is not final until the retail subsystem map is reviewed. Phases 0 to 2
  do not wait for it.
- Each system owns its config, settings and providers. `EngineConfig` shrinks phase by phase.
- Build-time gains appear late. The first phases buy fewer conflicts and enforced boundaries.
- `docs/specs/engine/architecture.md` lists the crates on `main` and marks this layout as
  proposed.
