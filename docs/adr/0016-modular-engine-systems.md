# ADR-0016: Modular engine systems and internal APIs

- **Status:** Proposed
- **Date:** 2026-12-01
- **Related:** #890 (feature providers and the grass pilot), #1140 (split `engine` for build
  time), #851 (split `config.rs`), [ADR-0015](0015-retail-rule-quirk-defect.md).
- **Migration plan:** [modular-migration.md](../specs/engine/modular-migration.md).

## Context

The `engine` crate is one library with about 209,000 lines in `crates/engine/src`, 125 top-level
modules and about 2,700 `#[test]` functions. A change to any file recompiles the whole crate
and relinks its test binary. Any module can name any other module's items through
`crate::...`, and many do.

Facts from a source scan of `main` at `1d49297fe` (2026-12-01). The scan counts `crate::<module>`
paths per top-level module, with grouped `use crate::{...}` imports expanded. It is a token
scan, not a compiler graph. The full matrix is in the survey evidence linked from the
migration plan.

| Module | Lines | Tests | Commits (60 days) | Modules it names | Modules that name it |
|---|---:|---:|---:|---:|---:|
| `streaming` | 38,852 | 420 | 119 | 39 | 33 |
| `physics` | 16,208 | 242 | 40 | 12 | 14 |
| `world` | 15,678 | 211 | 66 | 21 | 46 |
| `room_culling` | 10,155 | 155 | 104 | 5 | 6 |
| `config` | 6,915 | 138 | 96 | 9 | 39 |
| `app` | 6,797 | 81 | 113 | 57 | 7 |
| `grass*.rs` and `grass/` (all grass-owned files) | 9,673 | 112 | 8 | 5 (`grass`), 10 (`grass_render`) | 6 (`grass`), 5 (`grass_render`) |
| `papyrus_host` + `papyrus_runtime` | 4,766 | 55 | 5 | 2 | 1 |

Observed problems:

1. **Cycles.** Outside tests, `streaming` names 11 `physics` items (19 references) and
   `physics` names 3 `streaming` items (6 references). Tests add 66 more references from
   streaming to physics. `streaming` and `world` (84 and 8 non-test references),
   `streaming` and `render` (27 and 6), and `world` and `sky` also name each other. Cargo
   forbids cycles between crates, so these modules cannot become crates as they are.
   The survey finds that 74 of 91 non-test top-level modules form one strongly connected
   component. Five back-edges point up into `app` (for example `streaming` calls
   `app::sun_rotation`). Removing those five edges shrinks the component from 74 to 59
   modules.
2. **Field reaches.** The survey found 848 places where one module reads or writes a field of
   another module's struct. Each one ties the two modules to the struct layout. 267 of them
   are `EngineConfig` fields and 194 are `StreamingMetrics` fields.
3. **Systems reach into each other.** `streaming.rs` reads `config.grass`, calls
   `terrain_merge::mesh::cell_to_grid` and builds `grass::GrassTerrain` (lines 1596-1679).
   Grass reads `config`, `settings`, `shots`, `app` and `streaming` internals (#890).
4. **One config struct.** `EngineConfig` has 127 public fields and is named in 63 files. Every
   new flag edits `config.rs` in about six places (#851).
5. **Conflicts.** Open PRs #1166, #1167 and #1168 all edit `streaming.rs`. #1168 adds about
   1,340 lines there. `streaming.rs` alone has 14,986 lines that mix the cell window, cell
   spawn, collision derivation, asset readiness, validation and water materials.
6. **Almost nothing is Bevy-free.** Only about 4,000 lines of engine code (for example
   `skyrim_ini`, `papyrus_runtime`, `frame_budget`) name no Bevy, Rapier or wgpu type.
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
| Messages (`#[derive(Message)]`) | Requests to the owner and notices from the owner. | `CellCommitted`, `CellRetired`, `CoverageRequest` |
| Plain data types and pure functions | Values carried by the items above. | `CellKey` |
| Port traits | Data a system needs from outside, implemented by the app or a test. | `papyrus_host::FormSource` (exists today) |

Rules:

- Each component and resource has exactly one writing system: its owner. Other systems read
  published state or send a message.
- A system must not name another system's private module, private component or resource, or
  `pub(crate)` function. Today `streaming` calling `terrain_merge::mesh::cell_to_grid` is an
  example of a forbidden call.
- A system must not read another system's settings. Grass must not widen terrain radii by
  editing streaming config. It sends a `CoverageRequest`, and streaming decides.
- Traits are not the default API. Use a trait only for a port (data from outside) or a feature
  provider (section 6). Ordinary cross-system calls use the ECS items above.

Sketch of the streaming API and of what grass may call. This is a proposal, not existing code.

```rust
// crates/engine/src/streaming/api.rs (later: crate `streaming`, module `api`)
pub use super::{ActiveSpace, RenderOrigin, StreamingPlugin};
pub use crate::world::database::CellKey; // moves with `world-data`

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamingSet { Request, Commit, Publish }

/// The settled terrain surface of a committed exterior cell, on the cell root.
/// Streaming writes it once per commit and only when a consumer asked for it.
#[derive(Component, Clone)]
pub struct CommittedSurface {
    pub key: CellKey,
    pub heights: std::sync::Arc<[f32]>,
    pub normals: std::sync::Arc<[[f32; 3]]>,
}

#[derive(Message, Clone, Copy)] pub struct CellCommitted { pub key: CellKey, pub root: Entity }
#[derive(Message, Clone, Copy)] pub struct CellRetired { pub key: CellKey }

/// A consumer asks for a published surface and a minimum terrain coverage.
#[derive(Message, Clone, Copy)]
pub struct CoverageRequest { pub consumer: &'static str, pub surface: bool, pub terrain_radius_cells: u32 }
```

```rust
// Grass, after the change: it reads only the streaming API.
use streaming::api::{CellRetired, CommittedSurface, RenderOrigin, StreamingSet};

fn queue_new_cells(cells: Query<(Entity, &CommittedSurface), Added<CommittedSurface>>, /* ... */) {}
fn drop_retired(mut retired: MessageReader<CellRetired>, /* ... */) {}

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

| Layer | Crates (proposed names) | Bevy |
|---|---|---|
| L0 data and rules | `shared` (exists), `retail-rules` (exists), `scripting` (core), `grass-rules`, later other `*-rules` | No. CI enforces this. |
| L1 foundation | `world-data` (cell keys, components, database, caches, catalogs), `diagnostics` (profiler counters only) | Yes |
| L2 systems | `streaming`, `physics`, `grass`, `room-culling`, `sky`, render backends | Yes |
| L3 tools | shots, capture, metrics, bug report, console | Yes |
| L4 app | `engine` (binary, `app.rs` wiring, command line) | Yes |

Direction rules:

- A lower layer never names a higher layer. Today `world` names `sky`, `sun` and `lights`; that
  code moves up, or the dependency turns into a port.
- An L2 system names another L2 system only through its `api` module, and only in the direction
  that the boundary config allows. Streaming is below physics: physics reads
  `CellCommitted` and builds its colliders, and streaming stops naming physics.
- L3 tools may read every API. No system may name an L3 tool. Today room culling tests call
  `shots` and `app` helpers. Those helpers move to a test-support crate.
- Rejected: one crate per current module (125 crates, slow to link, no clear owners). One
  `features` crate (#890 option b): it recompiles all systems for one change. Keep all in
  `engine` with the ratchet only (#890 option c): it fixes coupling but gives no build gain.

### 3. Where shared types live

- `shared` keeps only the converter-to-engine data contracts: cache formats, schema versions
  and database row types. It stays Bevy-free. A type enters `shared` only if the converter and
  the engine both use it.
- A system's API types live in that system's crate, in its `api` module. Consumers depend on
  that crate.
- If two L2 systems need each other's API, the boundary config fixes one direction. If both
  directions are truly needed, the lower system gets a small `*-api` crate with types only.
  This is the exception, not the default.
- `world-data` holds only world data access. It does not hold rendering, lighting or sky
  state.
- Against a new god crate: every crate has a named owner in the boundary config. A type moves
  into a common crate (`shared`, `world-data`) only when two or more systems use it and the
  owner agrees. The ratchet reports the line count of each common crate, and a growth above
  the baseline needs a reviewer's approval in the PR.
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
    fn ini_keys() -> &'static [IniKey] { &[/* "[Grass] iMinGrassSize", ... */] }
    fn parse(args: &mut ArgCursor) -> Result<Self, ConfigError> { /* ... */ }
}

// In the app (L4): one line per system, no per-field code.
let mut registry = ConfigRegistry::from_env()?;
let grass: GrassConfig = registry.section()?;
app.insert_resource(grass).add_plugins(GrassPlugin);
```

- `ConfigSection`, `FlagSpec`, `ArgCursor`, `ConfigRegistry` and the usage-text builder live in
  a small L0 crate (`config-core`, no Bevy). The trait is called once at startup, so its
  cost does not matter.
- Saved, user-changeable settings follow the same pattern. Each system registers its own
  `SettingSpec` rows (the type exists in `settings.rs` today) with an app extension, for
  example `app.register_settings::<GrassSettings>()`.
- Cross-system influence is a message at startup, not a shared field. Grass sends a
  `CoverageRequest`. Streaming widens the radius and owns the rollback.
- Step on the way (#851): first split `EngineConfig` into per-area structs that stay in
  `config/` (`config.grass: GrassConfig`). Then move each struct to its system when that
  system is extracted.
- Defaults stay Skyrim's values. A section never invents a default for retail data.
- Rejected: keep `EngineConfig` and split only the file (#851 alone): files split but every
  system still depends on every field. A dynamic key-value store: it loses type checks.

### 5. Boundary enforcement

1. **Before extraction: a Python ratchet** in `tools/boundary_ratchet/`. It follows the six
   existing ratchets (`unwrap_ratchet`, `defaults_ratchet` and others): a `config.json`, a
   committed `baseline.json`, a `--base` check that rejects a raised baseline, and a unit test
   suite.
   - `config.json` maps each system to its module paths, its `api` items, its layer and the
     systems it may name.
   - The scanner counts `crate::<module>` paths per file, with grouped `use` lists expanded.
     A glob import (`use crate::x::*`) counts as access to all of `x`.
   - The baseline stores one count per (from system, to system, item) edge. A new edge or a
     higher count fails CI. A lower count must lower the baseline in the same PR.
2. **After extraction: Cargo.** A missing dependency or a private item is a compile error. The
   ratchet keeps checking the direction rules between crates and that L0 crates name no Bevy,
   Rapier or wgpu dependency in `Cargo.toml`.
3. Add `cargo-deny` with a `[bans]` rule only if the Cargo.toml check misses cases in practice.
   The repository has no `cargo-deny` setup today.

Rejected: `cargo-deny` alone (it sees crates, not modules, so it cannot guard the modules that
are not extracted yet). `cargo modules` (it needs a full analysis build per CI run, and it has
no baseline mode). A custom `syn` scanner (it is more exact, but a new Rust tool needs a build
in the CI gate; the Python scan matches the existing ratchets and runs in seconds).

### 6. Feature providers

A feature provider (#890) is a selectable implementation of one system, for example the
`skyrim` grass provider and a later Mudcrab authored-grass backend.

```rust
// L2 system crate: the provider id is data. Each provider is a Bevy plugin.
#[derive(Resource, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum GrassProviderId { #[default] Skyrim, AuthoredModern }

pub struct SkyrimGrass;
impl Plugin for SkyrimGrass {
    fn build(&self, app: &mut App) {
        app.add_systems(Update, place_and_pack::<RetailPlacement>
            .run_if(resource_equals(GrassProviderId::Skyrim)));
    }
}

// L0 rules crate: hot loops are generic, so the compiler resolves the calls at compile time.
pub trait PlacementRules { fn density(&self, layer: &GrassLayer, x: f32, y: f32) -> f32; }
pub fn place<R: PlacementRules>(rules: &R, cell: &GrassCell, out: &mut Vec<Placement>) { /* ... */ }
```

- **How a provider plugs in:** the system registers each provider plugin. A run condition on
  the provider id resource selects which plugin's systems run. A switch is a message to the
  owner, which drops the old provider's state and refreshes loaded cells (#890 step 7).
- **Parity stays the default:** the default provider id of every system is the `skyrim`
  provider. Parity gates (retail facts, reference shots, golden hashes, proofs) bind to that
  id. A non-parity provider lists its divergences with the ADR-0015 kinds before it can
  register. Providers are chosen per system. They do not follow a global visual profile.
- **Dispatch cost:** run conditions cost one comparison per system per frame. A `dyn` call is
  allowed at most once per cell or per frame. Per-instance, per-vertex and per-texel loops use
  generics. This is an estimate from the call counts. It is unverified until #890 step 5
  measures it against the grass budgets.
- Rejected: `Box<dyn GrassProvider>` called per instance (dynamic dispatch in the hot loop).
  Cargo features per provider (a user cannot switch without a rebuild, and CI must build each
  combination).

### 7. Migration order

The phases, gains, risks and gates are in
[modular-migration.md](../specs/engine/modular-migration.md). Summary:

1. Boundary ratchet with a baseline (no code moves), and removal of the five back-edges into `app`.
2. Split `streaming.rs` into submodules by concern, after #1166, #1167 and #1168 land.
3. First crate extraction: the Papyrus core (`papyrus_host` and `papyrus_runtime`) to a
   Bevy-free `scripting` crate.
4. Streaming API module, and grass leaves `streaming.rs` (#890 step 3).
5. Per-area config structs (#851), then `ConfigSection`.
6. `world-data` foundation crate. This is the precondition for every L2 system crate.
7. L2 system crates in the order their owners next touch them; streaming last.

**First extraction: Papyrus core, not streaming.** The lead's hypothesis was streaming. The
evidence rejects streaming as the first crate:

- `streaming` names 39 other modules and sits in cycles with `physics`, `world` and `render`.
  It cannot be a crate until those are below it.
- The conflicts of #1166, #1167 and #1168 are inside streaming's own files. A crate move does
  not separate them. A submodule split does (phase 2).

The Papyrus core is the best first crate:

- It names one engine module item (`world::enable_state::INITIALLY_DISABLED`, which is a
  re-export from `shared`). One module names it (`papyrus_plugin`, the Bevy adapter that stays
  in `engine`).
- It is almost Bevy-free: four `bevy::log` macro calls, which become `tracing` calls. Bevy logs
  through `tracing`, so the output does not change.
- It already has a port trait (`FormSource`) and a test fake. It is the three-layer pattern of
  #890 already.
- Milestone A1 (Luau runtime runs converted Papyrus) will grow it. A move now is cheaper than
  a move after that growth.
- Its gain is small: about 2% of engine lines and 55 tests. Its value is a low-risk proof of
  the crate pattern, the ratchet and the CI path changes.

Rules for every move: no big moves before v0.1.0 ships. Move a system when its owner next
touches it. A move changes no behaviour. Golden outputs and the test count stay the same.

### 8. Risks, costs and when to stop

- **Conflict cost of the moves.** Every move conflicts with every open PR in that area. Do a
  move between merge waves, with the area owner's agreement.
- **CI and tools assume `crates/engine/src`.** 32 files in `tools/` and `scripts/` and 4
  workflow lines name that path. Each extraction must update them in the same PR.
- **Shared test helpers.** Tests use `app::add_test_world_camera`, `shots::SettleCounts` and
  `test_support`. They need a test-support crate before L2 extractions.
- **Order changes.** Turning a direct call into a message can move work by one frame or change
  system order. Each such change needs an explicit set ordering and a golden check.
- **Bevy 0.20 (E3).** More crates means more `Cargo.toml` files to edit in the upgrade. Plan
  extractions after the upgrade lands, or keep Bevy in `[workspace.dependencies]` only.
- **Link time.** More crates add link steps. A crate split improves incremental builds only
  when the edited crate has few dependents and the top `engine` crate is small. Early phases
  give little build gain. This is an estimate. Clean, incremental and test-build times are
  **unverified**: the survey's build timing section was still pending when this ADR was
  written, because a benchmark run held the build host.
- **Stop or change course if** the boundary baseline does not fall over two milestones, or if
  the incremental test-build time of a typical streaming or grass change does not fall by at
  least 25% after phase 6 (the threshold is a proposal), or if the provider part has no second
  provider after the grass pilot (#890).

## Consequences

- New cross-system access goes through `api` modules. The ratchet blocks new private edges from
  the day it lands.
- Systems become crates one at a time, when their owners next touch them. No phase is a
  freeze-wide rewrite.
- Each system owns its config, settings and providers. `EngineConfig` shrinks phase by phase.
- Build-time gains appear late. The first phases buy fewer conflicts and enforced boundaries.
- `docs/specs/engine/architecture.md` lists the crates on `main` and marks this layout as
  proposed.
