# Engine Boundary Ratchet (`tools/boundary_ratchet/`)

This ratchet tracks and caps cross-system boundary violations in `crates/engine` (ADR-0016, Phase 1).

## Rules

1. **System ownership (`config.json`)**
   - `crates`: lists `engine` (`crates/engine`), `shared` (`crates/shared`), and `retail-rules` (`crates/retail-rules`).
   - `l0_crates` / `crate_layers`: enforces that L0 crates (`shared`, `retail-rules`) do not depend on Bevy/Rapier/wgpu or higher-layer crates in `Cargo.toml`.
   - `systems`: maps every module across configured crates to its owning system, layer, `api` items, `enforce_api` flag, and `allowed_deps`. Unmapped modules fail `--check` and `--update-baseline`.
   - `exempt_write_systems`: `["test_infra"]` is exempt from `foreign_write` only (while still checked for `non_pub_reach`, `disallowed_dep`, and `foreign_field_reach`).

2. **Cross-system checks (`boundary_ratchet.py`)**
   - `non_pub_reach`: cross-system `use`, `pub use`, glob imports, and inline `crate::` / `super::` paths that reach private modules, non-`pub` items, or non-API items once the target enables `enforce_api`.
   - `disallowed_dep`: cross-system references to systems outside `allowed_deps` when `allowed_deps` does not include `"*"`.
   - `foreign_field_reach`: non-test field accesses (`var.field`, lexically scoped per function/block) and struct literals/patterns (`Type { field }`) on types owned by another system.
   - `foreign_write`: non-test writes to another system's types via `ResMut<T>`, `&mut T` queries (`Query`/`Single`/`Populated`), `.resource_mut::<T>()`, `.get_resource_mut::<T>()`, `.get_mut::<T>()`, `.insert_resource(...)`, `.remove_resource::<T>()`, `.insert(...)`, or `.remove::<T>()`.
   - Lexical scope limit: `macro_rules!` definitions and macro-expanded types/writes are not expanded (though inline `crate::` / `$crate::` paths are checked).
   - L0 and layer rules in `Cargo.toml` are parsed structurally (including table headers, sub-crates, and renamed `package = "..."` dependencies).

3. **Baseline ratchet (`baseline.json`)**
   - Tracks full-tree counts per `{from_system}|{to_system}|{rule}|{item}` edge.
   - New edges or higher counts fail CI. Raising `baseline.json` above `--base` also fails CI when the `--base` revision contains `baseline.json`.
   - CI runs with `--strict`: when refactorings reduce or remove edges, the PR must lower `baseline.json` in the same PR via `--update-baseline`.

4. **Cross-system move refactors and `--base`**
   - Moving functions or types between configured systems re-keys existing edges under the new `from_system` or `to_system` (`0 -> N` on the new key while the old key drops `M -> 0`).
   - Because `--base` forbids raising any edge key in `baseline.json` above the merge-base, a move refactor should:
     1. Keep cross-system moved items behind `pub` / `<mod>::api` where possible so `non_pub_reach` edges are eliminated rather than shifted; and
     2. For unavoidable re-keyed edges during planned Phases 2–7 migrations, document the exact `M -> 0` / `0 -> N` key shift in the PR description and land the baseline update with explicit reviewer approval (or land the move first and update `baseline.json` on top of it).

## Commands

```sh
python3 -B tools/boundary_ratchet/boundary_ratchet.py --check
python3 -B tools/boundary_ratchet/boundary_ratchet.py --check --strict --base origin/main
python3 -B tools/boundary_ratchet/boundary_ratchet.py --audit-tree
python3 -B tools/boundary_ratchet/boundary_ratchet.py --update-baseline
python3 -B -m unittest discover -s tools/boundary_ratchet -p 'test_*.py' -v
```
