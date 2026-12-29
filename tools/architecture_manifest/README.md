# Architecture manifest (`tools/architecture_manifest/`)

`architecture.toml` is the one source for the target layout of ADR-0016: crates, the layer and
direction rules, state items and their writers, save contributors, ports, and the owners of Papyrus
natives, event sources and condition functions. State: **design proposal**. Nothing in it is
implemented. A pass proves properties of the manifest. It says nothing about the code or about
retail Skyrim.

## Files

| File | Content |
|---|---|
| `architecture.toml` | The manifest. |
| `check_manifest.py` | The checker, 19 invariants. Standard library only. |
| `test_check_manifest.py` | The baseline passes, and seeded violations fail with the expected text. |
| `generate_tables.py` | Writes `generated/adr-tables.md` and `generated/boundary-config.json`. |
| `extract_inventory.py` | Regenerates the inventory lists from their sources. |
| `inventory/condition_functions.csv` | The 402 decoded condition functions, from the converter table. |
| `generated/` | Generated files. Do not edit them. CI checks them. |

## Run

Python 3.11 or later is necessary (`tomllib`).

```sh
python3 -I -B tools/architecture_manifest/check_manifest.py               # exit 0: checked invariants hold
python3 -I -B tools/architecture_manifest/check_manifest.py --public-only # what CI checks
python3 -I -B tools/architecture_manifest/check_manifest.py --strict      # exit 2 while gaps remain
python3 -I -B tools/architecture_manifest/test_check_manifest.py
python3 -I -B tools/architecture_manifest/generate_tables.py [--check]
```

## What is not committed

| List | Rows | SHA-256 | Source |
|---|---:|---|---|
| `papyrus_natives.csv` | 686 | `133c99cf0b060a83ee5cce38c4a06526f337f17f6e10edcbcde02995ccf593a2` | Script declarations of a converted pack. |
| `event_sources.csv` | 54 | `bd0ccceb12bfa8e4113c14a434431b574fb8d55a33d63960c0c57a8a031aac6d` | `ScriptEventSourceHolder` in CommonLibSSE-NG `73dcfe6`. That tree is under the GPL. |
| `ownership.toml` | - | `[inventory_sha256] local_ownership` | Written by hand: the owner of each native, the native and condition pairs, and the source names of each `[[event]]`. |

The first row is a maintainer decision (2026-12-03): commit the generator and the counts only. The
second row follows the rule that outputs derived from copyleft sources stay private
([storage.md](../../docs/contributing/storage.md)). A maintainer can change either choice.

`architecture.toml` holds the counts: `[inventory]`, `[native_summary]`, `[native_counts]`, and
`sources` and `script_sources` of each `[[event]]`.

### What CI cannot check

Without the local lists the checker prints `PART` or `SKIP`, never `PASS`, for these:

| Invariant | CI checks | CI does not check |
|---|---|---|
| I1 | Names, and the condition list count and checksum. | Rows and checksums of the other lists. |
| I12 | The per-owner native counts add up, and each owner is a runtime crate. | Which owner each native has. |
| I13 | The per-raiser source counts add up. Extra families. | Which sources each raiser has. |
| I15 | Nothing. | That a native and a condition for one fact have one owner. |

The dependency duties (I16, I17) of native owners and event raisers need only the counts, so CI
checks them in full. The tests use made-up names that match the counts.

### Local lists

The checker looks in `$MUDCRAB_ARCH_LOCAL_DIR`, or else in
`<shared storage>/evidence/architecture-manifest-local/` (`workspace.py paths` shows shared
storage). `--local DIR` names a directory. A named directory that does not exist, or a directory
that lacks one of the three files, is an error.

To regenerate the two name lists:

```sh
python3 -I -B tools/architecture_manifest/extract_inventory.py \
  --conditions --pack-scripts <pack>/scripts --commonlib <commonlib>/include/RE/S
```

`ownership.toml` cannot be generated. Get it from a maintainer. To change an owner:

1. Edit `ownership.toml`. It has `[[native_class]]` entries (`class`, default `owner`, and `split`
   lists of functions per owner), `[[unassigned_native_reason]]`, `[twins] pairs` and
   `[event_families]` (one list of source names per `[[event]]` id).
2. Run the checker. It reports the counts and the checksum that `architecture.toml` must hold.
3. Commit the new counts and checksum. Do not commit the names.

## Invariants

The checker enumerates every entry of a finite manifest.

| Id | Invariant |
|---|---|
| I1 | Names resolve and are unique; lists have the expected counts and checksums. A check of form. |
| I2 | The crate graph is acyclic. |
| I3 | A dependency points to the same or a lower layer. |
| I4 | L2-to-L2 edges follow the direction table, and the table is acyclic. |
| I5 | No L0 crate depends on Bevy, directly or transitively. |
| I6 | A dev-only crate is never a normal dependency. |
| I7 | No L1 or L2 crate except `script-host` reaches `scripting`. |
| I8 | Each state item has one writer and one state class. |
| I9 | Each persistent item has exactly one save contributor, in the crate that writes it. |
| I10 | Save load order is acyclic. |
| I11 | `save-importer` writes only L0 record types and maps or skips all 30 retail global types. |
| I12 | Each Papyrus native has exactly one owner or is listed as unassigned. |
| I13 | Each event source has exactly one raiser or is listed as unassigned. |
| I14 | Each condition function has exactly one owner or is listed as unassigned. |
| I15 | A native and a condition that report one fact have one owner. The pairing is by name and meaning. |
| I16 | Each duty (save, native, script event, condition fact) has the dependency that it needs. |
| I17 | Each declared request, consumer, read and port implementer can name its target. |
| I18 | Feature providers default to parity. |
| I19 | Each rejected shape of a decision still breaks an invariant when someone adds it. |

## Limits

A pass does not show any of these:

- That the code matches the manifest. The [boundary ratchet](../boundary_ratchet/README.md) checks
  code, with its own hand-written config.
- That an owner choice, an event raiser or a state class matches retail. All are design choices.
- Frame order, event order, the save barrier or load phases.
- Reads that nobody declared. I17 checks only declared `reads`, `consumers`, `request` and `need`
  entries.
- That the native list is complete against retail. It is what the converter emitted for one pack.

## Boundary ratchet config

`generated/boundary-config.json` describes the **target** crates. The ratchet reads
`tools/boundary_ratchet/config.json`, which describes the **current** modules of `engine`. The two
do not agree, so the ratchet config stays hand-written and is the truth for the ratchet. The
manifest has no module paths, API items or Rust type names yet; the generated file lists them in
`missing`. [#1219](https://github.com/Mudcrab-Team/mudcrab/issues/1219) tracks this gap.
