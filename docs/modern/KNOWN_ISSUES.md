# Known issues

| Issue | Current evidence | Resolution gate |
| --- | --- | --- |
| Local workspace dependency availability | Missing pinned registry crates, with `basis-universal` the first blocker. GitHub Actions built the Linux and Windows binaries with the pinned workspace lock. | Run a local locked build with registry access or a complete matching dependency cache. |
| GPU access and benchmark window sizing | The desktop runs Vulkan on the RTX 5060. The sandbox has no GPU node or usable desktop connection. Benchmark mode skips saved window preferences and used 1600 × 900. The current `--headless` path still expects a winit event loop on Linux. | Run the benchmark from the desktop. Expose benchmark resolution before qualifying the 1080p target. |
| Shallow fork history | Verified the signed upstream base and its signed parent. Git connectivity checks passed for the recovered history. Direct Git transport still cannot resolve GitHub. | Deepen the remaining history when normal Git transport becomes available. |
| Native quest runtime | Headless rules and checkpoint tests pass. The Bevy event and durable save paths are pending. | Complete the original gameplay milestone and persist world effects alongside quest progress. |
| Legacy numbering | Import admission and some consumers still require packed legacy slots. | Add a native admission path and validate stable cross-package references and save round trips. |
| Unavailable source asset | A winning record can reference a missing model while conversion and manifest validation succeed. `world-inspect` identifies the path, and `record_overrides` preserves the source plugin and byte offset. | Supply the missing source model or correct the winning record and reconvert. |
| Upstream acceptance | The public manifest omits its private datasets. The engine's real-asset and visual acceptance campaign remains unverified here. | Run the public and applicable local gates with exact evidence and versioned results. |
| Mods and old data versions | Actual behavior depends on asset version, record coverage and required native bindings. | Verify each adopted format or mod profile and document unresolved fields and capabilities. |
