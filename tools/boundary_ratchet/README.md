# Engine Boundary Ratchet (`tools/boundary_ratchet/`)

This ratchet tracks and caps cross-system boundary violations in `crates/engine` (ADR-0016, Phase 1).

## Rules

1. **System ownership (`config.json`)**
   - `crates`: lists `engine` (`crates/engine`).
   - `systems`: maps every module in `crates/engine/src/` to its owning system, layer, `api` items, `enforce_api` flag, and `allowed_deps`.
   - `exempt_write_systems`: `["test_infra"]` is exempt from `foreign_write` only (while still checked for `non_pub_reach` and `foreign_field_reach`).

2. **Cross-system checks (`boundary_ratchet.py`)**
   - `non_pub_reach`: cross-system `use`, `pub use`, glob imports, and inline `crate::` / `super::` paths that reach private modules, non-`pub` items, or non-API items once the target enables `enforce_api`.
   - `foreign_field_reach`: non-test field accesses (`var.field`) and struct literals/patterns (`Type { field }`) on types owned by another system.
   - `foreign_write`: non-test writes to another system's types via `ResMut<T>`, `&mut T` queries (`Query`/`Single`/`Populated`), `.resource_mut::<T>()`, `.get_resource_mut::<T>()`, `.get_mut::<T>()`, `.insert_resource(...)`, `.remove_resource::<T>()`, `.insert(...)`, or `.remove::<T>()`.
   - Optional L0/layer rules in `Cargo.toml` when `l0_crates` / `crate_layers` are configured.

3. **Baseline ratchet (`baseline.json`)**
   - Tracks full-tree counts per `{from_system}|{to_system}|{rule}|{item}` edge.
   - New edges or higher counts fail CI. Raising `baseline.json` above `--base` also fails CI.
   - When refactorings reduce or remove edges, `--check` reports how many baseline entries can be shrunk via `--update-baseline`.

## Commands

```sh
python3 -B tools/boundary_ratchet/boundary_ratchet.py --check
python3 -B tools/boundary_ratchet/boundary_ratchet.py --check --base origin/main
python3 -B tools/boundary_ratchet/boundary_ratchet.py --audit-tree
python3 -B tools/boundary_ratchet/boundary_ratchet.py --update-baseline
python3 -B -m unittest discover -s tools/boundary_ratchet -p 'test_*.py' -v
```
