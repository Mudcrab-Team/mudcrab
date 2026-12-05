import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[1] / "m1_conversion_smoke.py"
SPEC = importlib.util.spec_from_file_location("m1_conversion_smoke", SCRIPT)
smoke = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(smoke)


class ConversionSmokeTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.output = root / "evidence"
        self.bins = root / "bin"
        self.bins.mkdir()
        suffix = ".exe" if smoke.os.name == "nt" else ""
        for binary in ("dummy-content", "converter", "world-inspect"):
            (self.bins / (binary + suffix)).touch()
        self.bad_failure_name = False
        self.reconvert_unchanged = False
        self.calls = []

    def tool(self, command, *, stdout, stderr, timeout):
        tool = Path(command[0]).stem
        args = command[1:]
        self.calls.append((tool, args))
        stdout.write(f"test {tool}\n".encode())
        if tool == "dummy-content":
            data = Path(args[1])
            source = data / smoke.SOURCE_TEXTURE
            source.parent.mkdir(parents=True)
            source.write_bytes(b"changed" if "--seed" in args else b"original")
            return subprocess.CompletedProcess(command, 0)

        if tool == "converter":
            if args[0] == "check":
                self.assertTrue((Path(args[1]) / "conversion-manifest.json").is_file())
                self.assertEqual(args[2:], ["--full"])
                return subprocess.CompletedProcess(command, 0)
            data, pack = (Path(value) for value in args[:2])
            receipt = Path(args[args.index("--report-json") + 1])
            pack.mkdir(exist_ok=True)
            broken = (data / smoke.BROKEN_INPUT).is_file()
            path = "different.dds" if self.bad_failure_name else smoke.BROKEN_INPUT
            failures = {path: "invalid DDS header"} if broken else {}
            old = pack.joinpath(smoke.PACK_TEXTURE)
            converted = 0
            cache_hits = 0
            reused_database = old.is_file()
            if not broken:
                input_bytes = (data / smoke.SOURCE_TEXTURE).read_bytes()
                new_texture = b"ktx2 " + input_bytes
                if reused_database:
                    converted = int(old.read_bytes() != new_texture or self.reconvert_unchanged)
                    cache_hits = 5 - converted
                else:
                    converted = 5
                old.parent.mkdir(exist_ok=True)
                old.write_bytes(new_texture)
                mesh = pack / smoke.PACK_MESH
                mesh.parent.mkdir(exist_ok=True)
                mesh.write_bytes(b"stable original mesh")
            receipt.write_text(json.dumps({
                "complete": not broken,
                "skipped": len(failures),
                "cache_hits": cache_hits,
                "database_cache_hit": reused_database,
                "converted": converted,
            }), encoding="utf-8")
            (pack / "conversion-manifest.json").write_text(json.dumps({
                "complete": not broken,
                "failures": failures,
            }), encoding="utf-8")
            (pack / "integration-report.json").write_text(json.dumps({
                "passed": not broken,
            }), encoding="utf-8")
            return subprocess.CompletedProcess(command, int(broken))

        self.assertEqual(tool, "world-inspect")
        receipt = Path(args[args.index("--output") + 1])
        interior = "--cell" in args
        receipt.write_text(json.dumps({
            "converter_manifest": {"passed": True},
            "integration_report": {"passed": True},
            "summary": {"references": 3, "ready_models": 1, "references_without_model": 0,
                        "missing_models": 0, "invalid_models": 0, "missing_texture_uris": 0,
                        "found_cells": 0 if interior else 9},
            "interior_cell": {"cell_id": smoke.INTERIOR_CELL} if interior else None,
            "cells": [] if interior else [{"terrain": {"dimensions": [33, 33]}}] * 9,
        }), encoding="utf-8")
        return subprocess.CompletedProcess(command, 0)

    def run_smoke(self):
        with mock.patch.object(smoke.subprocess, "run", side_effect=self.tool):
            smoke.smoke(self.bins, self.output, 10)

    def test_runs_cold_warm_replacement_interior_and_failure(self):
        self.run_smoke()
        report = json.loads((self.output / "summary.json").read_text(encoding="utf-8"))
        self.assertTrue(report["passed"])
        self.assertEqual(report["stages"]["warm"]["converted"], 0)
        self.assertEqual(report["stages"]["changed"]["converted"], 1)
        self.assertEqual(len(self.calls), 12)
        self.assertEqual(sum(args[0] == "check" for _, args in self.calls), 2)
        inspections = [args for tool, args in self.calls if tool == "world-inspect"]
        self.assertEqual(inspections[0][1:6], ["1", "0", "0", "--radius", "1"])
        self.assertEqual(inspections[1][1:3], ["--cell", smoke.INTERIOR_CELL])

    def test_reconversion_cannot_pass_the_warm_gate(self):
        self.reconvert_unchanged = True
        with self.assertRaisesRegex(ValueError, "unchanged conversion did not reuse"):
            self.run_smoke()
        self.assertTrue((self.output / "warm.json").is_file())
        self.assertFalse((self.output / "summary.json").exists())

    def test_failure_requires_the_actual_source_path(self):
        self.bad_failure_name = True
        with self.assertRaisesRegex(ValueError, "did not isolate and identify"):
            self.run_smoke()
        self.assertTrue((self.output / "broken.json").is_file())
        self.assertFalse((self.output / "summary.json").exists())

    def test_refuses_to_overwrite_an_existing_run(self):
        self.output.mkdir()
        record = self.output / "summary.json"
        record.write_text("previous run", encoding="utf-8")
        with self.assertRaises(FileExistsError):
            self.run_smoke()
        self.assertEqual(record.read_text(encoding="utf-8"), "previous run")
        self.assertEqual(self.calls, [])
