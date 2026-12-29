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

try:
    import tomllib  # Python 3.11+
except ModuleNotFoundError:  # pragma: no cover - Python 3.9/3.10 fallback
    tomllib = None

DEFAULT_CONFIG = Path("tools/boundary_ratchet/config.json")
DEFAULT_BASELINE = Path("tools/boundary_ratchet/baseline.json")

FORBIDDEN_L0_PREFIXES = ("bevy", "rapier", "wgpu")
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


_RAW_STR_RE = re.compile(r'(?:b|c)?r(#*)"')
_CFG_TEST_RE = re.compile(r"#\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\b)")
_CFG_TEST_ATTR_RE = re.compile(r"#\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\b)[^\]]*\]")
_PATH_ATTR_RE = re.compile(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]')
_BRACE_RE = re.compile(r"[{}]")
_PARAM_NAME_RE = re.compile(r"^\s*(?:mut\s+|ref\s+)*([a-z_][a-z0-9_]*)\s*:")
_CLOSURE_PARAM_RE = re.compile(r"^\s*(?:mut\s+|ref\s+)*([a-z_][a-z0-9_]*)\s*(?::|$)")
_INSERT_RES_TYPE_RE = re.compile(
    r"^((?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Za-z_][A-Za-z0-9_]*)\s*(?:$|\(|\{|::)"
)
_INSERT_ENT_TYPE_RE = re.compile(r"\b((?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Z][A-Za-z0-9_]*)\b")
_SELF_REBIND_PREFIX_RE = re.compile(r"^(?:&(?:\s*mut\s+)?\s*\*?\s*)?([A-Za-z_][A-Za-z0-9_]*)\b")
_STRUCT_FIELD_IDENT_RE = re.compile(r"(?<![.\w])([A-Za-z_][A-Za-z0-9_]*)\s*(?::|,|$)")
_COMP_DERIVE_RE = re.compile(r"\bComponent\b")
_RES_DERIVE_RE = re.compile(r"\bResource\b")
_VAR_CAND_RE = re.compile(r"(?<![.\w:])([a-z_][a-z0-9_]*)(?!\s*[.(:{])")
_AS_ALIAS_RE = re.compile(r"^(.*?)\s+as\s+([A-Za-z_][A-Za-z0-9_]*)\s*$")
_INCLUDE_MACRO_RE = re.compile(r"\binclude\s*!\s*\(")
_INCLUDE_STR_RE = re.compile(r'^\s*"([^"]+\.rs)"\s*$')


def _fallback_mask_with_comments(text: str) -> tuple[str, list[tuple[int, int]]]:
    """Strip comments and string/char literals while preserving line numbers and columns."""
    out = list(text)
    comments: list[tuple[int, int]] = []
    n = len(text)
    raw_re = _RAW_STR_RE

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
    if "cfg" not in code or "test" not in code:
        return []
    if _UNWRAP is not None:
        return _UNWRAP.cfg_test_spans(code)
    spans: list[tuple[int, int]] = []
    for m in _CFG_TEST_ATTR_RE.finditer(code):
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
    pos = text.find("\n")
    while pos != -1:
        starts.append(pos + 1)
        pos = text.find("\n", pos + 1)
    return starts


def line_of_offset(starts: list[int], offset: int) -> int:
    """1-based line number for 0-based byte/char offset."""
    return bisect_right(starts, offset)


def test_line_numbers(
    code: str,
    is_test_only: bool,
    *,
    lines: list[str] | None = None,
    starts: list[int] | None = None,
) -> set[int]:
    """Return 1-based line numbers belonging to #[cfg(test)] blocks."""
    if is_test_only:
        line_count = len(lines) if lines is not None else len(code.splitlines())
        return set(range(1, line_count + 1))
    spans = cfg_test_spans_for(code)
    if not spans:
        return set()
    if starts is None:
        starts = line_starts(code)
    out: set[int] = set()
    for start, end in spans:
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
class ParsedModule:
    raw: str
    clean: str
    raw_lines: list[str]
    lines: list[str]
    starts: list[int]
    t_lines: set[int]
    line_mods: list[str]
    inline_pub: dict[str, bool]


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
    _parsed: ParsedModule | None = field(default=None, repr=False, compare=False)


def get_parsed_module(mf: ModuleFile) -> ParsedModule:
    if mf._parsed is not None:
        return mf._parsed
    raw = mf.path.read_text(encoding="utf-8", errors="replace")
    clean = mask_code(raw)
    raw_lines = raw.splitlines()
    lines = clean.splitlines()
    starts = line_starts(clean)
    t_lines = test_line_numbers(clean, mf.is_test_only, lines=lines, starts=starts)
    line_mods, inline_pub = compute_line_modpaths(lines, mf.modpath, mf.effective_public, t_lines)
    mf._parsed = ParsedModule(
        raw=raw,
        clean=clean,
        raw_lines=raw_lines,
        lines=lines,
        starts=starts,
        t_lines=t_lines,
        line_mods=line_mods,
        inline_pub=inline_pub,
    )
    return mf._parsed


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


_MODPATH_INDEX_CACHE: dict[int, tuple[dict, int, dict[str, str], dict[str, str | None]]] = {}


def _modpath_lookup_tables(config: dict) -> tuple[dict[str, str], dict[str, str | None]]:
    """Build or reuse an O(depth) `mod_prefix -> system` map and memo dict for `config`."""
    systems = config["systems"]
    cid = id(config)
    cached = _MODPATH_INDEX_CACHE.get(cid)
    if cached is not None and cached[0] is systems and cached[1] == len(systems):
        return cached[2], cached[3]
    prefix_map: dict[str, str] = {}
    for sys_name, sys_cfg in systems.items():
        for mod_prefix in sys_cfg.get("modules", ()):
            if mod_prefix not in prefix_map:
                prefix_map[mod_prefix] = sys_name
    memo: dict[str, str | None] = {}
    if len(_MODPATH_INDEX_CACHE) > 32:
        _MODPATH_INDEX_CACHE.clear()
    _MODPATH_INDEX_CACHE[cid] = (systems, len(systems), prefix_map, memo)
    return prefix_map, memo


def system_for_modpath(modpath: str, config: dict) -> str | None:
    """Resolve `modpath` (e.g. `streaming::lod`) to a configured system using longest prefix."""
    prefix_map, memo = _modpath_lookup_tables(config)
    if modpath in memo:
        return memo[modpath]
    cur = modpath
    found: str | None = None
    while True:
        hit = prefix_map.get(cur)
        if hit is not None:
            found = hit
            break
        sep = cur.rfind("::")
        if sep < 0:
            break
        cur = cur[:sep]
    memo[modpath] = found
    return found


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
    raw_re = _RAW_STR_RE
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


def parse_mod_decls(raw_src: str, clean_src: str | None = None) -> list[dict[str, object]]:
    masked = clean_src if clean_src is not None else mask_code(raw_src)
    decls: list[dict[str, object]] = []
    pending_clean_attrs: list[str] = []
    pending_raw_attrs: list[str] = []
    brace_depth = 0
    inline_stack: list[dict[str, object]] = []

    for line, raw_line in zip(masked.splitlines(), raw_src.splitlines()):
        while True:
            s = line.strip()
            if not s.startswith("#["):
                break
            rel_idx = line.find("#[")
            close_idx = find_matching_bracket(line, rel_idx + 1)
            pending_clean_attrs.append(line[rel_idx : close_idx + 1])
            pending_raw_attrs.append(raw_line[rel_idx : close_idx + 1])
            line = line[close_idx + 1 :]
            raw_line = raw_line[close_idx + 1 :]
        s = line.strip()
        if not s:
            continue

        if "mod" in line:
            m = MOD_DECL_RE.match(line)
            if m:
                vis = (m.group(1) or "private").strip()
                name = m.group(2)
                clean_attrs_text = " ".join(pending_clean_attrs)
                raw_attrs_text = " ".join(pending_raw_attrs)
                is_test = bool(
                    any(bool(a["is_test"]) for a in inline_stack)
                    or _CFG_TEST_RE.search(clean_attrs_text)
                )
                path_m = _PATH_ATTR_RE.search(raw_attrs_text)
                ancestry = [
                    (str(a["name"]), str(a["vis"]), a["path"]) for a in inline_stack
                ]
                decls.append(
                    {
                        "name": name,
                        "vis": vis,
                        "is_test": "1" if is_test else "",
                        "path": path_m.group(1) if path_m else None,
                        "inline_ancestry": ancestry,
                    }
                )
                pending_clean_attrs.clear()
                pending_raw_attrs.clear()
                continue

            im = INLINE_MOD_RE.match(line)
            if im:
                mvis = (im.group(1) or "private").strip()
                mname = im.group(2)
                clean_attrs_text = " ".join(pending_clean_attrs)
                raw_attrs_text = " ".join(pending_raw_attrs)
                m_is_test = bool(
                    any(bool(a["is_test"]) for a in inline_stack)
                    or _CFG_TEST_RE.search(clean_attrs_text)
                )
                m_path_m = _PATH_ATTR_RE.search(raw_attrs_text)
                m_path = m_path_m.group(1) if m_path_m else None
                opens = line.count("{")
                closes = line.count("}")
                if opens > closes:
                    inline_stack.append(
                        {
                            "depth": brace_depth,
                            "name": mname,
                            "vis": mvis,
                            "is_test": m_is_test,
                            "path": m_path,
                        }
                    )
                brace_depth += opens - closes
                while inline_stack and brace_depth <= int(inline_stack[-1]["depth"]):
                    inline_stack.pop()
                pending_clean_attrs.clear()
                pending_raw_attrs.clear()
                continue

        if s and not s.startswith("#["):
            pending_clean_attrs.clear()
            pending_raw_attrs.clear()

        if "{" in line or "}" in line:
            if not inline_stack:
                brace_depth += line.count("{") - line.count("}")
            else:
                for ch in line:
                    if ch == "{":
                        brace_depth += 1
                    elif ch == "}":
                        brace_depth -= 1
                        while inline_stack and brace_depth <= int(inline_stack[-1]["depth"]):
                            inline_stack.pop()

    return decls


def resolve_mod_file(
    parent_file: Path,
    mod_name: str,
    explicit_path: str | None,
    inline_ancestry: Iterable[tuple[str, str, str | None]] = (),
) -> Path | None:
    ancestry = list(inline_ancestry)
    parent_dir = parent_file.parent
    is_mod_root = parent_file.name in ("lib.rs", "main.rs", "mod.rs")
    stem_dir = parent_dir if is_mod_root else (parent_dir / parent_file.stem)
    for anc_name, _anc_vis, anc_path in ancestry:
        stem_dir = stem_dir / (anc_path if anc_path else anc_name)
    if explicit_path:
        bases = (stem_dir, parent_dir) if ancestry else (parent_dir, stem_dir)
        for base in bases:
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
        crate_mod_prefix = "" if crate_name == "engine" else crate_name.replace("-", "_")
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
                if crate_name == "engine":
                    sys_name = system_for_modpath(modpath, config) or system_for_relpath(rel, config)
                else:
                    sys_name = system_for_relpath(rel, config) or system_for_modpath(modpath, config)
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

                parsed = get_parsed_module(mf)

                for child in parse_mod_decls(parsed.raw, clean_src=parsed.clean):
                    cname = str(child["name"])
                    ancestry = child.get("inline_ancestry") or ()
                    cpath = resolve_mod_file(resolved_p, cname, child["path"], ancestry)  # type: ignore[arg-type]
                    if cpath is None:
                        continue
                    cvis = str(child["vis"] or "private")
                    anc_names = [a[0] for a in ancestry]  # type: ignore[index]
                    c_modpath = "::".join([modpath, *anc_names, cname])
                    anc_pub = all(a[1] == "pub" for a in ancestry)  # type: ignore[index]
                    walk(
                        cpath,
                        c_modpath,
                        eff_pub and anc_pub and (cvis == "pub"),
                        cvis,
                        mf.is_test_only or bool(child["is_test"]),
                    )

                if "include!" in parsed.clean:
                    for inc_m in re.finditer(r"\binclude\s*!\s*\(", parsed.clean):
                        open_p = inc_m.end() - 1
                        close_p = find_matching_bracket(parsed.clean, open_p)
                        raw_arg = parsed.raw[open_p + 1 : close_p]
                        str_m = re.match(r'^\s*"([^"]+\.rs)"\s*$', raw_arg)
                        if not str_m:
                            continue
                        inc_rel = str_m.group(1)
                        inc_path = (resolved_p.parent / inc_rel).resolve()
                        if inc_path.is_file() and inc_path not in visited:
                            inc_line = line_of_offset(parsed.starts, inc_m.start())
                            walk(
                                inc_path,
                                f"{modpath}::{inc_path.stem}",
                                False,
                                "private",
                                mf.is_test_only or (inc_line in parsed.t_lines),
                            )

            for decl in parse_mod_decls(lib_raw):
                name = str(decl["name"])
                ancestry = decl.get("inline_ancestry") or ()
                fpath = resolve_mod_file(lib_path, name, decl["path"], ancestry)  # type: ignore[arg-type]
                if fpath is None:
                    continue
                vis = str(decl["vis"] or "private")
                anc_names = [a[0] for a in ancestry]  # type: ignore[index]
                root_parts = [crate_mod_prefix] if crate_mod_prefix else []
                top_modpath = "::".join([*root_parts, *anc_names, name])
                anc_pub = all(a[1] == "pub" for a in ancestry)  # type: ignore[index]
                walk(
                    fpath,
                    top_modpath,
                    anc_pub and (vis == "pub"),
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
        line = lines[i]
        if "use " not in line and "use\t" not in line:
            i += 1
            continue
        m = USE_STMT_RE.match(line)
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
    crate_name: str = "engine",
    normalize_type: bool = True,
) -> tuple[str, str, str] | None:
    """Resolve `crate::` / `super::` / `self::` / `<crate>::` segments.

    Returns `(root_kind_or_crate, target_modpath, item_name)` where `target_modpath`
    is the module holding `item_name` (or `item_name == "self"` / `"*"`).
    """
    if not segs:
        return None
    norm_crates = {c.replace("-", "_"): c for c in crate_names}
    norm_cur_crate = crate_name.replace("-", "_")
    cur_parts = [] if is_bin_root else current_modpath.split("::")
    head = segs[0]
    crate_prefix = "crate"
    if head == "crate":
        rest = segs[1:] if norm_cur_crate == "engine" else [norm_cur_crate, *segs[1:]]
    elif head == norm_cur_crate and is_bin_root:
        rest = segs[1:] if norm_cur_crate == "engine" else [norm_cur_crate, *segs[1:]]
    elif head in norm_crates and head != norm_cur_crate:
        crate_prefix = norm_crates[head]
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
    if normalize_type and len(rest) >= 3 and rest[-2] and rest[-2][0].isupper():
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
    # (modpath, exported_name) -> (orig_modpath, orig_item, reexport_vis, line_no, file_rel)
    reexports: dict[tuple[str, str], tuple[str, str, str, int, str]] = field(default_factory=dict)
    # modpath -> {exported_name: (orig_modpath, orig_item, reexport_vis, line_no, file_rel)}
    reexports_by_mod: dict[str, dict[str, tuple[str, str, str, int, str]]] = field(default_factory=lambda: defaultdict(dict))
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
        if "mod" in line:
            im = INLINE_MOD_RE.match(line)
            if im:
                mvis = (im.group(1) or "private").strip()
                mname = im.group(2)
                new_mod = f"{cur_mod}::{mname}"
                in_test = line_no in test_lines
                new_pub = False if in_test else (cur_pub and (mvis == "pub"))
                if not in_test:
                    inline_eff_pub[new_mod] = new_pub
                opens = line.count("{")
                closes = line.count("}")
                if opens > closes:
                    stack.append((new_mod, brace_depth + 1, new_pub))
                brace_depth += opens - closes
                continue
        if "{" in line or "}" in line:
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
        parsed = get_parsed_module(mf)
        clean = parsed.clean
        lines = parsed.lines
        starts = parsed.starts
        t_lines = parsed.t_lines
        line_mods = parsed.line_mods
        for mp, ep in parsed.inline_pub.items():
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

            line_base_off = starts[i]
            s = line.strip()
            consumed_empty = False
            while s.startswith("#["):
                rel_idx = line.find("#[")
                attr_start = line_base_off + rel_idx
                close_bracket = find_matching_bracket(clean, attr_start + 1)
                attr_text = clean[attr_start : close_bracket + 1]
                if "derive" in attr_text:
                    recent_derives.append(attr_text)
                end_line_idx = line_of_offset(starts, close_bracket) - 1
                i = end_line_idx
                line_no = i + 1
                cur_mod = line_mods[i]
                col_after = close_bracket + 1 - starts[i]
                line = lines[i][col_after:]
                line_base_off = starts[i] + col_after
                s = line.strip()
                if not s:
                    consumed_empty = True
                    break
            if consumed_empty:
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

                    derive_text = " ".join(recent_derives)
                    is_comp = bool(re.search(r"\bComponent\b", derive_text))
                    is_res = bool(re.search(r"\bResource\b", derive_text))
                    if kind == "struct" or (kind == "enum" and (is_comp or is_res)):
                        fields: dict[str, str] = {}
                        if kind == "struct":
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
                                    for fm in re.finditer(
                                        r"(?:^|[,{])\s*(pub(?:\s*\([^)]*\))?)?\s*([a-z_][a-z0-9_]*)\s*:",
                                        l2,
                                    ):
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
                resolved = resolve_segments(segs, modp, crate_names, mf.is_bin_root, crate_name=mf.crate_name)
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
                    reexport_val = (dst_mod, item, vis, line_no, mf.rel_path)
                    cat.reexports[(modp, exported)] = reexport_val
                    cat.reexports_by_mod[modp][exported] = reexport_val

    return cat


def _resolve_glob_targets(
    cat: Catalog,
    modpath: str,
    item: str,
    visited_mods: set[str],
) -> list[tuple[str, str, str]]:
    """Return candidate `(orig_mod, orig_item, effective_vis)` targets for a glob re-export."""
    if modpath in visited_mods:
        return []
    visited_mods = visited_mods | {modpath}
    out: list[tuple[str, str, str]] = []
    for glob_mod, glob_vis, _, _ in cat.glob_reexports.get(modpath, []):
        if glob_mod in visited_mods:
            continue
        if (glob_mod, item) in cat.reexports:
            out.append((glob_mod, item, glob_vis))
            continue
        if (
            (glob_mod, item) in cat.item_vis
            or (glob_mod, item) in cat.structs
            or f"{glob_mod}::{item}" in cat.mod_eff_pub
        ):
            out.append((glob_mod, item, glob_vis))
            continue
        sub = _resolve_glob_targets(cat, glob_mod, item, visited_mods)
        for omod, oitem, sub_vis in sub:
            comb_vis = sub_vis if glob_vis == "pub" else glob_vis
            out.append((omod, oitem, comb_vis))
    return out


def follow_reexports(
    cat: Catalog,
    dst_mod: str,
    item: str,
    config: dict,
) -> tuple[str, str, bool, bool]:
    """Follow `pub use` and glob re-exports from `(dst_mod, item)`.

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
        if entry is not None:
            orig_mod, orig_item, vis, _, _ = entry
        elif (
            (cur_mod, cur_item) in cat.item_vis
            or (cur_mod, cur_item) in cat.structs
            or f"{cur_mod}::{cur_item}" in cat.mod_eff_pub
        ):
            break
        elif cur_item not in ("*", "self"):
            visited_mods = {m for m, it in seen if it == cur_item and m != cur_mod}
            cands = _resolve_glob_targets(cat, cur_mod, cur_item, visited_mods)
            distinct_targets = {(m, it) for m, it, _ in cands}
            if len(distinct_targets) != 1:
                break
            orig_mod, orig_item, _ = cands[0]
            vis = "pub" if any(v == "pub" for _, _, v in cands) else cands[0][2]
        else:
            break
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
        is_mod_import = orig_item == "self"
        if orig_item != "self" and f"{check_mod}::{orig_item}" in cat.mod_eff_pub:
            check_mod = f"{check_mod}::{orig_item}"
            is_mod_import = True
        sys_modules = sys_cfg.get("modules", [])
        in_api_mod = (
            check_mod == "api"
            or check_mod.startswith("api::")
            or any(
                check_mod == f"{m}::api" or check_mod.startswith(f"{m}::api::")
                for m in sys_modules
            )
        )
        qualified = check_mod if is_mod_import else f"{check_mod}::{orig_item}"
        if not in_api_mod:
            if qualified not in api_items:
                return False, f"non-API item `{qualified}`"
        elif not is_mod_import and api_items:
            if orig_item not in api_items and qualified not in api_items:
                return False, f"non-API item `{qualified}`"
    return True, ""


INLINE_PATH_RE = re.compile(
    r"\b((?:crate|super|self|engine)(?:::[A-Za-z_][A-Za-z0-9_]*){2,})"
)
TYPE_PATH_PAT = r"(?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Z][A-Za-z0-9_]*"
BIND_RE = re.compile(
    rf"\b([a-z_][a-z0-9_]*)\s*:\s*"
    rf"(?:&(?:\s*'[a-z_]+)?\s*(?:mut\s+)?)?"
    rf"(?:Option\s*<\s*)?"
    rf"(?:(?:ResMut|Res|Single|Populated|Arc|Box|Mutex|RwLock)\s*<\s*)?"
    rf"(?:'[A-Za-z_][A-Za-z0-9_]*\s*,\s*)?"
    rf"(?:&(?:\s*'[a-z_]+)?\s*(?:mut\s+)?)?({TYPE_PATH_PAT})\b"
)
FIELD_ACCESS_RE = re.compile(r"\b([a-z_][a-z0-9_]*)\.([a-z_][a-z0-9_]*)\b(?!\s*\()")
FN_HEAD_RE = re.compile(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)\b")
LET_STMT_RE = re.compile(r"\blet\s+(?:mut\s+)?([a-z_][a-z0-9_]*)\b")
FOR_BIND_RE = re.compile(r"\bfor\s+(?:mut\s+)?([a-z_][a-z0-9_]*)\s+in\b")
RES_MUT_RE = re.compile(rf"\bResMut\s*<\s*(?:'[A-Za-z_][A-Za-z0-9_]*\s*,\s*)?((?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Za-z_][A-Za-z0-9_]*)\b")
QUERY_START_RE = re.compile(r"\b(?:Query|Single|Populated)\s*<")
MUT_REF_IN_QUERY_RE = re.compile(r"&\s*(?:'[A-Za-z_][A-Za-z0-9_]*\s+)?mut\s+((?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Za-z_][A-Za-z0-9_]*)\b")
METHOD_MUT_RE = re.compile(
    r"\.\s*(?:resource_mut|get_resource_mut|get_mut|remove_resource|remove)\s*::\s*<\s*((?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Za-z_][A-Za-z0-9_]*)\s*>"
)
INSERT_RES_RE = re.compile(r"\.\s*insert_resource\s*\(")
INSERT_ENT_RE = re.compile(r"\.\s*(?:insert|insert_if_new|try_insert)\s*\(")
LIT_HEAD_RE = re.compile(rf"\b({TYPE_PATH_PAT})\s*\{{")
RESOURCE_CALL_START_RE = re.compile(
    rf"^\s*(?:&\s*(?:mut\s+)?)?(?:\*?\s*[A-Za-z_][A-Za-z0-9_]*"
    rf"(?:\s*\.\s*[a-z_][a-z0-9_]*(?:\s*\(\s*\))?)*)"
    rf"\s*\.\s*(?:resource|get_resource|get_resource_mut|resource_mut)"
    rf"\s*::\s*<\s*({TYPE_PATH_PAT})\s*>\s*\(\s*\)"
)
CONSTRUCTOR_CALL_RE = re.compile(
    rf"^\s*(?:&(?:\s*mut\s+)?)?({TYPE_PATH_PAT})::(?:default|new)\s*\("
)
IF_LET_SOME_RE = re.compile(
    r"\b(?:if|while)\s+let\s+Some\s*\(\s*(?:mut\s+)?([a-z_][a-z0-9_]*)\s*\)\s*="
)
LET_ELSE_SOME_RE = re.compile(
    r"\blet\s+Some\s*\(\s*(?:mut\s+)?([a-z_][a-z0-9_]*)\s*\)\s*="
)
CLOSURE_START_RE = re.compile(r"(?:^|[=(,\s{!])(?:move\s+)?\|")

ZERO_ARG_IDENTITY_METHODS = frozenset({
    "clone",
    "cloned",
    "copied",
    "as_ref",
    "as_mut",
    "as_deref",
    "as_deref_mut",
    "unwrap",
    "unwrap_or_default",
    "into_inner",
    "ok",
})
ONE_ARG_IDENTITY_METHODS = frozenset({
    "expect",
    "ok_or",
    "ok_or_else",
    "unwrap_or",
    "unwrap_or_else",
    "filter",
})
_METHOD_NAME_RE = re.compile(r"[a-z_][a-z0-9_]*")
_TRAILING_TOKEN_RE = re.compile(r"(->|\b[a-z_][a-z0-9_]*)\s*$")


def _find_matching_paren(text: str, open_idx: int) -> int | None:
    depth = 0
    for i in range(open_idx, len(text)):
        ch = text[i]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return i
    return None


def _consume_identity_suffixes(text: str, pos: int) -> bool:
    """Return True iff `text[pos:]` consists solely of identity-preserving suffixes."""
    n = len(text)
    while pos < n and text[pos].isspace():
        pos += 1
    while pos < n:
        if text[pos] == "?":
            pos += 1
        elif text[pos] == ".":
            pos += 1
            while pos < n and text[pos].isspace():
                pos += 1
            mm = _METHOD_NAME_RE.match(text, pos)
            if not mm:
                return False
            mname = mm.group(0)
            pos = mm.end()
            while pos < n and text[pos].isspace():
                pos += 1
            if pos >= n or text[pos] != "(":
                return False
            close_idx = _find_matching_paren(text, pos)
            if close_idx is None:
                return False
            if mname in ZERO_ARG_IDENTITY_METHODS:
                if text[pos + 1 : close_idx].strip():
                    return False
            elif mname not in ONE_ARG_IDENTITY_METHODS:
                return False
            pos = close_idx + 1
        else:
            return False
        while pos < n and text[pos].isspace():
            pos += 1
    return True


def _preceding_keyword(text: str, start: int) -> str:
    """Return the token immediately before `text[:start]` without slicing the whole prefix."""
    i = start
    while i > 0 and text[i - 1].isspace():
        i -= 1
    lo = max(0, i - 32)
    m = _TRAILING_TOKEN_RE.search(text, lo, i)
    return m.group(1) if m else ""


def _find_top_level_else(text: str) -> int | None:
    """Return the offset of top-level `else` in `let ... else { ... }` or None."""
    paren = bracket = brace = 0
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == "(":
            paren += 1
        elif ch == ")":
            paren = max(0, paren - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            bracket = max(0, bracket - 1)
        elif ch == "{":
            brace += 1
        elif ch == "}":
            brace = max(0, brace - 1)
        elif (
            paren == 0
            and bracket == 0
            and brace == 0
            and text.startswith("else", i)
            and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
            and (i + 4 >= n or not (text[i + 4].isalnum() or text[i + 4] == "_"))
        ):
            return i
        i += 1
    return None


def normalize_type_expr(type_expr: str) -> str:
    """Strip trailing `::assoc_fn` or `::Variant` segments after an uppercase type."""
    if "::" not in type_expr:
        return type_expr
    segs = [s.strip() for s in type_expr.split("::") if s.strip()]
    while len(segs) >= 2 and segs[-2] and segs[-2][0].isupper():
        segs.pop()
    return "::".join(segs)


def _lookup_in_mod_chain(by_mod: dict[str, dict[str, object]], modp: str, key: str):
    cur = modp
    while cur:
        bucket = by_mod.get(cur)
        if bucket is not None and key in bucket:
            return bucket[key]
        if "::" not in cur:
            break
        cur = cur.rsplit("::", 1)[0]
    return None


def _resolve_type_segments(
    type_expr: str,
    file_modpath: str,
    imported_structs: dict[str, StructInfo],
    cat: Catalog,
    crate_names: set[str],
    is_bin_root: bool,
    config: dict,
    imported_mods: dict[str, str] | None = None,
    crate_name: str = "engine",
) -> StructInfo | None:
    if "::" not in type_expr:
        return imported_structs.get(type_expr)
    segs = [s.strip() for s in type_expr.split("::") if s.strip()]
    resolved = resolve_segments(
        segs, file_modpath, crate_names, is_bin_root, crate_name=crate_name, normalize_type=False
    )
    if resolved is not None and resolved[0] == "crate":
        _, dmod, ditem = resolved
        omod, oitem, _, _ = follow_reexports(cat, dmod, ditem, config)
        if (omod, oitem) in cat.structs:
            return cat.structs[(omod, oitem)]
    if imported_mods and segs and segs[0] in imported_mods and len(segs) >= 2:
        base_mod = imported_mods[segs[0]]
        dmod = "::".join([base_mod, *segs[1:-1]]) if len(segs) > 2 else base_mod
        ditem = segs[-1]
        omod, oitem, _, _ = follow_reexports(cat, dmod, ditem, config)
        if (omod, oitem) in cat.structs:
            return cat.structs[(omod, oitem)]
    return None


def resolve_type_ref(
    type_expr: str,
    file_modpath: str,
    imported_structs: dict[str, StructInfo],
    cat: Catalog,
    crate_names: set[str],
    is_bin_root: bool,
    config: dict,
    imported_mods: dict[str, str] | None = None,
    crate_name: str = "engine",
) -> StructInfo | None:
    """Resolve a type reference like `StreamingMetrics`, `A::StateA`, or `StateA::default`."""
    direct = _resolve_type_segments(
        type_expr,
        file_modpath,
        imported_structs,
        cat,
        crate_names,
        is_bin_root,
        config,
        imported_mods=imported_mods,
        crate_name=crate_name,
    )
    if direct is not None:
        return direct
    norm = normalize_type_expr(type_expr)
    if norm == type_expr:
        return None
    return _resolve_type_segments(
        norm,
        file_modpath,
        imported_structs,
        cat,
        crate_names,
        is_bin_root,
        config,
        imported_mods=imported_mods,
        crate_name=crate_name,
    )


def _collect_glob_structs(
    cat: Catalog,
    modpath: str,
    imported_structs: dict[str, StructInfo],
    visited: set[str],
    config: dict,
) -> None:
    if modpath in visited:
        return
    visited.add(modpath)
    for glob_mod, _, _, _ in cat.glob_reexports.get(modpath, []):
        _collect_glob_structs(cat, glob_mod, imported_structs, visited, config)
    for rexported, (dmod, ditem, _, _, _) in cat.reexports_by_mod.get(modpath, {}).items():
        omod, oitem, _, _ = follow_reexports(cat, dmod, ditem, config)
        if (omod, oitem) in cat.structs:
            imported_structs[rexported] = cat.structs[(omod, oitem)]
    for (sm, sn), sinfo in cat.structs.items():
        if sm == modpath:
            imported_structs[sn] = sinfo


def _top_level_brace_text(body: str) -> str:
    """Blank nested `{ ... }` blocks inside a struct literal body so inner keys stay isolated."""
    out: list[str] = []
    depth = 0
    for ch in body:
        if ch == "{":
            depth += 1
            out.append(" ")
        elif ch == "}":
            depth = max(0, depth - 1)
            out.append(" ")
        elif depth == 0:
            out.append(ch)
        else:
            out.append("\n" if ch == "\n" else " ")
    return "".join(out)


def _top_level_entity_var_candidates(arg: str) -> list[str]:
    """Return top-level (or tuple-level) lowercase variable names in `.insert(arg)`."""
    out: list[str] = []
    paren = bracket = brace = 0
    top_chars: list[str] = []
    for ch in arg:
        if ch == "(":
            paren += 1
            if paren == 1 and brace == 0 and bracket == 0:
                top_chars.append(" ")
                continue
        elif ch == ")":
            if paren == 1 and brace == 0 and bracket == 0:
                paren = 0
                top_chars.append(" ")
                continue
            paren = max(0, paren - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            bracket = max(0, bracket - 1)
        elif ch == "{":
            brace += 1
        elif ch == "}":
            brace = max(0, brace - 1)
        if brace == 0 and bracket == 0 and paren <= 1:
            top_chars.append(ch)
        else:
            top_chars.append(" ")
    masked = "".join(top_chars)
    for vm in re.finditer(r"(?<![.\w:])([a-z_][a-z0-9_]*)(?!\s*[.(:{])", masked):
        out.append(vm.group(1))
    return out


def _scan_closure_expr_end(code: str, start: int) -> int:
    paren = bracket = brace = 0
    i = start
    n = len(code)
    while i < n:
        ch = code[i]
        if ch == "(":
            paren += 1
        elif ch == ")":
            if paren == 0 and bracket == 0 and brace == 0:
                return i
            paren = max(0, paren - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            if paren == 0 and bracket == 0 and brace == 0:
                return i
            bracket = max(0, bracket - 1)
        elif ch == "{":
            brace += 1
        elif ch == "}":
            if paren == 0 and bracket == 0 and brace == 0:
                return i
            brace = max(0, brace - 1)
        elif ch in (",", ";") and paren == 0 and bracket == 0 and brace == 0:
            return i
        i += 1
    return n


def _split_top_level_commas(text: str) -> list[str]:
    parts: list[str] = []
    paren = bracket = brace = angle = 0
    cur: list[str] = []
    n = len(text)
    for idx, ch in enumerate(text):
        prev = text[idx - 1] if idx > 0 else ""
        if ch == "(":
            paren += 1
        elif ch == ")":
            paren = max(0, paren - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            bracket = max(0, bracket - 1)
        elif ch == "{":
            brace += 1
        elif ch == "}":
            brace = max(0, brace - 1)
        elif ch == "<":
            angle += 1
        elif ch == ">" and prev not in ("-", "="):
            angle = max(0, angle - 1)
        elif ch == "," and paren == 0 and bracket == 0 and brace == 0 and angle == 0:
            parts.append("".join(cur))
            cur = []
            continue
        cur.append(ch)
    if cur:
        parts.append("".join(cur))
    return parts


def _scan_to_body_brace(code: str, start: int) -> int | None:
    """From after a `fn(...)` closing paren, return the `{` offset of its body or None."""
    paren = bracket = angle = 0
    i = start
    n = len(code)
    while i < n:
        ch = code[i]
        prev = code[i - 1] if i > 0 else ""
        if ch == "(":
            paren += 1
        elif ch == ")":
            paren = max(0, paren - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            bracket = max(0, bracket - 1)
        elif ch == "<":
            angle += 1
        elif ch == ">" and prev not in ("-", "="):
            angle = max(0, angle - 1)
        elif paren == 0 and bracket == 0 and angle == 0:
            if ch == "{":
                return i
            if ch == ";":
                return None
        i += 1
    return None


def _scan_let_end(code: str, start: int, *, has_eq: bool = False) -> int | None:
    """Return the `;` offset ending a `let` statement at depth 0, or None if block-header."""
    paren = bracket = brace = 0
    i = start
    n = len(code)
    while i < n:
        ch = code[i]
        if ch == "(":
            paren += 1
        elif ch == ")":
            paren = max(0, paren - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            bracket = max(0, bracket - 1)
        elif ch == "{":
            if paren == 0 and bracket == 0 and brace == 0:
                if not has_eq and "=" not in code[start:i]:
                    return None
            brace += 1
        elif ch == "}":
            brace = max(0, brace - 1)
        elif ch == ";" and paren == 0 and bracket == 0 and brace == 0:
            return i
        i += 1
    return None


def _find_top_level_eq(text: str) -> int:
    paren = bracket = brace = angle = 0
    n = len(text)
    for i, ch in enumerate(text):
        prev = text[i - 1] if i > 0 else ""
        nxt = text[i + 1] if i + 1 < n else ""
        if ch == "(":
            paren += 1
        elif ch == ")":
            paren = max(0, paren - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            bracket = max(0, bracket - 1)
        elif ch == "{":
            brace += 1
        elif ch == "}":
            brace = max(0, brace - 1)
        elif ch == "<":
            angle += 1
        elif ch == ">" and prev not in ("-", "="):
            angle = max(0, angle - 1)
        elif (
            ch == "="
            and paren == 0
            and bracket == 0
            and brace == 0
            and angle == 0
            and prev not in ("=", "!", "<", ">")
            and nxt not in ("=", ">")
        ):
            return i
    return -1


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
    parsed = get_parsed_module(mf)
    clean = parsed.clean
    raw_lines = parsed.raw_lines
    lines = parsed.lines
    starts = parsed.starts
    t_lines = parsed.t_lines
    line_mods = parsed.line_mods
    crate_names = set(config["crates"].keys())
    exempt_write_systems = set(config.get("exempt_write_systems", []))

    from_sys = mf.system
    if from_sys is None:
        return []

    findings: list[Finding] = []
    imported_structs_by_mod: dict[str, dict[str, StructInfo]] = defaultdict(dict)
    imported_mods_by_mod: dict[str, dict[str, str]] = defaultdict(dict)
    merged_structs_cache: dict[str, dict[str, StructInfo]] = {}
    merged_mods_cache: dict[str, dict[str, str]] = {}

    def structs_for_mod(modp: str) -> dict[str, StructInfo]:
        cached = merged_structs_cache.get(modp)
        if cached is not None:
            return cached
        chain: list[str] = []
        cur = modp
        while cur:
            chain.append(cur)
            if "::" not in cur:
                break
            cur = cur.rsplit("::", 1)[0]
        merged: dict[str, StructInfo] = {}
        for mp in reversed(chain):
            merged.update(imported_structs_by_mod.get(mp, ()))
        merged_structs_cache[modp] = merged
        return merged

    def mods_for_mod(modp: str) -> dict[str, str]:
        cached = merged_mods_cache.get(modp)
        if cached is not None:
            return cached
        chain: list[str] = []
        cur = modp
        while cur:
            chain.append(cur)
            if "::" not in cur:
                break
            cur = cur.rsplit("::", 1)[0]
        merged: dict[str, str] = {}
        for mp in reversed(chain):
            merged.update(imported_mods_by_mod.get(mp, ()))
        merged_mods_cache[modp] = merged
        return merged

    def snippet_at(line_no: int) -> str:
        if 1 <= line_no <= len(raw_lines):
            return raw_lines[line_no - 1].strip()
        return ""

    def check_allowed_dep(cur_sys: str, to_sys: str, item_label: str, line_no: int) -> None:
        cur_cfg = config["systems"].get(cur_sys, {})
        allowed_deps = cur_sys_cfg = cur_cfg.get("allowed_deps", ["*"])
        del cur_sys_cfg
        if "*" not in allowed_deps and to_sys not in allowed_deps:
            findings.append(
                Finding(
                    from_system=cur_sys,
                    to_system=to_sys,
                    rule="disallowed_dep",
                    item=item_label,
                    path=mf.rel_path,
                    line=line_no,
                    snippet=snippet_at(line_no),
                    detail=f"system `{cur_sys}` may not depend on `{to_sys}`",
                )
            )

    # 1. Name rule (`non_pub_reach`): check ALL use statements & inline paths (including tests)
    for line_no, vis, modp, expr in extract_use_statements(lines, line_mods, None):
        cur_sys = system_for_modpath(modp, config) or from_sys
        for segs, alias in expand_use_tree_with_aliases(expr):
            resolved = resolve_segments(segs, modp, crate_names, mf.is_bin_root, crate_name=mf.crate_name)
            if resolved is None:
                continue
            crate_pfx, dst_mod, item = resolved
            if crate_pfx != "crate":
                continue
            orig_mod, orig_item, reexport_pub, same_sys_pub = follow_reexports(
                cat, dst_mod, item, config
            )
            if line_no not in t_lines and not mf.is_test_only:
                if orig_item == "self":
                    local_mod = alias or (dst_mod.split("::")[-1] if item == "self" else item)
                    imported_mods_by_mod[modp][local_mod] = orig_mod
                elif f"{orig_mod}::{orig_item}" in cat.mod_eff_pub:
                    local_mod = alias or orig_item
                    imported_mods_by_mod[modp][local_mod] = f"{orig_mod}::{orig_item}"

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
                    local_name = alias or (orig_item if item == "self" else item)
                    imported_structs_by_mod[modp][local_name] = cat.structs[(orig_mod, orig_item)]
                elif orig_item == "*":
                    _collect_glob_structs(cat, orig_mod, imported_structs_by_mod[modp], set(), config)

            item_label = orig_item if orig_mod == to_sys else f"{orig_mod}::{orig_item}"
            check_allowed_dep(cur_sys, to_sys, item_label, line_no)

            ok, reason = is_api_allowed(
                cat, to_sys, dst_mod, orig_mod, orig_item, same_sys_pub, config
            )
            if not reexport_pub and ok:
                ok = False
                reason = f"non-public re-export `{dst_mod}::{item}`"
            if not ok:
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
        if "::" not in line:
            continue
        line_no = idx + 1
        if ("use " in line or "use\t" in line) and USE_STMT_RE.match(line):
            continue
        matches = list(INLINE_PATH_RE.finditer(line))
        if not matches:
            continue
        modp = line_mods[idx]
        cur_sys = system_for_modpath(modp, config) or from_sys
        for m in matches:
            segs = m.group(1).split("::")
            resolved = resolve_segments(segs, modp, crate_names, mf.is_bin_root, crate_name=mf.crate_name)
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
                    imported_structs_by_mod[modp][orig_item] = cat.structs[(orig_mod, orig_item)]
            item_label = orig_item if orig_mod == to_sys else f"{orig_mod}::{orig_item}"
            check_allowed_dep(cur_sys, to_sys, item_label, line_no)
            ok, reason = is_api_allowed(
                cat, to_sys, dst_mod, orig_mod, orig_item, same_sys_pub, config
            )
            if not reexport_pub and ok:
                ok = False
                reason = f"non-public re-export `{dst_mod}::{item}`"
            if not ok:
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
    if not t_lines:
        prod_code = clean
    else:
        non_test_chars = list(clean)
        for idx, line in enumerate(lines):
            if (idx + 1) in t_lines:
                start_off = starts[idx]
                end_off = start_off + len(line)
                non_test_chars[start_off:end_off] = [" "] * (end_off - start_off)
        prod_code = "".join(non_test_chars)

    reserved_var_names = {"self", "mut", "ref", "pub", "let", "const", "type"}

    def resolve_at(offset: int, type_expr: str) -> tuple[str, str, StructInfo | None]:
        line_no = line_of_offset(starts, offset)
        modp = line_mods[line_no - 1]
        cur_sys = system_for_modpath(modp, config) or from_sys
        sinfo = resolve_type_ref(
            type_expr,
            modp,
            structs_for_mod(modp),
            cat,
            crate_names,
            mf.is_bin_root,
            config,
            imported_mods=mods_for_mod(modp),
            crate_name=mf.crate_name,
        )
        return modp, cur_sys, sinfo

    def infer_expr_struct(rhs: str, offset: int) -> StructInfo | None:
        _, cur_sys, _ = resolve_at(offset, "")
        s = rhs.strip()
        rm = RESOURCE_CALL_START_RE.match(s)
        if rm and _consume_identity_suffixes(s, rm.end()):
            _, _, sinfo = resolve_at(offset, rm.group(1))
            return sinfo if sinfo is not None and sinfo.system != cur_sys else None
        cm = CONSTRUCTOR_CALL_RE.match(s)
        if cm:
            _, _, sinfo = resolve_at(offset, cm.group(1))
            return sinfo if sinfo is not None and sinfo.system != cur_sys else None
        lm = LIT_HEAD_RE.match(s)
        if lm:
            _, _, sinfo = resolve_at(offset, lm.group(1))
            return sinfo if sinfo is not None and sinfo.system != cur_sys else None
        return None

    def is_self_rebind(vname: str, rhs: str) -> bool:
        s = rhs.strip()
        prefix_m = _SELF_REBIND_PREFIX_RE.match(s)
        if not prefix_m or prefix_m.group(1) != vname:
            return False
        return _consume_identity_suffixes(s, prefix_m.end())

    # Build lexical scope events for variable bindings (parameters, closures, `let`, `for`, `{ ... }`)
    pending_scope_at: dict[int, dict[str, StructInfo | None]] = defaultdict(dict)
    events: list[tuple[int, int, tuple]] = []

    for fm in FN_HEAD_RE.finditer(prod_code):
        pos = fm.end()
        while pos < len(prod_code) and prod_code[pos].isspace():
            pos += 1
        if pos < len(prod_code) and prod_code[pos] == "<":
            pos = find_matching_angle(prod_code, pos) + 1
            while pos < len(prod_code) and prod_code[pos].isspace():
                pos += 1
        if pos >= len(prod_code) or prod_code[pos] != "(":
            continue
        close_paren = find_matching_bracket(prod_code, pos)
        body_brace = _scan_to_body_brace(prod_code, close_paren + 1)
        if body_brace is None:
            continue
        params_text = prod_code[pos + 1 : close_paren]
        for chunk in _split_top_level_commas(params_text):
            bm = BIND_RE.search(chunk)
            if bm and bm.group(1) not in reserved_var_names:
                _, cur_sys, sinfo = resolve_at(fm.start(), bm.group(2))
                if sinfo is not None and sinfo.system == cur_sys:
                    sinfo = None
                pending_scope_at[body_brace][bm.group(1)] = sinfo
            else:
                pm = _PARAM_NAME_RE.match(chunk)
                if pm and pm.group(1) not in reserved_var_names:
                    pending_scope_at[body_brace][pm.group(1)] = None

    # Typed closures `|param: Type, ...| ...`
    for cm in CLOSURE_START_RE.finditer(prod_code):
        open_pipe = cm.end() - 1
        if open_pipe + 1 < len(prod_code) and prod_code[open_pipe + 1] == "|":
            continue
        close_pipe = -1
        angle = paren = bracket = 0
        j = open_pipe + 1
        while j < len(prod_code):
            ch = prod_code[j]
            prev = prod_code[j - 1] if j > 0 else ""
            if ch in (";", "{", "}"):
                break
            if ch == "<":
                angle += 1
            elif ch == ">" and prev not in ("-", "="):
                angle = max(0, angle - 1)
            elif ch == "(":
                paren += 1
            elif ch == ")":
                paren = max(0, paren - 1)
            elif ch == "[":
                bracket += 1
            elif ch == "]":
                bracket = max(0, bracket - 1)
            elif ch == "|" and angle == 0 and paren == 0 and bracket == 0:
                close_pipe = j
                break
            j += 1
        if close_pipe == -1:
            continue
        params_text = prod_code[open_pipe + 1 : close_pipe]
        if ":" not in params_text:
            continue
        chunks = _split_top_level_commas(params_text)
        closure_params: dict[str, StructInfo | None] = {}
        valid_closure = True
        for chunk in chunks:
            bm = BIND_RE.search(chunk)
            if bm and bm.group(1) not in reserved_var_names:
                _, cur_sys, sinfo = resolve_at(open_pipe, bm.group(2))
                if sinfo is not None and sinfo.system == cur_sys:
                    sinfo = None
                closure_params[bm.group(1)] = sinfo
            else:
                pm = _CLOSURE_PARAM_RE.match(chunk)
                if pm and pm.group(1) not in reserved_var_names:
                    closure_params[pm.group(1)] = None
                elif chunk.strip() in ("_", ""):
                    continue
                else:
                    valid_closure = False
                    break
        if not valid_closure or not closure_params:
            continue
        k = close_pipe + 1
        while k < len(prod_code) and prod_code[k].isspace():
            k += 1
        if k < len(prod_code) and prod_code[k] == "{":
            pending_scope_at[k].update(closure_params)
        elif prod_code.startswith("->", k):
            body_brace = _scan_to_body_brace(prod_code, k)
            if body_brace is not None:
                pending_scope_at[body_brace].update(closure_params)
        else:
            expr_end = _scan_closure_expr_end(prod_code, close_pipe + 1)
            events.append((close_pipe + 1, 2, ("open", closure_params)))
            events.append((expr_end, 1, ("close",)))

    for lm in LET_STMT_RE.finditer(prod_code):
        vname = lm.group(1)
        if vname in reserved_var_names:
            continue
        semi_off = _scan_let_end(prod_code, lm.end())
        if semi_off is None:
            continue
        stmt = prod_code[lm.start() : semi_off]
        eq_idx = _find_top_level_eq(stmt)
        lhs = stmt[:eq_idx] if eq_idx != -1 else stmt
        rhs = stmt[eq_idx + 1 :] if eq_idx != -1 else ""
        v_idx = lm.start(1) - lm.start()
        bm = BIND_RE.match(lhs[v_idx:]) if v_idx >= 0 else None
        if bm:
            _, cur_sys, sinfo = resolve_at(lm.start(), bm.group(2))
            if sinfo is not None and sinfo.system == cur_sys:
                sinfo = None
            events.append((semi_off + 1, 0, ("bind", vname, sinfo)))
        elif ":" in lhs:
            events.append((semi_off + 1, 0, ("bind", vname, None)))
        else:
            inferred = infer_expr_struct(rhs, lm.start())
            if inferred is not None:
                events.append((semi_off + 1, 0, ("bind", vname, inferred)))
            elif not is_self_rebind(vname, rhs):
                events.append((semi_off + 1, 0, ("bind", vname, None)))

    for im in IF_LET_SOME_RE.finditer(prod_code):
        vname = im.group(1)
        if vname in reserved_var_names:
            continue
        body_brace = _scan_to_body_brace(prod_code, im.end())
        if body_brace is None:
            continue
        rhs = prod_code[im.end() : body_brace]
        inferred = infer_expr_struct(rhs, im.start())
        if inferred is not None:
            pending_scope_at[body_brace][vname] = inferred
        elif not is_self_rebind(vname, rhs):
            pending_scope_at[body_brace][vname] = None

    for lm in LET_ELSE_SOME_RE.finditer(prod_code):
        if _preceding_keyword(prod_code, lm.start()) in ("if", "while"):
            continue
        vname = lm.group(1)
        if vname in reserved_var_names:
            continue
        semi_off = _scan_let_end(prod_code, lm.end(), has_eq=True)
        if semi_off is None:
            continue
        raw_rhs = prod_code[lm.end() : semi_off]
        else_idx = _find_top_level_else(raw_rhs)
        rhs = raw_rhs[:else_idx] if else_idx is not None else raw_rhs
        inferred = infer_expr_struct(rhs, lm.start())
        if inferred is not None:
            events.append((semi_off + 1, 0, ("bind", vname, inferred)))
        elif not is_self_rebind(vname, rhs):
            events.append((semi_off + 1, 0, ("bind", vname, None)))

    for fm in FOR_BIND_RE.finditer(prod_code):
        vname = fm.group(1)
        if vname not in reserved_var_names:
            body_brace = _scan_to_body_brace(prod_code, fm.end())
            if body_brace is not None:
                pending_scope_at[body_brace][vname] = None

    for bm in _BRACE_RE.finditer(prod_code):
        off = bm.start()
        if bm.group(0) == "{":
            events.append((off, 2, ("open", pending_scope_at.get(off))))
        else:
            events.append((off, 1, ("close",)))

    # 2. Foreign field reach (`foreign_field_reach`)
    for m in FIELD_ACCESS_RE.finditer(prod_code):
        events.append((m.start(), 3, ("field", m.group(1), m.group(2), m.start())))

    for m in INSERT_RES_RE.finditer(prod_code):
        open_paren = m.end() - 1
        close_paren = find_matching_bracket(prod_code, open_paren)
        arg = prod_code[open_paren + 1 : close_paren].strip()
        tm = _INSERT_RES_TYPE_RE.match(arg)
        if tm:
            events.append((m.start(), 3, ("insert_res", tm.group(1), m.start())))

    for m in INSERT_ENT_RE.finditer(prod_code):
        open_paren = m.end() - 1
        close_paren = find_matching_bracket(prod_code, open_paren)
        arg = prod_code[open_paren + 1 : close_paren]
        events.append((m.start(), 3, ("insert_ent", arg, m.start())))

    def emit_write_info(
        offset: int,
        sinfo: StructInfo | None,
        via: str,
        require_ecs: str | None = None,
    ) -> None:
        if sinfo is None:
            return
        line_no = line_of_offset(starts, offset)
        modp = line_mods[line_no - 1]
        cur_sys = system_for_modpath(modp, config) or from_sys
        if cur_sys in exempt_write_systems:
            return
        if sinfo.system == cur_sys:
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

    def emit_write(offset: int, type_expr: str, via: str, require_ecs: str | None = None) -> None:
        _, _, sinfo = resolve_at(offset, type_expr)
        emit_write_info(offset, sinfo, via, require_ecs=require_ecs)

    scopes: list[dict[str, StructInfo | None]] = [{}]

    def lookup_var(vname: str) -> StructInfo | None:
        for scope in reversed(scopes):
            if vname in scope:
                return scope[vname]
        return None

    events.sort(key=lambda e: (e[0], e[1]))
    for _, _, payload in events:
        kind = payload[0]
        if kind == "open":
            init = payload[1]
            scopes.append(dict(init) if init else {})
        elif kind == "close":
            if len(scopes) > 1:
                scopes.pop()
        elif kind == "bind":
            scopes[-1][payload[1]] = payload[2]
        elif kind == "field":
            _, vname, fname, offset = payload
            sinfo = lookup_var(vname)
            if sinfo is not None and fname in sinfo.fields:
                line_no = line_of_offset(starts, offset)
                cur_sys = system_for_modpath(line_mods[line_no - 1], config) or from_sys
                if sinfo.system != cur_sys:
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
        elif kind == "insert_res":
            _, ident, offset = payload
            sinfo = lookup_var(ident) if "::" not in ident else None
            if sinfo is not None:
                emit_write_info(offset, sinfo, "insert_resource(var)")
            elif ident[0].isupper() or "::" in ident:
                emit_write(offset, ident, "insert_resource")
        elif kind == "insert_ent":
            _, arg, offset = payload
            for tm in _INSERT_ENT_TYPE_RE.finditer(arg):
                emit_write(offset, tm.group(1), "entity.insert", require_ecs="component")
            for vname in _top_level_entity_var_candidates(arg):
                sinfo = lookup_var(vname)
                if sinfo is not None and sinfo.is_component:
                    emit_write_info(offset, sinfo, "entity.insert(var)", require_ecs="component")

    # Struct literals/patterns (`Type { field }` or `mod::Type { field }`)
    for m in LIT_HEAD_RE.finditer(prod_code):
        if _preceding_keyword(prod_code, m.start()) in ("->", "impl", "for"):
            continue
        type_expr = m.group(1)
        line_no = line_of_offset(starts, m.start())
        modp = line_mods[line_no - 1]
        cur_sys = system_for_modpath(modp, config) or from_sys
        _, _, sinfo = resolve_at(m.start(), type_expr)
        if sinfo is None or not sinfo.fields or sinfo.system == cur_sys:
            continue
        open_brace = m.end() - 1
        close_brace = find_matching_bracket(prod_code, open_brace)
        body = _top_level_brace_text(prod_code[open_brace + 1 : close_brace])
        present_fields = set(_STRUCT_FIELD_IDENT_RE.findall(body))
        for fname in sinfo.fields:
            if fname in present_fields:
                findings.append(
                    Finding(
                        from_system=cur_sys,
                        to_system=sinfo.system,
                        rule="foreign_field_reach",
                        item=f"{sinfo.name}.{fname}",
                        path=mf.rel_path,
                        line=line_no,
                        snippet=snippet_at(line_no),
                        detail=f"struct literal/pattern `{type_expr}`",
                    )
                )

    # 3. Remaining foreign write forms (`ResMut`, `Query<&mut>`, `.resource_mut`, etc.)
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

    return findings


def _strip_toml_comment(line: str) -> str:
    in_dq = False
    in_sq = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if ch == "\\" and in_dq:
            escaped = True
            continue
        if ch == '"' and not in_sq:
            in_dq = not in_dq
        elif ch == "'" and not in_dq:
            in_sq = not in_sq
        elif ch == "#" and not in_dq and not in_sq:
            return line[:idx]
    return line


def _unquote_toml_key(raw_key: str) -> str:
    k = raw_key.strip()
    if (k.startswith('"') and k.endswith('"')) or (k.startswith("'") and k.endswith("'")):
        return k[1:-1]
    return k


def _extract_toml_str_field(text: str, field_name: str) -> str | None:
    m = re.search(rf'\b{re.escape(field_name)}\s*=\s*(?:"([^"]+)"|\'([^\']+)\')', text)
    if m:
        return m.group(1) if m.group(1) is not None else m.group(2)
    return None


def _fallback_parse_dep_entries(
    text: str, *, workspace_mode: bool = False
) -> list[tuple[str, str | None, bool]]:
    """Parse TOML dependency tables into `[(dep_alias, package_override, is_workspace)]`."""
    entries: dict[tuple[int, str], tuple[str | None, bool]] = {}
    section_id = 0
    mode: str | None = None
    single_alias: str | None = None
    buf = ""
    brace_depth = 0
    if workspace_mode:
        dep_section_re = re.compile(
            r"^\[\s*workspace\.dependencies(?:\.([A-Za-z0-9_\"'-]+))?\s*\]$"
        )
    else:
        dep_section_re = re.compile(
            r"^\[\s*(?:target\.[^\]]+\.)?(?:dev-|build-)?dependencies(?:\.([A-Za-z0-9_\"'-]+))?\s*\]$"
        )

    def record(alias: str, pkg: str | None, is_ws: bool) -> None:
        key = (section_id, alias)
        prev_pkg, prev_ws = entries.get(key, (None, False))
        entries[key] = (pkg or prev_pkg, is_ws or prev_ws)

    for raw_line in text.splitlines():
        line = _strip_toml_comment(raw_line).strip()
        if not line:
            continue
        if brace_depth == 0 and line.startswith("[") and not line.startswith("[["):
            section_id += 1
            hm = dep_section_re.match(line)
            if hm:
                if hm.group(1):
                    mode = "single"
                    single_alias = _unquote_toml_key(hm.group(1))
                    record(single_alias, None, False)
                else:
                    mode = "table"
                    single_alias = None
            else:
                mode = None
                single_alias = None
            continue
        if mode is None:
            continue
        if mode == "single" and single_alias is not None:
            pkg = _extract_toml_str_field(line, "package") if re.match(r"^package\s*=", line) else None
            is_ws = bool(re.match(r"^workspace\s*=\s*true\b", line))
            if pkg or is_ws:
                record(single_alias, pkg, is_ws)
            continue
        buf = f"{buf} {line}".strip() if buf else line
        brace_depth += line.count("{") - line.count("}")
        if brace_depth > 0:
            continue
        brace_depth = 0
        km = re.match(r'^((?:"[^"]+"|\'[^\']+\'|[A-Za-z0-9_.-]+))\s*=\s*(.+)$', buf)
        buf = ""
        if km:
            raw_lhs = km.group(1).strip()
            rhs = km.group(2).strip()
            if "." in raw_lhs and not (raw_lhs.startswith('"') or raw_lhs.startswith("'")):
                alias_part, sub_part = raw_lhs.split(".", 1)
                alias = _unquote_toml_key(alias_part)
                sub = _unquote_toml_key(sub_part)
                if sub == "package":
                    m_val = re.match(r'^(?:"([^"]+)"|\'([^\']+)\')', rhs)
                    if m_val:
                        record(alias, m_val.group(1) or m_val.group(2), False)
                elif sub == "workspace" and rhs.startswith("true"):
                    record(alias, None, True)
                else:
                    record(alias, None, False)
            else:
                alias = _unquote_toml_key(raw_lhs)
                pkg = _extract_toml_str_field(rhs, "package")
                is_ws = bool(re.search(r"\bworkspace\s*=\s*true\b", rhs))
                record(alias, pkg, is_ws)
    return [(alias, pkg, is_ws) for (_, alias), (pkg, is_ws) in entries.items()]


def _resolve_dep_entries(
    entries: list[tuple[str, str | None, bool]],
    workspace_deps: dict[str, str] | None = None,
) -> list[str]:
    deps: list[str] = []
    ws = workspace_deps or {}
    for alias, pkg, is_ws in entries:
        if pkg:
            deps.append(pkg)
        elif is_ws and alias in ws:
            deps.append(ws[alias])
        else:
            deps.append(alias)
    return deps


def _extract_workspace_deps(root: Path) -> dict[str, str]:
    manifest = root / "Cargo.toml"
    if not manifest.is_file():
        return {}
    text = manifest.read_text(encoding="utf-8", errors="replace")
    if tomllib is not None:
        data = tomllib.loads(text)
        ws = data.get("workspace")
        table = ws.get("dependencies") if isinstance(ws, dict) else None
        out: dict[str, str] = {}
        if isinstance(table, dict):
            for key, spec in table.items():
                if isinstance(spec, dict) and isinstance(spec.get("package"), str):
                    out[str(key)] = spec["package"]
                else:
                    out[str(key)] = str(key)
        return out
    parsed = _fallback_parse_dep_entries(text, workspace_mode=True)
    return {alias: (pkg or alias) for alias, pkg, _ in parsed}


def _fallback_extract_cargo_deps(text: str, workspace_deps: dict[str, str] | None = None) -> list[str]:
    """Extract Cargo dependency package names on Python < 3.11 without `tomllib`."""
    entries = _fallback_parse_dep_entries(text, workspace_mode=False)
    return _resolve_dep_entries(entries, workspace_deps)


def _extract_cargo_deps(text: str, workspace_deps: dict[str, str] | None = None) -> list[str]:
    if tomllib is not None:
        data = tomllib.loads(text)
        entries: list[tuple[str, str | None, bool]] = []

        def collect(table: object) -> None:
            if not isinstance(table, dict):
                return
            for key, spec in table.items():
                alias = str(key)
                if isinstance(spec, dict):
                    pkg = spec.get("package") if isinstance(spec.get("package"), str) else None
                    is_ws = spec.get("workspace") is True
                    entries.append((alias, pkg, is_ws))
                else:
                    entries.append((alias, None, False))

        for section in ("dependencies", "dev-dependencies", "build-dependencies"):
            collect(data.get(section))
        targets = data.get("target")
        if isinstance(targets, dict):
            for tcfg in targets.values():
                if isinstance(tcfg, dict):
                    for section in ("dependencies", "dev-dependencies", "build-dependencies"):
                        collect(tcfg.get(section))
        return _resolve_dep_entries(entries, workspace_deps)
    return _fallback_extract_cargo_deps(text, workspace_deps)


def _is_forbidden_l0_dep(pkg: str) -> bool:
    norm = pkg.lower().replace("-", "_")
    return (
        norm == "bevy"
        or norm.startswith("bevy_")
        or norm == "rapier"
        or norm.startswith("rapier")
        or norm == "wgpu"
        or norm.startswith("wgpu_")
    )


def check_crate_manifests(root: Path, config: dict) -> list[str]:
    """Verify L0 crates have no Bevy/Rapier/wgpu deps and crate deps obey layer rules."""
    errors: list[str] = []
    l0_crates = set(config.get("l0_crates", []))
    crate_layers = config.get("crate_layers", {})
    norm_layers = {k.replace("-", "_"): (k, v) for k, v in crate_layers.items()}
    workspace_deps = _extract_workspace_deps(root)
    for crate_name, crate_rel in sorted(config["crates"].items()):
        manifest = root / crate_rel / "Cargo.toml"
        if not manifest.is_file():
            continue
        text = manifest.read_text(encoding="utf-8", errors="replace")
        deps = _extract_cargo_deps(text, workspace_deps)
        rel_manifest = manifest.relative_to(root).as_posix()
        if crate_name in l0_crates:
            for dep in deps:
                if _is_forbidden_l0_dep(dep):
                    errors.append(
                        f"{rel_manifest}: L0 crate `{crate_name}` must not depend on `{dep}`"
                    )
        if crate_name in crate_layers:
            src_layer = crate_layers[crate_name]
            for dep in deps:
                match = norm_layers.get(dep.replace("-", "_"))
                if match is None:
                    continue
                other_crate, dst_layer = match
                if other_crate != crate_name and dst_layer > src_layer:
                    errors.append(
                        f"{rel_manifest}: L{src_layer} crate `{crate_name}` must not depend on higher L{dst_layer} crate `{other_crate}`"
                    )
    return errors


def scan_tree(root: Path, config: dict) -> tuple[dict[str, int], list[Finding], list[str]]:
    modules, _ = discover_modules(root, config)
    errors: list[str] = []
    for mf in modules:
        if mf.system is None:
            errors.append(
                f"{mf.rel_path}: unmapped module `{mf.modpath}` (assign it to a system in config.json)"
            )
    cat = build_catalog(modules, config)
    findings: list[Finding] = []
    for mf in modules:
        findings.extend(scan_module(mf, cat, config))
    findings.sort(key=lambda f: (f.from_system, f.to_system, f.rule, f.item, f.path, f.line))
    counts: Counter[str] = Counter()
    for f in findings:
        counts[f.edge_key()] += 1
    errors.extend(check_crate_manifests(root, config))
    return dict(sorted(counts.items())), findings, errors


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
        for err in manifest_errors:
            print(f"boundary ratchet: {err}", file=sys.stderr)
        return 1 if manifest_errors else 0

    if args.update_baseline:
        if manifest_errors:
            for err in manifest_errors:
                print(f"boundary ratchet: {err}", file=sys.stderr)
            return 1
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
