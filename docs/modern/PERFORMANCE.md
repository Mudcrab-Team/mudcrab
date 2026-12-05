# Performance baseline

## Initial environment

The session saw an AMD Ryzen 7 260 with 16 logical CPUs and approximately 15 GiB system RAM. PCI enumeration listed the NVIDIA RTX 5060 Laptop GPU and Radeon 780M-class graphics. `nvidia-smi` could not communicate with the NVIDIA driver, and the display-backed Vulkan diagnostic failed to create a window surface. With display variables unset and the lavapipe ICD selected, `vulkaninfo` enumerated llvmpipe as a CPU device. This is a candidate for headless smoke, and a locked local build still stops at registry access before compilation. CPU and GPU frame times, RSS, VRAM use, loading times and engine FPS are pending.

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
