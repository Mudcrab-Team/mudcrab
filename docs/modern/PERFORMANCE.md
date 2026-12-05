# Performance baseline

## Initial environment

The reference machine runs Nobara with an AMD Ryzen 7 260, 16 logical CPUs and approximately 15 GiB system RAM. PCI enumeration listed the NVIDIA RTX 5060 Laptop GPU and Radeon 780M-class graphics. The Codex sandbox exposes neither GPU device node nor a usable display connection. It can run the converter with binaries from the pinned hosted build.

## Measured M1 checks

| Scenario | Build or sample | Outcome |
| --- | --- | --- |
| Hosted workspace binary build | Rust 1.98.1, locked `quick` profile | 20m 01s on Linux and 27m 34s on Windows. |
| Local original conversion | Three samples with CPU texture and LOD encoders | Median 0.465 s cold, 0.164 s unchanged, 0.164 s after one DDS change, and 0.415 s for the original interior. |
| Local converter memory | Three additional cold original exterior packs | Median peak RSS 85,648 KiB (83.6 MiB), sampled with `/usr/bin/time -v`. |
| Hosted original exterior startup and relocation | Three `quick` binary samples on the same Xvfb and llvmpipe runner | Median initial world readiness 418.0 ms, adjacent-cell readiness 136.6 ms, 6.69 FPS and p95 203.5 ms. |

The lockfile SHA-256 is `e1322497d032900f95acb73e2cba48f02270bb310075036954d0e9200ba60555`. The binary build commit is `4bfb8146bf550a591a7396777ffd1025c58ac919`. The exterior checks use streaming radius zero, disabled grass and a scripted relocation. The published JSON receipts retain full timing and available memory telemetry. Reference GPU frame time, VRAM and hardware traversal checks remain open. [Binary builds](https://github.com/TamsynnImogen/mudcrab/actions/runs/47568898046) · [Three-sample runtime and WALK evidence](https://github.com/TamsynnImogen/mudcrab/actions/runs/47572156521)

On the reference Nobara desktop, run the three-sample NVIDIA check with the verified Linux engine and generated exterior pack. It saves reports, per-frame times and device-wide NVIDIA memory samples under `.mudcrab-local/m1/`.

```bash
bash scripts/m1_reference_vulkan.sh
```

## Measurement protocol

Use [upstream profiling](../roadmap/02-profiling.md) and [the acceptance procedure](../roadmap/02-acceptance.md). Record the commit, dirty state, lock digest, binary hash, OS, graphics backend and driver, resolution, power mode, assets, scene route, quality settings, cache state and instrumentation. Compare only matching runs.

| Measurement | What to retain |
| --- | --- |
| Startup and loading | Time to renderer ready, route ready, first interaction and resolved cell transition. Record cold and warm separately. |
| Traversal | CPU and GPU p50/p95/p99 where supported, FPS, dropped frames, worst hitch, cell request queue, cancelled/failed work and asset upload time. |
| Memory | Peak and steady RSS, dedicated GPU residency when available, cache/asset bytes and growth through unload and re-entry. Use missing metrics when telemetry is unavailable. |
| Simulation | Tick p50/p95/p99, active and abstract NPC counts, event backlog, script time and physics stepped bodies. |
| Import and mods | Total and stage times, count/size of reused artifacts, diagnostic counts, dependency graph size and unchanged-output verification. |

Start with the upstream synthetic instancing benchmark and a generated traversal route. Add original dense woodland, settlement, dungeon, battle, high-NPC, physics-heavy and large-mod fixtures as their subsystems become available. Run three repeatable samples per case and record the median before comparing changes. Use a stable 1080p/60 FPS target, with an initial p95 frame budget of 16.67 ms. Preserve platform-specific fallbacks, and keep repeated measurements free of screenshot-only setting changes.
