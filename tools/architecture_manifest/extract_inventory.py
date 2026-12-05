#!/usr/bin/env python3
"""Regenerate the inventory lists from read-only sources. Needs only the standard library.

  python3 -I extract_inventory.py [--conditions [conditions.rs]]
                                  [--pack-scripts <pack>/scripts]
                                  [--commonlib <commonlib>/include/RE/S]
                                  [--local DIR]

The lists are the external facts that check_manifest.py must cover:
  - condition_functions.csv  every row of the decoded condition function table of the converter.
                             Committed, in inventory/.
  - papyrus_natives.csv      every native function declared by the scripts of a converted pack.
                             NOT committed. Written to the local list directory.
  - event_sources.csv        every source of ScriptEventSourceHolder, and whether SkyrimVM sinks it.
                             The pinned header tree is copyleft. NOT committed. Written to the
                             local list directory.

Each run prints the row count and the SHA-256. If a list changes, update [inventory],
[inventory_sha256] and the counts in architecture.toml in the same change.
"""
import argparse
import csv
import hashlib
import importlib.util
import io
import pathlib
import re
import sys

HERE = pathlib.Path(__file__).resolve().parent
CONDITIONS = HERE.parents[1] / "crates/converter/src/records/deciders/conditions.rs"


def render(header, rows):
    out = io.StringIO()
    writer = csv.writer(out, lineterminator="\n")
    writer.writerow(header)
    writer.writerows(rows)
    return out.getvalue().encode("utf-8")


def write(directory, name, header, rows):
    directory.mkdir(parents=True, exist_ok=True)
    data = render(header, rows)
    (directory / name).write_bytes(data)
    print(f"{name}: {len(rows)} rows sha256 {hashlib.sha256(data).hexdigest()}")


def conditions(source):
    text = pathlib.Path(source).read_text(encoding="utf-8")
    body = text.split("FUNCTION_PARAMETERS: &[(u16, &str, &str)] = &[", 1)[1].split("\n];", 1)[0]
    pattern = re.compile(r'\((\d+), "(\w+)", "(\w+)"\),\s*// (\S+)')
    rows = [(m[1], m[4], m[2], m[3]) for m in pattern.finditer(body)]
    declared = len(re.findall(r"^\s*\(\d+,", body, re.M))
    if not rows or declared != len(rows):
        sys.exit(f"parsed {len(rows)} of {declared} condition rows")
    return ["index", "name", "param1", "param2"], rows


def natives(scripts):
    rows = []
    for path in sorted(pathlib.Path(scripts).glob("*.luau")):
        text = path.read_text(encoding="utf-8", errors="replace")
        if "__rt:native(" not in text:
            continue
        name = re.search(r'^Script\.__name = "([^"]*)"', text, re.M)[1]
        parent = re.search(r'^Script\.__parent = "([^"]*)"', text, re.M)[1]
        for function in sorted(set(re.findall(r'__rt:native\(\w+, "([^"]+)"', text)), key=str.lower):
            rows.append((name, parent, function))
    if not rows:
        sys.exit(f"no native declarations found under {scripts}")
    rows.sort(key=lambda r: (r[0].lower(), r[2].lower()))
    return ["class", "parent", "function"], rows


def events(headers):
    root = pathlib.Path(headers)
    holder = (root / "ScriptEventSourceHolder.h").read_text(encoding="utf-8")
    holder = holder.split("class ScriptEventSourceHolder", 1)[1].split("GetSingleton", 1)[0]
    sources = list(dict.fromkeys(re.findall(r"BSTEventSource<([A-Za-z_:]+)>", holder)))
    if not sources:
        sys.exit(f"no event sources found under {headers}")
    vm = (root / "SkyrimVM.h").read_text(encoding="utf-8")
    vm = re.split(r"^\tclass SkyrimVM", vm, flags=re.M)[1].split("RTTI", 1)[0]
    sinks = set(re.findall(r"BSTEventSink<([A-Za-z_:]+)>", vm))
    return ["source", "vm_sink"], [(s, str(s in sinks).lower()) for s in sources]


def local_directory(explicit):
    if explicit:
        return pathlib.Path(explicit)
    spec = importlib.util.spec_from_file_location("check_manifest", HERE / "check_manifest.py")
    checker = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(checker)
    path = checker.default_local_dir()[0]
    if path is None:
        sys.exit("no local list directory: pass --local DIR")
    return path


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--conditions", nargs="?", const=CONDITIONS, help="converter condition table")
    parser.add_argument("--pack-scripts", help="the scripts directory of a converted pack (read only)")
    parser.add_argument("--commonlib", help="the include/RE/S directory of the header tree (read only)")
    parser.add_argument("--local", help="local list directory (default: as check_manifest.py)")
    args = parser.parse_args(argv)
    if not (args.conditions or args.pack_scripts or args.commonlib):
        parser.error("name at least one source")
    if args.conditions:
        write(HERE / "inventory", "condition_functions.csv", *conditions(args.conditions))
    if args.pack_scripts:
        write(local_directory(args.local), "papyrus_natives.csv", *natives(args.pack_scripts))
    if args.commonlib:
        write(local_directory(args.local), "event_sources.csv", *events(args.commonlib))


if __name__ == "__main__":
    main()
