# Project checklist

Start with [M1](#m1--reproducible-build-and-original-world), then finish [M2](#m2--original-quest-and-durable-save). Work on [M3](#m3--native-packages-and-modding-apis) can start once a locked build is available. The checklist covers the shared RPG engine, local Skyrim data interoperability, native modding, original gameplay packages, and release qualification.

Check an item when its result is reproducible and the relevant [feature](FEATURES.md), [test](TESTING.md), [compatibility](COMPATIBILITY.md), or [performance](PERFORMANCE.md) record links to the evidence. Keep licensed source inputs and converted game data local. Use original fixtures for playable acceptance tests. The [roadmap](ROADMAP.md) records milestone dependencies and exit checks.

## M0 — Audited source

- [x] Verify the supplied archive revision exists in the hosted fork and configure the local fork and upstream remotes.
- [x] Audit the source, roadmap, representative tests and issues. Record which capabilities have source evidence and which have runtime evidence.
- [x] Document the local AE install, source licensing, initial feature registry and mod integration registry.
- [x] Run the available upstream checks and record the build, graphics and Git access blockers.

## M1 — Reproducible build and original world

- [x] Recover the exact signed source revision, replay the local work on the tracking branch and verify its tree against the ZIP-based branch before switching.
- [x] Fetch the full upstream history and verify that the working branch descends from the audited revision.
- [x] Build the locked workspace binaries on Linux and Windows with the pinned toolchain. Record the build and conversion results.
- [x] Run the full locked workspace test suite on Linux.
- [x] Run the full locked workspace test suite on Windows and record its portability failures.
- [ ] Recheck the two Windows test fixes. Add a macOS smoke build where practical.
- [x] Verify the exact upstream Linux CI revision built and passed the original full-conversion, interior, door projection and incremental archive-repair cases.
- [x] Generate and hash original schema probes. Run the offline evidence suite on the local Python version.
- [x] Add a repeatable original-content conversion smoke runner with report and cache checks. Test its orchestration and rejection paths without the Rust binaries.
- [x] Generate original exterior, interior, terrain and malformed-input fixtures. Verify the upstream collision, actor and missing-master fixtures at the audited revision.
- [x] Convert both world fixtures through the normal importer. Check the SQLite projections, cached cells, converted assets, diagnostic report and launch-ready manifest.
- [x] Rerun conversion unchanged, then replace a single original DDS. Verify full cache reuse, exact invalidation and unchanged mesh output.
- [x] Verify the winning archive override on Linux and Windows. Interrupt a local pack swap and verify recovery, cache reuse and pack integrity.
- [x] Launch the converted exterior and measure initial and adjacent cell readiness on Linux software Vulkan.
- [x] Walk across an exterior cell boundary and return with the normal player controller on Linux. Verify grounded movement in the camera trace.
- [x] Cross a generated load door in both directions. Verify grounded landings and re-entry in the running engine, and use the streaming regressions to verify transforms, collider retention and cell eviction.
- [x] Capture build and import timings and three reference-hardware samples for startup, CPU/GPU frame time, relocation hitches, RAM and device VRAM.
- [x] Pin the local SE/AE executable, plugin and archive bytes for comparison. Check master closure, build a dependency-ordered candidate from the official masters and Creation Club catalog, and inspect configured locale and archive indexes.
- [x] Check the installed official SE/AE plugin set and slot order against original runtime save metadata.
- [ ] Qualify runtime archive precedence and localisation for the local SE/AE release. Complete official-content provenance and extend tests where expansion or Creation Club formats differ.
- [x] Record baseline read, conversion, runtime and diagnostic coverage separately for each format in the compatibility matrix.
- [ ] Qualify the remaining format and diagnostic cases in the matrix. Evaluate a separate Legendary Edition corpus when practical.
- [x] Verify success and partial-failure receipts on original inputs with a malformed texture, malformed script, missing master and unsupported interface format.
- [x] Reconcile an original record override with an unavailable model across conversion, SQLite provenance, world inspection and repair preview. Document the manual-repair case.

The locked builds and original conversion run on GitHub Actions. The verified Linux build runs the converter locally and passed the RTX 5060 benchmark from the reference desktop session. [Testing](TESTING.md) · [Performance](PERFORMANCE.md)

## M2 — Original quest and durable save

- [x] Implement native quest definitions, event transitions, branching endings and revision-checked checkpoints. Pass the five headless original-fixture tests.
- [ ] Wire one typed gameplay interaction through Bevy to the quest runtime. Keep quest state independent of cell and entity lifetimes.
- [ ] Add one native save contributor for quest checkpoints and applied effects. Write saves recoverably and validate version, dependency locks and required state before applying a load.
- [ ] Start the original quest in the engine, choose a route, save mid-quest, close the process, load and finish. Test both endings, duplicate events, interrupted writes and incompatible checkpoints.
- [ ] Add a minimal quest journal, player feedback and developer inspection for the fixture. Report the event, requesting actor and state change.
- [ ] Exercise cell unload/reload during the quest. Verify that progress and effects persist and that conversation and rewards can only be applied as intended.

## M3 — Native packages and modding APIs

- [ ] Define and version a human-readable manifest for namespaces, package identities, dependency ranges, optional dependencies, load constraints, conditional content, capabilities, feature flags and localisation.
- [ ] Use stable owner/local identities in native content and saves. Replace packed-ID assumptions in new runtime APIs, cache references, tooling and scripts. Preserve legacy mapping and diagnostics at import boundaries.
- [ ] Resolve dependencies and deterministic load order. Report missing dependencies, cycles and conflicts with the offending package or record. Persist the resolved profile and package versions in saves.
- [ ] Implement record overrides, typed field patches, asset replacement and cache invalidation. Verify conflict provenance, schema validation and deterministic results after load-order changes.
- [ ] Verify at least 300 full and 5,000 light test inputs through native admission, including cross-package references, overrides and save/reload. Check legacy export failures for identities that have no representable stock slot.
- [ ] Publish stable record, event, settings, diagnostics and extension interfaces. Define Luau permissions and resource limits and test denied capabilities. Evaluate a versioned native extension interface separately.
- [ ] Extend the existing Papyrus adapter with measured event and native-call coverage. Report unsupported behavior and use original script fixtures for binding and scheduling regressions.
- [ ] Build native distribution, tagging, base replacement and field patch rules inspired by SPID, KID, Base Object Swapper and SkyPatcher. Qualify any adopted input format independently.
- [ ] Build native animation selection and graph composition inspired by OAR, Pandora and Nemesis. Validate graph dependencies and preserve clear errors for unsupported behavior.
- [ ] Expose APIs for capabilities typically supplied by SKSE/CommonLibSSE, together with native diagnostics and relevant behavioral fixes. Keep native mods on documented engine APIs.
- [ ] Add package profiles, dependency and conflict views, mod settings, localisation controls and profile export. Verify MO2 resolving and evaluate Vortex import on representative fixtures.
- [ ] Document package compatibility and feature changes between saves. Test upgrades, missing optional packages, required package removal, and incompatible profile changes.

## M4 — Core player loop and engine systems

- [ ] Complete movement and both camera modes, including remapping, lock-on options, body awareness and camera collision. Verify frame-rate-independent controls and camera stability.
- [ ] Implement equipment and inventory transactions, interaction prompts, basic crafting and trade, dialogue choices and basic NPC navigation.
- [ ] Implement core combat and magic with weapon reach, collision, per-weapon timing, stamina, blocking, parrying, evasion, reactions, projectiles and AI. Verify readable first- and third-person gameplay and configurable difficulty.
- [ ] Connect physics and animation through a fixed-step simulation and validated events. Verify contact behavior, ragdolls, dynamic objects, projectiles and stable simulation under load.
- [ ] Qualify humanoid and non-humanoid skeletons, skinning, blending, layering, retargeting, foot and hand IK, look direction, face animation and lip sync.
- [ ] Complete world streaming controls for cell/camera prediction, background interiors, budgets, de-duplication and distant simulation. Test both seamless transitions and logical boundaries where geometry requires them.
- [ ] Qualify rendering quality tiers for PBR, shadows, fog, clouds, ambient occlusion, reflections, water, terrain detail, wetness, snow, foliage, LOD, culling, instancing and shader caches.
- [ ] Qualify HDR, ultrawide and high-refresh output. Evaluate optional ray tracing, upscalers and frame generation after the baseline, using backend fallbacks and appropriate licensing for any SDK.
- [ ] Complete an original quest using dialogue, inventory, navigation and an optional encounter. Verify save/reload and quest availability across world streaming.

## M5 — Modern gameplay packages and accessibility

- [ ] Define shared-runtime profiles for compatibility testing and modern original gameplay. Expose package and feature choices at new-game setup, with dependencies and save compatibility checked.
- [ ] Build character creation with attributes, skills, backgrounds, professions, ancestry traits, starting abilities and optional templates. Test an ordinary start and optional story paths. Evaluate persistent-world character switching after saves stabilise.
- [ ] Expand movement with climbing, mantling, vaulting, swimming, underwater traversal and mounted controls. Qualify animation transitions, collision and controller input.
- [ ] Extend combat with weapon-specific styles and responses, contextual actions, target-lock options and mounted combat. Test alternatives for players who prefer simpler timing and input.
- [ ] Build composable magic effects, spell crafting, research, rituals, summoning, enchantments, religion and supernatural progression. Test representative environmental interactions and predictable effect stacking.
- [ ] Add inventory search and sorting, comparisons, map, compass, journal, configurable HUD and quick loot. Test keyboard, mouse and controller flows.
- [ ] Add scalable text and layouts, subtitle controls, colour-vision options, reduced camera motion, input remapping, save management and automatic backups. Verify these settings during play.
- [ ] Implement character morphs, modular equipment, layered clothing and fitting across supported body types. Evaluate cloth and hair simulation with bounded costs and tool export validation.
- [ ] Build companions with personality, progression, orders, combat roles, equipment, contextual dialogue, relationships and independent activities. Verify state across dismissal, streaming and saves.
- [ ] Add configurable survival, climate and seasons. Test food, water, fatigue, temperature, camping, insulation, vegetation, wildlife and crop effects, including disabled combinations.

## M6 — Persistent world simulation

- [ ] Define deterministic clocks, seeds, snapshots and detail levels. Compare continuous execution against unloading, abstract simulation and reloading.
- [ ] Model NPC schedules, employment, necessities, commerce, relationships, reputation, local knowledge and reactions. Test optional families and migration with bounded simulation costs.
- [ ] Model production and consumption, inventories, regional prices, caravans, trade routes, resource risks, employment and settlement growth. Reconcile resources across the detailed and abstract layers.
- [ ] Add crafting commissions, businesses, property, staffing, farming, hunting, fishing and non-adventuring professions. Test viable player loops for a profession and a business.
- [ ] Implement wildlife populations, territory, migration, predation and seasonal behavior. Verify that populations stay bounded across long runs.
- [ ] Model witnesses, local reports, jurisdiction, recognition, disguises and responses. Test consequences that follow player choices without global awareness.
- [ ] Add faction ranks, entry criteria, training, assignments, relationships, politics and leadership responsibilities. Verify advancement through several routes.
- [ ] Add a fictional territorial campaign with recruitment, patrols, supply, morale, diplomacy, changing ownership and reconstruction. Demonstrate handoff between abstract and detailed encounters.
- [ ] Add quest checks and recovery paths for world simulation changes. Exercise unavailable actors, damaged locations, conflicting faction states and missed events.
- [ ] Run multi-settlement, long-duration fixtures and record regression thresholds for state correctness, CPU usage, memory and save size.

## M7 — Original worlds, content and authoring

- [ ] Deliver a package authoring path from creating a manifest through validating, building, installing and loading a playable package.
- [ ] Add record, world, terrain, NPC, dialogue, quest, animation and equipment inspection/editing. Verify a package round trip without engine changes and with deterministic output.
- [ ] Add a developer console, script debugging/profiling, precedence and conflict inspection and automatic terrain/object LOD generation.
- [ ] Author one original settlement with distinct districts, homes, services and surrounding activity, then verify traversal, schedules, navigation and world persistence.
- [ ] Add original exploration and research content with museums, artifact restoration, displays, collections and profession progression.
- [ ] Verify original quests with dialogue checks, multiple solutions, branching outcomes, persistent consequences and recovery from invalid states. Evaluate generated contracts with bounded scope.
- [ ] Expand to original regional worldspaces with geography and content appropriate to their scale. Validate cell transitions, coordinates, quest references and migration tools.
- [ ] Qualify optional local legacy imports through the published compatibility matrix. Complete author, version, dependency and license reviews for any selected code, configs or assets before incorporating them.

## M8 — Optimisation and release qualification

- [ ] Benchmark dense settlements, forests, interiors, traversal, crowds, battles, large profiles and physics-heavy scenes. Record cold/warm load times, p50/p95/p99 frame times and memory budgets. Compare matched baselines before and after major changes.
- [ ] Qualify the reference 1080p/60 FPS profile and scalable settings on lower and higher hardware tiers. Verify predictable fallbacks and allocation limits during long sessions.
- [ ] Run save migration, interrupted persistence, package updates, deterministic simulation, accessibility and regression tests on supported platform builds.
- [ ] Define and exercise CI lanes for original data, Rust tests, rendering smoke, packaging and platform builds. Publish sanitized results and known limitations.
- [ ] Produce license and attribution inventories, signed or checksummed release artifacts where supported, installers, user documentation and a repeatable rollback path. Verify that distributions contain only permitted materials.
- [ ] Assess macOS, ray tracing, upscaling, frame generation, VR and co-op independently. Record supported combinations and any decisions to defer them. Keep the single-player release independent of live services.
