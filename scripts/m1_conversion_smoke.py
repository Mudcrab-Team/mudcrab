#!/usr/bin/env python3
"""Exercise M1 conversion and inspection with generated content and built binaries."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time


SOURCE_TEXTURE = "textures/generated_color.dds"
PACK_TEXTURE = "textures/generated_color.ktx2"
PACK_MESH = "meshes/generated.glb"
BROKEN_INPUT = "textures/m1_broken.dds"
# The generated IDs in crates/dummy-content/src/esm.rs.
EXTERIOR_WORLD = "1"
INTERIOR_CELL = "0x10000"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read_report(path):
    report = json.loads(path.read_text(encoding="utf-8"))
    require(isinstance(report, dict), f"expected a JSON object in {path}")
    return report


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def smoke(bin_dir, output, timeout):
    suffix = ".exe" if os.name == "nt" else ""
    binaries = {name: bin_dir / (name + suffix)
                for name in ("dummy-content", "converter", "world-inspect")}
    for path in binaries.values():
        require(path.is_file(), f"missing built binary {path}")

    # Keep previous runs intact and generate every input inside this run's directory.
    output.mkdir(parents=True, exist_ok=False)
    stages = {}

    def run(stage, binary, *args, expected=0):
        log = output / f"{stage}.log"
        command = [str(binaries[binary]), *(str(arg) for arg in args)]
        started = time.monotonic()
        with log.open("wb") as stream:
            result = subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT, timeout=timeout)
        require(result.returncode == expected,
                f"{stage} exited {result.returncode}, expected {expected}. See {log}")
        stages[stage] = {"seconds": round(time.monotonic() - started, 3), "log": log.name}

    def convert(stage, data, pack, expected=0):
        receipt = output / f"{stage}.json"
        run(stage, "converter", data, pack, "--texture-encoder", "cpu", "--lod-encoder", "cpu",
            "--report-json", receipt, expected=expected)
        report = read_report(receipt)
        manifest = read_report(pack / "conversion-manifest.json")
        complete = expected == 0
        require(report.get("complete") is complete and manifest.get("complete") is complete,
                f"{stage} report and manifest must both match exit status")
        if complete:
            require(read_report(pack / "integration-report.json").get("passed") is True,
                    f"{stage} failed asset integration")
        stages[stage].update(report=receipt.name, converted=report["converted"],
                             cache_hits=report["cache_hits"],
                             database_cache_hit=report["database_cache_hit"])
        return report, manifest

    def inspect(stage, pack, *selection, interior=False):
        receipt = output / f"{stage}.json"
        run(f"{stage}-check", "converter", "check", pack, "--full")
        run(stage, "world-inspect", pack, *selection, "--output", receipt)
        report = read_report(receipt)
        require(report["converter_manifest"]["passed"] and report["integration_report"]["passed"],
                f"{stage} could not verify the pack contracts")
        summary = report["summary"]
        require(summary["references"] > 0 and summary["ready_models"] > 0,
                f"{stage} has no usable placements")
        require(not any(summary[key] for key in ("references_without_model", "missing_models",
                                                 "invalid_models", "missing_texture_uris")),
                f"{stage} has unresolved model or texture references")
        if interior:
            require(report.get("interior_cell"), f"{stage} did not find the generated interior")
        else:
            cells = report["cells"]
            require(summary["found_cells"] == len(cells) == 9
                    and all(cell["terrain"] for cell in cells),
                    f"{stage} did not find the generated 3×3 terrain grid")
        stages[stage]["report"] = receipt.name

    exterior_data, exterior_pack = output / "exterior-data", output / "exterior-pack"
    run("generate-exterior", "dummy-content", "gen", exterior_data)
    cold, _ = convert("cold", exterior_data, exterior_pack)
    original_texture = digest(exterior_pack / PACK_TEXTURE)
    original_mesh = digest(exterior_pack / PACK_MESH)
    warm, _ = convert("warm", exterior_data, exterior_pack)
    require(warm["converted"] == 0 and warm["cache_hits"] > cold["cache_hits"]
            and warm["database_cache_hit"],
            "unchanged conversion did not reuse the asset and world caches")
    require(digest(exterior_pack / PACK_TEXTURE) == original_texture
            and digest(exterior_pack / PACK_MESH) == original_mesh,
            "unchanged conversion altered the published texture or mesh")

    replacement = output / "replacement"
    run("generate-replacement", "dummy-content", "gen", replacement, "--formats", "dds", "--seed", "1")
    require(digest(replacement / SOURCE_TEXTURE) != digest(exterior_data / SOURCE_TEXTURE),
            "replacement fixture must change the source texture")
    shutil.copyfile(replacement / SOURCE_TEXTURE, exterior_data / SOURCE_TEXTURE)
    changed, _ = convert("changed", exterior_data, exterior_pack)
    require(changed["converted"] == 1 and changed["cache_hits"] + 1 == warm["cache_hits"]
            and changed["database_cache_hit"],
            "single texture change did not invalidate exactly one asset")
    require(digest(exterior_pack / PACK_TEXTURE) != original_texture
            and digest(exterior_pack / PACK_MESH) == original_mesh,
            "single texture change did not refresh the expected output alone")
    inspect("inspect-exterior", exterior_pack, EXTERIOR_WORLD, "0", "0", "--radius", "1")

    interior_data, interior_pack = output / "interior-data", output / "interior-pack"
    run("generate-interior", "dummy-content", "gen", interior_data, "--with-interior")
    convert("interior", interior_data, interior_pack)
    inspect("inspect-interior", interior_pack, "--cell", INTERIOR_CELL, interior=True)

    broken_data = output / "broken-data"
    broken_input = broken_data / BROKEN_INPUT
    broken_input.parent.mkdir(parents=True)
    broken_input.write_bytes(b"not a DDS")
    broken, manifest = convert("broken", broken_data, output / "broken-pack", expected=1)
    require(broken["skipped"] == 1 and set(manifest["failures"]) == {BROKEN_INPUT},
            "failed conversion did not isolate and identify the malformed source")
    (output / "summary.json").write_text(
        json.dumps({"passed": True, "stages": stages}, indent=2) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True, help="directory of built Mudcrab binaries")
    parser.add_argument("--output", type=Path, required=True, help="new local output directory")
    parser.add_argument("--timeout", type=int, default=300, help="maximum seconds per command")
    args = parser.parse_args()
    if args.timeout < 1:
        parser.error("--timeout must be positive")
    try:
        smoke(args.bin_dir.resolve(), args.output.resolve(), args.timeout)
    except (KeyError, OSError, TypeError, ValueError, subprocess.TimeoutExpired) as error:
        print(f"M1 conversion smoke failed: {error}", file=sys.stderr)
        return 1
    print(f"M1 conversion smoke passed: {args.output / 'summary.json'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
