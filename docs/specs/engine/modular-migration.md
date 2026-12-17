# Modular engine migration plan

- **Status:** Accepted in part (see ADR-0016). Phase 0 is done (#1170). Phase 1 is in progress
  (#1171 and #1220 merged; #1219 and #1227 remain). Phases 2 and 5 step 1 run together after
  retail LOD is on by default (#716); clarification on the earlier #1166/#1167/#1168 gate stays
  open. Phase 3 lands before the Rust Papyrus VM lane starts (Taylor, 2026-12-04).
- **Decision record:** [ADR-0016](../../adr/0016-modular-engine-systems.md)
- **Related:** #890, #1140, #851

This plan moves `engine` toward the layered crates of ADR-0016. Each phase is one or more
small PRs. A move changes no behaviour: tests, golden outputs and the test count stay the same.
The plan is not tied to a release or a release freeze (Taylor, 2026-12-01). Phase 0 is merged
(#1170), and phase 1 is in progress as small separate PRs (#1171 and #1220 merged; #1219 and
#1227 remain). A large move happens between merge waves. Each system moves when its owner next
touches it, with that owner's agreement.

Phases 0, 1 and 2 do not depend on the crate tables of ADR-0016 section 2 or on its
cross-cutting contracts (section 9), and can start first. Phase 3 is accepted (Taylor,
2026-12-04). Phase 4 and later wait until the tables for their crates, which use the reviewed
retail subsystem map, are accepted.

Gains are **estimates** unless a row says "measured". The survey's build timing section was
pending when this plan was written, so every build-time gain below is an unverified estimate.
Recording the phase 1 build-time baseline in a quiet window remains open in #1227 before any
extraction.

Every phase that moves files also updates, in the same PR, the path and package references
listed in ADR-0016 section 8: `tools/`, `scripts/`, `run_tests.yml`, `pr_title.yml` scopes,
`crates/engine/build.rs`, `crates/engine/tests/sqlite_null_guard.rs` and `shader_validation.rs`.

## Phases

| # | Phase | Gain | Risk | Gate |
|---|---|---|---|---|
| 0 | **Done (#1170, merged 2026-12-03). Remove the five back-edges into `app`** (`sun_rotation`, `sun_shadow_cascades_for`, `benchmark_jump_position`, the benchmark phase and route types). Moved each item down to the module that owns it. | The survey measures the large cycle shrinking from 74 to 59 modules. | Low. Small moves of free functions and types. | Move-only diff. Same test count. |
| 1 | **In progress. Boundary ratchet, architecture manifest, and build baseline.** Landed: `tools/boundary_ratchet/` and its CI job (#1171, hand-written `config.json` for 22 current systems), and `tools/architecture_manifest/` with `check_manifest.py --public-only`, `generate_tables.py --check`, and 62 tests in CI (#1220). Remaining: generate `tools/boundary_ratchet/config.json` from `architecture.toml` (#1219) and record the quiet-window build-time baseline (#1227). No code moves. | Stops new cross-system edges and new foreign writes. Gives the baselines that later phases must beat. | Low. False positives from macros or glob imports; the baseline absorbs them. | Ratchet unit tests pass and the baseline matches `main` (#1171). The manifest checker (`--public-only`), its 62 tests, and `generate_tables.py --check` pass in CI (#1220). The CI job fails on a seeded new edge and on a seeded foreign `ResMut`. Remaining gates: generated ratchet config (#1219) and a build receipt (#1227) recording clean build, one-line incremental build and incremental `cargo test -p engine --no-run` times using `workspace.py cargo --isolated` with `--timings`, recording profile, source head, machine, `sccache` state and load. |
| 2 | **Split `streaming.rs` into submodules** by concern: cell window, cell spawn, collision derivation (about lines 2524-3270 today), asset readiness and validation, terrain snapshot, water material. Scheduled (2026-12-04) to run with phase 5 step 1 after LOD is on by default (#716); earlier 2026-12-01 timing waited for #1166, #1167 and #1168 to be decided (whether #716 replaces or combines with waiting on those PRs awaits Taylor's clarification). | Fewer conflicts in `streaming.rs`. Streaming PRs still meet in shared submodules, so conflicts fall but do not stop. No build gain. | Medium. Large move diff; every open streaming PR must rebase. | Move-only diff (`git diff -M --color-moved` shows no changed lines outside `mod` and `use` lines). Same test count. Streaming tests pass. |
| 3 | **First new crates: `script-api` and `scripting`.** Accepted (Taylor, 2026-12-04); lands before the Rust Papyrus VM lane starts. The script runtime is decided (Taylor, 2026-12-02): a pure-Rust Papyrus VM. Create `script-api` (L0, value-only host ports) and `scripting` (L0, the VM). Move no Luau code. The Luau host and its Bevy adapter stay in `engine` until their removal is certain. | A home for the Rust VM that builds and tests without Bevy. Proves the plumbing for a new engine crate: workspace, CI paths, guards and ratchet. No build gain for existing engine code, because no code leaves `engine` (estimate). It does not prove the Bevy API pattern. | Low. New crates, so few conflicts with open PRs. | Both crates have no Bevy, Rapier or wgpu dependency (ratchet check). VM tests run against a fake host port. No file under `crates/engine/src` moves into them. |
| 4 | **Streaming API.** Add `streaming::api` (section 1 of the ADR). Grass reads `CommittedSurface` and sets its `CoverageRequests` entry. Remove grass code from `streaming.rs` (#890 step 3). Replace the foreign writes of `ActiveSpace`, `RenderOrigin` and `StreamingMetrics` with `SwitchSpace`, per-system counters and request resources. | Ratchet edge streaming → grass falls to 0. Foreign writes to streaming resources fall to 0. Other consumers (object LOD, trees) can use the same surface. | Medium. Surface and space-switch timing can move in the frame. | Grass golden placement hashes unchanged. A test proves a consumer after `StreamingSet::Publish` sees `CommittedSurface` in the commit frame. Door crossing and shot tests pass unchanged. Ratchet baseline lowered. |
| 5 | **Config split (#851).** First: per-area structs inside `config/` (`config.grass: GrassConfig`). Then: the `ConfigSection` trait, `IniValues` and registry in a Bevy-free `config-core` crate; `skyrim_ini.rs` writes move into the owning sections. | Fewer `config.rs` conflicts (96 commits since 2026-10-02). A new flag edits one area file. | Medium. `config` is named by 36 non-test modules; the first step conflicts with every open PR that adds a flag. Do it between merge waves. | Usage text and flag audit output byte-identical. `tools/flag_inventory/` output unchanged. The script-options test passes. A duplicate-flag test passes. |
| 6 | **`forms`, `world-data`, `collision` and `test-support` crates.** Create `forms` first or together with `world-data`, because `world-data` depends on it. Move world data access (components, database, caches, catalogs) to `world-data`. Move `world/environment/` and the other code that names the 15 higher modules up to L2, or turn those edges into data or ports. Move Rapier collider construction to `collision`. Move shared test helpers (`app::add_test_world_camera`, `test_support`) to `test-support`. `shots::SettleCounts` does **not** move there: non-test code uses it (the shot runner and frame capture), and `test-support` is a dev-dependency only. It stays in the `shots` tool crate, and the `capture` and `console` tools depend on `shots`. A system test that builds it today moves to a tool. | Precondition for all L2 crates. Little build gain for streaming or grass changes, because they stay in `engine` (estimate). | High. `world` is named by 41 non-test modules. | Ratchet: `world-data` names no L2 or higher module. `sqlite_null_guard.rs` scans each new crate that holds a SQLite reader, and a seeded NULL fallback there fails it. Same test count. Build times recorded and compared with phase 1. `run_tests.yml` test filters for `world::database::inventory_tests` updated. |
| 7 | **L2 system crates, in the order owners next touch them.** Likely order: grass (with `grass-rules`, #890 step 6), room culling, physics, sky, streaming last. Streaming needs the physics reversal of ADR-0016 section 7 first. | Each crate: its tests build and run alone. **First stop check:** after the first L2 crate, compare its incremental `cargo test -p <crate>` time with the phase 1 `cargo test -p engine` time for the same one-line change. | Medium per crate. The physics reversal must keep same-frame origin rebasing and #1168's off-thread collider builds. | Per crate: move-only diff, same test count, golden checks for the system, ratchet baseline lowered, build times measured. For physics: the timing tests listed in ADR-0016 section 7. Each system that owns persistent state classifies its state and implements `SaveContributor` (ADR-0016 section 9) when it is extracted, once phase 9 provides `save-core`. |
| 8 | **Thin `engine`.** `engine` keeps the binary, `app.rs` wiring and L3 tools. | The top crate becomes small, so a change in one system relinks less code. | Low by then. | Build times measured against the phase 1 baseline. |
| 9 | **Save foundation.** Add the Bevy-free `save-format` crate (L0), the `save-core` crate (L1) and the save orchestrator. Widen internal form ids beyond 24 bits and add the 32-bit Papyrus view pool. Before any pack writer change for the removal of `u32` ids (#542), settle its owner and list the invalidated asset kinds. Add the one-way `.ess` importer. Schema migration follows in #1174. This phase does not depend on phases 2 to 8. | Saves become possible, with a fixed contract for every system. | High. Form identity changes touch `shared` and every system that stores raw `u32` form ids. | Fixture saves round-trip byte-identical. A missing-plugin fixture loads with a warning and keeps its chunks. A changed-hash fixture loads and is flagged. An undecodable fixture stops before the world changes, because every chunk decodes before `revert`. The save barrier time is measured against the frame budget. |

## First new crates

Phase 3 creates `script-api` and `scripting`. It extracts nothing from streaming. ADR-0016
section 7 gives the evidence. In short: outside tests, streaming names 35 other modules and is in
the large cycle with `physics`, `world` and `render`, so it cannot be a crate yet. The conflicts
between streaming PRs are inside streaming's own files, so phase 2 (a submodule split) reduces
them.

## Stop rules

Stop or change course if any of these is true:

- The boundary baseline does not fall over two milestones.
- After the first L2 crate extraction (phase 7), the incremental `cargo test -p <crate>` time
  for a one-line change is not at least 25% lower than the phase 1 `cargo test -p engine` time
  for the same change. Taylor accepted this threshold on 2026-12-01. No build-time stop
  check runs before phase 7, because streaming and grass stay inside `engine` until then.
- The grass pilot (#890) ends without a second provider. Then keep the layers and the ratchet,
  and drop the provider registry.

## Evidence

- Source scan of `main` at `1d49297fe` (2026-12-01): line counts, `#[test]` counts, commit
  counts since 2026-10-02 and `crate::<module>` edges per top-level module. ADR-0016 lists the
  main numbers and the commands.
- Survey of module coupling and conflict hotspots (task label `modular-arch-20261201`), kept in
  the shared evidence store. The main tables in ADR-0016 summarise it. Build timings were not
  measured when this plan was written.
