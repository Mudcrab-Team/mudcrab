#!/usr/bin/env python3
"""Boundary ratchet for modular engine systems (ADR-0016).

Enforces system boundary rules across Mudcrab Rust source:
1. ``non_pub_reach``: cross-system references (``use`` trees, ``pub use`` re-exports,
   glob imports, and inline ``crate::`` / ``super::`` / ``<crate>::`` paths) that
   target private modules, non-``pub`` items, or non-API items once a system enables
   ``enforce_api``.
2. ``foreign_field_reach``: non-test direct field reads/writes (``var.field``) and
   struct literals/patterns (``Type { field }``) on structs/components/resources owned
   by another system.
3. ``foreign_write``: non-test writes to another system's types via ``ResMut<T>``,
   ``Query<... &mut T ...>``, ``Single<... &mut T ...>``, ``Populated<... &mut T ...>``,
   ``.resource_mut::<T>()``, ``.get_resource_mut::<T>()``, ``.get_mut::<T>()``,
   ``.insert_resource(T ...)``, ``.remove_resource::<T>()``, ``.insert(T ...)``,
   and ``.remove::<T>()``. ``#[cfg(test)]`` code and ``exempt_write_systems`` are
   exempt from ``foreign_write`` only.
4. Optional crate-level checks: L0 crates in ``config.json`` may not depend on
   Bevy/Rapier/wgpu in ``Cargo.toml``, and crate dependencies must follow layer order.

Usage:
  python3 -B tools/boundary_ratchet/boundary_ratchet.py --check
  python3 -B tools/boundary_ratchet/boundary_ratchet.py --check --base origin/main
  python3 -B tools/boundary_ratchet/boundary_ratchet.py --audit-tree
  python3 -B tools/boundary_ratchet/boundary_ratchet.py --update-baseline

Exit codes: 0 = pass, 1 = boundary or ratchet failure, 2 = config/git/baseline error.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import re
import subprocess
import sys
from bisect import bisect_right
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from pathlib import Path
from typing import Iterable

DEFAULT_CONFIG = Path("tools/boundary_ratchet/config.json")
DEFAULT_BASELINE = Path("tools/boundary_ratchet/baseline.json")

FORBIDDEN_L0_DEPS = ("bevy", "bevy_rapier3d", "rapier", "wgpu")
WRITE_EXCEPTIONS_DEFAULT: list[dict] = []


class RatchetError(Exception):
    """Raised on invalid config, baseline, or git invocation."""


def _load_unwrap_helpers():
    tools_root = Path(__file__).resolve().parents[2] / "tools" / "unwrap_ratchet" / "unwrap_ratchet.py"
    if tools_root.is_file():
        spec = importlib.util.spec_from_file_location("unwrap_ratchet_boundary_shared", tools_root)
        if spec is not None and spec.loader is not None:
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
            return mod
    return None


_UNWRAP = _load_unwrap_helpers()


def _fallback_mask_with_comments(text: str) -> tuple[str, list[tuple[int, int]]]:
    """Strip comments and string/char literals while preserving line numbers and columns."""
    out = list(text)
    comments: list[tuple[int, int]] = []
    n = len(text)
    raw_re = re.compile(r'(?:b|c)?r(#*)"')

    def blank(start: int, end: int) -> None:
        for k in range(start, min(end, n)):
            if out[k] != "\n":
                out[k] = " "

    def is_ident(idx: int) -> bool:
        return idx >= 0 and (text[idx].isalnum() or text[idx] == "_")

    i = 0
    while i < n:
        c = text[i]
        if text.startswith("//", i):
            end = text.find("\n", i)
            end = n if end < 0 else end
            comments.append((i, end))
            blank(i, end)
            i = end
            continue
        if text.startswith("/*", i):
            depth, j = 0, i
            while j < n:
                if text.startswith("/*", j):
                    depth += 1
                    j += 2
                elif text.startswith("*/", j):
                    depth -= 1
                    j += 2
                    if depth == 0:
                        break
                else:
                    j += 1
            comments.append((i, j))
            blank(i, j)
            i = j
            continue
        raw = raw_re.match(text, i) if c in "bcr" else None
        if raw and not is_ident(i - 1):
            closer = '"' + raw.group(1)
            end = text.find(closer, raw.end())
            end = n if end < 0 else end + len(closer)
            blank(i, end)
            i = end
            continue
        if c == '"' or (c in "bc" and text[i + 1 : i + 2] == '"' and not is_ident(i - 1)):
            quote = i if c == '"' else i + 1
            j = quote + 1
            while j < n:
                if text[j] == "\\":
                    j += 2
                elif text[j] == '"':
                    j += 1
                    break
                else:
                    j += 1
            blank(quote, j)
            i = j
            continue
        if c == "'" or (c == "b" and text[i + 1 : i + 2] == "'" and not is_ident(i - 1)):
            quote = i if c == "'" else i + 1
            if text[quote + 1 : quote + 2] == "\\":
                j = quote + 3
                while j < n and text[j] not in "'\n":
                    j += 1
                if j < n and text[j] == "'":
                    blank(quote, j + 1)
                    i = j + 1
                    continue
            elif text[quote + 2 : quote + 3] == "'" and text[quote + 1 : quote + 2] != "\n":
                blank(quote, quote + 3)
                i = quote + 3
                continue
            i = quote + 1
            continue
        i += 1
    return "".join(out), comments


def mask_code(text: str) -> str:
    if _UNWRAP is not None:
        return _UNWRAP.mask_with_comments(text)[0]
    return _fallback_mask_with_comments(text)[0]


def find_matching_bracket(code: str, start: int) -> int:
    if _UNWRAP is not None:
        return _UNWRAP.matching_bracket(code, start)
    pairs = {"(": ")", "[": "]", "{": "}"}
    stack: list[str] = []
    for idx in range(start, len(code)):
        ch = code[idx]
        if ch in pairs:
            stack.append(pairs[ch])
        elif stack and ch == stack[-1]:
            stack.pop()
            if not stack:
                return idx
    return len(code) - 1


def find_matching_angle(code: str, start: int) -> int:
    """Return the index of the `>` closing the `<` at `start` (ignoring `->` and `=>`)."""
    depth = 0
    i = start
    n = len(code)
    while i < n:
        ch = code[i]
        if ch == "<":
            depth += 1
        elif ch == ">":
            prev = code[i - 1] if i > 0 else ""
            if prev in ("-", "="):
                i += 1
                continue
            depth -= 1
            if depth <= 0:
                return i
        i += 1
    return n - 1


def cfg_test_spans_for(code: str) -> list[tuple[int, int]]:
    if _UNWRAP is not None:
        return _UNWRAP.cfg_test_spans(code)
    spans: list[tuple[int, int]] = []
    cfg_re = re.compile(r"#\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\b)[^\]]*\]")
    for m in cfg_re.finditer(code):
        pos = m.end()
        while pos < len(code):
            while pos < len(code) and code[pos].isspace():
                pos += 1
            if code.startswith("#[", pos):
                pos = find_matching_bracket(code, pos + 1) + 1
                continue
            break
        # Find `{` or `;`
        while pos < len(code) and code[pos] not in "{;":
            pos += 1
        if pos < len(code) and code[pos] == "{":
            end = find_matching_bracket(code, pos) + 1
            spans.append((m.start(), end))
        elif pos < len(code):
            spans.append((m.start(), pos + 1))
    return spans


def line_starts(text: str) -> list[int]:
    starts = [0]
    for idx, ch in enumerate(text):
        if ch == "\n":
            starts.append(idx + 1)
    return starts


def line_of_offset(starts: list[int], offset: int) -> int:
    """1-based line number for 0-based byte/char offset."""
    return bisect_right(starts, offset)


def test_line_numbers(code: str, is_test_only: bool) -> set[int]:
    """Return 1-based line numbers belonging to #[cfg(test)] blocks."""
    lines = code.splitlines()
    if is_test_only:
        return set(range(1, len(lines) + 1))
    starts = line_starts(code)
    out: set[int] = set()
    for start, end in cfg_test_spans_for(code):
        first = line_of_offset(starts, start)
        last = line_of_offset(starts, max(start, end - 1))
        out.update(range(first, last + 1))
    return out


TEST_PATH_RE = re.compile(r"(?:^|/)(?:tests|benches|examples)/")


def is_test_path(rel_path: str) -> bool:
    if not rel_path.endswith(".rs"):
        return True
    name = Path(rel_path).name
    if name == "tests.rs" or name.endswith("_tests.rs"):
        return True
    return TEST_PATH_RE.search(rel_path) is not None


@dataclass
class ModuleFile:
    path: Path
    rel_path: str
    crate_name: str
    modpath: str
    system: str | None
    effective_public: bool
    mod_vis: str
    is_test_only: bool
    is_bin_root: bool = False


@dataclass
class StructInfo:
    name: str
    system: str
    modpath: str
    visibility: str
    is_component: bool
    is_resource: bool
    fields: dict[str, str] = field(default_factory=dict)


@dataclass(frozen=True)
class Finding:
    from_system: str
    to_system: str
    rule: str
    item: str
    path: str
    line: int
    snippet: str
    detail: str = ""

    def edge_key(self) -> str:
        return f"{self.from_system}|{self.to_system}|{self.rule}|{self.item}"


def load_json(path: Path, label: str) -> dict:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise RatchetError(f"cannot read {label} {path}: {exc}") from exc
    try:
        data = json.loads(text)
    except ValueError as exc:
        raise RatchetError(f"invalid JSON in {label} {path}: {exc}") from exc
    if not isinstance(data, dict):
        raise RatchetError(f"{label} {path} must be a JSON object")
    return data


def load_config(path: Path) -> dict:
    data = load_json(path, "config.json")
    if data.get("format_version") != 1:
        raise RatchetError(
            f"config.json: unsupported format_version {data.get('format_version')!r}"
        )
    crates = data.get("crates")
    if not isinstance(crates, dict) or not crates:
        raise RatchetError("config.json: 'crates' must be a non-empty object")
    systems = data.get("systems")
    if not isinstance(systems, dict) or not systems:
        raise RatchetError("config.json: 'systems' must be a non-empty object")
    for sys_name, sys_cfg in systems.items():
        if not isinstance(sys_cfg, dict):
            raise RatchetError(f"config.json: system {sys_name!r} must be an object")
        layer = sys_cfg.get("layer")
        if not isinstance(layer, int) or isinstance(layer, bool) or layer < 0:
            raise RatchetError(f"config.json: system {sys_name!r} has invalid 'layer'")
        for list_key in ("modules", "paths", "api", "allowed_deps"):
            val = sys_cfg.get(list_key, [])
            if not isinstance(val, list) or not all(isinstance(x, str) for x in val):
                raise RatchetError(f"config.json: system {sys_name!r} '{list_key}' must be string list")
    return data


def system_for_modpath(modpath: str, config: dict) -> str | None:
    """Resolve `modpath` (e.g. `streaming::lod`) to a configured system using longest prefix."""
    best_len = -1
    best_sys: str | None = None
    for sys_name, sys_cfg in config["systems"].items():
        for mod_prefix in sys_cfg.get("modules", []):
            if modpath == mod_prefix or modpath.startswith(mod_prefix + "::"):
                if len(mod_prefix) > best_len:
                    best_len = len(mod_prefix)
                    best_sys = sys_name
    return best_sys


def system_for_relpath(rel_path: str, config: dict) -> str | None:
    best_len = -1
    best_sys: str | None = None
    for sys_name, sys_cfg in config["systems"].items():
        for p_prefix in sys_cfg.get("paths", []):
            norm = p_prefix.rstrip("/")
            if rel_path == norm or rel_path.startswith(norm + "/"):
                if len(norm) > best_len:
                    best_len = len(norm)
                    best_sys = sys_name
    return best_sys


def strip_comments_preserve_strings(raw_src: str) -> str:
    """Strip // and nested /* */ comments while keeping strings intact for #[path = "..."]."""
    out: list[str] = []
    i = 0
    n = len(raw_src)
    raw_re = re.compile(r'(?:b|c)?r(#*)"')
    while i < n:
        c = raw_src[i]
        if raw_src.startswith("//", i):
            while i < n and raw_src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if raw_src.startswith("/*", i):
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if raw_src.startswith("/*", i):
                    depth += 1
                    out.append("  ")
                    i += 2
                elif raw_src.startswith("*/", i):
                    depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append("\n" if raw_src[i] == "\n" else " ")
                    i += 1
            continue
        raw = raw_re.match(raw_src, i) if c in "bcr" else None
        if raw and (i == 0 or not (raw_src[i - 1].isalnum() or raw_src[i - 1] == "_")):
            closer = '"' + raw.group(1)
            end = raw_src.find(closer, raw.end())
            end = n if end < 0 else end + len(closer)
            out.append(raw_src[i:end])
            i = end
            continue
        if c == '"':
            j = i + 1
            while j < n:
                if raw_src[j] == "\\":
                    j += 2
                elif raw_src[j] == '"':
                    j += 1
                    break
                else:
                    j += 1
            out.append(raw_src[i:j])
            i = j
            continue
        out.append(c)
        i += 1
    return "".join(out)


MOD_DECL_RE = re.compile(
    r"^\s*(pub(?:\s*\([^)]*\))?)?\s*mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;"
)
INLINE_MOD_RE = re.compile(
    r"^\s*(pub(?:\s*\([^)]*\))?)?\s*mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{"
)


def parse_mod_decls(raw_src: str) -> list[dict[str, str | None]]:
    no_comments = strip_comments_preserve_strings(raw_src)
    decls: list[dict[str, str | None]] = []
    pending_attrs: list[str] = []
    brace_depth = 0
    in_cfg_test_depth: int | None = None

    for line in no_comments.splitlines():
        s = line.strip()
        if s.startswith("#["):
            pending_attrs.append(s)
            continue

        m = MOD_DECL_RE.match(line)
        if m:
            vis = (m.group(1) or "private").strip()
            name = m.group(2)
            attrs_text = " ".join(pending_attrs)
            is_test = bool(
                in_cfg_test_depth is not None
                or re.search(r"#\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\b)", attrs_text)
            )
            path_m = re.search(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]', attrs_text)
            decls.append(
                {
                    "name": name,
                    "vis": vis,
                    "is_test": "1" if is_test else "",
                    "path": path_m.group(1) if path_m else None,
                }
            )
            pending_attrs.clear()
            continue

        im = INLINE_MOD_RE.match(line)
        if im:
            attrs_text = " ".join(pending_attrs)
            if in_cfg_test_depth is None and re.search(
                r"#\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\b)", attrs_text
            ):
                in_cfg_test_depth = brace_depth
            pending_attrs.clear()

        if s and not s.startswith("#["):
            pending_attrs.clear()

        for ch in line:
            if ch == "{":
                brace_depth += 1
            elif ch == "}":
                brace_depth -= 1
                if in_cfg_test_depth is not None and brace_depth <= in_cfg_test_depth:
                    in_cfg_test_depth = None

    return decls


def resolve_mod_file(parent_file: Path, mod_name: str, explicit_path: str | None) -> Path | None:
    parent_dir = parent_file.parent
    is_mod_root = parent_file.name in ("lib.rs", "main.rs", "mod.rs")
    stem_dir = parent_dir if is_mod_root else (parent_dir / parent_file.stem)
    if explicit_path:
        for base in (stem_dir, parent_dir):
            cand = (base / explicit_path).resolve()
            if cand.is_file():
                return cand
        return None
    for cand in (stem_dir / f"{mod_name}.rs", stem_dir / mod_name / "mod.rs"):
        if cand.is_file():
            return cand.resolve()
    return None


def discover_modules(root: Path, config: dict) -> tuple[list[ModuleFile], dict[str, ModuleFile]]:
    """Discover all modules across configured crates (`lib.rs`, `main.rs`, `bin/*.rs`)."""
    modules: list[ModuleFile] = []
    by_modpath: dict[str, ModuleFile] = {}
    visited: set[Path] = set()

    for crate_name, crate_rel in sorted(config["crates"].items()):
        src_root = (root / crate_rel / "src").resolve()
        if not src_root.is_dir():
            continue
        lib_path = src_root / "lib.rs"
        if lib_path.is_file():
            visited.add(lib_path.resolve())
            lib_raw = lib_path.read_text(encoding="utf-8", errors="replace")

            def walk(
                file_path: Path,
                modpath: str,
                eff_pub: bool,
                mod_vis: str,
                is_test_only: bool,
            ) -> None:
                resolved_p = file_path.resolve()
                if resolved_p in visited:
                    return
                visited.add(resolved_p)
                rel = resolved_p.relative_to(root.resolve()).as_posix()
                sys_name = system_for_modpath(modpath, config) or system_for_relpath(rel, config)
                mf = ModuleFile(
                    path=resolved_p,
                    rel_path=rel,
                    crate_name=crate_name,
                    modpath=modpath,
                    system=sys_name,
                    effective_public=eff_pub,
                    mod_vis=mod_vis,
                    is_test_only=is_test_only or is_test_path(rel),
                )
                modules.append(mf)
                by_modpath[modpath] = mf

                raw = resolved_p.read_text(encoding="utf-8", errors="replace")
                clean = mask_code(raw)
                t_lines = test_line_numbers(clean, mf.is_test_only)

                for child in parse_mod_decls(raw):
                    cname = child["name"]
                    assert cname is not None
                    cpath = resolve_mod_file(resolved_p, cname, child["path"])
                    if cpath is None:
                        continue
                    cvis = child["vis"] or "private"
                    c_modpath = f"{modpath}::{cname}"
                    walk(
                        cpath,
                        c_modpath,
                        eff_pub and (cvis == "pub"),
                        cvis,
                        mf.is_test_only or bool(child["is_test"]),
                    )

                for inc_m in re.finditer(r'\binclude!\s*\(\s*"([^"]+\.rs)"\s*\)', raw):
                    inc_rel = inc_m.group(1)
                    inc_path = (resolved_p.parent / inc_rel).resolve()
                    if inc_path.is_file() and inc_path not in visited:
                        inc_line = raw[: inc_m.start()].count("\n") + 1
                        walk(
                            inc_path,
                            f"{modpath}::{inc_path.stem}",
                            False,
                            "private",
                            mf.is_test_only or (inc_line in t_lines),
                        )

            for decl in parse_mod_decls(lib_raw):
                name = decl["name"]
                assert name is not None
                fpath = resolve_mod_file(lib_path, name, decl["path"])
                if fpath is None:
                    continue
                vis = decl["vis"] or "private"
                walk(
                    fpath,
                    name,
                    vis == "pub",
                    vis,
                    bool(decl["is_test"]),
                )

        # Also include main.rs and src/bin/*.rs
        bin_candidates: list[Path] = []
        if (src_root / "main.rs").is_file():
            bin_candidates.append((src_root / "main.rs").resolve())
        if (src_root / "bin").is_dir():
            for p in sorted((src_root / "bin").glob("*.rs")):
                bin_candidates.append(p.resolve())
        for bp in bin_candidates:
            if bp in visited:
                continue
            visited.add(bp)
            rel = bp.relative_to(root.resolve()).as_posix()
            sys_name = system_for_relpath(rel, config)
            mf = ModuleFile(
                path=bp,
                rel_path=rel,
                crate_name=crate_name,
                modpath=f"__bin::{bp.stem}",
                system=sys_name,
                effective_public=False,
                mod_vis="private",
                is_test_only=False,
                is_bin_root=True,
            )
            modules.append(mf)

    return modules, by_modpath


def expand_use_tree_with_aliases(expr: str) -> list[tuple[list[str], str | None]]:
    """Expand a Rust use tree into `(segments, local_alias)` pairs.

    For `crate::a::{X as Y, self}`, returns:
      [(['crate', 'a', 'X'], 'Y'), (['crate', 'a', 'self'], None)]
    """
    expr = expr.strip()
    if not expr:
        return []

    def split_top_level(s: str) -> list[str]:
        parts: list[str] = []
        depth = 0
        cur: list[str] = []
        for ch in s:
            if ch == "{":
                depth += 1
                cur.append(ch)
            elif ch == "}":
                depth -= 1
                cur.append(ch)
            elif ch == "," and depth == 0:
                parts.append("".join(cur).strip())
                cur = []
            else:
                cur.append(ch)
        if cur:
            parts.append("".join(cur).strip())
        return [p for p in parts if p]

    if "{" not in expr:
        alias: str | None = None
        m = re.match(r"^(.*?)\s+as\s+([A-Za-z_][A-Za-z0-9_]*)\s*$", expr)
        if m:
            expr = m.group(1).strip()
            alias = m.group(2).strip()
        segs = [p.strip() for p in expr.split("::") if p.strip()]
        return [(segs, alias)] if segs else []

    idx = expr.find("{")
    depth = 0
    end_idx = -1
    for i in range(idx, len(expr)):
        if expr[i] == "{":
            depth += 1
        elif expr[i] == "}":
            depth -= 1
            if depth == 0:
                end_idx = i
                break
    prefix_str = expr[:idx].strip()
    if prefix_str.endswith("::"):
        prefix_str = prefix_str[:-2].strip()
    prefix = [p.strip() for p in prefix_str.split("::") if p.strip()] if prefix_str else []
    inner = expr[idx + 1 : end_idx] if end_idx != -1 else expr[idx + 1 :]
    out: list[tuple[list[str], str | None]] = []
    for item in split_top_level(inner):
        for sub_segs, sub_alias in expand_use_tree_with_aliases(item):
            out.append((prefix + sub_segs, sub_alias))
    return out


USE_STMT_RE = re.compile(r"^\s*(pub(?:\s*\([^)]*\))?)?\s*use\s+(.*)$")


def extract_use_statements(
    lines: list[str],
    modpath_per_line: list[str],
    allowed_lines: set[int] | None = None,
) -> list[tuple[int, str, str, str]]:
    """Return `(line_no_1based, vis, line_modpath, use_expr)` for all `use ...;` statements."""
    results: list[tuple[int, str, str, str]] = []
    i = 0
    n = len(lines)
    while i < n:
        line_no = i + 1
        if allowed_lines is not None and line_no not in allowed_lines:
            i += 1
            continue
        m = USE_STMT_RE.match(lines[i])
        if m:
            vis = (m.group(1) or "private").strip()
            modp = modpath_per_line[i]
            buf = [m.group(2)]
            while ";" not in buf[-1] and i + 1 < n:
                i += 1
                buf.append(lines[i])
            full = " ".join(buf)
            semi = full.find(";")
            if semi != -1:
                full = full[:semi]
            results.append((line_no, vis, modp, full))
        i += 1
    return results


def resolve_segments(
    segs: list[str],
    current_modpath: str,
    crate_names: Iterable[str],
    is_bin_root: bool,
) -> tuple[str, str, str] | None:
    """Resolve `crate::` / `super::` / `self::` / `<crate>::` segments.

    Returns `(root_kind_or_crate, target_modpath, item_name)` where `target_modpath`
    is the module holding `item_name` (or `item_name == "self"` / `"*"`).
    """
    if not segs:
        return None
    cur_parts = [] if is_bin_root else current_modpath.split("::")
    head = segs[0]
    crate_prefix = "crate"
    if head == "crate":
        rest = segs[1:]
    elif head == "engine" and is_bin_root:
        rest = segs[1:]
    elif head in crate_names and head != "engine":
        crate_prefix = head
        rest = segs[1:]
    elif head == "super":
        up = 0
        while up < len(segs) and segs[up] == "super":
            up += 1
        if up > len(cur_parts):
            return None
        base = cur_parts[: len(cur_parts) - up]
        rest = base + segs[up:]
    elif head == "self":
        rest = cur_parts + segs[1:]
    else:
        return None

    if not rest:
        return None
    if rest[0] in ("self", "*"):
        return None
    if len(rest) == 1:
        if rest[0] == "*":
            return None
        return (crate_prefix, rest[0], "self")
    if rest[-1] == "self":
        rest = rest[:-1]
        if not rest:
            return None
        return (crate_prefix, "::".join(rest), "self")
    if rest[-1] == "*":
        return (crate_prefix, "::".join(rest[:-1]), "*")
    # Normalize Type::assoc_fn or Enum::Variant to Type/Enum
    if len(rest) >= 3 and rest[-2] and rest[-2][0].isupper():
        rest = rest[:-1]
    item = rest[-1]
    target_modpath = "::".join(rest[:-1])
    return (crate_prefix, target_modpath, item)


ITEM_DECL_RE = re.compile(
    r"^\s*(pub(?:\s*\([^)]*\))?)?\s*"
    r"(?:(?:async|unsafe|const)\s+)*"
    r"(struct|enum|union|fn|const|static|type|trait|mod)\s+"
    r"([A-Za-z_][A-Za-z0-9_]*)\b"
)


@dataclass
class Catalog:
    # (modpath, item_name) -> vis ("pub", "pub(crate)", "private", ...)
    item_vis: dict[tuple[str, str], str] = field(default_factory=dict)
    # modpath -> effective_public (for inline modules too)
    mod_eff_pub: dict[str, bool] = field(default_factory=dict)
    # (modpath, struct_name) -> StructInfo
    structs: dict[tuple[str, str], StructInfo] = field(default_factory=dict)
    # (modpath, exported_name) -> (orig_modpath, orig_item, reexport_vis, line_no, file_rel, orig_alias_sys)
    reexports: dict[tuple[str, str], tuple[str, str, str, int, str]] = field(default_factory=dict)
    # modpath -> list of (orig_modpath, reexport_vis, line_no, file_rel)
    glob_reexports: dict[str, list[tuple[str, str, int, str]]] = field(default_factory=lambda: defaultdict(list))
    # short struct name -> list[StructInfo] (used as fallback if uniquely named)
    structs_by_name: dict[str, list[StructInfo]] = field(default_factory=lambda: defaultdict(list))


def compute_line_modpaths(
    lines: list[str],
    base_modpath: str,
    base_eff_pub: bool,
    test_lines: set[int],
) -> tuple[list[str], dict[str, bool]]:
    """Map each 0-based line index to its active modpath (tracking inline `mod name {`)."""
    modpaths: list[str] = []
    inline_eff_pub: dict[str, bool] = {base_modpath: base_eff_pub}
    stack: list[tuple[str, int, bool]] = [(base_modpath, 0, base_eff_pub)]
    brace_depth = 0
    for idx, line in enumerate(lines):
        line_no = idx + 1
        cur_mod, _, cur_pub = stack[-1]
        modpaths.append(cur_mod)
        if line_no not in test_lines:
            im = INLINE_MOD_RE.match(line)
            if im:
                mvis = (im.group(1) or "private").strip()
                mname = im.group(2)
                new_mod = f"{cur_mod}::{mname}"
                new_pub = cur_pub and (mvis == "pub")
                inline_eff_pub[new_mod] = new_pub
                # Opening brace is on this line (or very soon)
                opens = line.count("{")
                closes = line.count("}")
                if opens > closes:
                    stack.append((new_mod, brace_depth + 1, new_pub))
                brace_depth += opens - closes
                continue
        brace_depth += line.count("{") - line.count("}")
        while len(stack) > 1 and brace_depth < stack[-1][1]:
            stack.pop()
    return modpaths, inline_eff_pub


def build_catalog(modules: list[ModuleFile], config: dict) -> Catalog:
    cat = Catalog()
    crate_names = set(config["crates"].keys())

    for mf in modules:
        cat.mod_eff_pub[mf.modpath] = mf.effective_public

    # Pass 1: inline modpaths, declared items, structs, and raw pub-use reexports
    for mf in modules:
        if mf.is_test_only:
            continue
        raw = mf.path.read_text(encoding="utf-8", errors="replace")
        clean = mask_code(raw)
        lines = clean.splitlines()
        t_lines = test_line_numbers(clean, False)
        line_mods, inline_pub = compute_line_modpaths(lines, mf.modpath, mf.effective_public, t_lines)
        for mp, ep in inline_pub.items():
            cat.mod_eff_pub.setdefault(mp, ep)

        # Brace depth relative to the active inline mod
        mod_base_depth = 0
        stack_depths: list[int] = [0]
        brace_depth = 0
        recent_derives: list[str] = []
        i = 0
        while i < len(lines):
            line = lines[i]
            line_no = i + 1
            cur_mod = line_mods[i]
            if line_no in t_lines:
                brace_depth += line.count("{") - line.count("}")
                recent_derives.clear()
                i += 1
                continue

            s = line.strip()
            if s.startswith("#["):
                if "derive" in s:
                    recent_derives.append(s)
                i += 1
                continue

            im = INLINE_MOD_RE.match(line)
            if im:
                mvis = (im.group(1) or "private").strip()
                mname = im.group(2)
                cat.item_vis[(cur_mod, mname)] = mvis
                opens = line.count("{")
                closes = line.count("}")
                if opens > closes:
                    stack_depths.append(brace_depth + 1)
                    mod_base_depth = stack_depths[-1]
                brace_depth += opens - closes
                recent_derives.clear()
                i += 1
                continue

            if brace_depth == mod_base_depth:
                m = ITEM_DECL_RE.match(line)
                if m:
                    vis = (m.group(1) or "private").strip()
                    kind = m.group(2)
                    name = m.group(3)
                    prev = cat.item_vis.get((cur_mod, name))
                    if prev is None or (prev != "pub" and vis == "pub"):
                        cat.item_vis[(cur_mod, name)] = vis

                    if kind == "struct":
                        derive_text = " ".join(recent_derives)
                        is_comp = bool(re.search(r"\bComponent\b", derive_text))
                        is_res = bool(re.search(r"\bResource\b", derive_text))
                        fields: dict[str, str] = {}
                        j = i
                        found_brace = False
                        found_end = False
                        s_depth = 0
                        while j < len(lines) and not found_end:
                            l2 = lines[j]
                            if not found_brace:
                                start_idx = l2.find(name) + len(name) if j == i else 0
                                for ch in l2[start_idx:]:
                                    if ch == "{":
                                        found_brace = True
                                        s_depth = 1
                                        break
                                    if ch == ";":
                                        found_end = True
                                        break
                                if found_brace:
                                    brace_idx = l2.find("{")
                                    rest = l2[brace_idx + 1 :]
                                    close_idx = rest.find("}")
                                    inline_body = rest[:close_idx] if close_idx != -1 else rest
                                    for fm in re.finditer(
                                        r"(?:^|[,{])\s*(pub(?:\s*\([^)]*\))?)?\s*([a-z_][a-z0-9_]*)\s*:",
                                        inline_body,
                                    ):
                                        fields[fm.group(2)] = (fm.group(1) or "private").strip()
                                    s_depth += rest.count("{") - rest.count("}")
                                    if s_depth <= 0:
                                        found_end = True
                                j += 1
                                continue
                            if s_depth == 1:
                                fm = re.match(
                                    r"^\s*(pub(?:\s*\([^)]*\))?)?\s*([a-z_][a-z0-9_]*)\s*:",
                                    l2,
                                )
                                if fm:
                                    fields[fm.group(2)] = (fm.group(1) or "private").strip()
                            s_depth += l2.count("{") - l2.count("}")
                            if s_depth <= 0:
                                found_end = True
                            j += 1

                        owner_sys = system_for_modpath(cur_mod, config) or mf.system or "unknown"
                        sinfo = StructInfo(
                            name=name,
                            system=owner_sys,
                            modpath=cur_mod,
                            visibility=vis,
                            is_component=is_comp,
                            is_resource=is_res,
                            fields=fields,
                        )
                        cat.structs[(cur_mod, name)] = sinfo
                        cat.structs_by_name[name].append(sinfo)
                    recent_derives.clear()
                elif s and not s.startswith("#["):
                    recent_derives.clear()

            brace_depth += line.count("{") - line.count("}")
            while len(stack_depths) > 1 and brace_depth < stack_depths[-1]:
                stack_depths.pop()
                mod_base_depth = stack_depths[-1]
            i += 1

        # Collect `pub* use ...;` re-exports in non-test code
        non_test_set = set(range(1, len(lines) + 1)) - t_lines
        for line_no, vis, modp, expr in extract_use_statements(lines, line_mods, non_test_set):
            if not vis.startswith("pub"):
                continue
            for segs, alias in expand_use_tree_with_aliases(expr):
                resolved = resolve_segments(segs, modp, crate_names, mf.is_bin_root)
                if resolved is None:
                    # Also handle relative submodule `pub use vertical::{JumpHeight, ResolvedWalk};`
                    if segs and segs[0] not in ("crate", "super", "self") and segs[0] not in crate_names:
                        if len(segs) >= 2:
                            cand_mod = f"{modp}::" + "::".join(segs[:-1])
                            if cand_mod in cat.mod_eff_pub or segs[-1] == "*":
                                resolved = ("crate", cand_mod, segs[-1])
                if resolved is None:
                    continue
                crate_pfx, dst_mod, item = resolved
                if crate_pfx != "crate":
                    continue
                if item == "*":
                    cat.glob_reexports[modp].append((dst_mod, vis, line_no, mf.rel_path))
                else:
                    exported = alias or (dst_mod.split("::")[-1] if item == "self" else item)
                    cat.reexports[(modp, exported)] = (dst_mod, item, vis, line_no, mf.rel_path)

    return cat


def follow_reexports(
    cat: Catalog,
    dst_mod: str,
    item: str,
    config: dict,
) -> tuple[str, str, bool, bool]:
    """Follow `pub use` re-exports from `(dst_mod, item)`.

    Returns `(orig_mod, orig_item, reexport_is_public, same_system_pub_reexport)`.
    """
    cur_mod = dst_mod
    cur_item = item
    reexport_pub = True
    same_sys_pub = False
    dst_sys = system_for_modpath(dst_mod, config)
    seen: set[tuple[str, str]] = set()
    for _ in range(8):
        if (cur_mod, cur_item) in seen:
            break
        seen.add((cur_mod, cur_item))
        entry = cat.reexports.get((cur_mod, cur_item))
        if entry is None:
            break
        orig_mod, orig_item, vis, _, _ = entry
        if vis != "pub":
            reexport_pub = False
        orig_sys = system_for_modpath(orig_mod, config)
        if vis == "pub" and orig_sys is not None and orig_sys == dst_sys:
            # Intra-system `pub use private_submod::PubItem` intentionally promotes `PubItem`
            # at `cur_mod` if `cur_mod` itself is public and `PubItem` is `pub`.
            if cat.mod_eff_pub.get(cur_mod, False):
                same_sys_pub = True
        else:
            same_sys_pub = False
        cur_mod, cur_item = orig_mod, orig_item
    return cur_mod, cur_item, reexport_pub, same_sys_pub


def is_api_allowed(
    cat: Catalog,
    to_sys: str,
    dst_mod: str,
    orig_mod: str,
    orig_item: str,
    same_sys_pub: bool,
    config: dict,
) -> tuple[bool, str]:
    """Return `(is_ok, reason_if_violation)` for referencing `orig_mod::orig_item`."""
    sys_cfg = config["systems"].get(to_sys, {})
    if not same_sys_pub:
        mod_pub = cat.mod_eff_pub.get(orig_mod)
        if mod_pub is False:
            return False, f"private module `{orig_mod}`"
    if orig_item == "*":
        # Glob import from another system: flag unless explicitly from an api module
        if not (orig_mod.endswith("::api") or "::api::" in orig_mod):
            return False, f"cross-system glob import from `{orig_mod}`"
        return True, ""
    if orig_item != "self":
        vis = cat.item_vis.get((orig_mod, orig_item))
        if vis is not None and vis != "pub":
            return False, f"{vis} item `{orig_mod}::{orig_item}`"
    if sys_cfg.get("enforce_api", False):
        api_items = set(sys_cfg.get("api", []))
        check_mod = dst_mod if same_sys_pub else orig_mod
        in_api_mod = check_mod == f"{to_sys}::api" or check_mod.startswith(f"{to_sys}::api::")
        if not in_api_mod and orig_item not in api_items:
            return False, f"non-API item `{check_mod}::{orig_item}`"
    return True, ""


INLINE_PATH_RE = re.compile(
    r"\b((?:crate|super|self|engine)(?:::[A-Za-z_][A-Za-z0-9_]*){2,})"
)
TYPE_PATH = r"(?:[A-Za-z_][A-Za-z0-9_]*::)*([A-Za-z_][A-Za-z0-9_]*)"
RES_MUT_RE = re.compile(rf"\bResMut\s*<\s*(?:'[A-Za-z_][A-Za-z0-9_]*\s*,\s*)?((?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Za-z_][A-Za-z0-9_]*)\b")
QUERY_START_RE = re.compile(r"\b(?:Query|Single|Populated)\s*<")
MUT_REF_IN_QUERY_RE = re.compile(r"&\s*(?:'[A-Za-z_][A-Za-z0-9_]*\s+)?mut\s+((?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Za-z_][A-Za-z0-9_]*)\b")
METHOD_MUT_RE = re.compile(
    r"\.\s*(?:resource_mut|get_resource_mut|get_mut|remove_resource|remove)\s*::\s*<\s*((?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Za-z_][A-Za-z0-9_]*)\s*>"
)
INSERT_RES_RE = re.compile(r"\.\s*insert_resource\s*\(")
INSERT_ENT_RE = re.compile(r"\.\s*(?:insert|insert_if_new|try_insert)\s*\(")


def resolve_type_ref(
    type_expr: str,
    file_modpath: str,
    imported_structs: dict[str, StructInfo],
    cat: Catalog,
    crate_names: set[str],
    is_bin_root: bool,
    config: dict,
) -> StructInfo | None:
    """Resolve a type reference like `StreamingMetrics` or `crate::streaming::StreamingMetrics`."""
    if "::" in type_expr:
        segs = [s.strip() for s in type_expr.split("::") if s.strip()]
        resolved = resolve_segments(segs, file_modpath, crate_names, is_bin_root)
        if resolved is not None and resolved[0] == "crate":
            _, dmod, ditem = resolved
            omod, oitem, _, _ = follow_reexports(cat, dmod, ditem, config)
            if (omod, oitem) in cat.structs:
                return cat.structs[(omod, oitem)]
        short = segs[-1]
        return imported_structs.get(short)
    return imported_structs.get(type_expr)


def is_write_excepted(from_sys: str, to_sys: str, item: str, config: dict) -> bool:
    for exc in config.get("write_exceptions", []):
        if (
            exc.get("from_system") in (from_sys, "*")
            and exc.get("to_system") in (to_sys, "*")
            and exc.get("item") in (item, "*")
        ):
            return True
    return False


def scan_module(
    mf: ModuleFile,
    cat: Catalog,
    config: dict,
) -> list[Finding]:
    raw = mf.path.read_text(encoding="utf-8", errors="replace")
    clean = mask_code(raw)
    raw_lines = raw.splitlines()
    lines = clean.splitlines()
    starts = line_starts(clean)
    t_lines = test_line_numbers(clean, mf.is_test_only)
    line_mods, _ = compute_line_modpaths(lines, mf.modpath, mf.effective_public, t_lines)
    crate_names = set(config["crates"].keys())
    exempt_write_systems = set(config.get("exempt_write_systems", []))

    from_sys = mf.system
    if from_sys is None:
        return []

    findings: list[Finding] = []
    imported_structs: dict[str, StructInfo] = {}
    # Also map local module aliases from `use crate::streaming;` -> `streaming`

    def snippet_at(line_no: int) -> str:
        if 1 <= line_no <= len(raw_lines):
            return raw_lines[line_no - 1].strip()
        return ""

    # 1. Name rule (`non_pub_reach`): check ALL use statements & inline paths (including tests)
    for line_no, vis, modp, expr in extract_use_statements(lines, line_mods, None):
        cur_sys = system_for_modpath(modp, config) or from_sys
        for segs, alias in expand_use_tree_with_aliases(expr):
            resolved = resolve_segments(segs, modp, crate_names, mf.is_bin_root)
            if resolved is None:
                continue
            crate_pfx, dst_mod, item = resolved
            if crate_pfx != "crate":
                continue
            orig_mod, orig_item, reexport_pub, same_sys_pub = follow_reexports(
                cat, dst_mod, item, config
            )
            to_sys = system_for_modpath(orig_mod, config)
            if to_sys is None or to_sys == cur_sys:
                # Intra-system `use` from non-pub module? Check if `dst_mod` itself was cross-system
                dst_sys = system_for_modpath(dst_mod, config)
                if dst_sys is None or dst_sys == cur_sys:
                    continue
                to_sys = dst_sys
                orig_mod = dst_mod
                orig_item = item
                same_sys_pub = False

            # Record imported foreign structs for non-test field/write analysis
            if line_no not in t_lines and not mf.is_test_only:
                if (orig_mod, orig_item) in cat.structs:
                    local_name = alias or orig_item
                    imported_structs[local_name] = cat.structs[(orig_mod, orig_item)]
                elif orig_item == "*":
                    for (sm, sn), sinfo in cat.structs.items():
                        if sm == orig_mod:
                            imported_structs[sn] = sinfo

            ok, reason = is_api_allowed(
                cat, to_sys, dst_mod, orig_mod, orig_item, same_sys_pub, config
            )
            if not reexport_pub and ok:
                ok = False
                reason = f"non-public re-export `{dst_mod}::{item}`"
            if not ok:
                item_label = orig_item if orig_mod == to_sys else f"{orig_mod}::{orig_item}"
                findings.append(
                    Finding(
                        from_system=cur_sys,
                        to_system=to_sys,
                        rule="non_pub_reach",
                        item=item_label,
                        path=mf.rel_path,
                        line=line_no,
                        snippet=snippet_at(line_no),
                        detail=reason,
                    )
                )

    # Inline paths `crate::...` / `super::...` / `engine::...`
    for idx, line in enumerate(lines):
        line_no = idx + 1
        if USE_STMT_RE.match(line):
            continue
        modp = line_mods[idx]
        cur_sys = system_for_modpath(modp, config) or from_sys
        for m in INLINE_PATH_RE.finditer(line):
            segs = m.group(1).split("::")
            resolved = resolve_segments(segs, modp, crate_names, mf.is_bin_root)
            if resolved is None:
                continue
            crate_pfx, dst_mod, item = resolved
            if crate_pfx != "crate":
                continue
            orig_mod, orig_item, reexport_pub, same_sys_pub = follow_reexports(
                cat, dst_mod, item, config
            )
            to_sys = system_for_modpath(orig_mod, config)
            if to_sys is None or to_sys == cur_sys:
                continue
            if line_no not in t_lines and not mf.is_test_only:
                if (orig_mod, orig_item) in cat.structs:
                    imported_structs[orig_item] = cat.structs[(orig_mod, orig_item)]
            ok, reason = is_api_allowed(
                cat, to_sys, dst_mod, orig_mod, orig_item, same_sys_pub, config
            )
            if not reexport_pub and ok:
                ok = False
                reason = f"non-public re-export `{dst_mod}::{item}`"
            if not ok:
                item_label = orig_item if orig_mod == to_sys else f"{orig_mod}::{orig_item}"
                findings.append(
                    Finding(
                        from_system=cur_sys,
                        to_system=to_sys,
                        rule="non_pub_reach",
                        item=item_label,
                        path=mf.rel_path,
                        line=line_no,
                        snippet=snippet_at(line_no),
                        detail=reason,
                    )
                )

    # Rules 2 and 3 apply ONLY to non-test code
    if mf.is_test_only:
        return findings

    # Build clean text with test lines blanked out (preserving character offsets!)
    non_test_chars = list(clean)
    for idx, line in enumerate(lines):
        if (idx + 1) in t_lines:
            start_off = starts[idx]
            end_off = start_off + len(line)
            for k in range(start_off, end_off):
                non_test_chars[k] = " "
    prod_code = "".join(non_test_chars)

    # 2. Foreign field reach (`foreign_field_reach`)
    if imported_structs:
        var_types: dict[str, dict[tuple[str, str], StructInfo]] = defaultdict(dict)
        for sname, sinfo in imported_structs.items():
            if sinfo.system == from_sys:
                continue
            bind_re = re.compile(
                rf"\b([a-z_][a-z0-9_]*)\s*:\s*"
                rf"(?:&(?:\s*'[a-z_]+)?\s*(?:mut\s+)?)?"
                rf"(?:Option\s*<\s*)?"
                rf"(?:ResMut|Res|Single|Populated|Arc|Box|Mutex|RwLock)?\s*<?\s*"
                rf"(?:'[A-Za-z_][A-Za-z0-9_]*\s*,\s*)?"
                rf"(?:&(?:\s*mut\s+)?)?\b{re.escape(sname)}\b"
            )
            for m in bind_re.finditer(prod_code):
                vname = m.group(1)
                if vname not in ("self", "mut", "ref", "pub", "let", "const", "type"):
                    var_types[vname][(sinfo.modpath, sinfo.name)] = sinfo

        for vname, sinfos_map in var_types.items():
            sinfos = list(sinfos_map.values())
            f_re = re.compile(rf"\b{re.escape(vname)}\.([a-z_][a-z0-9_]*)\b(?!\s*\()")
            for m in f_re.finditer(prod_code):
                fname = m.group(1)
                line_no = line_of_offset(starts, m.start())
                cur_sys = system_for_modpath(line_mods[line_no - 1], config) or from_sys
                for sinfo in sinfos:
                    if sinfo.system != cur_sys and fname in sinfo.fields:
                        findings.append(
                            Finding(
                                from_system=cur_sys,
                                to_system=sinfo.system,
                                rule="foreign_field_reach",
                                item=f"{sinfo.name}.{fname}",
                                path=mf.rel_path,
                                line=line_no,
                                snippet=snippet_at(line_no),
                                detail=f"via `{vname}.{fname}`",
                            )
                        )

        for sname, sinfo in imported_structs.items():
            if not sinfo.fields or sinfo.system == from_sys:
                continue
            lit_re = re.compile(rf"\b{re.escape(sname)}\s*\{{([^}}]{{1,600}})\}}")
            for m in lit_re.finditer(prod_code):
                body = m.group(1)
                line_no = line_of_offset(starts, m.start())
                cur_sys = system_for_modpath(line_mods[line_no - 1], config) or from_sys
                if sinfo.system == cur_sys:
                    continue
                for fname in sinfo.fields:
                    if re.search(rf"(?<![.\w]){re.escape(fname)}\s*(?::|,|$)", body):
                        findings.append(
                            Finding(
                                from_system=cur_sys,
                                to_system=sinfo.system,
                                rule="foreign_field_reach",
                                item=f"{sinfo.name}.{fname}",
                                path=mf.rel_path,
                                line=line_no,
                                snippet=snippet_at(line_no),
                                detail=f"struct literal/pattern `{sname}`",
                            )
                        )

    # 3. Foreign write rule (`foreign_write`)
    if from_sys not in exempt_write_systems:
        # Track typed local variables for `insert_resource(var)` / `insert(var)`
        local_var_types: dict[str, StructInfo] = {}
        for sname, sinfo in imported_structs.items():
            v_re = re.compile(rf"\b([a-z_][a-z0-9_]*)\s*:\s*{re.escape(sname)}\b")
            for m in v_re.finditer(prod_code):
                local_var_types[m.group(1)] = sinfo

        def emit_write(offset: int, type_expr: str, via: str, require_ecs: str | None = None) -> None:
            line_no = line_of_offset(starts, offset)
            modp = line_mods[line_no - 1]
            cur_sys = system_for_modpath(modp, config) or from_sys
            if cur_sys in exempt_write_systems:
                return
            sinfo = resolve_type_ref(
                type_expr, modp, imported_structs, cat, crate_names, mf.is_bin_root, config
            )
            if sinfo is None or sinfo.system == cur_sys:
                return
            if require_ecs == "component" and not sinfo.is_component:
                return
            if require_ecs == "resource" and not sinfo.is_resource:
                return
            if is_write_excepted(cur_sys, sinfo.system, sinfo.name, config):
                return
            findings.append(
                Finding(
                    from_system=cur_sys,
                    to_system=sinfo.system,
                    rule="foreign_write",
                    item=sinfo.name,
                    path=mf.rel_path,
                    line=line_no,
                    snippet=snippet_at(line_no),
                    detail=via,
                )
            )

        # (a) ResMut<T>
        for m in RES_MUT_RE.finditer(prod_code):
            emit_write(m.start(), m.group(1), "ResMut")

        # (b) Query<... &mut T ...>, Single<... &mut T ...>, Populated<... &mut T ...>
        for qm in QUERY_START_RE.finditer(prod_code):
            lt_pos = qm.end() - 1
            gt_pos = find_matching_angle(prod_code, lt_pos)
            inner = prod_code[lt_pos + 1 : gt_pos]
            for mm in MUT_REF_IN_QUERY_RE.finditer(inner):
                emit_write(lt_pos + 1 + mm.start(), mm.group(1), "Query<&mut>")

        # (c) .resource_mut::<T>(), .get_resource_mut::<T>(), .get_mut::<T>(), .remove_resource::<T>(), .remove::<T>()
        for m in METHOD_MUT_RE.finditer(prod_code):
            method_text = prod_code[m.start() : m.end()]
            req = "component" if ".remove::<" in method_text else None
            emit_write(m.start(), m.group(1), "mut/remove method", require_ecs=req)

        # (d) .insert_resource(T ...)
        for m in INSERT_RES_RE.finditer(prod_code):
            open_paren = m.end() - 1
            close_paren = find_matching_bracket(prod_code, open_paren)
            arg = prod_code[open_paren + 1 : close_paren].strip()
            tm = re.match(r"^((?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Za-z_][A-Za-z0-9_]*)\s*(?:$|\(|\{|::)", arg)
            if tm:
                ident = tm.group(1)
                if ident in local_var_types and not arg[tm.end(1) :].lstrip().startswith("."):
                    sinfo = local_var_types[ident]
                    emit_write(m.start(), sinfo.name, "insert_resource(var)")
                elif ident[0].isupper() or "::" in ident:
                    emit_write(m.start(), ident, "insert_resource")

        # (e) .insert(T ...) on entities (only match known foreign #[derive(Component)] types)
        for m in INSERT_ENT_RE.finditer(prod_code):
            open_paren = m.end() - 1
            close_paren = find_matching_bracket(prod_code, open_paren)
            arg = prod_code[open_paren + 1 : close_paren]
            for tm in re.finditer(r"\b((?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Z][A-Za-z0-9_]*)\b", arg):
                emit_write(m.start(), tm.group(1), "entity.insert", require_ecs="component")
            for vm in re.finditer(r"\b([a-z_][a-z0-9_]*)\b", arg):
                vname = vm.group(1)
                if vname in local_var_types and local_var_types[vname].is_component:
                    emit_write(m.start(), local_var_types[vname].name, "entity.insert(var)", require_ecs="component")

    return findings


def check_crate_manifests(root: Path, config: dict) -> list[str]:
    """Verify L0 crates have no Bevy/Rapier/wgpu deps and crate deps obey layer rules."""
    errors: list[str] = []
    l0_crates = set(config.get("l0_crates", []))
    crate_layers = config.get("crate_layers", {})
    for crate_name, crate_rel in sorted(config["crates"].items()):
        manifest = root / crate_rel / "Cargo.toml"
        if not manifest.is_file():
            continue
        text = manifest.read_text(encoding="utf-8", errors="replace")
        if crate_name in l0_crates:
            for dep in FORBIDDEN_L0_DEPS:
                if re.search(rf"(?m)^\s*{re.escape(dep)}\b\s*[=.]", text):
                    errors.append(
                        f"{manifest.relative_to(root).as_posix()}: L0 crate `{crate_name}` must not depend on `{dep}`"
                    )
        if crate_name in crate_layers:
            src_layer = crate_layers[crate_name]
            for other_crate, dst_layer in crate_layers.items():
                if other_crate != crate_name and dst_layer > src_layer:
                    if re.search(rf"(?m)^\s*{re.escape(other_crate)}\b\s*[=.]", text):
                        errors.append(
                            f"{manifest.relative_to(root).as_posix()}: L{src_layer} crate `{crate_name}` must not depend on higher L{dst_layer} crate `{other_crate}`"
                        )
    return errors


def scan_tree(root: Path, config: dict) -> tuple[dict[str, int], list[Finding], list[str]]:
    modules, _ = discover_modules(root, config)
    cat = build_catalog(modules, config)
    findings: list[Finding] = []
    for mf in modules:
        findings.extend(scan_module(mf, cat, config))
    findings.sort(key=lambda f: (f.from_system, f.to_system, f.rule, f.item, f.path, f.line))
    counts: Counter[str] = Counter()
    for f in findings:
        counts[f.edge_key()] += 1
    manifest_errors = check_crate_manifests(root, config)
    return dict(sorted(counts.items())), findings, manifest_errors


def read_baseline(path: Path) -> tuple[dict[str, int], int]:
    data = load_json(path, "baseline.json")
    if data.get("format_version") != 1:
        raise RatchetError(
            f"baseline.json: unsupported format_version {data.get('format_version')!r}"
        )
    counts = data.get("counts")
    revision = data.get("revision", 1)
    if not isinstance(counts, dict):
        raise RatchetError(f"baseline.json {path} has no 'counts' object")
    if not isinstance(revision, int) or isinstance(revision, bool) or revision < 0:
        raise RatchetError(f"baseline.json {path} has invalid 'revision'")
    for key, value in counts.items():
        if not isinstance(key, str) or not isinstance(value, int) or isinstance(value, bool) or value < 0:
            raise RatchetError(f"baseline.json {path} has invalid count for {key!r}")
    return counts, revision


def write_baseline(path: Path, counts: dict[str, int], revision: int) -> None:
    doc = {"format_version": 1, "counts": dict(sorted(counts.items())), "revision": revision}
    text = json.dumps(doc, indent=2) + "\n"
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="\n") as handle:
        handle.write(text)


def git(root: Path, *args: str) -> str:
    cmd = ["git", "-C", str(root), "-c", "core.quotePath=false", *args]
    res = subprocess.run(
        cmd,
        text=True,
        encoding="utf-8",
        errors="replace",
        capture_output=True,
        check=False,
    )
    if res.returncode != 0:
        msg = res.stderr.strip() or res.stdout.strip()
        raise RatchetError(f"{' '.join(cmd)}: {msg}")
    return res.stdout


def read_base_baseline(root: Path, merge_base: str, baseline_rel: str) -> dict[str, int] | None:
    res = subprocess.run(
        ["git", "-C", str(root), "show", f"{merge_base}:{baseline_rel}"],
        text=True,
        encoding="utf-8",
        errors="replace",
        capture_output=True,
        check=False,
    )
    if res.returncode != 0:
        return None
    try:
        data = json.loads(res.stdout)
    except ValueError as exc:
        raise RatchetError(f"invalid base {baseline_rel} at {merge_base}: {exc}") from exc
    if not isinstance(data, dict):
        raise RatchetError(f"base {baseline_rel} at {merge_base} must be a JSON object")
    counts = data.get("counts")
    if not isinstance(counts, dict):
        raise RatchetError(f"base {baseline_rel} at {merge_base} has non-object 'counts'")
    return counts


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=Path("."), help="repository root")
    parser.add_argument("--config", type=Path, help=f"default: {DEFAULT_CONFIG}")
    parser.add_argument("--baseline", type=Path, help=f"default: {DEFAULT_BASELINE}")
    parser.add_argument("--base", help="git revision to verify baseline did not rise against")
    parser.add_argument("--check", action="store_true", help="check tree against baseline.json")
    parser.add_argument("--audit-tree", action="store_true", help="print every boundary hit")
    parser.add_argument(
        "--update-baseline",
        action="store_true",
        help="write current edge counts to baseline.json",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="fail if any baseline entry is strictly above the measured count",
    )
    args = parser.parse_args(argv)

    root = args.root.resolve()
    config_path = args.config if args.config else root / DEFAULT_CONFIG
    baseline_path = args.baseline if args.baseline else root / DEFAULT_BASELINE
    if not config_path.is_absolute():
        config_path = root / config_path
    if not baseline_path.is_absolute():
        baseline_path = root / baseline_path

    try:
        config = load_config(config_path)
    except RatchetError as exc:
        print(f"boundary ratchet: {exc}", file=sys.stderr)
        return 2

    measured, findings, manifest_errors = scan_tree(root, config)

    if args.audit_tree:
        for f in findings:
            extra = f" ({f.detail})" if f.detail else ""
            print(
                f"{f.path}:{f.line}: [{f.rule}] {f.from_system} -> {f.to_system}: "
                f"{f.item}{extra} | {f.snippet}"
            )
        by_rule = Counter(f.rule for f in findings)
        summary = ", ".join(f"{k}={v}" for k, v in sorted(by_rule.items()))
        print(
            f"boundary ratchet tree scan: {len(findings)} hit(s) across {len(measured)} edge(s) ({summary})"
        )
        return 1 if manifest_errors else 0

    if args.update_baseline:
        prev_rev = 0
        if baseline_path.is_file():
            try:
                _, prev_rev = read_baseline(baseline_path)
            except RatchetError:
                prev_rev = 0
        write_baseline(baseline_path, measured, prev_rev + 1)
        by_rule = Counter()
        for k, cnt in measured.items():
            rule = k.split("|")[2]
            by_rule[rule] += cnt
        summary = ", ".join(f"{k}={v}" for k, v in sorted(by_rule.items()))
        print(
            f"boundary ratchet: wrote {baseline_path} (revision {prev_rev + 1}, "
            f"{len(measured)} edges, {sum(measured.values())} total hits: {summary})"
        )
        return 0

    try:
        baseline_counts, revision = read_baseline(baseline_path)
    except RatchetError as exc:
        print(f"boundary ratchet: {exc}", file=sys.stderr)
        return 2

    failed = False
    for err in manifest_errors:
        print(f"boundary ratchet: {err}", file=sys.stderr)
        failed = True

    by_edge: dict[str, list[Finding]] = defaultdict(list)
    for f in findings:
        by_edge[f.edge_key()].append(f)

    lowered: list[str] = []
    for key, count in sorted(measured.items()):
        limit = baseline_counts.get(key)
        if limit is None:
            print(f"boundary ratchet: NEW edge {key} (count={count})", file=sys.stderr)
            for hit in by_edge[key][:5]:
                print(f"  {hit.path}:{hit.line}: {hit.snippet}", file=sys.stderr)
            failed = True
        elif count > limit:
            print(
                f"boundary ratchet: RAISED edge {key} ({count} > baseline {limit})",
                file=sys.stderr,
            )
            for hit in by_edge[key][:5]:
                print(f"  {hit.path}:{hit.line}: {hit.snippet}", file=sys.stderr)
            failed = True
        elif count < limit:
            lowered.append(f"{key} ({count} < {limit})")

    for key, limit in sorted(baseline_counts.items()):
        if key not in measured and limit > 0:
            lowered.append(f"{key} (0 < {limit})")

    if args.base:
        try:
            mb_lines = git(root, "merge-base", args.base, "HEAD").splitlines()
            if not mb_lines or not mb_lines[0].strip():
                raise RatchetError(f"{args.base} and HEAD have no merge base")
            merge_base = mb_lines[0].strip()
            try:
                baseline_rel = baseline_path.relative_to(root).as_posix()
            except ValueError:
                baseline_rel = DEFAULT_BASELINE.as_posix()
            base_counts = read_base_baseline(root, merge_base, baseline_rel)
        except RatchetError as exc:
            print(f"boundary ratchet: {exc}", file=sys.stderr)
            return 2

        if base_counts is not None:
            for key, limit in sorted(baseline_counts.items()):
                base_limit = base_counts.get(key, 0)
                if limit > base_limit:
                    print(
                        f"boundary ratchet: baseline for {key} rose above {merge_base[:12]} "
                        f"({base_limit} -> {limit}); baseline may only go down",
                        file=sys.stderr,
                    )
                    failed = True

    if failed:
        print(
            "boundary ratchet: use the owning system's public API instead of adding cross-system "
            "private reaches, foreign field accesses, or foreign writes.",
            file=sys.stderr,
        )
        return 1

    if lowered:
        print(
            f"boundary ratchet: count fell for {len(lowered)} edge(s) (e.g. {lowered[0]}). "
            "Lower the baseline with `python3 -B tools/boundary_ratchet/boundary_ratchet.py --update-baseline`.",
            file=sys.stderr,
        )
        if args.strict:
            return 1

    by_rule = Counter()
    for k, cnt in measured.items():
        by_rule[k.split("|")[2]] += cnt
    summary = ", ".join(f"{k}={v}" for k, v in sorted(by_rule.items()))
    print(
        f"boundary ratchet: ok (revision {revision}, {len(measured)} edges, "
        f"{sum(measured.values())} hits: {summary})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
