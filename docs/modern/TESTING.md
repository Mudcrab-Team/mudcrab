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

The runner's Python tests check orchestration with test doubles. M1 still requires a run using the built binaries, a runtime traversal and a reciprocal load-door walk. Use the runner's `interior-pack` as the asset directory for the door walk. Keep [performance](PERFORMANCE.md) results separate from conversion and inspection. The [upstream synthetic fixture guide](../specs/converters/dummy-content.md) documents additional shapes and integration tests.
