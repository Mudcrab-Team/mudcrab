#!/usr/bin/env python3
"""Seed one violation per invariant and demand that check_manifest.py reports it.

  python3 -I test_check_manifest.py

The real native names and event source names are not committed. The tests build synthetic names that
match the committed counts, so every invariant also runs in CI. One extra test class checks the
real local lists when they exist and skips with a message when they do not.
"""
import contextlib
import copy
import hashlib
import importlib.util
import io
import os
import pathlib
import tempfile
import unittest
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_manifest", HERE / "check_manifest.py")
checker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checker)
PUBLIC, PUBLIC_INVENTORY = checker.load(HERE / "architecture.toml")
gen_spec = importlib.util.spec_from_file_location("generate_tables", HERE / "generate_tables.py")
generator = importlib.util.module_from_spec(gen_spec)
gen_spec.loader.exec_module(generator)


def synthetic(manifest, inventory):
    """Add made-up native and event names that match the committed counts."""
    m, inv = copy.deepcopy(manifest), copy.deepcopy(inventory)
    natives, classes = [], []
    for owner, count in m["native_counts"].items():
        cls = "Made" + "".join(part.title() for part in owner.split("-"))
        classes.append({"class": cls, "owner": owner, "split": {}})
        natives += [{"class": cls, "parent": "", "function": f"F{n}"} for n in range(count)]
    m["native_class"] = classes
    m["unassigned_native_reason"] = [{"class": "MadeUnassigned", "reason": "test"}]
    # Real condition names, paired with a made-up native of the same owner.
    pairs = []
    for group in m["condition_group"]:
        native = next((f"{c['class']}.F0" for c in classes if c["owner"] == group["owner"]), None)
        if native and group["functions"]:
            pairs.append([group["functions"][0], native])
    m["twins"] = {"pairs": pairs}
    m["native_summary"] = {"classes": len(classes), "condition_twin_pairs": len(pairs)}
    events = []
    for entry in m["event"]:
        entry["families"] = [f"Made-{entry['id']}-{n}" for n in range(entry["sources"])]
        events += [{"source": name, "vm_sink": str(n < entry["script_sources"]).lower()}
                   for n, name in enumerate(entry["families"])]
    inv["papyrus_natives"], inv["event_sources"] = natives, events
    return m, inv


MANIFEST, INVENTORY = synthetic(PUBLIC, PUBLIC_INVENTORY)


def entry(manifest, table, key, value):
    return next(e for e in manifest[table] if e[key] == value)


def native_class(manifest, owner):
    return next(e for e in manifest["native_class"] if e["owner"] == owner)


class Seeded(unittest.TestCase):
    def setUp(self):
        self.m = copy.deepcopy(MANIFEST)
        self.inv = copy.deepcopy(INVENTORY)

    def expect(self, invariant, fragment):
        model, _ = checker.run(self.m, self.inv)
        found = model.fail[invariant]
        self.assertTrue(any(fragment in text for text in found),
                        f"{invariant} did not report {fragment!r}: {found}")

    def dep(self, crate, name):
        entry(self.m, "crate", "name", crate)["deps"].append(name)

    def test_baseline_passes(self):
        model, _ = checker.run(self.m, self.inv)
        self.assertEqual({k: v for k, v in model.fail.items() if v}, {})
        self.assertEqual(model.skipped, {})

    def test_i1_unknown_crate(self):
        self.dep("sky", "nowhere")
        self.expect("I1", "nowhere")

    def test_invariants_that_did_not_run_do_not_pass(self):
        self.dep("sky", "nowhere")
        model, _ = checker.run(self.m, self.inv)
        lines = []
        checker.report(model, {}, lines.append)
        passed = {line.split()[1] for line in lines if line.startswith("  PASS ")}
        self.assertEqual(passed - {"I2", "I3", "I4", "I6"}, set())
        self.assertTrue(any(line.startswith("  SKIP I9 ") for line in lines))

    def test_i1_truncated_inventory(self):
        self.inv["papyrus_natives"].pop()
        self.expect("I1", "papyrus_natives")

    def test_i1_changed_checksum(self):
        self.inv["sha256"]["condition_functions"] = "0" * 64
        self.expect("I1", "condition_functions has checksum")

    def test_i1_local_section_in_committed_file(self):
        self.inv["committed_local_sections"] = ["native_class"]
        self.expect("I1", "the committed manifest holds `native_class`")

    def test_i2_cycle(self):
        self.dep("shared", "forms-rules")
        self.expect("I2", "cycle:")

    def test_i3_upward_edge(self):
        self.dep("sky", "console")
        self.expect("I3", "`sky` (L2) depends on `console` (L3)")

    def test_i4_direction(self):
        self.m["l2_direction"]["sky"].append("render")
        self.expect("I4", "cycle")

    def test_i4_declared_outside_table(self):
        self.dep("sky", "streaming")
        self.expect("I4", "declares L2 dependency `streaming`")

    def test_i5_bevy_external(self):
        entry(self.m, "crate", "name", "shared")["external"].append("bevy_ecs")
        self.expect("I5", "bevy_ecs")

    def test_i5_bevy_transitive(self):
        self.dep("scripting", "script-registry")
        self.expect("I5", "`scripting` reaches a Bevy crate")

    def test_i6_dev_only(self):
        self.dep("sky", "test-support")
        self.expect("I6", "test-support")

    def test_i7_gameplay_reaches_vm(self):
        self.dep("quests", "scripting")
        self.expect("I7", "quests -> scripting")

    def test_i7_transitive_through_l1(self):
        self.dep("script-registry", "scripting")
        self.expect("I7", "`actors` reaches `scripting`")

    def test_i8_two_writers(self):
        self.m["state"].append({"name": "ActiveSpace", "writer": "doors", "class": "derived"})
        self.expect("I8", "`ActiveSpace` has two writers")

    def test_i8_no_class(self):
        del entry(self.m, "state", "name", "ActiveSpace")["class"]
        self.expect("I8", "needs one state class")

    def test_i9_no_contributor(self):
        entry(self.m, "save_contributor", "crate", "sky")["items"].remove("WeatherState")
        self.expect("I9", "`WeatherState` has 0 SaveContributors")

    def test_i9_two_contributors(self):
        entry(self.m, "save_contributor", "crate", "audio")["items"].append("WeatherState")
        self.expect("I9", "`WeatherState` has 2 SaveContributors")

    def test_i9_saved_derived(self):
        entry(self.m, "save_contributor", "crate", "sky")["items"].append("SkyEnvironment")
        self.expect("I9", "which is derived")

    def test_i10_load_cycle(self):
        entry(self.m, "save_contributor", "crate", "world-state")["depends_on"].append("mudcrab.quests")
        self.expect("I10", "load order cycle")

    def test_i11_l2_record(self):
        self.dep("save-importer", "actors")
        self.expect("I11", "can write only L0 types")

    def test_i11_missing_global_type(self):
        self.m["ess_global"].pop()
        self.expect("I11", "has no mapping")

    def test_i12_unowned_native(self):
        self.inv["papyrus_natives"].append({"class": "NewClass", "parent": "", "function": "F"})
        self.expect("I12", "`NewClass.F` has no owner")

    def test_i12_double_owner(self):
        cls = native_class(self.m, "actors")
        cls["split"] = {"quests": ["F0"], "magic": ["F0"]}
        self.expect("I12", f"`{cls['class']}.F0` has two owners")

    def test_i12_stale_entry(self):
        native_class(self.m, "actors")["split"]["quests"] = ["NoSuchFunction"]
        self.expect("I12", "not in the inventory")

    def test_i12_owner_moved_without_new_counts(self):
        native_class(self.m, "actors")["split"]["quests"] = ["F1"]
        self.expect("I12", "[native_counts] says")

    def test_i12_counts_do_not_add_up(self):
        self.m["native_counts"]["actors"] += 1
        self.expect("I12", "add up to")

    def test_i13_wrong_source_count(self):
        entry(self.m, "event", "id", "magic")["families"].pop()
        self.expect("I13", "[[event]] `magic` has")

    def test_i13_wrong_script_count(self):
        entry(self.m, "event", "id", "magic")["script_sources"] -= 1
        self.expect("I13", "script_sources says")

    def test_i13_two_raisers(self):
        name = entry(self.m, "event", "id", "actors")["families"][0]
        entry(self.m, "event", "id", "ai")["families"].append(name)
        self.expect("I13", f"`{name}` has two owners")

    def test_i14_unowned_condition(self):
        entry(self.m, "condition_group", "group", "evaluator")["functions"].clear()
        self.expect("I14", "`GetRandomPercent` has no owner")

    def test_i15_twin_split(self):
        condition = self.m["twins"]["pairs"][0][0]
        group = next(g for g in self.m["condition_group"] if condition in g["functions"])
        other = next(c["class"] for c in self.m["native_class"] if c["owner"] not in (group["owner"], "unassigned"))
        self.m["twins"]["pairs"][0][1] = f"{other}.F0"
        self.expect("I15", f"condition `{condition}` is owned by `{group['owner']}`")

    def test_i16_missing_duty(self):
        entry(self.m, "crate", "name", "sky")["deps"].remove("save-core")
        self.expect("I16", "lacks a dependency on `save-core`")

    def test_i17_request_upward(self):
        self.m["request"].append({"from": "streaming", "to": "physics", "via": "x"})
        self.expect("I17", "`streaming` sends `x` to `physics`")

    def test_i17_condition_read(self):
        entry(self.m, "condition_group", "group", "inventory")["reads"].append("actors")
        self.expect("I17", "owner `inventory` cannot name `actors`")

    def test_i17_consumer(self):
        entry(self.m, "event", "id", "quests")["consumers"].append("actors")
        self.expect("I17", "consumer `actors`")

    def test_i18_default_provider(self):
        entry(self.m, "provider_point", "name", "GrassProvider")["default"] = "Mudcrab"
        self.expect("I18", "Mudcrab")

    def test_i19_stale_conflict(self):
        conflict = entry(self.m, "conflict", "id", "C11")
        conflict["status"] = "open"
        conflict["rejected_edges"] = [["doors", "audio"], ["magic", "quests"]]
        self.m["l2_direction"]["doors"].remove("audio")
        self.m["l2_direction"]["magic"].append("quests")
        self.expect("I19", "the conflict is stale")

    def test_i19_decision_undone(self):
        self.m["l2_direction"]["doors"].append("inventory")
        self.expect("I19", "which the decision rejects")

    def test_i19_registry_names_forms(self):
        self.dep("script-registry", "forms")
        self.expect("I2", "cycle:")
        self.expect("I19", "`script-registry` -> `forms`, which the decision rejects")

    def test_i19_resolved_conflict_still_cited(self):
        entry(self.m, "state", "name", "GameClock")["conflict"] = "C2"
        self.expect("I19", "still depend on resolved conflict `C2`")

    def test_i19_resolved_without_decision(self):
        del entry(self.m, "conflict", "id", "C9")["decision"]
        self.expect("I19", "resolved without a decision text")

    def test_i19_unknown_proposal(self):
        entry(self.m, "state", "name", "CameraState")["proposal"] = "Q9"
        self.expect("I19", "unknown proposal `Q9`")

    def test_i19_proposal_not_provisional(self):
        del entry(self.m, "state", "name", "CameraState")["provisional"]
        self.expect("I19", "is not marked provisional")

    def test_open_conflict_counts(self):
        del entry(self.m, "conflict", "id", "C9")["status"]
        model, _ = checker.run(self.m, self.inv)
        self.assertEqual(checker.open_conflicts(model), ["C9"])

    def test_no_open_conflict_and_no_unassigned_state(self):
        model, _ = checker.run(self.m, self.inv)
        self.assertEqual(checker.open_conflicts(model), [])
        self.assertEqual(self.m.get("unassigned_state", []), [])

    def test_boundary_config_follows_manifest(self):
        model, _ = checker.run(self.m, self.inv)
        config = generator.boundary_config(model)
        self.assertEqual(set(config["systems"]), set(model.crates))
        for name, system in config["systems"].items():
            self.assertEqual(system["may_name"], sorted(model.deps[name]))
        self.assertEqual(config["published_state"]["CameraState"]["writer"], "physics")
        self.assertEqual(config["published_state"]["LoadingHolds"]["entry_writers"], ["physics"])
        self.assertIn("world-state", config["line_ratchet"])


class PublicOnly(unittest.TestCase):
    """What CI checks: the committed files without the local lists."""

    def setUp(self):
        self.m = copy.deepcopy(PUBLIC)
        self.inv = copy.deepcopy(PUBLIC_INVENTORY)

    def run_model(self):
        return checker.run(self.m, self.inv)[0]

    def test_passes_and_says_what_it_skipped(self):
        model = self.run_model()
        self.assertEqual({k: v for k, v in model.fail.items() if v}, {})
        self.assertEqual({k: v[0] for k, v in model.skipped.items()},
                         {"I1": "PART", "I12": "PART", "I13": "PART", "I15": "SKIP"})
        lines = []
        checker.report(model, {}, lines.append)
        self.assertTrue(any(line.startswith("  SKIP I15") for line in lines))
        self.assertFalse(any(line.startswith("  PASS I12") for line in lines))

    def test_committed_files_hold_no_local_names(self):
        self.assertEqual(self.inv["committed_local_sections"], [])
        self.assertEqual(sorted(p.name for p in (HERE / "inventory").iterdir()), ["condition_functions.csv"])

    def test_native_duty_needs_no_names(self):
        entry(self.m, "crate", "name", "sky")["deps"].remove("script-registry")
        self.assertTrue(any("`sky` registers natives" in t for t in self.run_model().fail["I16"]))

    def test_script_event_duty_needs_no_names(self):
        entry(self.m, "crate", "name", "ai")["deps"].remove("script-api")
        self.assertTrue(any("`ai` raises a script event ([[event]] `ai`)" in t
                            for t in self.run_model().fail["I16"]))

    def test_event_counts_do_not_add_up(self):
        entry(self.m, "event", "id", "ai")["sources"] += 1
        self.assertTrue(any("add up to" in t for t in self.run_model().fail["I13"]))

    def test_unknown_native_owner(self):
        self.m["native_counts"]["nowhere"] = self.m["native_counts"].pop("audio")
        self.assertTrue(any("nowhere" in t for t in self.run_model().fail["I1"]))


class LocalDirectory(unittest.TestCase):
    def main(self, *args, environ=None):
        out = io.StringIO()
        with mock.patch.dict(os.environ, environ or {}), contextlib.redirect_stdout(out):
            status = checker.main(list(args))
        return status, out.getvalue()

    def test_public_only_run_passes(self):
        status, text = self.main("--public-only")
        self.assertEqual(status, 0, text)
        self.assertIn("Native ownership and event source names are NOT checked", text)

    def test_strict_fails_when_something_is_unchecked(self):
        self.assertEqual(self.main("--public-only", "--strict")[0], 2)

    def test_absent_default_directory_is_not_an_error(self):
        with tempfile.TemporaryDirectory() as root:
            status, text = self.main(environ={"MUDCRAB_WORKSPACE_ROOT": root, checker.LOCAL_ENV: ""})
        self.assertEqual(status, 0, text)
        self.assertIn("Local lists: absent", text)

    def test_require_local(self):
        with tempfile.TemporaryDirectory() as root:
            status, text = self.main("--require-local",
                                     environ={"MUDCRAB_WORKSPACE_ROOT": root, checker.LOCAL_ENV: ""})
        self.assertEqual(status, 1, text)

    def test_named_directory_must_exist(self):
        with tempfile.TemporaryDirectory() as root:
            missing = str(pathlib.Path(root) / "gone")
            self.assertEqual(self.main("--local", missing)[0], 1)
            self.assertEqual(self.main(environ={checker.LOCAL_ENV: missing})[0], 1)

    def test_partial_directory_is_an_error(self):
        with tempfile.TemporaryDirectory() as root:
            (pathlib.Path(root) / "papyrus_natives.csv").write_text("class,parent,function\n")
            status, text = self.main("--local", root)
        self.assertEqual(status, 1, text)
        self.assertIn("ownership.toml", text)

    def test_local_files_are_read_and_checksummed(self):
        with tempfile.TemporaryDirectory() as root:
            directory = pathlib.Path(root)
            (directory / "papyrus_natives.csv").write_text("class,parent,function\nMade,,F\n")
            (directory / "event_sources.csv").write_text("source,vm_sink\n")
            overlay = '[[native_class]]\nclass = "Made"\nowner = "sky"\n[event_families]\nai = ["A"]\n'
            (directory / "ownership.toml").write_bytes(overlay.encode())
            manifest, inventory = checker.load(HERE / "architecture.toml", directory)
        self.assertEqual(manifest["native_class"][0]["owner"], "sky")
        self.assertEqual(entry(manifest, "event", "id", "ai")["families"], ["A"])
        self.assertEqual(inventory["sha256"]["local_ownership"], hashlib.sha256(overlay.encode()).hexdigest())
        model, _ = checker.run(manifest, inventory)
        self.assertTrue(any("local_ownership has checksum" in t for t in model.fail["I1"]))


def real_local():
    try:
        return checker.find_local()
    except checker.LocalDataError:
        return None


@unittest.skipUnless(real_local(), "local native and event lists are absent: real ownership is NOT checked")
class RealLocalLists(unittest.TestCase):
    def test_real_ownership_passes(self):
        model, _ = checker.run(*checker.load(HERE / "architecture.toml", real_local()))
        self.assertEqual({k: v for k, v in model.fail.items() if v}, {})
        self.assertEqual(model.skipped, {})


if __name__ == "__main__":
    unittest.main()
