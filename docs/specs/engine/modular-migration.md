# Modular engine migration plan

- **Status:** Proposed
- **Decision record:** [ADR-0016](../../adr/0016-modular-engine-systems.md)
- **Related:** #890, #1140, #851

This plan moves `engine` toward the layered crates of ADR-0016. Each phase is one or more
small PRs. A move changes no behaviour: tests, golden outputs and the test count stay the same.
No big move starts before v0.1.0 ships. Each system moves when its owner next touches it, with
that owner's agreement.

Gains are **estimates** unless a row says "measured". Build-time baselines come from the
survey (see [Evidence](#evidence)). The survey's build timing section was pending when this
plan was written. All build-time gains below are therefore unverified estimates. Phase 1 must
record the clean, incremental and test-build baseline before any extraction.

## Phases

| # | Phase | Gain | Risk | Gate |
|---|---|---|---|---|
| 0 | **Remove the five back-edges into `app`** (`sun_rotation`, `sun_shadow_cascades_for`, `benchmark_jump_position`, the benchmark phase and route types). Move each item down to the module that owns it. Can join phase 1. | The survey measures the strongly connected component shrinking from 74 to 59 modules. | Low. Small moves of free functions and types. | Move-only diff. Same test count. |
| 1 | **Boundary ratchet.** Add `tools/boundary_ratchet/` (config, baseline, `--base` check, unit tests) and a CI job. No code moves. | Stops new cross-system edges from the first day. Gives the baseline that later phases must lower. | Low. False positives from macros or glob imports; the baseline absorbs them. | Ratchet unit tests pass. The baseline matches `main`. The CI job fails on a seeded new edge. |
| 2 | **Split `streaming.rs` into submodules** by concern: cell window, cell spawn, collision derivation (about lines 2524-3290 today), asset readiness and validation, terrain snapshot, water material. Start after #1166, #1167 and #1168 land. | Fewer conflicts. Those three PRs edit `streaming.rs` at the same time today. Estimate: most streaming PRs touch one or two submodules instead of one 15,000-line file. No build gain. | Medium. Large move diff; every open streaming PR must rebase. | Move-only diff (`git diff -M --color-moved` shows no changed lines outside `mod` and `use` lines). Same test count. Streaming tests pass. |
| 3 | **First crate: `scripting`.** Move `papyrus_host.rs` and `papyrus_runtime.rs` to a Bevy-free crate. Change the four `bevy::log` calls to `tracing`. `papyrus_plugin.rs` stays in `engine` as the Bevy adapter. | Proves the crate pattern, the ratchet update and the CI path changes. Moves about 4,800 lines (about 2% of engine) and 55 tests out of the engine test binary. Papyrus tests build without Bevy. Build gain for other changes: small (estimate). | Low. 5 commits in 60 days; one module names it. | The crate builds with no Bevy dependency (ratchet check). Papyrus tests pass in the new crate. Engine tests pass. Log target `papyrus` unchanged. |
| 4 | **Streaming API.** Add `streaming::api` with `StreamingSet`, `CommittedSurface`, `CellCommitted`, `CellRetired` and `CoverageRequest`. Grass reads `CommittedSurface`. Remove grass code from `streaming.rs` (#890 step 3). | Ratchet edge streaming → grass falls to 0. Other consumers (object LOD, trees) can use the same surface. | Medium. Surface timing can move by one frame. | Grass golden placement hashes unchanged. Ratchet baseline lowered. Streaming and grass tests pass. |
| 5 | **Config split (#851).** First: per-area structs inside `config/` (`config.grass: GrassConfig`). Then: the `ConfigSection` trait and registry in a Bevy-free `config-core` crate. | Fewer `config.rs` conflicts (96 commits in 60 days). A new flag edits one area file. | Medium. `config.rs` is named in 39 modules; the first step conflicts with every open PR that adds a flag. Do it between merge waves. | Usage text and flag audit output byte-identical. Config tests pass. Flag inventory unchanged. |
| 6 | **`world-data` foundation crate.** Move world data access (components, database, caches, catalogs). Move or invert the parts that name `sky`, `sun` and `lights`. Add a test-support crate for shared test helpers. | Precondition for all L2 crates. First real incremental build gain for changes outside `world` (estimate; to be measured before and after). | High. `world` is named by 46 modules. | Ratchet: `world-data` names no L2 or higher module. Measured clean, incremental and test-build times recorded before and after. |
| 7 | **L2 system crates, in the order owners next touch them.** Likely order: grass (with `grass-rules`, #890 step 6), room culling, physics, sky, streaming last. | Each crate: its tests build and run alone. Gain grows as the `engine` crate shrinks. | Medium per crate. Streaming needs the physics direction fixed first (physics reacts to `CellCommitted`). | Per crate: move-only diff, same test count, golden checks for the system, ratchet baseline lowered, build times measured. |
| 8 | **Thin `engine`.** `engine` keeps the binary, `app.rs` wiring and L3 tools. | The top crate becomes small, so a change in one system relinks less code. | Low by then. | Build times measured against the phase 1 baseline. |

## First extraction

Phase 3 extracts the Papyrus core, not streaming. ADR-0016 section 7 gives the evidence. In
short: streaming names 39 other modules and sits in cycles with `physics`, `world` and
`render`, so it cannot be a crate yet. The conflicts between streaming PRs are inside
streaming's own files, so phase 2 (a submodule split) is the fix for them.

## Stop rules

Stop or change course if any of these is true:

- The boundary baseline does not fall over two milestones.
- After phase 6, the incremental test-build time of a typical streaming or grass change does not
  fall by at least 25% (the threshold is a proposal for Taylor to confirm).
- The grass pilot (#890) ends without a second provider. Then keep the layers and the ratchet,
  and drop the provider registry.

## Evidence

- Source scan of `main` at `1d49297fe` (2026-12-01): line counts, `#[test]` counts, commit counts
  over 60 days and `crate::<module>` edges per top-level module. ADR-0016 has the main numbers.
- Survey of module coupling, build times and conflict hotspots: kept in the shared evidence
  store under the task label `modular-arch-20261201`. Numbers that the survey did not measure are
  marked unverified in ADR-0016.
