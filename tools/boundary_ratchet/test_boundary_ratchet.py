#!/usr/bin/env python3
"""Unit tests for tools/boundary_ratchet/boundary_ratchet.py."""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import boundary_ratchet  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[2]


def run_git(root: Path, *args: str) -> str:
    res = subprocess.run(
        ["git", "-C", str(root), *args],
        text=True,
        encoding="utf-8",
        capture_output=True,
        check=True,
    )
    return res.stdout


class BoundaryRatchetTests(unittest.TestCase):
    def _make_repo(self, tmp: Path, *, enforce_api: bool = False) -> Path:
        root = tmp / "repo"
        (root / "crates" / "engine" / "src" / "sys_a").mkdir(parents=True)
        (root / "crates" / "engine" / "src" / "sys_b").mkdir(parents=True)
        (root / "crates" / "engine" / "src" / "sys_c").mkdir(parents=True)
        (root / "crates" / "engine" / "src" / "priv_mod").mkdir(parents=True)
        (root / "tools" / "boundary_ratchet").mkdir(parents=True)

        (root / "crates" / "engine" / "Cargo.toml").write_text(
            '[package]\nname = "engine"\nversion = "0.1.0"\n',
            encoding="utf-8",
        )
        (root / "crates" / "engine" / "src" / "lib.rs").write_text(
            "pub mod sys_a;\n"
            "pub mod sys_b;\n"
            "pub mod sys_c;\n"
            "mod priv_mod;\n"
            "#[cfg(test)]\n"
            "pub mod test_support;\n",
            encoding="utf-8",
        )
        (root / "crates" / "engine" / "src" / "sys_a.rs").write_text(
            "pub mod api;\n"
            "mod inner;\n"
            "pub use inner::PromotedPublic;\n"
            "pub(crate) use inner::CrateOnlyExport;\n"
            "#[derive(Resource)]\n"
            "pub struct StateA { pub count: u32 }\n"
            "#[derive(Component)]\n"
            "pub struct CompA { pub active: bool }\n"
            "pub(crate) fn secret_a() {}\n",
            encoding="utf-8",
        )
        (root / "crates" / "engine" / "src" / "sys_a" / "api.rs").write_text(
            "pub use super::StateA;\n"
            "pub fn public_fn() {}\n",
            encoding="utf-8",
        )
        (root / "crates" / "engine" / "src" / "sys_a" / "inner.rs").write_text(
            "pub struct PromotedPublic;\n"
            "pub struct CrateOnlyExport;\n"
            "pub fn intra_helper() {}\n",
            encoding="utf-8",
        )
        (root / "crates" / "engine" / "src" / "sys_b.rs").write_text(
            "pub mod sub;\n"
            "pub fn b_fn() {}\n",
            encoding="utf-8",
        )
        (root / "crates" / "engine" / "src" / "sys_b" / "sub.rs").write_text(
            "pub fn sub_fn() {\n"
            "    super::b_fn();\n"
            "}\n",
            encoding="utf-8",
        )
        (root / "crates" / "engine" / "src" / "sys_c.rs").write_text(
            "pub fn c_fn() {}\n",
            encoding="utf-8",
        )
        (root / "crates" / "engine" / "src" / "priv_mod" / "mod.rs").write_text(
            "pub fn hidden() {}\n",
            encoding="utf-8",
        )
        (root / "crates" / "engine" / "src" / "test_support.rs").write_text(
            "use crate::sys_a::StateA;\n"
            "pub fn reset(mut s: ResMut<StateA>) { let _ = &mut s; }\n",
            encoding="utf-8",
        )

        config = {
            "format_version": 1,
            "crates": {"engine": "crates/engine"},
            "exempt_write_systems": ["test_infra"],
            "write_exceptions": [],
            "systems": {
                "sys_a": {
                    "layer": 2,
                    "owner": "a",
                    "modules": ["sys_a"],
                    "paths": ["crates/engine/src/sys_a.rs", "crates/engine/src/sys_a"],
                    "api": ["StateA", "public_fn"],
                    "enforce_api": enforce_api,
                    "allowed_deps": ["*"],
                },
                "sys_b": {
                    "layer": 2,
                    "owner": "b",
                    "modules": ["sys_b"],
                    "paths": ["crates/engine/src/sys_b.rs", "crates/engine/src/sys_b"],
                    "api": [],
                    "enforce_api": False,
                    "allowed_deps": ["*"],
                },
                "sys_c": {
                    "layer": 2,
                    "owner": "c",
                    "modules": ["sys_c"],
                    "paths": ["crates/engine/src/sys_c.rs"],
                    "api": [],
                    "enforce_api": False,
                    "allowed_deps": ["*"],
                },
                "priv_mod": {
                    "layer": 2,
                    "owner": "p",
                    "modules": ["priv_mod"],
                    "paths": ["crates/engine/src/priv_mod"],
                    "api": [],
                    "enforce_api": False,
                    "allowed_deps": ["*"],
                },
                "test_infra": {
                    "layer": 1,
                    "owner": "tests",
                    "modules": ["test_support"],
                    "paths": ["crates/engine/src/test_support.rs"],
                    "api": [],
                    "enforce_api": False,
                    "allowed_deps": ["*"],
                },
            },
        }
        (root / "tools" / "boundary_ratchet" / "config.json").write_text(
            json.dumps(config, indent=2) + "\n", encoding="utf-8"
        )
        (root / "tools" / "boundary_ratchet" / "baseline.json").write_text(
            json.dumps({"format_version": 1, "counts": {}, "revision": 1}, indent=2) + "\n",
            encoding="utf-8",
        )

        run_git(root, "init")
        run_git(root, "config", "user.email", "test@example.com")
        run_git(root, "config", "user.name", "Test")
        run_git(root, "add", ".")
        run_git(root, "commit", "-m", "base")
        return root

    def _commit_file(self, root: Path, rel_path: str, content: str, msg: str = "edit") -> None:
        p = root / rel_path
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content, encoding="utf-8")
        run_git(root, "add", rel_path)
        run_git(root, "commit", "-m", msg)

    def test_clean_repo_passes_and_exempts_intra_system_super_and_test_support(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self.assertEqual(boundary_ratchet.main(["--root", str(root), "--check"]), 0)

    def test_catches_non_pub_reaches_super_escape_and_glob(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b/sub.rs",
                "use super::super::sys_a::{PromotedPublic, CrateOnlyExport, secret_a};\n"
                "use crate::priv_mod::hidden;\n"
                "use crate::sys_a::*;\n"
                "pub fn sub_fn() {\n"
                "    super::b_fn();\n"
                "    secret_a();\n"
                "    hidden();\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, findings, _ = boundary_ratchet.scan_tree(root, cfg)
            edges = {(f.from_system, f.to_system, f.rule, f.item) for f in findings}
            # Intra-system `pub use inner::PromotedPublic` is public -> NOT flagged.
            self.assertNotIn(("sys_b", "sys_a", "non_pub_reach", "PromotedPublic"), edges)
            # `pub(crate) use` -> flagged.
            self.assertIn(("sys_b", "sys_a", "non_pub_reach", "sys_a::inner::CrateOnlyExport"), edges)
            # `super::super::sys_a::secret_a` -> flagged.
            self.assertIn(("sys_b", "sys_a", "non_pub_reach", "secret_a"), edges)
            # Private module -> flagged.
            self.assertIn(("sys_b", "priv_mod", "non_pub_reach", "hidden"), edges)
            # Glob import -> flagged.
            self.assertIn(("sys_b", "sys_a", "non_pub_reach", "*"), edges)
            self.assertEqual(boundary_ratchet.main(["--root", str(root), "--check"]), 1)

    def test_pub_use_cannot_hide_private_reach_or_foreign_ownership(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            # sys_b re-exports sys_a::secret_a and sys_a::StateA; sys_c imports via sys_b.
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "pub use crate::sys_a::{StateA, secret_a};\n"
                "pub fn b_fn() {}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_c.rs",
                "use crate::sys_b::{StateA, secret_a};\n"
                "pub fn c_fn(mut s: ResMut<StateA>) {\n"
                "    let _ = s.count;\n"
                "    secret_a();\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            _, findings, _ = boundary_ratchet.scan_tree(root, cfg)
            edges = {(f.from_system, f.to_system, f.rule, f.item) for f in findings}
            self.assertIn(("sys_b", "sys_a", "non_pub_reach", "secret_a"), edges)
            self.assertIn(("sys_c", "sys_a", "non_pub_reach", "secret_a"), edges)
            self.assertIn(("sys_c", "sys_a", "foreign_field_reach", "StateA.count"), edges)
            self.assertIn(("sys_c", "sys_a", "foreign_write", "StateA"), edges)

    def test_enforce_api_blocks_non_api_items_and_non_api_reexports(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp), enforce_api=True)
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::api::public_fn;\n"
                "use crate::sys_a::PromotedPublic;\n"
                "pub fn b_fn() { public_fn(); let _ = PromotedPublic; }\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            _, findings, _ = boundary_ratchet.scan_tree(root, cfg)
            edges = {(f.from_system, f.to_system, f.rule, f.item) for f in findings}
            self.assertNotIn(("sys_b", "sys_a", "non_pub_reach", "sys_a::api::public_fn"), edges)
            self.assertIn(("sys_b", "sys_a", "non_pub_reach", "sys_a::inner::PromotedPublic"), edges)

    def test_catches_all_foreign_write_forms_and_ignores_cfg_test_writes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::{CompA, StateA};\n"
                "pub fn writer(\n"
                "    mut s: ResMut<StateA>,\n"
                "    mut q: Query<(Entity, &mut CompA)>,\n"
                "    world: &mut World,\n"
                "    mut cmds: Commands,\n"
                ") {\n"
                "    s.count += 1;\n"
                "    let _ = world.resource_mut::<StateA>();\n"
                "    let _ = world.get_mut::<CompA>(Entity::PLACEHOLDER);\n"
                "    world.insert_resource(StateA { count: 0 });\n"
                "    world.remove_resource::<StateA>();\n"
                "    cmds.entity(Entity::PLACEHOLDER).insert(CompA { active: true });\n"
                "    cmds.entity(Entity::PLACEHOLDER).remove::<CompA>();\n"
                "    let _ = q;\n"
                "}\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    use super::*;\n"
                "    fn test_only_write(mut s: ResMut<StateA>) {\n"
                "        let _ = StateA { count: 1 };\n"
                "        s.count = 2;\n"
                "    }\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, findings, _ = boundary_ratchet.scan_tree(root, cfg)
            write_hits = [f for f in findings if f.rule == "foreign_write"]
            # ResMut, resource_mut, insert_resource, remove_resource -> 4 StateA writes
            self.assertEqual(counts["sys_b|sys_a|foreign_write|StateA"], 4)
            # Query<&mut>, get_mut, entity.insert, entity.remove -> 4 CompA writes
            self.assertEqual(counts["sys_b|sys_a|foreign_write|CompA"], 4)
            # #[cfg(test)] lines were NOT counted
            self.assertTrue(all(f.line < 18 for f in write_hits))

    def test_insert_resource_field_does_not_blamed_on_parent_struct(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub fn init(app: &mut App, state: StateA) {\n"
                "    app.insert_resource(state.count);\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertNotIn("sys_b|sys_a|foreign_write|StateA", counts)

    def test_write_exception_allows_named_edge(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            cfg_path = root / "tools/boundary_ratchet/config.json"
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            cfg["write_exceptions"] = [
                {
                    "from_system": "sys_b",
                    "to_system": "sys_a",
                    "item": "StateA",
                    "reason": "approved consumer entry",
                }
            ]
            cfg_path.write_text(json.dumps(cfg, indent=2) + "\n", encoding="utf-8")
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub fn ok_writer(mut _s: ResMut<StateA>) {}\n",
            )
            self.assertEqual(boundary_ratchet.main(["--root", str(root), "--check"]), 0)

    def test_baseline_ratchet_update_shrink_hint_and_base_check(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub fn writer(mut _s: ResMut<StateA>) {}\n",
            )
            # Fails before baseline update
            self.assertEqual(boundary_ratchet.main(["--root", str(root), "--check"]), 1)
            # Update baseline and commit
            self.assertEqual(
                boundary_ratchet.main(["--root", str(root), "--update-baseline"]), 0
            )
            run_git(root, "add", "tools/boundary_ratchet/baseline.json")
            run_git(root, "commit", "-m", "record baseline")
            # Passes against HEAD, but fails --base HEAD~1 because baseline rose above base!
            self.assertEqual(boundary_ratchet.main(["--root", str(root), "--check"]), 0)
            self.assertEqual(
                boundary_ratchet.main(["--root", str(root), "--check", "--base", "HEAD~1"]),
                1,
            )
            # Remove the foreign write -> passes with shrink hint, fails --strict!
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\npub fn b_fn() {}\n",
            )
            self.assertEqual(boundary_ratchet.main(["--root", str(root), "--check"]), 0)
            self.assertEqual(
                boundary_ratchet.main(["--root", str(root), "--check", "--strict"]), 1
            )

    def test_l0_crate_forbids_bevy_and_layer_inversion(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            (root / "crates" / "l0_rules" / "src").mkdir(parents=True)
            (root / "crates" / "l0_rules" / "Cargo.toml").write_text(
                '[package]\nname = "l0_rules"\n[dependencies]\nbevy = "0.19"\n',
                encoding="utf-8",
            )
            cfg_path = root / "tools/boundary_ratchet/config.json"
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            cfg["crates"]["l0_rules"] = "crates/l0_rules"
            cfg["l0_crates"] = ["l0_rules"]
            cfg["crate_layers"] = {"l0_rules": 0, "engine": 4}
            cfg_path.write_text(json.dumps(cfg, indent=2) + "\n", encoding="utf-8")
            self.assertEqual(boundary_ratchet.main(["--root", str(root), "--check"]), 1)

    def test_real_repository_passes_and_maps_all_engine_files(self):
        cfg = boundary_ratchet.load_config(
            REPO_ROOT / "tools/boundary_ratchet/config.json"
        )
        modules, _ = boundary_ratchet.discover_modules(REPO_ROOT, cfg)
        unmapped = [mf.rel_path for mf in modules if mf.system is None]
        self.assertEqual(unmapped, [])
        self.assertEqual(
            boundary_ratchet.main(["--root", str(REPO_ROOT), "--check"]), 0
        )

    def test_enum_resource_and_component_foreign_writes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_a.rs",
                "pub mod api;\n"
                "mod inner;\n"
                "pub use inner::PromotedPublic;\n"
                "pub(crate) use inner::CrateOnlyExport;\n"
                "#[derive(Resource)]\n"
                "pub struct StateA { pub count: u32 }\n"
                "#[derive(Resource)]\n"
                "pub enum EnumRes { Idle, Active }\n"
                "#[derive(Component)]\n"
                "pub enum EnumComp { Initial { x: u32 } }\n"
                "pub(crate) fn secret_a() {}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::{EnumComp, EnumRes};\n"
                "pub fn write_enums(\n"
                "    mut r: ResMut<EnumRes>,\n"
                "    world: &mut World,\n"
                "    mut cmds: Commands,\n"
                ") {\n"
                "    let _ = &mut r;\n"
                "    let _ = world.resource_mut::<EnumRes>();\n"
                "    world.insert_resource(EnumRes::Active);\n"
                "    cmds.entity(Entity::PLACEHOLDER).insert(EnumComp::Initial { x: 1 });\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|EnumRes"), 3)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|EnumComp"), 1)

    def test_insert_resource_associated_fn_catches_foreign_write(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub fn init(world: &mut World) {\n"
                "    world.insert_resource(StateA::default());\n"
                "    world.insert_resource(crate::sys_a::StateA::new(1));\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|StateA"), 2)

    def test_glob_reexport_preserves_original_owner_and_catches_writes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "pub use crate::sys_a::*;\n"
                "pub fn b_fn() {}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_c.rs",
                "use crate::sys_b::{StateA, secret_a};\n"
                "pub fn c_fn(mut s: ResMut<StateA>) {\n"
                "    let _ = s.count;\n"
                "    secret_a();\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            _, findings, _ = boundary_ratchet.scan_tree(root, cfg)
            edges = {(f.from_system, f.to_system, f.rule, f.item) for f in findings}
            self.assertIn(("sys_c", "sys_a", "non_pub_reach", "secret_a"), edges)
            self.assertIn(("sys_c", "sys_a", "foreign_field_reach", "StateA.count"), edges)
            self.assertIn(("sys_c", "sys_a", "foreign_write", "StateA"), edges)

    def test_inline_module_external_children_are_scanned(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "pub mod nested {\n"
                "    pub mod child;\n"
                "}\n"
                "pub fn b_fn() {}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_b/nested/child.rs",
                "use crate::sys_a::StateA;\n"
                "pub fn child_fn(mut s: ResMut<StateA>) {\n"
                "    let _ = s.count;\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            _, by_mod = boundary_ratchet.discover_modules(root, cfg)
            self.assertIn("sys_b::nested::child", by_mod)
            _, findings, _ = boundary_ratchet.scan_tree(root, cfg)
            edges = {(f.from_system, f.to_system, f.rule, f.item) for f in findings}
            self.assertIn(("sys_b", "sys_a", "foreign_field_reach", "StateA.count"), edges)
            self.assertIn(("sys_b", "sys_a", "foreign_write", "StateA"), edges)

    def test_check_fails_closed_on_unmapped_module(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/lib.rs",
                "pub mod sys_a;\n"
                "pub mod sys_b;\n"
                "pub mod sys_c;\n"
                "pub mod unmapped_mod;\n"
                "mod priv_mod;\n"
                "#[cfg(test)]\n"
                "pub mod test_support;\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/unmapped_mod.rs",
                "use crate::sys_a::StateA;\n"
                "pub fn f(mut _s: ResMut<StateA>) {}\n",
            )
            self.assertNotEqual(boundary_ratchet.main(["--root", str(root), "--check"]), 0)

    def test_module_qualified_and_aliased_imports_catch_writes_and_fields(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a;\n"
                "use crate::sys_a as alias_a;\n"
                "pub fn f(\n"
                "    mut s: ResMut<sys_a::StateA>,\n"
                "    r: &alias_a::StateA,\n"
                "    q: &crate::sys_a::StateA,\n"
                ") {\n"
                "    let _ = r.count;\n"
                "    let _ = q.count;\n"
                "    let _ = &mut s;\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|StateA"), 1)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_field_reach|StateA.count"), 2)

    def test_variable_bindings_are_lexically_scoped_and_shadowed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub struct Local { pub count: u32 }\n"
                "pub fn f1(state: &StateA) {\n"
                "    let _ = state.count;\n"
                "    {\n"
                "        let state = Local { count: 1 };\n"
                "        let _ = state.count;\n"
                "    }\n"
                "    let _ = state.count;\n"
                "}\n"
                "pub fn f2(state: &Local) {\n"
                "    let _ = state.count;\n"
                "}\n"
                "pub fn f3() {\n"
                "    let state = Local { count: 2 };\n"
                "    let _ = state.count;\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_field_reach|StateA.count"), 2)

    def test_multiline_derive_and_intervening_multiline_attr(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_a.rs",
                "pub mod api;\n"
                "mod inner;\n"
                "pub use inner::PromotedPublic;\n"
                "pub(crate) use inner::CrateOnlyExport;\n"
                "#[derive(\n"
                "    Resource,\n"
                "    Component,\n"
                ")]\n"
                "#[allow(\n"
                "    dead_code,\n"
                ")]\n"
                "pub struct MultiLineEcs { pub val: u32 }\n"
                "#[derive(Resource)]\n"
                "pub struct StateA { pub count: u32 }\n"
                "pub(crate) fn secret_a() {}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::MultiLineEcs;\n"
                "pub fn write_multiline(world: &mut World, mut cmds: Commands) {\n"
                "    cmds.entity(Entity::PLACEHOLDER).insert(MultiLineEcs { val: 1 });\n"
                "    world.remove::<MultiLineEcs>();\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|MultiLineEcs"), 2)

    def test_super_escape_inside_cfg_test_inline_mod(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "pub fn b_fn() {}\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    use super::super::sys_a::secret_a;\n"
                "    #[test]\n"
                "    fn t() { secret_a(); }\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            _, findings, _ = boundary_ratchet.scan_tree(root, cfg)
            edges = {(f.from_system, f.to_system, f.rule, f.item) for f in findings}
            self.assertIn(("sys_b", "sys_a", "non_pub_reach", "secret_a"), edges)

    def test_l0_crate_catches_subcrates_renamed_and_table_deps(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            (root / "crates" / "l0_rules" / "src").mkdir(parents=True)
            (root / "crates" / "l0_rules" / "Cargo.toml").write_text(
                '[package]\n'
                'name = "l0_rules"\n'
                '[dependencies]\n'
                'bevy_ecs = "0.19"\n'
                'my_bevy = { package = "bevy", version = "0.19" }\n'
                'higher = { package = "engine", path = "../engine" }\n'
                '[dependencies.wgpu]\n'
                'version = "29.0"\n'
                '[target.\'cfg(unix)\'.dependencies]\n'
                'rapier3d = "0.22"\n',
                encoding="utf-8",
            )
            cfg_path = root / "tools/boundary_ratchet/config.json"
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            cfg["crates"]["l0_rules"] = "crates/l0_rules"
            cfg["l0_crates"] = ["l0_rules"]
            cfg["crate_layers"] = {"l0_rules": 0, "engine": 4}
            cfg_path.write_text(json.dumps(cfg, indent=2) + "\n", encoding="utf-8")
            errs = boundary_ratchet.check_crate_manifests(root, cfg)
            joined = "\n".join(errs)
            self.assertIn("bevy_ecs", joined)
            self.assertIn("bevy", joined)
            self.assertIn("wgpu", joined)
            self.assertIn("rapier3d", joined)
            self.assertIn("engine", joined)

    def test_allowed_deps_rejects_disallowed_system(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            cfg_path = root / "tools/boundary_ratchet/config.json"
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            cfg["systems"]["sys_b"]["allowed_deps"] = []
            cfg_path.write_text(json.dumps(cfg, indent=2) + "\n", encoding="utf-8")
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::api::public_fn;\n"
                "pub fn b_fn() { public_fn(); }\n",
            )
            self.assertEqual(boundary_ratchet.main(["--root", str(root), "--check"]), 1)

    def test_enforce_api_blocks_bypass_and_supports_multi_module_systems(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp), enforce_api=True)
            self._commit_file(
                root,
                "crates/engine/src/lib.rs",
                "pub mod sys_a;\n"
                "pub mod sys_a_extra;\n"
                "pub mod sys_b;\n"
                "pub mod sys_c;\n"
                "mod priv_mod;\n"
                "#[cfg(test)]\n"
                "pub mod test_support;\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_a_extra.rs",
                "pub mod api;\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_a_extra/api.rs",
                "pub struct ExtraApi;\n",
            )
            cfg_path = root / "tools/boundary_ratchet/config.json"
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            cfg["systems"]["sys_a"]["modules"].append("sys_a_extra")
            cfg["systems"]["sys_a"]["paths"].extend(
                ["crates/engine/src/sys_a_extra.rs", "crates/engine/src/sys_a_extra"]
            )
            cfg["systems"]["sys_a"]["api"].append("ExtraApi")
            cfg_path.write_text(json.dumps(cfg, indent=2) + "\n", encoding="utf-8")
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "use crate::sys_a_extra::api::ExtraApi;\n"
                "pub fn b_fn(_: StateA, _: ExtraApi) {}\n",
            )
            loaded = boundary_ratchet.load_config(cfg_path)
            _, findings, _ = boundary_ratchet.scan_tree(root, loaded)
            edges = {(f.from_system, f.to_system, f.rule, f.item) for f in findings}
            self.assertIn(("sys_b", "sys_a", "non_pub_reach", "StateA"), edges)
            self.assertNotIn(("sys_b", "sys_a", "non_pub_reach", "sys_a_extra::api::ExtraApi"), edges)

    def test_fallback_toml_dep_extractor_matches_tables_and_renames(self):
        cargo_toml = (
            '[package]\nname = "l0_rules"\n'
            '[dependencies]\n'
            'bevy_ecs = "0.19"\n'
            'my_bevy = {\n  package = "bevy",\n  version = "0.19"\n}\n'
            '[dependencies.wgpu]\nversion = "29.0"\n'
            '[target.\'cfg(unix)\'.dev-dependencies.rapier3d]\nversion = "0.22"\n'
        )
        deps = boundary_ratchet._fallback_extract_cargo_deps(cargo_toml)
        self.assertEqual(set(deps), {"bevy_ecs", "bevy", "wgpu", "rapier3d"})

    def test_glob_reexport_ambiguity_does_not_arbitrarily_choose(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "pub use crate::sys_a::*;\n"
                "pub use crate::sys_c::*;\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_a.rs",
                "pub mod api;\n"
                "mod inner;\n"
                "pub use inner::PromotedPublic;\n"
                "pub(crate) use inner::CrateOnlyExport;\n"
                "#[derive(Resource)]\n"
                "pub struct StateA { pub count: u32 }\n"
                "pub fn dup_fn() {}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_c.rs",
                "pub fn dup_fn() {}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            modules, _ = boundary_ratchet.discover_modules(root, cfg)
            cat = boundary_ratchet.build_catalog(modules, cfg)
            orig_mod, orig_item, _, _ = boundary_ratchet.follow_reexports(cat, "sys_b", "dup_fn", cfg)
            self.assertEqual((orig_mod, orig_item), ("sys_b", "dup_fn"))

    def test_foreign_struct_literal_inside_return_type_fn_and_outer_literal(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub struct LocalOuter { pub inner: StateA }\n"
                "pub struct LocalRet { pub val: u32 }\n"
                "pub fn make_ret() -> LocalRet {\n"
                "    let s = StateA { count: 1 };\n"
                "    LocalRet { val: s.count }\n"
                "}\n"
                "pub fn make_outer() -> LocalOuter {\n"
                "    LocalOuter { inner: StateA { count: 2 } }\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_field_reach|StateA.count"), 3)

    def test_wrapper_prefix_struct_names_not_stripped(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_a.rs",
                "pub mod api;\n"
                "mod inner;\n"
                "pub use inner::PromotedPublic;\n"
                "pub(crate) use inner::CrateOnlyExport;\n"
                "#[derive(Resource)]\n"
                "pub struct StateA { pub count: u32 }\n"
                "#[derive(Resource)]\n"
                "pub struct ResA { pub val: u32 }\n"
                "#[derive(Resource)]\n"
                "pub struct SingleShot { pub position: u32 }\n"
                "#[derive(Resource)]\n"
                "pub struct Shot { pub position: u32 }\n"
                "pub(crate) fn secret_a() {}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::{ResA, Shot, SingleShot};\n"
                "pub fn f1(s: &ResA) { let _ = s.val; }\n"
                "pub fn f2(s: &SingleShot) { let _ = s.position; }\n"
                "pub fn f3(_: &Shot) {}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_field_reach|ResA.val"), 1)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_field_reach|SingleShot.position"), 1)
            self.assertNotIn("sys_b|sys_a|foreign_field_reach|Shot.position", counts)

    def test_insert_var_with_module_alias_and_type_alias(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a as sa;\n"
                "use crate::sys_a::{CompA as AliasComp, StateA as AliasRes};\n"
                "pub fn f(\n"
                "    w: &mut World,\n"
                "    mut cmds: Commands,\n"
                "    v1: sa::StateA,\n"
                "    v2: AliasRes,\n"
                "    c1: sa::CompA,\n"
                "    c2: AliasComp,\n"
                ") {\n"
                "    w.insert_resource(v1);\n"
                "    w.insert_resource(v2);\n"
                "    cmds.entity(Entity::PLACEHOLDER).insert(c1);\n"
                "    cmds.entity(Entity::PLACEHOLDER).insert(c2);\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|StateA"), 2)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|CompA"), 2)

    def test_lexical_scoping_preserves_bevy_resource_constructors_closures_and_rebinds(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub fn ex(world: &mut World, link: Option<&StateA>, tuning: Option<Res<StateA>>) -> Option<u32> {\n"
                "    let c1 = world.resource::<StateA>();\n"
                "    let _ = c1.count;\n"
                "    if let Some(mut c2) = world.get_resource_mut::<StateA>() {\n"
                "        c2.count += 1;\n"
                "    }\n"
                "    let c3 = StateA::default();\n"
                "    let _ = c3.count;\n"
                "    let closure = |chunk: &StateA| chunk.count;\n"
                "    let _ = closure;\n"
                "    let link = link?;\n"
                "    let _ = link.count;\n"
                "    let tuning = tuning.as_deref().cloned().unwrap_or_default();\n"
                "    let _ = tuning.count;\n"
                "    let t: &StateA = c1;\n"
                "    let _ = t.count;\n"
                "    None\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_field_reach|StateA.count"), 7)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|StateA"), 1)

    def test_fallback_toml_single_quotes_dotted_keys_quoted_keys_and_workspace_deps(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            (root / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/l0_rules", "crates/engine"]\n'
                '[workspace.dependencies]\n'
                'ws_bevy = { package = "bevy", version = "0.19" }\n',
                encoding="utf-8",
            )
            (root / "crates" / "l0_rules" / "src").mkdir(parents=True)
            cargo_text = (
                '[package]\nname = "l0_rules"\n'
                '[dependencies]\n'
                "sq_bevy = { package = 'bevy', version = '0.19' }\n"
                'bevy_ecs.version = "0.19"\n'
                'my_dep.package = "wgpu-core"\n'
                '"quoted-bevy" = { package = "bevy_render", version = "0.19" }\n'
                'ws_bevy.workspace = true\n'
            )
            (root / "crates" / "l0_rules" / "Cargo.toml").write_text(cargo_text, encoding="utf-8")
            ws_deps = boundary_ratchet._extract_workspace_deps(root)
            fb_deps = boundary_ratchet._fallback_extract_cargo_deps(cargo_text, ws_deps)
            self.assertCountEqual(fb_deps, ["bevy", "bevy_ecs", "wgpu-core", "bevy_render", "bevy"])
            cfg_path = root / "tools/boundary_ratchet/config.json"
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            cfg["crates"]["l0_rules"] = "crates/l0_rules"
            cfg["l0_crates"] = ["l0_rules"]
            cfg_path.write_text(json.dumps(cfg, indent=2) + "\n", encoding="utf-8")
            with mock.patch.object(boundary_ratchet, "tomllib", None):
                errs = boundary_ratchet.check_crate_manifests(root, cfg)
            self.assertEqual(len(errs), 5)

    def test_coderabbit_second_pass_edge_cases(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            # 1. String-literal brace before child mod, inline module alias scoping,
            # uppercase module alias, glob re-export of explicit alias, same-offset bind+close,
            # and entity.insert(Local { count: s.count }) non-write.
            self._commit_file(
                root,
                "crates/engine/src/sys_a/api.rs",
                "pub use super::StateA as PublicState;\n"
                "pub fn public_fn() {}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                'pub mod nested {\n'
                '    const TEXT: &str = "}";\n'
                '    pub mod child;\n'
                '}\n'
                'pub mod sub;\n'
                'use crate::sys_a as A;\n'
                'use crate::sys_c::*;\n'
                'pub struct Local { pub count: u32 }\n'
                'pub fn upper_alias(mut s: ResMut<A::StateA>, mut cmds: Commands, c: crate::sys_a::CompA) {\n'
                '    let _ = &mut s;\n'
                '    { let s: &Local = &Local { count: 1 };}\n'
                '    let _ = s.count;\n'
                '    cmds.entity(Entity::PLACEHOLDER).insert(Local { count: if c.active { 1 } else { 0 } });\n'
                '}\n',
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_b/nested/child.rs",
                "use crate::sys_a::api::*;\n"
                "pub fn child_fn(mut s: ResMut<PublicState>) { let _ = &mut s; }\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, findings, _ = boundary_ratchet.scan_tree(root, cfg)
            # A::StateA + PublicState via glob-of-explicit-reexport = 2 StateA writes
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|StateA"), 2)
            # s.count after `{ let s: &Local = ...;}` must STILL be reported as StateA.count!
            self.assertEqual(counts.get("sys_b|sys_a|foreign_field_reach|StateA.count"), 1)
            # entity.insert(Local { count: if c.active ... }) must NOT report CompA write
            self.assertNotIn("sys_b|sys_a|foreign_write|CompA", counts)

    def test_let_else_and_if_let_filter_scoping(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub struct Local { pub count: u32 }\n"
                "pub fn f_let_else(app: &App) -> Option<u32> {\n"
                "    let Some(config) = app.world().get_resource::<StateA>() else {\n"
                "        return None;\n"
                "    };\n"
                "    Some(config.count)\n"
                "}\n"
                "pub fn f_filter_else(clock: Option<&StateA>) -> Option<u32> {\n"
                "    let Some(clock) = clock.filter(|c| c.count != 0) else {\n"
                "        return None;\n"
                "    };\n"
                "    Some(clock.count)\n"
                "}\n"
                "pub fn f_if_let_no_leak(world: &World, flag: bool, x: Local) -> u32 {\n"
                "    if let Some(x) = world.get_resource::<StateA>().filter(|_| flag == true) {\n"
                "        let _ = x.count;\n"
                "    }\n"
                "    let _y = 1;\n"
                "    x.count\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            # f_let_else: config.count (1)
            # f_filter_else: c.count (1) + clock.count (1) -> note `|c|` is untyped, only `clock` is StateA!
            # f_if_let_no_leak: inner x.count (1), outer x.count MUST NOT be counted (0)
            self.assertEqual(counts.get("sys_b|sys_a|foreign_field_reach|StateA.count"), 3)

    def test_infer_expr_struct_and_self_rebind_reject_projections_and_wrappers(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub struct Local { pub count: u32 }\n"
                "pub fn f(world: &mut World, s: Option<StateA>, s2: Option<StateA>, s3: Option<StateA>) {\n"
                "    let other = build_other(world.resource::<StateA>());\n"
                "    let _ = other.count;\n"
                "    world.insert_resource(other);\n"
                "    let mapped = world.get_resource::<StateA>().map(|x| Local { count: x.count }).unwrap();\n"
                "    let _ = mapped.count;\n"
                "    let nested = Local { count: world.resource::<StateA>().count };\n"
                "    let _ = nested.count;\n"
                "    let s = s?.child;\n"
                "    let _ = s.count;\n"
                "    let s2 = s2.as_ref().map(|x| make_child(x));\n"
                "    let _ = s2.count;\n"
                "    let s3 = s3.unwrap().child;\n"
                "    let _ = s3.count;\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertNotIn("sys_b|sys_a|foreign_write|StateA", counts)
            # Only the direct `.count` inside `mapped`'s closure (`x.count` if inferred? No, untyped `|x|`!)
            # and `world.resource::<StateA>().count`? None of `other.count`, `mapped.count`,
            # `nested.count`, `s.count`, `s2.count`, `s3.count` should emit `StateA.count`.
            self.assertNotIn("sys_b|sys_a|foreign_field_reach|StateA.count", counts)

    def test_trait_impl_on_foreign_type_and_duplicate_dep_alias_across_sections(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub trait LocalTrait { fn check(&self, count: u32); }\n"
                "impl LocalTrait for StateA {\n"
                "    fn check(&self, count: u32) { let _ = count; }\n"
                "}\n",
            )
            (root / "crates" / "l0_rules" / "src").mkdir(parents=True)
            (root / "crates" / "l0_rules" / "Cargo.toml").write_text(
                '[package]\nname = "l0_rules"\n'
                '[dependencies]\nbackend = { package = "bevy", version = "0.19" }\n'
                '[build-dependencies]\nbackend = "1.0"\n',
                encoding="utf-8",
            )
            cfg_path = root / "tools/boundary_ratchet/config.json"
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            cfg["crates"]["l0_rules"] = "crates/l0_rules"
            cfg["l0_crates"] = ["l0_rules"]
            cfg_path.write_text(json.dumps(cfg, indent=2) + "\n", encoding="utf-8")
            loaded = boundary_ratchet.load_config(cfg_path)
            counts, _, errs = boundary_ratchet.scan_tree(root, loaded)
            self.assertNotIn("sys_b|sys_a|foreign_field_reach|StateA.count", counts)
            self.assertTrue(any("bevy" in e for e in errs))

    def test_coderabbit_third_pass_edge_cases(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_a.rs",
                "pub mod api;\n"
                "pub mod Group {\n"
                "    #[derive(Resource)]\n"
                "    pub struct State { pub count: u32 }\n"
                "}\n"
                "mod inner;\n"
                "pub use inner::PromotedPublic;\n"
                "pub(crate) use inner::CrateOnlyExport;\n"
                "#[derive(Resource)]\n"
                "pub struct StateA { pub count: u32 }\n"
                "pub(crate) fn secret_a() {}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_a/api.rs",
                "pub use super::StateA as PublicState;\n"
                "pub fn public_fn() {}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_c.rs",
                "#[derive(Resource)]\n"
                "pub struct PublicState { pub count: u32 }\n"
                "pub use crate::sys_a::api::PublicState as NamedOverride;\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "// #[path = \"decoy.rs\"]\n"
                "#[allow(dead_code)] // #[path = \"decoy.rs\"]\n"
                "#[path = \"sys_b/real_child.rs\"] mod child;\n"
                "// include!(\"ignored_note.rs\");\n"
                "use crate::sys_a::api::PublicState;\n"
                "pub fn f(mut s: ResMut<PublicState>, mut g: ResMut<crate::sys_a::Group::State>) {\n"
                "    let _ = (&mut s, &mut g);\n"
                "}\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_b/real_child.rs",
                "use crate::sys_a::StateA;\n"
                "pub fn rc(mut s: ResMut<StateA>) { let _ = &mut s; }\n",
            )
            self._commit_file(
                root,
                "crates/engine/src/sys_b/ignored_note.rs",
                "use crate::sys_a::StateA;\n"
                "pub fn ig(mut s: ResMut<StateA>) { let _ = &mut s; }\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            _, by_mod = boundary_ratchet.discover_modules(root, cfg)
            self.assertIn("sys_b::child", by_mod)
            self.assertNotIn("sys_b::ignored_note", by_mod)
            counts, _, _ = boundary_ratchet.scan_tree(root, cfg)
            # PublicState from sys_a::api (1) + StateA from real_child (1) = 2 StateA writes
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|StateA"), 2)
            # Group::State = 1 State write
            self.assertEqual(counts.get("sys_b|sys_a|foreign_write|State"), 1)

    def test_ignores_standalone_test_fn_without_cfg_test(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self._make_repo(Path(tmp))
            self._commit_file(
                root,
                "crates/engine/src/sys_b.rs",
                "pub mod sub;\n"
                "use crate::sys_a::StateA;\n"
                "pub fn b_fn() {}\n"
                "#[test]\n"
                "fn standalone_test_write(mut s: ResMut<StateA>) {\n"
                "    s.count = 1;\n"
                "}\n",
            )
            cfg = boundary_ratchet.load_config(root / "tools/boundary_ratchet/config.json")
            counts, findings, _ = boundary_ratchet.scan_tree(root, cfg)
            self.assertEqual(findings, [])
            self.assertEqual(counts, {})


if __name__ == "__main__":
    unittest.main()
