# Development report

## Baseline

The supplied ZIP identifies upstream commit `bfb403bf0887d8adf5846b4566f8b73e20ee3315`, which is present in the GitHub fork. The archive passed CRC validation and has SHA-256 `3b54ee3e372ba57d5b57f9137a7c5a42feeea6ac8f23d7dd21ba9ab4eefe3b8b`. Its Git tree matches `ed91e89992503eff4f59bc9a51c79c9f8fb47c08`. The exact signed upstream commit and its signed parent were recovered from GitHub's Git data and checked for connectivity. The first three work commits were replayed on the upstream base, and their combined tree matched the preserved `modern-foundation` branch. Local `origin` points to the fork and `upstream` points to Mudcrab. The `m1-validation` branch runs public source and original fixtures. [Fork](https://github.com/TamsynnImogen/mudcrab) · [Source revision](https://github.com/Mudcrab-Team/mudcrab/commit/bfb403bf0887d8adf5846b4566f8b73e20ee3315) · [Validation branch](https://github.com/TamsynnImogen/mudcrab/tree/m1-validation)

The audit covered the seven explicitly listed upstream workspace packages, runtime entry points, converter families and cache contracts, phase plans, architecture manifest, representative tests and targeted issues. The 610 first-party Rust files were inventoried, with findings traced to representative code and tests.

A desktop fetch expanded the shallow checkout to the full history. Git verified connectivity, and all 2,111 commits through the audited source revision are available. The fetched upstream branch also contains its later commits, leaving the audited revision as the foundation for this validation.

## Source findings

| Component | Findings and evidence |
| --- | --- |
| Conversion and virtual filesystem | BSA, loose-file overlays, plugin decoding, model and texture conversion, generated world data, staged publication, cache reuse, repair and reports are implemented. Full-install output remains unverified here. [Converter](../../crates/converter/src/lib.rs) · [Asset pipeline](../roadmap/01-asset-pipeline.md) |
| World identity | Owner and local IDs are represented independently of load order. Legacy admission enforces full/light caps and several runtime paths carry packed numeric IDs. Native package admission needs its own path. [FormKey](../../crates/shared/src/form_key.rs) · [Legacy view](../../crates/shared/src/legacy_id_view.rs) · [Load order](../../crates/converter/src/esm/load_order.rs) |
| Rendering and streaming | Bevy startup, bounded cell work, exterior and interior streaming, terrain materials, water, LOD, batching, lighting and telemetry exist in source. Target-hardware and visual acceptance remain separate. [App](../../crates/engine/src/app.rs) · [Streaming](../../crates/engine/src/streaming.rs) · [Phase 2](../roadmap/02-core-engine.md) |
| Controls, collision and actors | Rapier walking, collision, load-door transitions, skinned actors and gait/idle work are wired into the app. Full behavior-graph execution, combat animation and population simulation remain incomplete or unverified. [Physics](../../crates/engine/src/physics.rs) · [Doors](../../crates/engine/src/door_crossing.rs) · [Animation](../../crates/engine/src/actor_animation.rs) |
| Scripts, dialogue and quests | PEX conversion and an opt-in, allowlisted Bevy host support a subset of reference events and effects. The host has partial quest state. General dialogue, story, aliases and durable game saves need runtime work. [Converter](../../crates/converter/src/script.rs) · [Host](../../crates/engine/src/papyrus_host.rs) · [Bevy plugin](../../crates/engine/src/papyrus_plugin.rs) |
| Tools | The launcher, local conversion, MO2 profile resolution, original fixtures and placement rules exist. Native package authoring, a full editor suite and Vortex import need their own milestones. [Launcher](../../crates/launcher/src) · [MO2](../../crates/mo2/src) · [Fixture generator](../../crates/dummy-content/src/main.rs) · [Placement rules](../../crates/retail-rules/src/lib.rs) |

The architecture manifest's 59 declared crates and 16 save contributors describe intended ownership. They exceed the package count and save capabilities in the checkout. Its public checker verified 15 invariants, checked three in part and skipped one that requires local data. Upstream Phases 1 and 2 establish the import and world platform. Phase 3 integration is partial, while Phase 4 is the point where an end-to-end gameplay loop must be demonstrated. Phase 5 ray tracing, co-op and VR are independent of the first single-player milestone. [Architecture manifest](../../tools/architecture_manifest/README.md) · [Phase plans](../roadmap/README.md)

## Verification

| Check | Result |
| --- | --- |
| Archive | 2,115 entries and two repository-relative symlinks validated. GitHub returned the named source commit from the fork. |
| Locked workspace | GitHub Actions built the locked workspace binaries on Linux and Windows with Rust 1.98.1. The local source build stops at uncached `basis-universal` because `index.crates.io` cannot resolve. The downloaded Linux binaries passed conversion and pack inspection on the local machine. [Build validation](https://github.com/TamsynnImogen/mudcrab/actions/runs/47568898046) |
| Upstream Linux CI | The exact upstream base built a locked Nextest archive. Its partitions passed original Data conversion, NIF/DDS/BSA/PEX round-trips, reciprocal door projection, interior conversion and archive repair with incremental model refresh. A software Vulkan scene-pipeline test passed. This covers upstream tests on CI hardware. [Build and tests](https://github.com/Mudcrab-Team/mudcrab/actions/runs/47468319353) |
| Public tests | Ran 62 architecture tests with one skip, 13 record comparison tests, 13 Papyrus parity-tool tests and 43 inventory tests. Generated tables and public invariants passed their checks. |
| Local source qualification | Generated and hashed 10 original schema probes. All 92 standalone schema tests pass on Python 3.14 after accommodating the JSON decoder's two valid rejection paths. The AE manifest matched the executable pin and validated master closure and an 80-plugin candidate order. [Input evidence](COMPATIBILITY.md) |
| New quest rules | Five original-content integration tests passed with `rustc 1.99.1` and warnings denied. |
| Formatting and CI | `git diff --check` and workflow YAML validation passed. Rustfmt is unavailable locally. Both platforms passed 22 targeted converter regressions each. The full locked Linux suite passed 5,897 tests with 115 skipped. [Linux and Windows jobs](https://github.com/TamsynnImogen/mudcrab/actions/runs/47573772509) · [Linux workspace suite](https://github.com/TamsynnImogen/mudcrab/actions/runs/47573772502/job/145842338328) |
| Engine and performance | Three software Vulkan start and relocation samples passed. Keyboard input drove a grounded crossing over an exterior cell boundary and back, and a separate original fixture passed both load-door crossings. Three matched runs on the reference RTX 5060 recorded startup, frame time, RAM and device VRAM at 1600 × 900. [Measurements](PERFORMANCE.md) · [Exterior walk](https://github.com/TamsynnImogen/mudcrab/actions/runs/47572156521) · [Door round trip](https://github.com/TamsynnImogen/mudcrab/actions/runs/47573877313) |

See [Compatibility](COMPATIBILITY.md), [Performance](PERFORMANCE.md) and [Testing](TESTING.md) for the install profile, hardware evidence and exact checks. Upstream [#523](https://github.com/Mudcrab-Team/mudcrab/issues/523) tracks baseline identity and methodology, and [#1191](https://github.com/Mudcrab-Team/mudcrab/issues/1191) identifies a scenario repetition that can differ when capturing screenshots. Hold camera, settings and instrumentation constant across measured runs.

## Technical debt and design decisions

- Bind native saves and scripted APIs to portable names. Packed `u32` consumers in streaming, database projections, console and the Papyrus host need a compatibility boundary before native admission can exceed stock limits.
- Preserve versioned SQLite, rkyv and script ABI contracts. Keep state owned by gameplay systems rather than by streamed entities.
- Track the vendored Bevy patches and NIF parser changes when updating dependencies. Performance risks include first-use shader compilation, asset upload bursts, CPU/GPU cache pressure, physics wakeups and unbounded scripting work.
- Ship a single Bevy runtime. Native profiles enable content and feature packages through a dependency lock and use the same APIs as external mods. Keep the compatibility layer at import and script boundaries.
- Preserve the GPL-3.0-or-later license and attribution. Builds containing upstream's GPL-3.0-only shader-derived code use the distribution terms described in [the third-party notes](../../THIRD_PARTY.md). Keep proprietary input data local. [License](../../LICENSE) · [Asset policy](../../LEGAL.md)

The native quest state and checkpoint contract has five passing original-fixture tests. Its next integration gate is a Bevy interaction and durable save using original content. M1 world and compatibility evidence is tracked separately. [Milestones](ROADMAP.md) · [Architecture](ARCHITECTURE.md) · [Feature registry](FEATURES.md) · [Mod registry](MOD_INTEGRATION.md) · [Known issues](KNOWN_ISSUES.md) · [Changelog](CHANGELOG.md)
