#!/usr/bin/env python3
"""Check the invariants of architecture.toml by exhaustive enumeration. Standard library only.

  python3 -I check_manifest.py [--manifest PATH] [--local DIR | --public-only]
                               [--require-local] [--strict]

Exit status: 0 all checked invariants hold. 1 at least one invariant fails, or the local lists are
broken (or missing with --require-local). 2 with --strict when the checked invariants hold but open
conflicts, unassigned items or unchecked invariants remain. Provisional proposals are reported and
do not change the exit status.

Some lists are not committed: the Papyrus native names (they come from a converted pack), the
event source names (they come from a copyleft header tree) and the owners of both. The repository
holds their counts and checksums. Without the local lists the checker prints SKIP for the
invariants that need the names. It never reports them as passed. See README.md.

"Holds" means: holds for every entry of this manifest and its inventories, under the manifest's
provisional choices. It says nothing about the code.
"""
import argparse
import csv
import fnmatch
import hashlib
import io
import os
import pathlib
import subprocess
import sys

try:
    import tomllib
except ModuleNotFoundError:  # Python older than 3.11
    sys.exit("check_manifest.py needs Python 3.11 or later (tomllib)")

HERE = pathlib.Path(__file__).resolve().parent
LOCAL_ENV = "MUDCRAB_ARCH_LOCAL_DIR"
LOCAL_NAME = "architecture-manifest-local"
LOCAL_OVERLAY = "ownership.toml"
LOCAL_LISTS = ("papyrus_natives", "event_sources")
# Sections and keys that only the local overlay may hold.
LOCAL_SECTIONS = ("native_class", "unassigned_native_reason", "twins")
CLASSES = ("persistent", "derived", "transient")
VM = "scripting"
VM_HOST = "script-host"

INVARIANTS = [
    ("I1", "Every name resolves and is unique"),
    ("I2", "The crate graph is acyclic"),
    ("I3", "A dependency points to the same or a lower layer"),
    ("I4", "L2-to-L2 edges follow the direction table"),
    ("I5", "L0 crates never depend on Bevy, directly or transitively"),
    ("I6", "A dev-only crate is never a normal dependency"),
    ("I7", "No crate below L3 except script-host reaches `scripting`; no system names script-host"),
    ("I8", "Every state item has exactly one writer and exactly one state class"),
    ("I9", "Every persistent item has exactly one SaveContributor; no other item has one"),
    ("I10", "Save load order is acyclic"),
    ("I11", "save-importer writes only L0 record types and covers every retail global type"),
    ("I12", "Every Papyrus native has exactly one owner or is listed as unassigned"),
    ("I13", "Every event family has exactly one raiser or is listed as unassigned"),
    ("I14", "Every condition function has exactly one owner or is listed as unassigned"),
    ("I15", "A native and a condition that report one fact have one owner"),
    ("I16", "Every ownership duty has the crate dependency that it needs"),
    ("I17", "Requests, consumers, reads and ports follow the direction rules"),
    ("I18", "Feature providers default to parity"),
    ("I19", "Every conflict and decision is sound: a rejected shape breaks an invariant"),
]


class LocalDataError(Exception):
    """The local lists are named or partly present, but cannot be used."""


def default_local_dir(environ=os.environ):
    """Return (directory or None, named by the user). The default is in shared storage."""
    if environ.get(LOCAL_ENV):
        return pathlib.Path(environ[LOCAL_ENV]), True
    root = environ.get("MUDCRAB_WORKSPACE_ROOT")
    if not root:
        try:
            common = subprocess.run(["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
                                    cwd=HERE, capture_output=True, text=True, check=True).stdout.strip()
        except (OSError, subprocess.CalledProcessError):
            return None, False
        root = pathlib.Path(common).parent / ".mudcrab-local"
    return pathlib.Path(root) / "evidence" / LOCAL_NAME, False


def find_local(explicit=None):
    """The local list directory to use, or None. A directory that the user names must exist."""
    if explicit is not None:
        path, named = pathlib.Path(explicit), True
    else:
        path, named = default_local_dir()
    if path is not None and path.is_dir():
        return path
    if named:
        raise LocalDataError(f"the named local list directory does not exist: {path}")
    return None


def read_list(path):
    """Rows and SHA-256 of one inventory file."""
    data = path.read_bytes()
    rows = list(csv.DictReader(io.StringIO(data.decode("utf-8"), newline="")))
    return rows, hashlib.sha256(data).hexdigest()


def merge_overlay(manifest, overlay):
    """Put the local owners into the manifest. Public entries must not already hold them."""
    for section in LOCAL_SECTIONS:
        if section in overlay:
            manifest[section] = overlay[section]
    families = dict(overlay.get("event_families", {}))
    for entry in manifest.get("event", []):
        entry["families"] = families.pop(entry.get("id"), [])
    if families:
        raise LocalDataError(f"{LOCAL_OVERLAY} names unknown [[event]] ids: {', '.join(sorted(families))}")


def load(path, local=None):
    """Read the manifest and its inventories. `local` is the local list directory, or None."""
    path = pathlib.Path(path)
    with open(path, "rb") as handle:
        manifest = tomllib.load(handle)
    digests, inventory = {}, {}
    inventory["condition_functions"], digests["condition_functions"] = read_list(
        path.parent / "inventory" / "condition_functions.csv")
    committed = [s for s in LOCAL_SECTIONS if s in manifest]
    committed += ["event families"] if any("families" in e for e in manifest.get("event", [])) else []
    inventory["committed_local_sections"] = committed
    if local is not None:
        local = pathlib.Path(local)
        needed = [f"{name}.csv" for name in LOCAL_LISTS] + [LOCAL_OVERLAY]
        missing = [name for name in needed if not (local / name).is_file()]
        if missing:
            raise LocalDataError(f"local list directory {local} lacks: {', '.join(missing)}")
        for name in LOCAL_LISTS:
            inventory[name], digests[name] = read_list(local / f"{name}.csv")
        data = (local / LOCAL_OVERLAY).read_bytes()
        digests["local_ownership"] = hashlib.sha256(data).hexdigest()
        merge_overlay(manifest, tomllib.loads(data.decode("utf-8")))
    inventory["sha256"] = digests
    return manifest, inventory


class Model:
    """Indexed view of the manifest. Building it records I1 failures instead of raising."""

    def __init__(self, manifest, inventory):
        self.m = manifest
        self.inv = inventory
        self.fail = {key: [] for key, _ in INVARIANTS}
        self.counts = {}
        self.skipped = {}  # invariant -> (PART or SKIP, what was not checked)
        self.has_natives = "papyrus_natives" in inventory
        self.has_events = "event_sources" in inventory
        self.native_counts = manifest.get("native_counts", {})
        self.crates = {}
        for crate in manifest.get("crate", []):
            if not isinstance(crate.get("bevy_free"), bool):
                self.error("I1", f"crate `{crate['name']}` does not state bevy_free")
            if crate["name"] in self.crates:
                self.error("I1", f"crate `{crate['name']}` is declared twice")
            self.crates[crate["name"]] = crate
        self.tools = {c["name"]: c for c in manifest.get("tool_crate", [])}
        self.table = manifest.get("l2_direction", {})
        self.l2 = {n for n, c in self.crates.items() if c["layer"] == 2}
        self.deps = {n: self._deps(n) for n in self.crates}
        self.conflicts = {c["id"]: c for c in manifest.get("conflict", [])}
        registrar = manifest.get("registrar", {})
        self.native_registrar = registrar.get("natives", {})
        self.condition_registrar = registrar.get("conditions", {})
        self.states = {}
        self.natives = {}  # (class, function) -> owner, "unassigned" included
        self.conditions = {}  # name -> owner or "unassigned"
        self.events = {}  # family -> (raiser, entry, vm_sink); central sources only with local lists

    def error(self, key, text):
        self.fail[key].append(text)

    def layer(self, name):
        return self.crates[name]["layer"]

    def _deps(self, name):
        crate = self.crates[name]
        deps = list(crate.get("deps", []))
        if deps == ["*"]:
            return {n for n, c in self.crates.items() if n != name and not c.get("dev_only")}
        return set(deps) | set(self.table.get(name, []))

    def names(self, src, dst):
        return src == dst or dst in self.deps.get(src, set())

    def known(self, name, where):
        if name in self.crates:
            return True
        self.error("I1", f"{where} names unknown crate `{name}`")
        return False


def cycle_in(graph):
    """Return one cycle as a node list, or None. Depth-first search over every node."""
    state, stack = {}, []

    def visit(node):
        state[node] = 1
        stack.append(node)
        for nxt in sorted(graph.get(node, ())):
            if state.get(nxt) == 1:
                return stack[stack.index(nxt):] + [nxt]
            if nxt not in state:
                found = visit(nxt)
                if found:
                    return found
        stack.pop()
        state[node] = 2
        return None

    for node in sorted(graph):
        if node not in state:
            found = visit(node)
            if found:
                return found
    return None


def path_to(graph, start, goal):
    """Shortest dependency path from start to goal, or None."""
    frontier, seen = [[start]], {start}
    while frontier:
        path = frontier.pop(0)
        for nxt in sorted(graph.get(path[-1], ())):
            if nxt == goal:
                return path + [nxt]
            if nxt not in seen:
                seen.add(nxt)
                frontier.append(path + [nxt])
    return None


def edge_problems(model, src, dst):
    """Layer and direction-table problems of one edge."""
    problems = []
    if model.layer(dst) > model.layer(src):
        problems.append(("I3", f"`{src}` (L{model.layer(src)}) depends on `{dst}` (L{model.layer(dst)})"))
    if model.layer(src) == 2 and model.layer(dst) == 2 and dst not in model.table.get(src, []):
        problems.append(("I4", f"`{src}` -> `{dst}` is not in the direction table row of `{src}`"))
    return problems


def check_graph(model):
    edges = 0
    for name, deps in sorted(model.deps.items()):
        for dep in sorted(deps):
            if not model.known(dep, f"crate `{name}`"):
                continue
            edges += 1
            for key, text in edge_problems(model, name, dep):
                model.error(key, text)
            if model.crates[dep].get("dev_only"):
                model.error("I6", f"`{name}` has a normal dependency on dev-only `{dep}`")
    for name, tool in model.tools.items():
        for dep in tool.get("deps", []):
            if dep in model.tools:
                continue
            if model.known(dep, f"tool crate `{name}`") and model.layer(dep) > 0:
                model.error("I3", f"tool crate `{name}` depends on runtime crate `{dep}` above L0")
    cycle = cycle_in({n: set(t.get("deps", [])) & set(model.tools) for n, t in model.tools.items()})
    if cycle:
        model.error("I2", "tool crate cycle: " + " -> ".join(cycle))
    cycle = cycle_in(model.deps)
    if cycle:
        model.error("I2", "cycle: " + " -> ".join(cycle))
    for name, row in model.table.items():
        if name not in model.l2:
            model.error("I4", f"direction table row `{name}` is not an L2 crate")
        for dep in row:
            if dep not in model.l2:
                model.error("I4", f"direction table row `{name}` lists `{dep}`, which is not an L2 crate")
    for name in sorted(model.l2 - set(model.table)):
        model.error("I4", f"L2 crate `{name}` has no direction table row")
    for name in model.l2:
        declared = set(model.crates[name].get("deps", [])) & model.l2
        for dep in sorted(declared):
            model.error("I4", f"L2 crate `{name}` declares L2 dependency `{dep}` outside the table")
    cycle = cycle_in({k: set(v) for k, v in model.table.items()})
    if cycle:
        model.error("I4", "direction table cycle: " + " -> ".join(cycle))
    if "ui" in model.table:
        want = model.l2 - {"ui", VM_HOST}
        have = set(model.table["ui"])
        for name in sorted(want - have):
            model.error("I4", f"`ui` row misses `{name}`")
        for name in sorted(have - want):
            model.error("I4", f"`ui` row must not list `{name}`")
    for name, row in model.table.items():
        for banned in ("ui", VM_HOST):
            if banned in row:
                model.error("I4", f"row `{name}` names `{banned}`, which no L2 crate may name")
    model.counts["crates"] = len(model.crates)
    model.counts["edges"] = edges
    model.counts["ordered crate pairs examined"] = len(model.crates) * (len(model.crates) - 1)


def check_bevy(model):
    family = model.m.get("external", {}).get("bevy_family", [])
    for name, crate in sorted(model.crates.items()):
        if crate["layer"] != 0:
            continue
        if not crate.get("bevy_free"):
            model.error("I5", f"L0 crate `{name}` is not marked bevy_free")
        for external in crate.get("external", []):
            if any(fnmatch.fnmatch(external, pattern) for pattern in family):
                model.error("I5", f"L0 crate `{name}` names external crate `{external}`")
        for other, dependency in sorted(model.crates.items()):
            if dependency.get("bevy_free") or other == name:
                continue
            path = path_to(model.deps, name, other)
            if path:
                model.error("I5", f"L0 crate `{name}` reaches a Bevy crate: " + " -> ".join(path))


def check_script_isolation(model):
    for name, crate in sorted(model.crates.items()):
        layer = crate["layer"]
        if name != VM_HOST and layer in (1, 2) and VM in model.crates:
            path = path_to(model.deps, name, VM)
            if path:
                model.error("I7", f"`{name}` reaches `{VM}`: " + " -> ".join(path))
        if layer in (1, 2) and VM_HOST in model.deps[name]:
            model.error("I7", f"`{name}` names `{VM_HOST}`")


def check_state(model):
    for item in model.m.get("state", []):
        name = item["name"]
        if name in model.states:
            model.error("I8", f"`{name}` has two writers or two entries: "
                              f"`{model.states[name].get('writer')}` and `{item.get('writer')}`")
            continue
        model.states[name] = item
        writer = item.get("writer")
        if not isinstance(writer, str) or not writer:
            model.error("I8", f"`{name}` needs exactly one writer, found {writer!r}")
        elif model.known(writer, f"state `{name}`") and model.layer(writer) == 0:
            model.error("I8", f"`{name}` is written by L0 crate `{writer}`, which has no ECS state")
        if item.get("class") not in CLASSES:
            model.error("I8", f"`{name}` needs one state class of {CLASSES}, found {item.get('class')!r}")
    requested = {(r["to"], r["via"]) for r in model.m.get("request", [])}
    for name, item in model.states.items():
        if item.get("kind") == "request-resource" and (item["writer"], name) not in requested:
            model.error("I8", f"request resource `{name}` has no [[request]] entry")
    for item in model.m.get("passthrough", []) + model.m.get("unassigned_state", []):
        if item["name"] in model.states:
            model.error("I8", f"`{item['name']}` is both a state item and pass-through or unassigned")
    model.counts["state items"] = len(model.states)
    for value in CLASSES:
        model.counts[f"{value} items"] = sum(1 for i in model.states.values() if i.get("class") == value)


def check_save(model):
    contributors, owners, systems = model.m.get("save_contributor", []), {}, {}
    crates_seen = set()
    for entry in contributors:
        system, crate, records = entry["system"], entry["crate"], entry["records"]
        if system in systems:
            model.error("I9", f"SystemId `{system}` is used twice")
        systems[system] = entry
        if crate in crates_seen:
            model.error("I9", f"crate `{crate}` has two SaveContributors")
        crates_seen.add(crate)
        if not (model.known(crate, system) and model.known(records, system)):
            continue
        if model.layer(records) != 0 or not model.crates[records].get("bevy_free"):
            model.error("I11", f"records of `{system}` live in `{records}`, which is not an L0 Bevy-free crate")
        for need in ("save-core", records):
            if not model.names(crate, need):
                model.error("I16", f"`{crate}` is a SaveContributor and lacks a dependency on `{need}`")
        for item in entry["items"]:
            owners.setdefault(item, []).append(system)
            state = model.states.get(item)
            if state is None:
                model.error("I9", f"`{system}` saves unknown item `{item}`")
            elif state.get("class") != "persistent":
                model.error("I9", f"`{system}` saves `{item}`, which is {state.get('class')}")
            elif state.get("writer") != crate:
                model.error("I9", f"`{system}` ({crate}) saves `{item}`, which `{state.get('writer')}` writes")
    for name, state in model.states.items():
        if state.get("class") != "persistent":
            continue
        found = owners.get(name, [])
        if len(found) != 1:
            model.error("I9", f"persistent `{name}` has {len(found)} SaveContributors: {found}")
    graph = {}
    for system, entry in systems.items():
        graph[system] = set(entry.get("depends_on", []))
        for other in graph[system] - set(systems):
            model.error("I10", f"`{system}` depends on unknown system `{other}`")
    cycle = cycle_in(graph)
    if cycle:
        model.error("I10", "load order cycle: " + " -> ".join(cycle))
    model.counts["save contributors"] = len(contributors)

    importer = model.m.get("importer", {})
    crate = importer.get("crate")
    if not model.known(crate, "[importer]"):
        return
    if model.layer(crate) != 0:
        model.error("I11", f"`{crate}` is not L0")
    for dep in sorted(model.deps[crate]):
        if dep in model.crates and model.layer(dep) != 0:
            model.error("I11", f"`{crate}` depends on `{dep}` (L{model.layer(dep)}); it can write only L0 types")
    writes = set(importer.get("writes", []))
    for record in sorted(writes):
        if model.known(record, "[importer] writes"):
            if model.layer(record) != 0:
                model.error("I11", f"`{crate}` writes types of `{record}` (L{model.layer(record)})")
            if not model.names(crate, record):
                model.error("I16", f"`{crate}` writes `{record}` and lacks the dependency")
    seen = {}
    for entry in model.m.get("ess_global", []):
        if entry["type"] in seen:
            model.error("I11", f"retail global type {entry['type']} is mapped twice")
        seen[entry["type"]] = entry
        if bool(entry.get("items")) == bool(entry.get("skip")):
            model.error("I11", f"retail global type {entry['type']} needs `items` or `skip`, not both")
        for item in entry.get("items", []):
            holders = [e for e in contributors if item in e["items"]]
            if not holders:
                model.error("I11", f"retail global type {entry['type']} maps to `{item}`, which no contributor saves")
            elif holders[0]["records"] not in writes:
                model.error("I11", f"type {entry['type']} writes `{item}`, but `{holders[0]['records']}` "
                                   "is not in the importer's writes")
    expected = set(range(0, 9)) | set(range(100, 115)) | set(range(1000, 1006))
    for number in sorted(expected - set(seen)):
        model.error("I11", f"retail global type {number} has no mapping")
    for number in sorted(set(seen) - expected):
        model.error("I11", f"retail global type {number} is not a known type")
    model.counts["retail global types"] = len(seen)


def exclusive(model, key, universe, assignments, label):
    """Every universe member is assigned exactly once, and nothing outside it is assigned."""
    result = {}
    for member, owner in assignments:
        if member not in universe:
            model.error(key, f"{label} `{member}` assigned to `{owner}` is not in the inventory")
        elif member in result:
            model.error(key, f"{label} `{member}` has two owners: `{result[member]}` and `{owner}`")
        else:
            result[member] = owner
    for member in sorted(universe - set(result)):
        model.error(key, f"{label} `{member}` has no owner and is not listed as unassigned")
    return result


def check_inventory(model):
    """Committed counts and checksums. Lists that are present must match them exactly."""
    for section in model.inv.get("committed_local_sections", []):
        model.error("I1", f"the committed manifest holds `{section}`; names from a converted pack or "
                          "a copyleft source belong in the local overlay")
    counts = model.m.get("inventory", {})
    sums = model.m.get("inventory_sha256", {})
    names = ("condition_functions",) + LOCAL_LISTS
    for name in names:
        if not isinstance(counts.get(name), int):
            model.error("I1", f"[inventory] has no count for {name}")
    for name in names + ("local_ownership",):
        if not sums.get(name):
            model.error("I1", f"[inventory_sha256] has no checksum for {name}")
    for name in names:
        if name not in model.inv:
            continue
        actual = len(model.inv[name])
        if actual != counts.get(name):
            model.error("I1", f"inventory {name} has {actual} rows, manifest expects {counts.get(name)}")
    for name, digest in model.inv.get("sha256", {}).items():
        if digest != sums.get(name):
            model.error("I1", f"{name} has checksum {digest}, manifest expects {sums.get(name)}")
    absent = [name for name in LOCAL_LISTS if name not in model.inv]
    if absent:
        model.skipped["I1"] = ("PART", f"rows and checksums of {', '.join(absent)} and of the local overlay")


def check_native_counts(model):
    """The committed per-owner counts. They need no names."""
    total = 0
    for owner, count in sorted(model.native_counts.items()):
        if not isinstance(count, int) or count < 1:
            model.error("I12", f"[native_counts] `{owner}` needs a positive count, found {count!r}")
            continue
        total += count
        if owner == "unassigned" or not model.known(owner, "[native_counts]"):
            continue
        if model.layer(owner) not in (1, 2, 3):
            model.error("I12", f"[native_counts] owner `{owner}` is an L{model.layer(owner)} crate")
    expected = model.m.get("inventory", {}).get("papyrus_natives")
    if total != expected:
        model.error("I12", f"[native_counts] add up to {total}, [inventory] says {expected}")
    model.counts["natives"] = expected
    model.counts["natives unassigned"] = model.native_counts.get("unassigned", 0)


def check_natives(model):
    check_native_counts(model)
    if not model.has_natives:
        model.skipped["I12"] = ("PART", "which owner each native has; only the committed per-owner counts are checked")
        return
    inventory = {}
    for row in model.inv["papyrus_natives"]:
        inventory.setdefault(row["class"], []).append(row["function"])
    universe = {f"{c}.{f}" for c, fs in inventory.items() for f in fs}
    if len({u.lower() for u in universe}) != len(universe):
        model.error("I12", "two natives differ only in ASCII case")
    assignments, classes = [], set()
    for entry in model.m.get("native_class", []):
        cls = entry["class"]
        if cls in classes:
            model.error("I12", f"class `{cls}` is declared twice")
        classes.add(cls)
        if cls not in inventory:
            model.error("I12", f"class `{cls}` has no natives in the inventory")
            continue
        split = {}
        for owner, functions in entry.get("split", {}).items():
            for function in functions:
                assignments.append((f"{cls}.{function}", owner))
                split[function] = owner
        assignments += [(f"{cls}.{f}", entry["owner"]) for f in inventory[cls] if f not in split]
    model.natives = exclusive(model, "I12", universe, assignments, "native")
    reasons = {r["class"] for r in model.m.get("unassigned_native_reason", [])}
    for native, owner in sorted(model.natives.items()):
        cls = native.split(".")[0]
        if owner == "unassigned":
            if cls not in reasons:
                model.error("I12", f"`{native}` is unassigned and class `{cls}` gives no reason")
            continue
        if not model.known(owner, f"native `{native}`"):
            continue
        if model.layer(owner) not in (1, 2, 3):
            model.error("I12", f"native `{native}` is owned by L{model.layer(owner)} crate `{owner}`")
    actual = {}
    for owner in model.natives.values():
        actual[owner] = actual.get(owner, 0) + 1
    for owner in sorted(set(actual) | set(model.native_counts)):
        if actual.get(owner, 0) != model.native_counts.get(owner, 0):
            model.error("I12", f"`{owner}` owns {actual.get(owner, 0)} natives in the local overlay, "
                               f"[native_counts] says {model.native_counts.get(owner, 0)}")
    summary = model.m.get("native_summary", {})
    if len(inventory) != summary.get("classes"):
        model.error("I12", f"the list has {len(inventory)} classes, [native_summary] says {summary.get('classes')}")


def check_events(model):
    """Public duties come from the counts of each [[event]]. Source names need the local list."""
    ids, total, script_total, public = set(), 0, 0, []
    for entry in model.m.get("event", []):
        ident = entry.get("id")
        if not ident or ident in ids:
            model.error("I13", f"[[event]] needs a unique id, found {ident!r}")
        ids.add(ident)
        sources, scripts = entry.get("sources"), entry.get("script_sources")
        if not (isinstance(sources, int) and isinstance(scripts, int) and 0 <= scripts <= sources and sources):
            model.error("I13", f"[[event]] `{ident}` needs sources >= 1 and 0 <= script_sources <= sources")
            continue
        total += sources
        script_total += scripts
        public.append((f"[[event]] `{ident}`", entry["raiser"], entry, scripts > 0))
    unnamed = sum(entry.get("sources", 0) for entry in model.m.get("unassigned_event", []))
    if model.has_events:
        unnamed = sum(len(entry["families"]) for entry in model.m.get("unassigned_event", []))
    expected = model.m.get("inventory", {}).get("event_sources")
    if total + unnamed != expected:
        model.error("I13", f"[[event]] counts add up to {total + unnamed}, [inventory] says {expected}")

    extras = {}
    for entry in model.m.get("extra_event", []):
        family = entry["family"]
        if family in extras:
            model.error("I13", f"event family `{family}` is declared twice")
        extras[family] = entry
        public.append((f"event `{family}`", entry["raiser"], entry, entry.get("vm_sink", False)))

    if model.has_events:
        universe = {r["source"] for r in model.inv["event_sources"]}
        vm_sinks = {r["source"] for r in model.inv["event_sources"] if r["vm_sink"] == "true"}
        assignments, entries = [], {}
        for entry in model.m.get("event", []):
            families = entry.get("families", [])
            if len(families) != entry.get("sources"):
                model.error("I13", f"[[event]] `{entry.get('id')}` has {len(families)} names, "
                                   f"sources says {entry.get('sources')}")
            scripts = sum(1 for family in families if family in vm_sinks)
            if scripts != entry.get("script_sources"):
                model.error("I13", f"[[event]] `{entry.get('id')}` has {scripts} script sources, "
                                   f"script_sources says {entry.get('script_sources')}")
            for family in families:
                assignments.append((family, entry["raiser"]))
                entries[family] = entry
        for entry in model.m.get("unassigned_event", []):
            assignments += [(family, "unassigned") for family in entry["families"]]
        owners = exclusive(model, "I13", universe, assignments, "event source")
        for family, owner in owners.items():
            model.events[family] = (owner, entries.get(family, {}), family in vm_sinks)
    else:
        model.skipped["I13"] = ("PART", "which sources each raiser has; only the committed counts and the "
                                        "extra families are checked")
    for family, entry in extras.items():
        if family in model.events:
            model.error("I13", f"event family `{family}` is declared twice")
        model.events[family] = (entry["raiser"], entry, entry.get("vm_sink", False))

    for label, raiser, entry, vm_sink in public:
        if raiser == "unassigned" or not model.known(raiser, label):
            continue
        if vm_sink:
            registrar = model.native_registrar.get(raiser, raiser)
            for need in ("script-registry", "script-api"):
                if registrar in model.crates and not model.names(registrar, need):
                    model.error("I16", f"`{registrar}` raises a script event ({label}) and lacks `{need}`")
        for consumer in entry.get("consumers", []):
            if model.known(consumer, label) and not model.names(consumer, raiser):
                model.error("I17", f"consumer `{consumer}` of {label} cannot name raiser `{raiser}`")
        if entry.get("type_in") and not model.names(raiser, entry["type_in"]):
            model.error("I17", f"raiser `{raiser}` of {label} cannot name type crate `{entry['type_in']}`")
    model.counts["event families"] = total + unnamed + len(extras)
    model.counts["event families unassigned"] = unnamed + sum(1 for e in extras.values() if e["raiser"] == "unassigned")


def check_conditions(model):
    universe = {r["name"] for r in model.inv["condition_functions"]}
    if len(universe) != len(model.inv["condition_functions"]):
        model.error("I14", "the condition inventory repeats a name")
    assignments, groups = [], set()
    for group in model.m.get("condition_group", []):
        if group["group"] in groups:
            model.error("I14", f"condition group `{group['group']}` is declared twice")
        groups.add(group["group"])
        owner = group["owner"]
        assignments += [(f, owner) for f in group["functions"]]
        if not model.known(owner, f"condition group `{group['group']}`"):
            continue
        for read in group.get("reads", []):
            if model.known(read, f"condition group `{group['group']}`") and not model.names(owner, read):
                model.error("I17", f"condition group `{group['group']}`: owner `{owner}` cannot name `{read}`")
    for group in model.m.get("condition_unassigned", []):
        if not group.get("reason"):
            model.error("I14", "an unassigned condition list has no reason")
        assignments += [(f, "unassigned") for f in group["functions"]]
    model.conditions = exclusive(model, "I14", universe, assignments, "condition function")
    model.counts["condition functions"] = len(universe)
    model.counts["condition functions unassigned"] = sum(1 for o in model.conditions.values() if o == "unassigned")


def check_twins(model):
    expected = model.m.get("native_summary", {}).get("condition_twin_pairs")
    model.counts["twin pairs"] = expected
    if not model.has_natives:
        model.skipped["I15"] = ("SKIP", "the native and condition pairs; they are in the local overlay")
        return
    pairs = model.m.get("twins", {}).get("pairs", [])
    for condition, native in pairs:
        if condition not in model.conditions or native not in model.natives:
            model.error("I15", f"twin ({condition}, {native}) names an unknown entry")
        elif model.conditions[condition] != model.natives[native]:
            model.error("I15", f"condition `{condition}` is owned by `{model.conditions[condition]}`, "
                               f"native `{native}` by `{model.natives[native]}`")
    if len(pairs) != expected:
        model.error("I15", f"the overlay has {len(pairs)} twin pairs, [native_summary] says {expected}")


def registrars(model):
    # The committed counts name every native owner, so this duty needs no local list.
    natives = {model.native_registrar.get(o, o) for o in model.native_counts if o != "unassigned"}
    conditions = {model.condition_registrar.get(o, o) for o in model.conditions.values()
                  if o not in ("unassigned", "conditions")}
    return natives, conditions


def check_duties(model):
    natives, conditions = registrars(model)
    for crate in sorted(natives & set(model.crates)):
        for need in ("script-registry", "script-api"):
            if not model.names(crate, need):
                model.error("I16", f"`{crate}` registers natives and lacks `{need}`")
    for crate in sorted(conditions & set(model.crates)):
        if not model.names(crate, "conditions"):
            model.error("I16", f"`{crate}` registers condition facts and lacks `conditions`")
    for table, label in ((model.native_registrar, "natives"), (model.condition_registrar, "conditions")):
        for owner, registrar in table.items():
            if model.known(owner, "[registrar]") and model.known(registrar, "[registrar]"):
                if not model.names(registrar, owner) and not model.names(registrar, "world-data"):
                    model.error("I16", f"{label}: registrar `{registrar}` cannot reach `{owner}`")


def check_requests(model):
    open_needs = 0
    for request in model.m.get("request", []):
        src, dst = request["from"], request["to"]
        if model.known(src, "[[request]]") and model.known(dst, "[[request]]") and not model.names(src, dst):
            model.error("I17", f"`{src}` sends `{request['via']}` to `{dst}` but cannot name it")
    for need in model.m.get("need", []):
        src, dst = need["from"], need["to"]
        if not (model.known(src, "[[need]]") and model.known(dst, "[[need]]")):
            continue
        met = model.names(src, dst)
        if need.get("open"):
            open_needs += 1
            if met:
                model.error("I17", f"need `{src}` -> `{dst}` is marked open but the manifest allows it")
            if need.get("conflict") not in model.conflicts:
                model.error("I17", f"open need `{src}` -> `{dst}` has no conflict entry")
        elif not met:
            model.error("I17", f"need `{src}` -> `{dst}` is not allowed: {need['why']}")
    natives, conditions = registrars(model)
    dynamic = {"@contributors": {e["crate"] for e in model.m.get("save_contributor", [])},
               "@native-registrars": natives, "@condition-registrars": conditions}
    for point in model.m.get("provider_point", []):
        target = point["defined_in"]
        if not model.known(target, f"provider point `{point['name']}`"):
            continue
        for implementer in point["implementers"]:
            for crate in sorted(dynamic.get(implementer, {implementer})):
                if model.known(crate, f"provider point `{point['name']}`") and not model.names(crate, target):
                    model.error("I17", f"`{crate}` implements `{point['name']}` but cannot name `{target}`")
        if point.get("kind") == "feature" and point.get("default") != "Skyrim":
            model.error("I18", f"feature provider `{point['name']}` defaults to {point.get('default')!r}")
    model.counts["requests"] = len(model.m.get("request", []))
    model.counts["open needs"] = open_needs
    model.counts["provider points"] = len(model.m.get("provider_point", []))


def check_conflicts(model):
    """Add each rejected shape to the graph and demand a counterexample."""
    witnesses = {}
    used = set()

    proposed = set()

    def walk(value):
        if isinstance(value, dict):
            if "conflict" in value:
                used.add(value["conflict"])
            if "proposal" in value:
                proposed.add(value["proposal"])
                if not value.get("provisional"):
                    model.error("I19", f"an entry of proposal `{value['proposal']}` is not marked provisional: "
                                       f"{value.get('name') or value.get('class') or value.get('system') or value.get('raiser') or value.get('group')}")
            for inner in value.values():
                walk(inner)
        elif isinstance(value, list):
            for inner in value:
                walk(inner)

    walk({k: v for k, v in model.m.items() if k not in ("conflict", "proposal")})
    for ident in sorted(used - set(model.conflicts)):
        model.error("I19", f"entries cite unknown conflict `{ident}`")
    for ident in sorted(used & set(model.conflicts)):
        if model.conflicts[ident].get("status") == "resolved":
            model.error("I19", f"entries still depend on resolved conflict `{ident}`")
    proposals = [p["id"] for p in model.m.get("proposal", [])]
    if len(proposals) != len(set(proposals)):
        model.error("I19", "a proposal id is used twice")
    for ident in sorted(proposed - set(proposals)):
        model.error("I19", f"entries cite unknown proposal `{ident}`")
    for ident in sorted(set(proposals) - proposed):
        model.error("I19", f"proposal `{ident}` marks no entry")
    for ident, conflict in model.conflicts.items():
        status = conflict.get("status", "open")
        if status not in ("open", "resolved"):
            model.error("I19", f"{ident}: unknown status `{status}`")
        if status == "resolved" and not conflict.get("decision"):
            model.error("I19", f"{ident}: resolved without a decision text")
    ids = [c["id"] for c in model.m.get("conflict", [])]
    if len(ids) != len(set(ids)):
        model.error("I19", "a conflict id is used twice")
    for ident, conflict in model.conflicts.items():
        found = []
        graph = {name: set(deps) for name, deps in model.deps.items()}
        for src, dst in conflict.get("without_edges", []):
            graph.get(src, set()).discard(dst)
        for src, dst in conflict.get("rejected_edges", []):
            if not (model.known(src, ident) and model.known(dst, ident)):
                continue
            problems = [text for _, text in edge_problems(model, src, dst)]
            back = path_to(graph, dst, src)
            if back:
                problems.append("cycle: " + " -> ".join([src] + back))
            present = dst in model.deps[src]
            if present:
                problems = []
            if problems:
                found.append(f"add {src} -> {dst}: " + "; ".join(problems))
            elif present and conflict.get("status") == "resolved":
                model.error("I19", f"{ident}: the manifest has `{src}` -> `{dst}`, which the decision rejects")
            else:
                model.error("I19", f"{ident}: adding `{src}` -> `{dst}` breaks nothing; the conflict is stale")
        witnesses[ident] = found
    model.counts["conflicts open"] = len(open_conflicts(model))
    model.counts["conflicts resolved"] = len(model.conflicts) - len(open_conflicts(model))
    model.counts["proposals awaiting review"] = len(proposals)
    return witnesses


def open_conflicts(model):
    return [i for i, c in model.conflicts.items() if c.get("status", "open") != "resolved"]


def number(ident):
    return int(ident[1:])


def run(manifest, inventory):
    model = Model(manifest, inventory)
    check_inventory(model)
    check_graph(model)
    # Later checks index crates by name. Stop here if a name is unknown.
    if any("unknown crate" in text for text in model.fail["I1"]):
        for key, _ in INVARIANTS:
            if key not in ("I1", "I2", "I3", "I4", "I6"):  # only check_graph ran
                model.skipped[key] = ("SKIP", "not run: an unknown crate name stops the checker")
        return model, {}
    check_bevy(model)
    check_script_isolation(model)
    check_state(model)
    check_save(model)
    check_natives(model)
    check_events(model)
    check_conditions(model)
    check_twins(model)
    check_duties(model)
    check_requests(model)
    return model, check_conflicts(model)


def report(model, witnesses, out=print):
    out("Invariants")
    for key, title in INVARIANTS:
        failures = model.fail[key]
        state = "FAIL" if failures else model.skipped[key][0] if key in model.skipped else "PASS"
        out(f"  {state} {key:<4} {title}")
        for text in failures:
            out(f"         counterexample: {text}")
        if key in model.skipped:
            out(f"         not checked: {model.skipped[key][1]}")
    out("")
    out("Coverage")
    for name, value in model.counts.items():
        out(f"  {name}: {value}")
    provisional = sum(1 for k in ("crate", "state", "native_class", "condition_group", "event", "save_contributor")
                      for e in model.m.get(k, []) if e.get("provisional"))
    out(f"  entries marked provisional: {provisional}")
    out("")
    opened = open_conflicts(model)
    for title, wanted in (("Open conflicts (manifest choice is not approved)", True),
                          ("Resolved conflicts (lead decisions; the rejected shapes stay guarded)", False)):
        out(title)
        chosen = sorted((i for i in model.conflicts if (i in opened) is wanted), key=number)
        if not chosen:
            out("  none")
        for ident in chosen:
            conflict = model.conflicts[ident]
            out(f"  {ident} {conflict['title'].replace('`', '')}")
            for line in witnesses.get(ident, []):
                out(f"       witness: {line}")
            if wanted and not conflict.get("rejected_edges"):
                out("       witness: none (a source conflict that a graph check cannot decide)")
        out("")
    out("Proposals awaiting lead review (provisional)")
    for item in model.m.get("proposal", []):
        out(f"  {item['id']} {item['title']}")
    out("")
    out("Unassigned (visible gaps, not invariant failures)")
    for entry in model.m.get("unassigned_state", []):
        out(f"  persistent state: {entry['name']}")
    if not model.m.get("unassigned_state"):
        out("  persistent state: none")
    sources = sorted(f for f, (r, _, _) in model.events.items() if r == "unassigned")
    count = model.counts.get("event families unassigned", 0)
    out(f"  event sources ({count}): {', '.join(sources) or ('names are local' if count else 'none')}")
    for label, table, count in (("native", model.natives, model.counts.get("natives unassigned", 0)),
                                ("condition function", model.conditions,
                                 model.counts.get("condition functions unassigned", 0))):
        names = sorted(n for n, o in table.items() if o == "unassigned")
        out(f"  {label}s ({count}): {', '.join(names) or ('names are local' if count else 'none')}")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--manifest", default=HERE / "architecture.toml")
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--local", help=f"local list directory (default: ${LOCAL_ENV}, then shared storage)")
    source.add_argument("--public-only", action="store_true", help="ignore the local lists, as CI does")
    parser.add_argument("--require-local", action="store_true", help="fail if the local lists are absent")
    parser.add_argument("--strict", action="store_true",
                        help="fail on open conflicts, unassigned items and unchecked invariants")
    args = parser.parse_args(argv)
    try:
        local = None if args.public_only else find_local(args.local)
        if local is None and args.require_local:
            raise LocalDataError("--require-local: no local list directory was found")
        model, witnesses = run(*load(args.manifest, local))
    except LocalDataError as error:
        print(f"RESULT: FAIL (local lists): {error}")
        return 1
    if local is None:
        where = "ignored (--public-only)" if args.public_only else (
            f"absent (looked in {default_local_dir()[0] or 'no directory: git is not available'})")
        print(f"Local lists: {where}. Native ownership and event source names are NOT checked.")
        if os.environ.get("GITHUB_ACTIONS") == "true":
            print("::notice::architecture manifest: native ownership and event source names are not "
                  "checked in CI; the lists are not committed")
    else:
        print(f"Local lists: {local}")
    print("")
    report(model, witnesses)
    failed = [key for key, _ in INVARIANTS if model.fail[key]]
    opened = len(open_conflicts(model))
    gaps = opened + len(model.m.get("unassigned_state", []))
    gaps += model.counts.get("natives unassigned", 0) + model.counts.get("condition functions unassigned", 0)
    gaps += model.counts.get("event families unassigned", 0)
    print("")
    if failed:
        print(f"RESULT: FAIL ({', '.join(failed)})")
        return 1
    unchecked = "".join(
        f"; {label}: {', '.join(keys)}" for state, label in (("PART", "checked in part"), ("SKIP", "NOT checked"))
        if (keys := [k for k, _ in INVARIANTS if model.skipped.get(k, ("",))[0] == state]))
    held = len(INVARIANTS) - len(model.skipped)
    print(f"RESULT: PASS, {held} invariants hold under the manifest's provisional choices{unchecked}; "
          f"{opened} conflicts open; {gaps - opened} items unassigned; "
          f"{len(model.m.get('proposal', []))} proposals await review")
    return 2 if args.strict and (gaps or model.skipped) else 0


if __name__ == "__main__":
    sys.exit(main())
