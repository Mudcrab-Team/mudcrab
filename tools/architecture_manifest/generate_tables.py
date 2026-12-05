#!/usr/bin/env python3
"""Render the ADR tables from architecture.toml. Standard library only.

  python3 -I generate_tables.py           write generated/adr-tables.md and
                                          generated/boundary-config.json
  python3 -I generate_tables.py --check   fail if a generated file differs from the manifest

The generator reads the committed files only, never the local lists, so every checkout gets the
same output. It prints counts for the natives and the event sources.
adr-tables.md holds the tables for ADR-0016. boundary-config.json holds the facts that the manifest
has for the boundary ratchet config (ADR-0016 section 5). The ratchet does not read it yet; see
README.md. The manifest must pass check_manifest.py first.
"""
import argparse
import importlib.util
import json
import pathlib
import sys

HERE = pathlib.Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("check_manifest", HERE / "check_manifest.py")
checker = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(checker)

LAYERS = ["L0 data and rules", "L1 foundation", "L2 systems", "L3 tools", "L4 app"]
BEVY = ["No", "Yes", "Yes", "Yes", "Yes"]
BANNER = ("<!-- Generated from architecture.toml by generate_tables.py. Do not edit by hand. -->\n\n"
          "State: **proposed**. Nothing here is implemented. *p* marks an entry that no approved document fixes.\n")


def tick(name):
    return f"`{name}`"


def mark(entry):
    return " *p*" if entry.get("provisional") else ""


def table(header, rows):
    out = ["| " + " | ".join(header) + " |", "|" + "---|" * len(header)]
    out += ["| " + " | ".join(row) + " |" for row in rows]
    return "\n".join(out) + "\n"


def crate_tables(model):
    crates = model.m["crate"]
    summary = []
    for layer, title in enumerate(LAYERS):
        names = [tick(c["name"]) + mark(c) for c in crates if c["layer"] == layer]
        summary.append([title, ", ".join(names), BEVY[layer]])
    detail = [[tick(c["name"]) + mark(c), f"L{c['layer']}", "yes" if c["bevy_free"] else "no", c["status"],
               c.get("note", "")] for c in crates]
    direction = []
    for name, row in model.table.items():
        if name == "ui":
            cell = "every other L2 crate except `script-host`"
        else:
            cell = ", ".join(map(tick, row)) or "no other L2 crate"
        direction.append([tick(name), cell])
    return ("## Crate layers\n\n" + table(["Layer", "Crates", "Bevy"], summary)
            + "\n## Crates\n\n" + table(["Crate", "Layer", "Bevy-free", "Status", "Contents"], detail)
            + "\n## L2 direction table\n\nA crate may name only the `api` of the L2 crates in its row. "
              "Every row may also name the L0 and L1 crates that its duties need.\n\n"
            + table(["L2 crate", "May name"], direction))


def state_tables(model):
    rows = []
    writers = sorted({s["writer"] for s in model.states.values()},
                     key=lambda n: (model.layer(n), n))
    for writer in writers:
        cells = []
        for value in checker.CLASSES:
            items = [tick(s["name"]) + mark(s) for s in model.states.values()
                     if s["writer"] == writer and s["class"] == value]
            cells.append(", ".join(items) or "-")
        rows.append([tick(writer)] + cells)
    text = ("## State ownership\n\nEach item has one writing system and one state class. Others read it "
            "or send a request.\n\n" + table(["Writer", "Persistent", "Derived", "Transient"], rows))
    passthrough = ", ".join(tick(p["name"]) for p in model.m.get("passthrough", []))
    gaps = ", ".join(tick(p["name"]) for p in model.m.get("unassigned_state", [])) or "none"
    text += f"\nKept verbatim by the save orchestrator: {passthrough}.\n"
    text += f"\nPersistent state with no owner yet: {gaps}.\n"
    saves = [[tick(c["crate"]) + mark(c), tick(c["system"]), tick(c["records"]),
              ", ".join(tick(d.removeprefix("mudcrab.")) for d in c["depends_on"]) or "-",
              ", ".join(map(tick, c["items"]))] for c in model.m["save_contributor"]]
    text += ("\n## Save contributors\n\nLoad order follows `Loads after`. It is separate from the crate "
             "direction.\n\n"
             + table(["Crate", "System id", "Record types (L0)", "Loads after", "Saves"], saves))
    return text


def native_tables(model):
    owners = {o: n for o, n in model.native_counts.items()}
    summary = [[tick(o), str(n)] for o, n in sorted(owners.items(), key=lambda kv: (-kv[1], kv[0]))]
    classes = model.m["native_summary"]["classes"]
    text = (f"## Papyrus native ownership\n\n{model.m['inventory']['papyrus_natives']} natives in {classes} "
            "classes. Counts only: the names come from a converted pack and are not committed. "
            "An owner choice stays open until the system exists.\n\n"
            + table(["Owner", "Natives"], summary))
    if model.native_registrar:
        for owner, registrar in model.native_registrar.items():
            text += f"\nThe natives of `{owner}` are registered by `{registrar}` *p*.\n"
    return text


def event_tables(model):
    rows = {}
    for entry in model.m.get("event", []):
        total = rows.setdefault(entry["raiser"], [0, 0, []])
        total[0] += entry["sources"]
        total[1] += entry["script_sources"]
    for entry in model.m.get("extra_event", []):
        family = tick(entry["family"]) + (" (script)" if entry.get("vm_sink") else "")
        rows.setdefault(entry["raiser"], [0, 0, []])[2].append(family)
    body = [[tick(raiser), str(sources), str(scripts), ", ".join(sorted(families)) or "-"]
            for raiser, (sources, scripts, families) in sorted(rows.items())]
    return ("## Event families and raisers\n\nOne raiser per family. A central source is a source of the "
            "retail event source holder. Their names are not committed. A script source is one that the "
            "retail script VM receives. Other families are listed by name; `(script)` marks a script "
            "source.\n\n" + table(["Raiser", "Central sources", "Of them script sources", "Other families"], body))


def condition_tables(model):
    rows = []
    for group in model.m["condition_group"]:
        rows.append([tick(group["owner"]) + mark(group), group["group"], str(len(group["functions"])),
                     ", ".join(map(tick, sorted(group["functions"], key=str.lower)))])
    unassigned = sorted(n for n, o in model.conditions.items() if o == "unassigned")
    rows.append(["unassigned", "no owner yet", str(len(unassigned)), ", ".join(map(tick, unassigned))])
    text = (f"## Condition function ownership\n\n{len(model.conditions)} decoded functions. All owner "
            "choices stay open.\n\n" + table(["Owner", "Group", "Count", "Functions"], rows))
    for owner, registrar in model.condition_registrar.items():
        text += f"\nThe facts of `{owner}` are registered by `{registrar}` *p*.\n"
    return text


def port_table(model):
    rows = []
    for point in model.m["provider_point"]:
        names = [", ".join(map(tick, point["implementers"]))]
        if point["implementers"] == ["@contributors"]:
            names = ["every save contributor"]
        elif point["implementers"] == ["@native-registrars"]:
            names = ["every native registrar"]
        elif point["implementers"] == ["@condition-registrars"]:
            names = ["every condition registrar"]
        kind = f"feature provider, default `{point['default']}`" if point.get("kind") == "feature" else "port"
        rows.append([tick(point["name"]), tick(point["defined_in"]), kind, names[0]])
    return "## Ports and providers\n\n" + table(["Point", "Defined in", "Kind", "Implemented by"], rows)


def boundary_config(model):
    """The facts of the boundary ratchet config. The manifest holds no paths, API items or
    owners yet, so those fields are empty and listed in `missing`."""
    requests = {}
    for request in model.m.get("request", []):
        requests.setdefault(request["via"], set()).add(request["from"])
    systems = {}
    for name, crate in model.crates.items():
        systems[name] = {
            "layer": crate["layer"],
            "status": crate["status"],
            "bevy_free": crate["bevy_free"],
            "dev_only": bool(crate.get("dev_only")),
            "provisional": bool(crate.get("provisional")),
            "paths": [f"crates/{name}/src"] if crate["status"] == "existing" else [],
            "api": [],
            "owner": None,
            "may_name": sorted(model.deps[name]),
        }
    state = {}
    for name, item in model.states.items():
        state[name] = {"writer": item["writer"], "class": item["class"]}
        if item.get("kind") == "request-resource":
            state[name]["entry_writers"] = sorted(requests.get(name, ()))
    return {
        "schema": 1,
        "generated_from": "architecture.toml (generate_tables.py). Do not edit by hand.",
        "state": "proposed",
        "missing": ["module paths of crates that do not exist yet", "api items", "owners",
                    "Rust type names of state items"],
        "l0_forbidden_dependencies": model.m.get("external", {}).get("bevy_family", []),
        "line_ratchet": sorted(n for n, c in model.crates.items() if c.get("line_ratchet")),
        "systems": systems,
        "published_state": state,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    model, _ = checker.run(*checker.load(HERE / "architecture.toml"))
    failed = [key for key, _ in checker.INVARIANTS if model.fail[key]]
    if failed:
        sys.exit(f"manifest fails {', '.join(failed)}; run check_manifest.py")
    public = "\n".join([BANNER, crate_tables(model), state_tables(model), native_tables(model),
                        event_tables(model), condition_tables(model), port_table(model)])
    pages = {"adr-tables.md": public,
             "boundary-config.json": json.dumps(boundary_config(model), indent=2) + "\n"}
    stale = []
    (HERE / "generated").mkdir(exist_ok=True)
    extra = sorted(p.name for p in (HERE / "generated").iterdir() if p.name not in pages)
    if extra:
        sys.exit(f"unexpected files in generated/: {', '.join(extra)}")
    for name, text in pages.items():
        path = HERE / "generated" / name
        if args.check:
            if not path.exists() or path.read_text(encoding="utf-8") != text:
                stale.append(name)
        else:
            path.write_text(text, encoding="utf-8")
            print(f"wrote generated/{name} ({len(text.splitlines())} lines)")
    if stale:
        sys.exit(f"stale: {', '.join(stale)}")
    if args.check:
        print("generated files match the manifest")


if __name__ == "__main__":
    main()
