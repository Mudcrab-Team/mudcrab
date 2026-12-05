# Known issues

| Issue | Current evidence | Resolution gate |
| --- | --- | --- |
| Workspace dependency availability | Missing pinned registry crates, with `basis-universal` the first blocker. Registry DNS fails in this environment. | Run a locked build with registry access or a complete matching dependency cache. |
| No graphical baseline | Software Vulkan enumerates llvmpipe with the window environment unset. NVIDIA telemetry and a desktop window surface were unavailable in this session. | Run a headless smoke once the binaries build. Use a GPU-enabled desktop for target profiling. |
| Shallow fork history | The signed upstream base and working commits are attached to `origin/main`. Direct Git transport still cannot resolve GitHub. | Deepen the history when normal Git transport becomes available. |
| Native quest runtime | Headless rules and checkpoint tests pass. The Bevy event and durable save paths are pending. | Complete the original gameplay milestone and persist world effects alongside quest progress. |
| Legacy numbering | Import admission and some consumers still require packed legacy slots. | Add a native admission path and validate stable cross-package references and save round trips. |
| Upstream acceptance | The public manifest omits its private datasets. The engine's real-asset and visual acceptance campaign remains unverified here. | Run the public and applicable local gates with exact evidence and versioned results. |
| Mods and old data versions | Actual behavior depends on asset version, record coverage and required native bindings. | Verify each adopted format or mod profile and document unresolved fields and capabilities. |
