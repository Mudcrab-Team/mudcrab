# Testing

Use the commands below from the repository root. [Upstream engine](../guides/engine.md) and [converter](../guides/converter.md) guides describe the normal launch and conversion options.

## Offline checks

```bash
python3 -I -B tools/architecture_manifest/test_check_manifest.py
python3 -I -B tools/architecture_manifest/check_manifest.py --public-only
python3 -I -B tools/architecture_manifest/generate_tables.py --check
python3 -B -m unittest discover -s tools/record_comparison -p 'test_*.py'
python3 -B -m unittest discover -s tools/papyrus-parity -p 'test_*.py'
python3 -B -m unittest discover -s tools/world_data_inventory -p 'test_*.py'
python3 -B -m unittest discover -s tools/schema_validation -p 'test_*.py'
python3 -I -B -m unittest discover -s scripts/tests -p 'test_m1_conversion_smoke.py'

quest_tests=$(mktemp -d)
rustc --edition 2024 -D warnings --crate-name quests_rules --crate-type lib crates/quests-rules/src/lib.rs --out-dir "$quest_tests"
rustc --edition 2024 -D warnings --test crates/quests-rules/tests/original_quest.rs --extern "quests_rules=$quest_tests/libquests_rules.rlib" -o "$quest_tests/quest-tests"
"$quest_tests/quest-tests"
```

The Linux and Windows [native quest workflow](../../.github/workflows/native-quests.yml) covers the same dependency-free Rust test. The checkpoint test discards the original quest instance and restores a fresh definition with a portable record. A world-save file and the graphical play loop have their own exit check.

In the current sandbox, the z-fighting audit's two-worker CLI tests fail when process-pool startup returns `EPERM`. A direct run of the same duplicate-triangle input with one worker reports the expected overlap.

## Full baseline when build dependencies are available

Run the locked workspace check, build and tests using [the upstream workspace wrapper](../../scripts/workspace.py) where appropriate. Then generate an original fixture and execute the normal importer and launcher paths.

```bash
cargo check --workspace --locked
cargo test --workspace --locked
cargo build --workspace --release --locked --bins

python3 -B scripts/m1_conversion_smoke.py --bin-dir target/release --output .mudcrab-local/m1/conversion-smoke
target/release/engine --assets .mudcrab-local/m1/conversion-smoke/exterior-pack --worldspace 1
```

The runner requires a fresh output path. It generates both original fixtures, checks cold and unchanged runs, replaces one generated DDS and requires only its asset cache entry to miss, then runs `converter check --full` and `world-inspect` against both packs. It also checks that a separate malformed DDS run exits incomplete and names the exact failing input. Logs, receipts and the summary stay in the run directory.

## M1 evidence

- The upstream Linux Nextest archive passed 5,891 unit and integration tests across three partitions, plus five software Vulkan tests. These include original actor decoding and corruption isolation, missing-master handling, reciprocal door projection, the streaming lifecycle and interrupted-publication recovery at the fork base. [Upstream Linux CI](https://github.com/Mudcrab-Team/mudcrab/actions/runs/47468319353)
- GitHub Actions built the locked workspace binaries with Rust 1.98.1 and the `quick` profile on Linux and Windows. Both ran original conversion and inspection, and both passed 22 converter regressions with one ignored each. The Linux runtime step initially failed on a missing `libxkbcommon-x11.so.0`. The replay installed the library and verified exterior startup and adjacent-cell readiness through Vulkan. [Linux and Windows validation](https://github.com/TamsynnImogen/mudcrab/actions/runs/47568898046) · [Linux runtime replay](https://github.com/TamsynnImogen/mudcrab/actions/runs/47571573287)
- The rebuilt validation matrix passed on both platforms with the Linux runtime dependency in place. The clean rebuild took 15m 28s on Linux and 25m 48s on Windows. [Passing validation matrix](https://github.com/TamsynnImogen/mudcrab/actions/runs/47573772509)
- The fork's full locked Linux workspace suite passed all 5,897 tests it ran, with 115 skipped. An earlier run isolated a script option-audit failure. The scoped allowlist now accounts for options owned by the fixture generator, converter, xdotool and NVIDIA sampler. [Linux workspace result](https://github.com/TamsynnImogen/mudcrab/actions/runs/47573772502/job/145842338328)
- The first full fork Windows run passed 5,837 tests, failed three and skipped 118. The failures were the script option audit and two portability issues also present in the exact upstream baseline. The catalog test now releases cache mappings before corrupting the fixture. The Rapier source audit now compares native paths. [First fork Windows result](https://github.com/TamsynnImogen/mudcrab/actions/runs/47572911575/job/145839614878) · [Upstream Windows result](https://github.com/Mudcrab-Team/mudcrab/actions/runs/47540925172/job/145738777775) · [Targeted Windows retest](https://github.com/TamsynnImogen/mudcrab/actions/runs/47585825008)
- With the option audit fixed, the next full Windows suite passed 5,838 tests and skipped 118. Its two failures matched the upstream cache-mapping and path-separator errors. [Full fork Windows rerun](https://github.com/TamsynnImogen/mudcrab/actions/runs/47573772502/job/145842338159)
- GitHub canceled the first attempt at the paired validation run during the build. The Windows job was restarted separately to run the two fixed tests. [Windows retest](https://github.com/TamsynnImogen/mudcrab/actions/runs/47585825008)
- GitHub accepted the restarted job and was still reporting it queued without a runner at 00:41 UTC on 6 December 2026. The published Windows-only workflow had no run assigned. [Restarted job](https://github.com/TamsynnImogen/mudcrab/actions/runs/47585825008) · [Windows-only workflow source](https://github.com/TamsynnImogen/mudcrab/blob/m1-validation/.github/workflows/m1-windows-portability.yml)
- The downloaded Linux binaries matched the hosted artifact SHA-256 and passed the same conversion smoke locally. `world-inspect` resolved models in all nine exterior cells and the generated interior, with zero missing models or texture URIs. `converter check --full` accepted both packs. The malformed DDS exited incomplete with the exact input path. The local receipt is `.mudcrab-local/m1/local-conversion-smoke/summary.json`.
- A local original-pack run stopped the converter after renaming the previous output to its backup. The journal's old-manifest hash matched the on-disk backup. After terminating that process, a rerun restored the pack, reused all 20 assets and the database, passed `converter check --full` and removed the backup and journal. The local receipt is `.mudcrab-local/m1/interrupt-smoke/summary.json`.
- A separate local original fixture published 20 good assets with an incomplete manifest. It reported the malformed PEX by path, named the rejected plugin and its missing master, and counted the unsupported SWF by extension. The receipts are under `.mudcrab-local/m1/diagnostic-smoke/`.
- Both local record readers resolved the English and French names in an original plugin. Selecting German with no bank produced an incomplete manifest and named the plugin, record and missing string ID. The local receipt is `.mudcrab-local/m1/localization-smoke/summary.json`.
- An original plugin overrode `STAT 00000003` with a model path absent from the source tree. The converter kept both input records and offsets in `record_overrides`. The integration report counted one unavailable model source and `world-inspect` named the missing model. The manifest had no failed conversion entry, so `repair-failed` could not queue it. The source model or winning plugin entry needs repair before reconversion. The local receipt is `.mudcrab-local/m1/diagnostic-override/summary.json`.
- The hosted keyboard walk recorded a grounded starting position at world X 4020, a grounded position beyond the cell boundary at X 4151.50 and a grounded return to X 4046.02. [Three-sample runtime and WALK evidence](https://github.com/TamsynnImogen/mudcrab/actions/runs/47572156521)
- The generated walkable interior passed conversion, pack integrity and the interactive door round trip. The player activated the auto-load door by walking into it and pressed E on the return door. Both crossings reported successful fades with grounded positions at their intended X coordinates. The exact-base streaming tests also passed same-frame old-space eviction, scaled collider rebase and reload, and terrain contact while neighbouring cells change. [Door round trip](https://github.com/TamsynnImogen/mudcrab/actions/runs/47573877313) · [Streaming regressions](https://github.com/Mudcrab-Team/mudcrab/actions/runs/47468319353)

The Linux replay uses `--benchmark-jump` for repeatable load timing. The interactive walk step drives the normal player with keyboard input and checks grounded player positions in the WALK trace. The reciprocal door step uses `dummy-content walkable-interior` with a fixed floor collider and a return-door model the player can target. The [upstream synthetic fixture guide](../specs/converters/dummy-content.md) documents additional fixtures.
