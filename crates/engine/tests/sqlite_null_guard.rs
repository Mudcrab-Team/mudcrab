//! Guard: a SQL NULL column must stay absent in the engine's SQLite readers (#1095).
//!
//! The VMAD property reader once read every value column as `Option<_>` and then replaced
//! NULL with `0`, `""` or `false` (`object.unwrap_or(0)`, `string.unwrap_or_default()`). A
//! corrupt row then looked like a real zero value. This test parses the production code of
//! `crates/engine/src` and reports that shape: a fallback to a default value on a value that
//! comes from a SQLite row.
//!
//! A value comes from a row when it is
//! - a `get` on `row` (or `*_row`), or any `get::<_, Option<..>>`;
//! - a binding made from such a value, also through a tuple pattern or `?`;
//! - a field of a struct that is filled from row reads and declares that field `Option`.
//!
//! It stays that value through methods that keep an absent value absent (`map`, `and_then`,
//! `ok`, ...). A call inside a closure or an argument list is a different value. A binding
//! ends where its scope ends or where a new binding takes its name.
//!
//! A fallback is `unwrap_or_default`, or `unwrap_or`, `map_or`, `unwrap_or_else` or
//! `map_or_else` whose default is a literal number, `bool` or `""`, or a `default()` or empty
//! constructor. Items under `#[cfg(test)]` are skipped.
//!
//! A site is allowed when one of its lines, or the line above, carries `// null-ok: <reason>`.
//! The reason must say why the default is retail data, not an invention. Sites that exist
//! today and are not fixed yet are listed in [`KNOWN`] by function and source text. A new site
//! fails the test, and so does a listed site that is gone.

use proc_macro2::Span;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Block, Expr, ExprMethodCall, Fields, File, FnArg, GenericArgument, ImplItem, Item,
    Lit, Member, Meta, Pat, Token, Type,
};

/// `(file, function, source text)` of each known unlabelled site. None is in the VMAD reader.
/// Do not add an entry for new code: keep NULL absent, or label the site.
const KNOWN: &[(&str, &str, &str)] = &[
    // `world-inspect` prints an interior cell's missing grid as `[0, 0]`; a report that shows
    // `null` instead is the fix.
    (
        "crates/engine/src/bin/world-inspect.rs",
        "find_cell",
        "row.get::<_, Option<i32>>(2)?.unwrap_or(0),",
    ),
    (
        "crates/engine/src/bin/world-inspect.rs",
        "find_cell",
        "row.get::<_, Option<i32>>(3)?.unwrap_or(0),",
    ),
    // The flags are read only with an enable parent, and `map_enable_inputs` rejects a parent
    // with no flags first.
    (
        "crates/engine/src/world/database.rs",
        "map_enable_inputs",
        "parent_flags: parent_flags.unwrap_or(0),",
    ),
    // A missing or invalid base fade becomes 1.0, a Mudcrab compatibility fallback.
    (
        "crates/engine/src/lights.rs",
        "evaluate_light",
        "light.fade.filter(|fade| fade.is_finite() && *fade >= 0.0).unwrap_or(1.0)",
    ),
    // RF-LIGHT-CPU-014 (as the source comments cite it): a missing interior lighting field
    // applies as 0. The missing fog maximum of 1.0 is marked UNVERIFIED there.
    (
        "crates/engine/src/world/environment/interior.rs",
        "CellFog::from_lighting",
        "let near = lighting.fog_near.unwrap_or(0.0);",
    ),
    (
        "crates/engine/src/world/environment/interior.rs",
        "CellFog::from_lighting",
        "let far = lighting.fog_far.unwrap_or(0.0);",
    ),
    (
        "crates/engine/src/world/environment/interior.rs",
        "CellFog::from_lighting",
        "let max = lighting.fog_max.unwrap_or(1.0);",
    ),
    (
        "crates/engine/src/world/environment/interior.rs",
        "CellFog::from_lighting",
        "power: lighting.fog_power.unwrap_or(0.0),",
    ),
    (
        "crates/engine/src/world/environment/interior.rs",
        "InteriorRender::new",
        "lighting.directional_rotation_xy.unwrap_or(0),",
    ),
    (
        "crates/engine/src/world/environment/interior.rs",
        "InteriorRender::new",
        "lighting.directional_rotation_z.unwrap_or(0),",
    ),
];

/// Methods that keep an absent value absent cleanly regardless of extra arguments, so a later
/// fallback still replaces a NULL. `or`, `or_else`, and `xor` are checked separately because
/// another non-row operand supplies a value.
const KEEPS_ABSENCE: &[&str] = &[
    "and_then",
    "as_deref",
    "as_deref_mut",
    "as_mut",
    "as_ref",
    "clone",
    "cloned",
    "copied",
    "filter",
    "flatten",
    "inspect",
    "map",
    "ok",
    "take",
    "transpose",
];

/// One coercion: where it is and what it says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Site {
    function: String,
    line: usize,
    text: String,
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "tests" {
                rust_files(&path, out);
            }
        } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
            out.push(path);
        }
    }
}

// ---- Test-only items ---------------------------------------------------------------------

/// Whether a `cfg` predicate can only be true in a test build.
fn needs_test(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) => {
            let Ok(items) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            else {
                return false;
            };
            if list.path.is_ident("all") {
                items.iter().any(needs_test)
            } else {
                list.path.is_ident("any") && !items.is_empty() && items.iter().all(needs_test)
            }
        }
        Meta::NameValue(_) => false,
    }
}

fn is_test_only(attributes: &[Attribute]) -> bool {
    attributes.iter().any(|attribute| {
        attribute.path().is_ident("test")
            || (attribute.path().is_ident("cfg")
                && attribute
                    .parse_args::<Meta>()
                    .is_ok_and(|meta| needs_test(&meta)))
    })
}

fn impl_item_attributes(item: &ImplItem) -> &[Attribute] {
    match item {
        ImplItem::Const(item) => &item.attrs,
        ImplItem::Fn(item) => &item.attrs,
        ImplItem::Type(item) => &item.attrs,
        ImplItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

fn trait_item_attributes(item: &syn::TraitItem) -> &[Attribute] {
    match item {
        syn::TraitItem::Const(item) => &item.attrs,
        syn::TraitItem::Fn(item) => &item.attrs,
        syn::TraitItem::Type(item) => &item.attrs,
        syn::TraitItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}
fn item_attributes(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(item) => &item.attrs,
        Item::Enum(item) => &item.attrs,
        Item::Fn(item) => &item.attrs,
        Item::Impl(item) => &item.attrs,
        Item::Macro(item) => &item.attrs,
        Item::Mod(item) => &item.attrs,
        Item::Static(item) => &item.attrs,
        Item::Struct(item) => &item.attrs,
        Item::Trait(item) => &item.attrs,
        Item::Use(item) => &item.attrs,
        _ => &[],
    }
}

// ---- Expression shapes -------------------------------------------------------------------

fn last_segment(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(path) => path
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string()),
        Type::Reference(reference) => last_segment(&reference.elem),
        Type::Paren(paren) => last_segment(&paren.elem),
        _ => None,
    }
}

fn is_option(ty: &Type) -> bool {
    last_segment(ty).is_some_and(|name| name == "Option")
}

/// The name of a plain one-segment path expression, such as a local binding.
fn local_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Path(path) => path.path.get_ident().map(ToString::to_string),
        Expr::Reference(reference) => local_name(&reference.expr),
        Expr::Paren(paren) => local_name(&paren.expr),
        _ => None,
    }
}

/// Whether this call reads a column of a SQLite row.
fn is_row_get(call: &ExprMethodCall) -> bool {
    if call.method != "get" {
        return false;
    }
    let on_row =
        local_name(&call.receiver).is_some_and(|name| name == "row" || name.ends_with("_row"));
    // rusqlite's `get` takes two type arguments, the index and the value. A one-argument
    // `get::<Option<_>>` is another API (`mlua::Table::get`).
    let optional_turbofish = call.turbofish.as_ref().is_some_and(|generics| {
        generics.args.len() == 2
            && matches!(generics.args.last(), Some(GenericArgument::Type(ty)) if is_option(ty))
    });
    on_row || optional_turbofish
}

/// Whether the expression is a row read, directly or through methods that keep absence.
fn reads_a_row(expr: &Expr) -> bool {
    reads_a_row_with_locals(expr, &HashSet::new())
}

fn reads_a_row_with_locals(expr: &Expr, locals: &HashSet<String>) -> bool {
    match expr {
        Expr::MethodCall(call) => {
            is_row_get(call)
                || (KEEPS_ABSENCE.iter().any(|name| call.method == name)
                    && reads_a_row_with_locals(&call.receiver, locals))
                || (call.method == "or"
                    && reads_a_row_with_locals(&call.receiver, locals)
                    && call
                        .args
                        .first()
                        .is_some_and(|arg| reads_a_row_with_locals(arg, locals)))
                || (call.method == "or_else"
                    && reads_a_row_with_locals(&call.receiver, locals)
                    && matches!(
                        call.args.first(),
                        Some(Expr::Closure(closure)) if reads_a_row_with_locals(&closure.body, locals)
                    ))
        }
        Expr::Try(inner) => reads_a_row_with_locals(&inner.expr, locals),
        Expr::Paren(inner) => reads_a_row_with_locals(&inner.expr, locals),
        Expr::Group(inner) => reads_a_row_with_locals(&inner.expr, locals),
        Expr::Reference(inner) => reads_a_row_with_locals(&inner.expr, locals),
        Expr::Path(_) => local_name(expr).is_some_and(|name| locals.contains(&name)),
        Expr::Block(block) => {
            let Some((last, init_stmts)) = block.block.stmts.split_last() else {
                return false;
            };
            let syn::Stmt::Expr(inner, None) = last else {
                return false;
            };
            let mut inner_locals = locals.clone();
            for stmt in init_stmts {
                match stmt {
                    syn::Stmt::Local(local) if !is_test_only(&local.attrs) => {
                        let is_row = local
                            .init
                            .as_ref()
                            .is_some_and(|init| reads_a_row_with_locals(&init.expr, &inner_locals));
                        let mut names = Vec::new();
                        collect_pat_names(&local.pat, &mut names);
                        for name in names {
                            if is_row {
                                inner_locals.insert(name);
                            } else {
                                inner_locals.remove(&name);
                            }
                        }
                    }
                    syn::Stmt::Expr(Expr::Assign(assign), _) => {
                        if let Some(name) = local_name(&assign.left) {
                            if reads_a_row_with_locals(&assign.right, &inner_locals) {
                                inner_locals.insert(name);
                            } else {
                                inner_locals.remove(&name);
                            }
                        }
                    }
                    _ => {}
                }
            }
            reads_a_row_with_locals(inner, &inner_locals)
        }
        _ => false,
    }
}

fn collect_pat_names(pat: &Pat, out: &mut Vec<String>) {
    match pat {
        Pat::Ident(ident) => out.push(ident.ident.to_string()),
        Pat::Type(typed) => collect_pat_names(&typed.pat, out),
        Pat::Reference(reference) => collect_pat_names(&reference.pat, out),
        Pat::Paren(paren) => collect_pat_names(&paren.pat, out),
        Pat::Tuple(tuple) => {
            for elem in &tuple.elems {
                collect_pat_names(elem, out);
            }
        }
        Pat::TupleStruct(tuple) => {
            for elem in &tuple.elems {
                collect_pat_names(elem, out);
            }
        }
        Pat::Struct(st) => {
            for field in &st.fields {
                collect_pat_names(&field.pat, out);
            }
        }
        Pat::Slice(slice) => {
            for elem in &slice.elems {
                collect_pat_names(elem, out);
            }
        }
        _ => {}
    }
}

/// Whether an expression builds a default value out of nothing.
fn is_default_value(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(literal) => match &literal.lit {
            Lit::Int(_) | Lit::Float(_) | Lit::Bool(_) => true,
            Lit::Str(text) => text.value().is_empty(),
            _ => false,
        },
        Expr::Unary(unary) => is_default_value(&unary.expr),
        Expr::Paren(inner) => is_default_value(&inner.expr),
        Expr::Group(inner) => is_default_value(&inner.expr),
        Expr::Return(ret) => ret.expr.as_deref().is_some_and(is_default_value),
        Expr::Block(block) => match block.block.stmts.last() {
            Some(syn::Stmt::Expr(inner, _)) => is_default_value(inner),
            _ => false,
        },
        Expr::MethodCall(call) => {
            ["into", "to_owned", "to_string"]
                .iter()
                .any(|name| call.method == name)
                && is_default_value(&call.receiver)
        }
        Expr::Call(call) => match call.args.len() {
            0 => is_default_constructor(&call.func),
            1 => {
                is_path_ending(&call.func, &["String", "from"])
                    && call.args.first().is_some_and(is_default_value)
            }
            _ => false,
        },
        _ => false,
    }
}

fn is_path_ending(expr: &Expr, tail: &[&str]) -> bool {
    let Expr::Path(path) = expr else {
        return false;
    };
    let names: Vec<String> = path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    names.len() >= tail.len() && names[names.len() - tail.len()..] == *tail
}

/// `T::default`, `String::new` or `Vec::new`, as a function path.
fn is_default_constructor(function: &Expr) -> bool {
    is_path_ending(function, &["default"])
        || is_path_ending(function, &["String", "new"])
        || is_path_ending(function, &["Vec", "new"])
}

/// Whether this call replaces an absent value with a default value.
fn replaces_absence(call: &ExprMethodCall) -> bool {
    let method = call.method.to_string();
    let first = call.args.first();
    match method.as_str() {
        "unwrap_or_default" => true,
        "unwrap_or" | "map_or" => first.is_some_and(is_default_value),
        "unwrap_or_else" | "map_or_else" => first.is_some_and(|argument| match argument {
            Expr::Closure(closure) => is_default_value(&closure.body),
            path => is_default_constructor(path),
        }),
        _ => false,
    }
}

// ---- Module & struct resolution ----------------------------------------------------------

/// Module-qualified struct identity (`("crate::world::water", "FlatWater")`).
type StructKey = (String, String);

fn join_module(segments: &[String]) -> String {
    segments.join("::")
}

fn file_module_segments(relative: &str) -> Vec<String> {
    let trimmed = relative
        .strip_prefix("crates/engine/src/")
        .unwrap_or(relative)
        .strip_suffix(".rs")
        .unwrap_or(relative);
    let mut parts = vec!["crate".to_string()];
    let segments: Vec<&str> = trimmed.split('/').filter(|part| !part.is_empty()).collect();
    for (index, segment) in segments.iter().enumerate() {
        let is_last = index + 1 == segments.len();
        if is_last && matches!(*segment, "mod" | "lib" | "main") {
            continue;
        }
        if matches!(*segment, "snippet" | "a.rs") {
            continue;
        }
        parts.push((*segment).to_string());
    }
    parts
}

fn path_segments(path: &syn::Path) -> Vec<String> {
    path.segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect()
}

fn type_path_segments(ty: &Type) -> Option<Vec<String>> {
    match ty {
        Type::Path(path) => Some(path_segments(&path.path)),
        Type::Reference(reference) => type_path_segments(&reference.elem),
        Type::Paren(paren) => type_path_segments(&paren.elem),
        Type::Group(group) => type_path_segments(&group.elem),
        _ => None,
    }
}

fn resolve_use_prefix(current_mod: &[String], segments: &[String]) -> Vec<String> {
    match segments.first().map(String::as_str) {
        Some("crate") => segments.to_vec(),
        Some("self") => {
            let mut out = current_mod.to_vec();
            out.extend(segments.iter().skip(1).cloned());
            out
        }
        Some("super") => {
            let mut out = current_mod.to_vec();
            let mut idx = 0;
            while segments.get(idx).map(String::as_str) == Some("super") {
                if out.len() > 1 {
                    out.pop();
                }
                idx += 1;
            }
            out.extend(segments.iter().skip(idx).cloned());
            out
        }
        _ => {
            let mut out = current_mod.to_vec();
            out.extend(segments.iter().cloned());
            out
        }
    }
}

fn collect_use_tree(
    tree: &syn::UseTree,
    prefix: &[String],
    current_mod: &[String],
    imports: &mut HashMap<String, Vec<String>>,
    globs: &mut Vec<Vec<String>>,
) {
    match tree {
        syn::UseTree::Path(path) => {
            let mut next = prefix.to_vec();
            next.push(path.ident.to_string());
            collect_use_tree(&path.tree, &next, current_mod, imports, globs);
        }
        syn::UseTree::Name(name) => {
            let ident = name.ident.to_string();
            let mut target = prefix.to_vec();
            target.push(ident.clone());
            let resolved = resolve_use_prefix(current_mod, &target);
            if ident == "self" {
                if let Some(alias) = prefix.last() {
                    imports.insert(alias.clone(), resolve_use_prefix(current_mod, prefix));
                }
            } else {
                imports.insert(ident, resolved);
            }
        }
        syn::UseTree::Rename(rename) => {
            let mut target = prefix.to_vec();
            if rename.ident != "self" {
                target.push(rename.ident.to_string());
            }
            imports.insert(
                rename.rename.to_string(),
                resolve_use_prefix(current_mod, &target),
            );
        }
        syn::UseTree::Glob(_) => {
            globs.push(resolve_use_prefix(current_mod, prefix));
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                collect_use_tree(item, prefix, current_mod, imports, globs);
            }
        }
    }
}

#[derive(Default, Clone)]
struct LocalScope {
    imports: HashMap<String, Vec<String>>,
    globs: Vec<Vec<String>>,
    structs: HashMap<String, StructKey>,
}

/// All non-test struct definitions, `Option` fields, and per-module `use` tables.
#[derive(Default)]
struct StructIndex {
    defined: HashSet<StructKey>,
    optional: HashSet<(StructKey, String)>,
    imports: HashMap<String, HashMap<String, Vec<String>>>,
    globs: HashMap<String, Vec<Vec<String>>>,
}

impl StructIndex {
    /// Resolves an absolute module-space path `head::name` through module reexports and globs.
    fn resolve_target(
        &self,
        path: &[String],
        depth: usize,
        active: &mut HashSet<Vec<String>>,
    ) -> Option<StructKey> {
        if path.is_empty() || depth >= 16 || !active.insert(path.to_vec()) {
            return None;
        }
        let mut found_key = None;
        if let Some((last, head)) = path.split_last() {
            let mod_key = join_module(head);
            let key = (mod_key.clone(), last.clone());
            if self.defined.contains(&key) {
                found_key = Some(key);
            } else if let Some(target) = self.imports.get(&mod_key).and_then(|map| map.get(last)) {
                found_key = self.resolve_target(target, depth + 1, active);
            }
            if found_key.is_none()
                && let Some(glob_mods) = self.globs.get(&mod_key)
            {
                for glob_mod in glob_mods {
                    let mut candidate = glob_mod.clone();
                    candidate.push(last.clone());
                    if let Some(found) = self.resolve_target(&candidate, depth + 1, active) {
                        found_key = Some(found);
                        break;
                    }
                }
            }
        }
        if found_key.is_none() {
            // Expand module-prefix reexports such as `pub use crate::model as api;`.
            for split in (1..path.len()).rev() {
                let parent_mod = join_module(&path[..split - 1]);
                let alias = &path[split - 1];
                if let Some(target) = self.imports.get(&parent_mod).and_then(|map| map.get(alias)) {
                    let mut expanded = target.clone();
                    expanded.extend(path[split..].iter().cloned());
                    if let Some(found) = self.resolve_target(&expanded, depth + 1, active) {
                        found_key = Some(found);
                        break;
                    }
                }
            }
        }
        active.remove(path);
        found_key
    }

    fn resolve_segments(
        &self,
        current_mod: &[String],
        self_struct: Option<&StructKey>,
        local_scopes: &[LocalScope],
        segments: &[String],
    ) -> Option<StructKey> {
        if segments.is_empty() {
            return None;
        }
        let mut active = HashSet::new();
        if segments.len() == 1 {
            let name = &segments[0];
            if name == "Self" {
                return self_struct.cloned();
            }
            // Check block-local struct definitions and imports/globs before module-level
            // definitions so local items shadow properly without leaking across functions.
            for scope in local_scopes.iter().rev() {
                if let Some(local_key) = scope.structs.get(name) {
                    return Some(local_key.clone());
                }
                if let Some(target) = scope.imports.get(name)
                    && let Some(found) = self.resolve_target(target, 0, &mut active)
                {
                    return Some(found);
                }
                for glob_mod in &scope.globs {
                    let mut candidate = glob_mod.clone();
                    candidate.push(name.clone());
                    if let Some(found) = self.resolve_target(&candidate, 0, &mut active) {
                        return Some(found);
                    }
                }
            }
            let mod_key = join_module(current_mod);
            let local = (mod_key.clone(), name.clone());
            if self.defined.contains(&local) {
                return Some(local);
            }
            if let Some(target) = self.imports.get(&mod_key).and_then(|map| map.get(name))
                && let Some(found) = self.resolve_target(target, 0, &mut active)
            {
                return Some(found);
            }
            if let Some(glob_mods) = self.globs.get(&mod_key) {
                for glob_mod in glob_mods {
                    let mut candidate = glob_mod.clone();
                    candidate.push(name.clone());
                    if let Some(found) = self.resolve_target(&candidate, 0, &mut active) {
                        return Some(found);
                    }
                }
            }
            return None;
        }
        let mod_key = join_module(current_mod);
        let expanded = match segments[0].as_str() {
            "crate" | "self" | "super" => resolve_use_prefix(current_mod, segments),
            first => {
                if let Some(prefix) = local_scopes
                    .iter()
                    .rev()
                    .find_map(|scope| scope.imports.get(first))
                    .or_else(|| self.imports.get(&mod_key).and_then(|map| map.get(first)))
                {
                    let mut out = prefix.clone();
                    out.extend(segments.iter().skip(1).cloned());
                    out
                } else {
                    resolve_use_prefix(current_mod, segments)
                }
            }
        };
        if let Some(found) = self.resolve_target(&expanded, 0, &mut active) {
            return Some(found);
        }
        for glob_mod in local_scopes
            .iter()
            .rev()
            .flat_map(|scope| scope.globs.iter())
            .chain(self.globs.get(&mod_key).into_iter().flatten())
        {
            let mut candidate = glob_mod.clone();
            candidate.extend(segments.iter().cloned());
            if let Some(found) = self.resolve_target(&candidate, 0, &mut active) {
                return Some(found);
            }
        }
        None
    }

    fn resolve_type(
        &self,
        current_mod: &[String],
        self_struct: Option<&StructKey>,
        local_scopes: &[LocalScope],
        ty: &Type,
    ) -> Option<StructKey> {
        let segments = type_path_segments(ty)?;
        self.resolve_segments(current_mod, self_struct, local_scopes, &segments)
    }

    fn resolve_path(
        &self,
        current_mod: &[String],
        self_struct: Option<&StructKey>,
        local_scopes: &[LocalScope],
        path: &syn::Path,
    ) -> Option<StructKey> {
        self.resolve_segments(current_mod, self_struct, local_scopes, &path_segments(path))
    }
}

fn collect_block_items(
    block: &Block,
    mods: &[String],
    scope: &mut LocalScope,
    local_optional: Option<&mut HashSet<(StructKey, String)>>,
) {
    let mut local_optional = local_optional;
    for stmt in &block.stmts {
        match stmt {
            syn::Stmt::Item(Item::Use(item_use)) if !is_test_only(&item_use.attrs) => {
                collect_use_tree(
                    &item_use.tree,
                    &[],
                    mods,
                    &mut scope.imports,
                    &mut scope.globs,
                );
            }
            syn::Stmt::Item(Item::Struct(item_struct)) if !is_test_only(&item_struct.attrs) => {
                let name = item_struct.ident.to_string();
                let start = item_struct.ident.span().start();
                let key = (
                    format!(
                        "{}@local:{}:{}",
                        join_module(mods),
                        start.line,
                        start.column
                    ),
                    name.clone(),
                );
                scope.structs.insert(name, key.clone());
                if let Some(optional) = local_optional.as_deref_mut()
                    && let Fields::Named(fields) = &item_struct.fields
                {
                    for field in &fields.named {
                        if is_option(&field.ty)
                            && let Some(field_name) = &field.ident
                        {
                            optional.insert((key.clone(), field_name.to_string()));
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn collect_block_uses(block: &Block, mods: &[String], scope: &mut LocalScope) {
    collect_block_items(block, mods, scope, None);
}

struct StructCollector<'a> {
    index: &'a mut StructIndex,
    mods: Vec<String>,
    block_depth: usize,
}

impl<'ast> Visit<'ast> for StructCollector<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        if !is_test_only(item_attributes(item)) {
            visit::visit_item(self, item);
        }
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        self.mods.push(item.ident.to_string());
        visit::visit_item_mod(self, item);
        self.mods.pop();
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        // Only collect module-level `use` items so block-local imports never leak into module
        // tables, while still indexing structs defined inside function/block bodies.
        if self.block_depth > 0 {
            return;
        }
        let mod_key = join_module(&self.mods);
        let imports = self.index.imports.entry(mod_key.clone()).or_default();
        let globs = self.index.globs.entry(mod_key).or_default();
        collect_use_tree(&item.tree, &[], &self.mods, imports, globs);
    }

    fn visit_block(&mut self, block: &'ast Block) {
        self.block_depth += 1;
        visit::visit_block(self, block);
        self.block_depth -= 1;
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        // Keep function/block-local structs out of the module-level `defined` set so they cannot
        // shadow module imports for unrelated functions in the same module.
        if self.block_depth > 0 {
            return;
        }
        let key = (join_module(&self.mods), item.ident.to_string());
        self.index.defined.insert(key.clone());
        if let Fields::Named(fields) = &item.fields {
            for field in &fields.named {
                if is_option(&field.ty)
                    && let Some(name) = &field.ident
                {
                    self.index.optional.insert((key.clone(), name.to_string()));
                }
            }
        }
    }
}

// ---- Row structs -------------------------------------------------------------------------

/// Finds the `(struct, field)` pairs that a non-test struct literal fills from a row.
struct RowStructs<'a> {
    index: &'a StructIndex,
    mods: Vec<String>,
    local_imports: Vec<LocalScope>,
    self_struct: Option<StructKey>,
    filled: HashSet<(StructKey, String)>,
    local_optional: HashSet<(StructKey, String)>,
}

impl<'ast> Visit<'ast> for RowStructs<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        if !is_test_only(item_attributes(item)) {
            visit::visit_item(self, item);
        }
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        self.mods.push(item.ident.to_string());
        visit::visit_item_mod(self, item);
        self.mods.pop();
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        if let Some(scope) = self.local_imports.last_mut() {
            collect_use_tree(
                &item.tree,
                &[],
                &self.mods,
                &mut scope.imports,
                &mut scope.globs,
            );
        }
    }

    fn visit_block(&mut self, block: &'ast Block) {
        let mut scope = LocalScope::default();
        collect_block_items(
            block,
            &self.mods,
            &mut scope,
            Some(&mut self.local_optional),
        );
        self.local_imports.push(scope);
        visit::visit_block(self, block);
        self.local_imports.pop();
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        let resolved = self.index.resolve_type(
            &self.mods,
            self.self_struct.as_ref(),
            &self.local_imports,
            &item.self_ty,
        );
        let outer = std::mem::replace(&mut self.self_struct, resolved);
        visit::visit_item_impl(self, item);
        self.self_struct = outer;
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        if !is_test_only(impl_item_attributes(item)) {
            visit::visit_impl_item(self, item);
        }
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if !is_test_only(trait_item_attributes(item)) {
            visit::visit_trait_item(self, item);
        }
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if !is_test_only(&local.attrs) {
            visit::visit_local(self, local);
        }
    }

    fn visit_expr_struct(&mut self, expr: &'ast syn::ExprStruct) {
        if let Some(struct_key) = self.index.resolve_path(
            &self.mods,
            self.self_struct.as_ref(),
            &self.local_imports,
            &expr.path,
        ) {
            for field in &expr.fields {
                if let Member::Named(name) = &field.member
                    && reads_a_row(&field.expr)
                {
                    self.filled.insert((struct_key.clone(), name.to_string()));
                }
            }
        }
        visit::visit_expr_struct(self, expr);
    }
}

/// Computes the set of 1-based line numbers containing a real `// null-ok: <reason>` comment
/// outside string literals, raw string literals, char literals, and nested `/* ... */` block
/// comments, tracking lexical state across multiline tokens.
fn null_ok_lines(source: &str) -> HashSet<usize> {
    #[derive(Clone, Copy)]
    enum LexState {
        Normal,
        BlockComment(usize),
        StringLit,
        RawStringLit(usize),
    }

    let bytes = source.as_bytes();
    let mut state = LexState::Normal;
    let mut line = 1usize;
    let mut i = 0usize;
    let mut out = HashSet::new();

    while i < bytes.len() {
        match state {
            LexState::BlockComment(depth) => {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = LexState::BlockComment(depth + 1);
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    state = if depth == 1 {
                        LexState::Normal
                    } else {
                        LexState::BlockComment(depth - 1)
                    };
                    i += 2;
                } else {
                    i += 1;
                }
            }
            LexState::StringLit => {
                if bytes[i] == b'\\' {
                    if bytes.get(i + 1) == Some(&b'\n') {
                        line += 1;
                    }
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'"' {
                    state = LexState::Normal;
                    i += 1;
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            LexState::RawStringLit(hashes) => {
                if bytes[i] == b'"' {
                    let mut matched = 0;
                    while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                        matched += 1;
                    }
                    if matched == hashes {
                        state = LexState::Normal;
                        i += 1 + hashes;
                        continue;
                    }
                }
                if bytes[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            LexState::Normal => {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                    continue;
                }
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    let end = bytes[i..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map_or(bytes.len(), |offset| i + offset);
                    if let Some((_, reason)) = source[i..end].split_once("// null-ok:")
                        && !reason.trim().is_empty()
                    {
                        out.insert(line);
                    }
                    i = end;
                    continue;
                }
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = LexState::BlockComment(1);
                    i += 2;
                    continue;
                }
                let is_raw = (bytes[i] == b'r' && matches!(bytes.get(i + 1), Some(b'"' | b'#')))
                    || (matches!(bytes[i], b'b' | b'c')
                        && bytes.get(i + 1) == Some(&b'r')
                        && matches!(bytes.get(i + 2), Some(b'"' | b'#')));
                if is_raw {
                    let mut probe = if bytes[i] == b'r' { i + 1 } else { i + 2 };
                    let mut hashes = 0usize;
                    while bytes.get(probe) == Some(&b'#') {
                        hashes += 1;
                        probe += 1;
                    }
                    if bytes.get(probe) == Some(&b'"') {
                        state = LexState::RawStringLit(hashes);
                        i = probe + 1;
                        continue;
                    }
                }
                let is_string = bytes[i] == b'"'
                    || (matches!(bytes[i], b'b' | b'c') && bytes.get(i + 1) == Some(&b'"'));
                if is_string {
                    state = LexState::StringLit;
                    i += if bytes[i] == b'"' { 1 } else { 2 };
                    continue;
                }
                let char_start = if bytes[i] == b'\'' {
                    Some(i)
                } else if bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'\'') {
                    Some(i + 1)
                } else {
                    None
                };
                if let Some(start) = char_start {
                    if bytes.get(start + 1) == Some(&b'\\') {
                        let mut end = start + 2;
                        if end < bytes.len() {
                            end += 1;
                            while end < bytes.len()
                                && bytes[end] != b'\''
                                && bytes[end] != b'\n'
                                && end - start <= 10
                            {
                                end += 1;
                            }
                            if bytes.get(end) == Some(&b'\'') {
                                i = end + 1;
                                continue;
                            }
                        }
                    } else if bytes.get(start + 1).is_some_and(|&b| b != b'\n')
                        && bytes.get(start + 2) == Some(&b'\'')
                    {
                        i = start + 3;
                        continue;
                    }
                }
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
fn has_null_ok_comment(line: &str) -> bool {
    null_ok_lines(line).contains(&1)
}

// ---- The scan ----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Binding {
    Plain,
    /// Absent exactly when a column is NULL.
    Row,
    /// A value of a struct that has such fields.
    Struct(StructKey),
}

#[derive(Clone, Copy)]
enum BoundSource<'a> {
    Expr(&'a Expr),
    Row,
}

struct Scanner<'a> {
    lines: Vec<&'a str>,
    null_ok_lines: HashSet<usize>,
    index: &'a StructIndex,
    fields: &'a HashSet<(StructKey, String)>,
    mods: Vec<String>,
    inline_mods: Vec<String>,
    scopes: Vec<HashMap<String, Binding>>,
    local_imports: Vec<LocalScope>,
    functions: Vec<String>,
    self_type: Option<String>,
    self_struct: Option<StructKey>,
    found: Vec<Site>,
}

impl Scanner<'_> {
    fn is_row_struct(&self, key: &StructKey) -> bool {
        self.fields.iter().any(|(owner, _)| owner == key)
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
        self.local_imports.push(LocalScope::default());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
        self.local_imports.pop();
    }

    fn lookup(&self, name: &str) -> Binding {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
            .cloned()
            .unwrap_or(Binding::Plain)
    }

    fn declare(&mut self, name: String, binding: Binding) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, binding);
        }
    }

    fn reassign(&mut self, name: &str, binding: Binding) {
        let top = self.scopes.len().saturating_sub(1);
        for (depth, scope) in self.scopes.iter_mut().enumerate().rev() {
            if let Some(slot) = scope.get_mut(name) {
                if matches!(slot, Binding::Struct(_)) && binding == Binding::Plain {
                    break;
                }
                if binding != Binding::Plain || depth == top {
                    *slot = binding;
                }
                break;
            }
        }
    }

    fn closure_nullable(&mut self, closure: &syn::ExprClosure) -> bool {
        self.push_scope();
        for input in &closure.inputs {
            self.bind(input, None, None);
        }
        let result = self.nullable(&closure.body);
        self.pop_scope();
        result
    }

    fn block_nullable(&mut self, block: &Block) -> bool {
        let Some((last, init_stmts)) = block.stmts.split_last() else {
            return false;
        };
        let syn::Stmt::Expr(tail, None) = last else {
            return false;
        };
        // Snapshot outer scopes/imports so receiver classification never mutates outer bindings
        // (e.g. `{ keep(x.unwrap_or(0)); x = row.get(...)?; x }.unwrap_or(0)`).
        let saved_scopes = self.scopes.clone();
        let saved_imports = self.local_imports.clone();
        self.push_scope();
        if let Some(scope) = self.local_imports.last_mut() {
            collect_block_uses(block, &self.mods, scope);
        }
        for stmt in init_stmts {
            match stmt {
                syn::Stmt::Local(local) if !is_test_only(&local.attrs) => {
                    self.bind(&local.pat, local.init.as_ref().map(|i| &*i.expr), None);
                }
                syn::Stmt::Expr(Expr::Assign(assign), _) => {
                    if let Some(name) = local_name(&assign.left) {
                        let binding = self.classify(Some(BoundSource::Expr(&assign.right)), None);
                        self.reassign(&name, binding);
                    }
                }
                _ => {}
            }
        }
        let result = self.nullable(tail);
        self.scopes = saved_scopes;
        self.local_imports = saved_imports;
        result
    }

    /// Whether the expression is absent exactly when a SQL column is NULL.
    fn nullable(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::MethodCall(call) => {
                is_row_get(call)
                    || (KEEPS_ABSENCE.iter().any(|name| call.method == name)
                        && self.nullable(&call.receiver))
                    || (call.method == "or"
                        && self.nullable(&call.receiver)
                        && call.args.first().is_some_and(|arg| self.nullable(arg)))
                    || (call.method == "or_else"
                        && self.nullable(&call.receiver)
                        && matches!(
                            call.args.first(),
                            Some(Expr::Closure(closure)) if self.closure_nullable(closure)
                        ))
            }
            Expr::Try(inner) => self.nullable(&inner.expr),
            Expr::Paren(inner) => self.nullable(&inner.expr),
            Expr::Group(inner) => self.nullable(&inner.expr),
            Expr::Reference(inner) => self.nullable(&inner.expr),
            Expr::Block(block) => self.block_nullable(&block.block),
            Expr::Path(_) => {
                local_name(expr).is_some_and(|name| self.lookup(&name) == Binding::Row)
            }
            Expr::Field(field) => {
                let (Some(base), Member::Named(member)) = (local_name(&field.base), &field.member)
                else {
                    return false;
                };
                matches!(self.lookup(&base), Binding::Struct(owner)
                    if self.fields.contains(&(owner.clone(), member.to_string())))
            }
            _ => false,
        }
    }

    fn resolve_expr_struct(&self, path: &syn::Path) -> Option<StructKey> {
        self.index
            .resolve_path(
                &self.mods,
                self.self_struct.as_ref(),
                &self.local_imports,
                path,
            )
            .filter(|key| self.is_row_struct(key))
    }

    fn resolve_type_struct(&self, ty: &Type) -> Option<StructKey> {
        self.index
            .resolve_type(
                &self.mods,
                self.self_struct.as_ref(),
                &self.local_imports,
                ty,
            )
            .filter(|key| self.is_row_struct(key))
    }

    fn classify(&mut self, init: Option<BoundSource<'_>>, ty: Option<&Type>) -> Binding {
        if let Some(key) = ty.and_then(|ty| self.resolve_type_struct(ty)) {
            return Binding::Struct(key);
        }
        if let Some(BoundSource::Expr(Expr::Struct(literal))) = init
            && let Some(key) = self.resolve_expr_struct(&literal.path)
        {
            return Binding::Struct(key);
        }
        // A declared type that is neither `Option` nor a `Result` cannot be absent.
        if let Some(name) = ty.and_then(last_segment)
            && name != "Option"
            && name != "Result"
        {
            return Binding::Plain;
        }
        match init {
            Some(BoundSource::Row) => Binding::Row,
            Some(BoundSource::Expr(expr)) if self.nullable(expr) => Binding::Row,
            _ => Binding::Plain,
        }
    }

    fn collect_bindings(
        &mut self,
        pattern: &Pat,
        init: Option<BoundSource<'_>>,
        ty: Option<&Type>,
        out: &mut Vec<(String, Binding)>,
    ) {
        match pattern {
            Pat::Type(typed) => self.collect_bindings(&typed.pat, init, Some(&typed.ty), out),
            Pat::Paren(inner) => self.collect_bindings(&inner.pat, init, ty, out),
            Pat::Reference(inner) => self.collect_bindings(&inner.pat, init, ty, out),
            Pat::Ident(ident) => {
                let binding = self.classify(init, ty);
                out.push((ident.ident.to_string(), binding));
                if let Some((_, rest)) = &ident.subpat {
                    self.collect_bindings(rest, None, None, out);
                }
            }
            Pat::Tuple(tuple) => {
                let rest_pos = tuple
                    .elems
                    .iter()
                    .position(|elem| matches!(elem, Pat::Rest(_)));
                let expr_elems = match init {
                    Some(BoundSource::Expr(Expr::Tuple(values))) => {
                        Some(values.elems.iter().collect::<Vec<_>>())
                    }
                    _ => None,
                };
                let ty_elems = match ty {
                    Some(Type::Tuple(types)) => Some(types.elems.iter().collect::<Vec<_>>()),
                    _ => None,
                };
                let pat_len = tuple.elems.len();
                for (position, element) in tuple.elems.iter().enumerate() {
                    if matches!(element, Pat::Rest(_)) {
                        continue;
                    }
                    let slot = |len: usize| -> Option<usize> {
                        match rest_pos {
                            Some(rest) if position > rest => {
                                let from_end = pat_len - 1 - position;
                                len.checked_sub(1 + from_end).filter(|&idx| idx >= rest)
                            }
                            _ => (position < len).then_some(position),
                        }
                    };
                    let elem_init = expr_elems.as_ref().and_then(|elems| {
                        slot(elems.len()).map(|idx| BoundSource::Expr(elems[idx]))
                    });
                    let elem_ty = ty_elems
                        .as_ref()
                        .and_then(|elems| slot(elems.len()).map(|idx| elems[idx]));
                    self.collect_bindings(element, elem_init, elem_ty, out);
                }
            }
            Pat::Struct(destructured) => {
                let owner = self.index.resolve_path(
                    &self.mods,
                    self.self_struct.as_ref(),
                    &self.local_imports,
                    &destructured.path,
                );
                for field in &destructured.fields {
                    let nullable = owner.as_ref().is_some_and(|owner| {
                        matches!(&field.member, Member::Named(member)
                            if self.fields.contains(&(owner.clone(), member.to_string())))
                    });
                    match &*field.pat {
                        Pat::Ident(ident) if nullable => {
                            out.push((ident.ident.to_string(), Binding::Row));
                        }
                        other => self.collect_bindings(other, None, None, out),
                    }
                }
            }
            Pat::TupleStruct(inner) => {
                let is_ok = inner
                    .path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == "Ok");
                if is_ok
                    && inner.elems.len() == 1
                    && match init {
                        Some(BoundSource::Row) => true,
                        Some(BoundSource::Expr(expr)) => self.nullable(expr),
                        None => false,
                    }
                {
                    self.collect_bindings(&inner.elems[0], Some(BoundSource::Row), None, out);
                } else {
                    for element in &inner.elems {
                        self.collect_bindings(element, None, None, out);
                    }
                }
            }
            Pat::Slice(inner) => {
                for element in &inner.elems {
                    self.collect_bindings(element, None, None, out);
                }
            }
            Pat::Or(inner) => {
                for case in &inner.cases {
                    self.collect_bindings(case, None, None, out);
                }
            }
            _ => {}
        }
    }

    /// Declare every name `pattern` binds, in the innermost scope, classifying all elements
    /// before introducing any new binding from the same pattern.
    fn bind(&mut self, pattern: &Pat, init: Option<&Expr>, ty: Option<&Type>) {
        let mut planned = Vec::new();
        self.collect_bindings(pattern, init.map(BoundSource::Expr), ty, &mut planned);
        for (name, binding) in planned {
            self.declare(name, binding);
        }
    }

    fn function_key(&self, name: &str) -> String {
        let mut parts = self.inline_mods.clone();
        if let Some(owner) = &self.self_type {
            parts.push(owner.clone());
        }
        parts.push(name.to_string());
        parts.join("::")
    }

    /// Visit a function body with its own local variable scopes (it cannot see the caller's
    /// locals) while keeping enclosing block `use` imports visible to the signature and body.
    fn function(&mut self, signature: &syn::Signature, body: &Block) {
        let outer = std::mem::take(&mut self.scopes);
        self.push_scope();
        self.functions
            .push(self.function_key(&signature.ident.to_string()));
        for input in &signature.inputs {
            match input {
                FnArg::Receiver(_) => {
                    if let Some(owner) = self.self_struct.clone()
                        && self.is_row_struct(&owner)
                    {
                        self.declare("self".to_string(), Binding::Struct(owner));
                    }
                }
                FnArg::Typed(typed) => self.bind(&typed.pat, None, Some(&typed.ty)),
            }
        }
        self.visit_nested_block(body);
        self.functions.pop();
        self.pop_scope();
        self.scopes = outer;
    }

    fn visit_nested_block(&mut self, block: &Block) {
        self.push_scope();
        if let Some(scope) = self.local_imports.last_mut() {
            collect_block_uses(block, &self.mods, scope);
        }
        for statement in &block.stmts {
            <Self as Visit<'_>>::visit_stmt(self, statement);
        }
        self.pop_scope();
    }

    fn record(&mut self, start: Span, end: Span) {
        let first = start.start().line;
        let last = end.start().line.max(first);
        let exempt =
            (first.saturating_sub(1)..=last).any(|line| self.null_ok_lines.contains(&line));
        if exempt {
            return;
        }
        let text = self.lines[first - 1..last]
            .iter()
            .map(|line| line.trim())
            .collect::<String>();
        self.found.push(Site {
            function: self.functions.last().cloned().unwrap_or_default(),
            line: first,
            text,
        });
    }
}

impl<'ast> Visit<'ast> for Scanner<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        if !is_test_only(item_attributes(item)) {
            visit::visit_item(self, item);
        }
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        let name = item.ident.to_string();
        self.mods.push(name.clone());
        self.inline_mods.push(name);
        visit::visit_item_mod(self, item);
        self.inline_mods.pop();
        self.mods.pop();
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        if !self.functions.is_empty()
            && let Some(scope) = self.local_imports.last_mut()
        {
            collect_use_tree(
                &item.tree,
                &[],
                &self.mods,
                &mut scope.imports,
                &mut scope.globs,
            );
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.function(&item.sig, &item.block);
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        let owner_name = last_segment(&item.self_ty).map(|self_name| {
            if let Some((_, trait_path, _)) = &item.trait_ {
                let trait_name = trait_path
                    .segments
                    .last()
                    .map(|segment| segment.ident.to_string())
                    .unwrap_or_default();
                format!("{trait_name} for {self_name}")
            } else {
                self_name
            }
        });
        let resolved_struct = self.index.resolve_type(
            &self.mods,
            self.self_struct.as_ref(),
            &self.local_imports,
            &item.self_ty,
        );
        let outer_type = std::mem::replace(&mut self.self_type, owner_name);
        let outer_struct = std::mem::replace(&mut self.self_struct, resolved_struct);
        visit::visit_item_impl(self, item);
        self.self_struct = outer_struct;
        self.self_type = outer_type;
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        if !is_test_only(impl_item_attributes(item)) {
            visit::visit_impl_item(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.function(&item.sig, &item.block);
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if !is_test_only(trait_item_attributes(item)) {
            visit::visit_trait_item(self, item);
        }
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if let Some(body) = &item.default {
            self.function(&item.sig, body);
        }
    }

    fn visit_block(&mut self, block: &'ast Block) {
        self.visit_nested_block(block);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if is_test_only(&local.attrs) {
            return;
        }
        let init = local.init.as_ref();
        if let Some(init) = init {
            self.visit_expr(&init.expr);
            if let Some((_, diverge)) = &init.diverge {
                self.visit_expr(diverge);
            }
        }
        self.bind(&local.pat, init.map(|init| &*init.expr), None);
    }

    fn visit_expr_assign(&mut self, assign: &'ast syn::ExprAssign) {
        self.visit_expr(&assign.left);
        self.visit_expr(&assign.right);
        if let Some(name) = local_name(&assign.left) {
            let binding = self.classify(Some(BoundSource::Expr(&assign.right)), None);
            self.reassign(&name, binding);
        }
    }

    fn visit_expr_closure(&mut self, closure: &'ast syn::ExprClosure) {
        // Save and restore enclosing bindings so assignments inside an unexecuted or `move`
        // closure never mutate the enclosing function's bindings.
        let saved_scopes = self.scopes.clone();
        self.push_scope();
        for input in &closure.inputs {
            self.bind(input, None, None);
        }
        self.visit_expr(&closure.body);
        self.scopes = saved_scopes;
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        self.push_scope();
        self.bind(&arm.pat, None, None);
        visit::visit_arm(self, arm);
        self.pop_scope();
    }

    fn visit_expr_let(&mut self, expr: &'ast syn::ExprLet) {
        self.visit_expr(&expr.expr);
        self.bind(&expr.pat, Some(&expr.expr), None);
    }

    fn visit_expr_if(&mut self, expr: &'ast syn::ExprIf) {
        self.push_scope();
        self.visit_expr(&expr.cond);
        self.visit_block(&expr.then_branch);
        self.pop_scope();
        if let Some((_, otherwise)) = &expr.else_branch {
            self.visit_expr(otherwise);
        }
    }

    fn visit_expr_while(&mut self, expr: &'ast syn::ExprWhile) {
        self.push_scope();
        self.visit_expr(&expr.cond);
        self.visit_block(&expr.body);
        self.pop_scope();
    }

    fn visit_expr_for_loop(&mut self, expr: &'ast syn::ExprForLoop) {
        self.visit_expr(&expr.expr);
        self.push_scope();
        self.bind(&expr.pat, None, None);
        self.visit_block(&expr.body);
        self.pop_scope();
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        if replaces_absence(call) && self.nullable(&call.receiver) {
            self.record(call.receiver.span(), call.paren_token.span.close());
        }
        visit::visit_expr_method_call(self, call);
    }

    /// Macro arguments that parse as expressions (`format!`, `info!`, ...) are code too.
    fn visit_macro(&mut self, invocation: &'ast syn::Macro) {
        if let Ok(arguments) =
            invocation.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
        {
            for argument in &arguments {
                <Self as Visit<'_>>::visit_expr(self, argument);
            }
        }
    }
}

/// Every unlabelled coercion in one parsed file.
fn scan(
    relative: &str,
    source: &str,
    file: &File,
    index: &StructIndex,
    fields: &HashSet<(StructKey, String)>,
) -> Vec<Site> {
    if is_test_only(&file.attrs) {
        return Vec::new();
    }
    let mut scanner = Scanner {
        lines: source.lines().collect(),
        null_ok_lines: null_ok_lines(source),
        index,
        fields,
        mods: file_module_segments(relative),
        inline_mods: Vec::new(),
        scopes: vec![HashMap::new()],
        local_imports: vec![LocalScope::default()],
        functions: Vec::new(),
        self_type: None,
        self_struct: None,
        found: Vec::new(),
    };
    scanner.visit_file(file);
    scanner.found
}

fn parse(name: &str, source: &str) -> File {
    syn::parse_file(source).unwrap_or_else(|error| panic!("{name} does not parse: {error}"))
}

fn scan_sources(sources: &[(&str, &str, File)]) -> Vec<(String, Site)> {
    let mut index = StructIndex::default();
    for (relative, _, file) in sources {
        if !is_test_only(&file.attrs) {
            let mut collector = StructCollector {
                index: &mut index,
                mods: file_module_segments(relative),
                block_depth: 0,
            };
            collector.visit_file(file);
        }
    }
    let mut filled = HashSet::new();
    let mut local_optional = HashSet::new();
    for (relative, _, file) in sources {
        if !is_test_only(&file.attrs) {
            let mut structs = RowStructs {
                index: &index,
                mods: file_module_segments(relative),
                local_imports: Vec::new(),
                self_struct: None,
                filled: std::mem::take(&mut filled),
                local_optional: std::mem::take(&mut local_optional),
            };
            structs.visit_file(file);
            filled = structs.filled;
            local_optional = structs.local_optional;
        }
    }
    let fields: HashSet<(StructKey, String)> = index
        .optional
        .union(&local_optional)
        .filter(|pair| filled.contains(*pair))
        .cloned()
        .collect();
    sources
        .iter()
        .flat_map(|(relative, source, file)| {
            scan(relative, source, file, &index, &fields)
                .into_iter()
                .map(|site| ((*relative).to_string(), site))
        })
        .collect()
}

/// Lines of the coercions in a single source text.
fn coercions(source: &str) -> Vec<usize> {
    let file = parse("snippet", source);
    scan_sources(&[("snippet", source, file)])
        .into_iter()
        .map(|(_, site)| site.line)
        .collect()
}

/// The sites in `found` that `known` does not list, and the `known` entries with no site.
/// Each entry covers one site.
fn compare(found: &[(String, Site)], known: &[(&str, &str, &str)]) -> (Vec<String>, Vec<String>) {
    let mut left: Vec<_> = known.to_vec();
    let mut unknown = Vec::new();
    for (file, site) in found {
        let entry = left.iter().position(|(name, function, text)| {
            name == file && *function == site.function && *text == site.text
        });
        match entry {
            Some(position) => {
                left.remove(position);
            }
            None => unknown.push(format!(
                "{file}:{} in `{}`: {}",
                site.line, site.function, site.text
            )),
        }
    }
    let retired = left
        .into_iter()
        .map(|(file, function, text)| format!("{file} in `{function}`: {text}"))
        .collect();
    (unknown, retired)
}

// ---- Self tests --------------------------------------------------------------------------

#[test]
fn the_scan_finds_the_shapes_that_caused_1095() {
    // The reader as it was written before the fix, reduced to its coercions.
    let old = r#"
fn read(row: &Row) {
    let object: Option<u32> = row.get(0)?;
    let string: Option<String> = row.get(2)?;
    let boolean: Option<i64> = row.get(5)?;
    Ok(match kind {
        VMAD_OBJECT => form_id(object.unwrap_or(0)),
        VMAD_STRING => PropertyValue::Str(string.unwrap_or_default()),
        VMAD_BOOL => PropertyValue::Bool(boolean.unwrap_or(0) != 0),
    })
}
"#;
    assert_eq!(coercions(old), vec![7, 8, 9]);
    let direct = "fn f() { let x = row.get::<_, Option<i32>>(3)?.unwrap_or(0); }";
    assert_eq!(coercions(direct), vec![1]);
    let mapped = "fn f() { let x = row.get::<_, Option<u32>>(2)?.map(g).unwrap_or(false); }";
    assert_eq!(coercions(mapped), vec![1]);
    let error_as_zero = "fn f() { let x = row.get::<_, i64>(2).ok().unwrap_or(0); }";
    assert_eq!(coercions(error_as_zero), vec![1]);
}

#[test]
fn the_scan_reads_every_default_argument() {
    for fallback in [
        "unwrap_or(0)",
        "unwrap_or(-1)",
        "unwrap_or(\"\")",
        "unwrap_or(String::new())",
        "unwrap_or(\"\".to_string())",
        "unwrap_or(String::from(\"\"))",
        "unwrap_or(Default::default())",
        "unwrap_or(Vec::new())",
        "unwrap_or_default()",
        "unwrap_or_else(|| 0)",
        "unwrap_or_else(|| { false })",
        "unwrap_or_else(String::new)",
        "unwrap_or_else(Default::default)",
        "map_or(0, |v| v + 1)",
        "map_or_else(|| 0.0, |v| v)",
    ] {
        let source = format!(
            "fn f() {{\n    let name: Option<T> = row.get(0)?;\n    use_it(name.{fallback});\n}}"
        );
        assert_eq!(coercions(&source), vec![3], "{fallback}");
        let direct = format!("fn f() {{ let x = row.get(0)?.{fallback}; }}");
        assert_eq!(coercions(&direct), vec![1], "{fallback}");
    }
}

#[test]
fn the_scan_follows_multi_line_lets_and_destructuring() {
    let multi_line = "
fn f() {
    let name: Option<String> =
        row.get(0)?;
    let other = row
        .get::<_, Option<String>>(1)?
        .map(trim);
    keep(name.unwrap_or_default());
    keep(other.unwrap_or_default());
    keep(row
        .get::<_, Option<u32>>(2)?
        .unwrap_or_else(|| 0));
}";
    assert_eq!(coercions(multi_line), vec![8, 9, 10]);
    let tuple = "
fn f() {
    let (a, b): (Option<u32>, u32) = (row.get(0)?, row.get(1)?);
    let (c, d) = (row.get::<_, Option<u32>>(2)?, 7);
    keep(a.unwrap_or(0));
    keep(c.unwrap_or(0));
}";
    assert_eq!(coercions(tuple), vec![5, 6]);
    let value_row = "
struct ValueRow { object: Option<i64>, note: Option<String> }
fn read(row: &Row) -> ValueRow { ValueRow { object: row.get(0)?, note: None } }
fn destructure(value: ValueRow) {
    let ValueRow { object, note } = value;
    keep(object.unwrap_or(0));
    keep(note.unwrap_or_default());
}
fn field(value: &ValueRow) {
    keep(value.object.unwrap_or(0));
}
impl ValueRow {
    fn method(&self) { keep(self.object.unwrap_or(0)); }
}
fn macro_argument() { info!(\"{}\", row.get::<_, Option<u32>>(0)?.unwrap_or(0)); }";
    assert_eq!(coercions(value_row), vec![6, 10, 13, 15]);
}

#[test]
fn a_binding_ends_with_its_scope_or_a_new_binding() {
    let unrelated = "
fn read() { let flags: Option<u32> = row.get(0)?; keep(flags); }
fn later(flags: Option<u32>) { keep(flags.unwrap_or(0)); }
fn shadowed() {
    let flags: Option<u32> = row.get(0)?;
    let flags = other();
    keep(flags.unwrap_or(0));
}
fn inner_scope() {
    { let flags: Option<u32> = row.get(0)?; keep(flags); }
    keep(flags.unwrap_or(0));
    let mask: Option<u32> = row.get(0)?;
    keep(values.map(|mask| mask.unwrap_or(0)));
    if let Some(mask) = mask { keep(mask.checked_sub(1).unwrap_or(0)); }
}";
    assert!(
        coercions(unrelated).is_empty(),
        "{:?}",
        coercions(unrelated)
    );
    let still_bound = "
fn f() {
    let flags: Option<u32> = row.get(0)?;
    if ready { keep(flags.unwrap_or(0)); }
    keep(items.map(|item| flags.unwrap_or(0) + item));
    let copy = flags;
    keep(copy.unwrap_or(0));
}";
    assert_eq!(coercions(still_bound), vec![4, 5, 7]);
}

#[test]
fn the_scan_leaves_honest_handling_alone() {
    // A NULL that stays absent, an explicit sentinel, a non-Option read, a fallback inside a
    // closure or an argument (it handles another value) and a labelled site.
    let clean = r#"
fn f() {
    let object: Option<u32> = row.get(0)?;
    let value = object.ok_or_else(|| "object_form_id is NULL".to_string())?;
    let side = row.get::<_, Option<u32>>(2)?.map(g).unwrap_or(PortalSide::Unknown);
    let total: i64 = row.get(0)?;
    let count = total.checked_sub(1).unwrap_or(0);
    let under = row.get::<_, Option<u32>>(0)?.map(|n| n.checked_sub(1).unwrap_or(0));
    let other = row.get::<_, Option<u32>>(0)?.map(|n| lookup(n, table.get(&n).unwrap_or(0)));
    let map_value = table.get(&key).copied().unwrap_or(0);
    let lua_field = target.get::<Option<i64>>("__alias_id")?.unwrap_or(-1);
}
"#;
    assert!(coercions(clean).is_empty(), "{:?}", coercions(clean));
    let labelled = "fn f() {\n// null-ok: xEdit says an absent flags field is 0\n\
                    let flags = row.get::<_, Option<u32>>(1)?.unwrap_or(0);\n}";
    assert!(coercions(labelled).is_empty());
    let empty_reason =
        "fn f() {\n// null-ok:\nlet flags = row.get::<_, Option<u32>>(1)?.unwrap_or(0);\n}";
    assert_eq!(coercions(empty_reason), vec![3]);
}

#[test]
fn only_test_only_items_are_skipped() {
    let source = "
#[cfg(test)]
fn helper() { keep(row.get::<_, Option<u32>>(0)?.unwrap_or(0)); }
fn production() { keep(row.get::<_, Option<u32>>(1)?.unwrap_or(0)); }
#[cfg(all(test, unix))]
mod fixtures { fn f() { keep(row.get::<_, Option<u32>>(2)?.unwrap_or(0)); } }
impl Reader {
    #[cfg(test)]
    fn probe(&self) { keep(row.get::<_, Option<u32>>(3)?.unwrap_or(0)); }
    fn read(&self) { keep(row.get::<_, Option<u32>>(4)?.unwrap_or(0)); }
}
#[cfg(not(test))]
fn release_only() { keep(row.get::<_, Option<u32>>(5)?.unwrap_or(0)); }
#[cfg(any(test, unix))]
fn also_unix() { keep(row.get::<_, Option<u32>>(6)?.unwrap_or(0)); }
#[cfg(test)]
mod tests { fn f() { keep(row.get::<_, Option<u32>>(7)?.unwrap_or(0)); } }
fn after_tests() { keep(row.get::<_, Option<u32>>(8)?.unwrap_or(0)); }
";
    assert_eq!(coercions(source), vec![4, 10, 13, 15, 18]);
}

#[test]
fn a_known_site_is_matched_by_its_place_not_by_a_count() {
    let site = |function: &str, text: &str| {
        (
            "a.rs".to_string(),
            Site {
                function: function.to_string(),
                line: 1,
                text: text.to_string(),
            },
        )
    };
    let known = [("a.rs", "f", "x"), ("a.rs", "f", "y")];
    assert_eq!(
        compare(&[site("f", "x"), site("f", "y")], &known),
        (Vec::new(), Vec::new())
    );
    // One site fixed and another added: the count is the same, and both are reported.
    let (unknown, retired) = compare(&[site("f", "x"), site("g", "y")], &known);
    assert_eq!(unknown, ["a.rs:1 in `g`: y"]);
    assert_eq!(retired, ["a.rs in `f`: y"]);
    // A second copy of a listed line is a new site.
    let (unknown, retired) = compare(&[site("f", "x"), site("f", "x"), site("f", "y")], &known);
    assert_eq!((unknown.len(), retired.len()), (1, 0));
}

#[test]
fn the_engine_readers_keep_null_absent() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = root.parent().unwrap().parent().unwrap();
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    files.sort();
    let owned_sources: Vec<(String, String, File)> = files
        .iter()
        .map(|path| {
            let relative = path
                .strip_prefix(workspace)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let source = std::fs::read_to_string(path).unwrap();
            let file = parse(&relative, &source);
            (relative, source, file)
        })
        .collect();
    let sources: Vec<(&str, &str, File)> = owned_sources
        .iter()
        .map(|(rel, src, file)| (rel.as_str(), src.as_str(), file.clone()))
        .collect();
    let found = scan_sources(&sources);
    let (unknown, retired) = compare(&found, KNOWN);
    assert!(
        unknown.is_empty() && retired.is_empty(),
        "\nNULL-to-default coercions not in KNOWN (keep NULL absent, or label a retail default \
         with `// null-ok: <reason>`):\n{}\nKNOWN entries with no site (remove them):\n{}",
        unknown.join("\n"),
        retired.join("\n")
    );
}

#[test]
fn hardened_guard_catches_missed_coercions_and_avoids_false_reports() {
    // 1. Multi-statement fallback block.
    let multi_stmt_block = "fn f() {\n    let x: Option<u32> = row.get(0)?;\n    keep(x.unwrap_or_else(|| { warn!(\"x\"); 0 }));\n}";
    assert_eq!(coercions(multi_stmt_block), vec![3]);

    // 2. Tuple `..` matches suffix elements from the end.
    let rest_tuple = "fn f() {\n    let (.., tail) = (1, 2, row.get::<_, Option<u32>>(0)?);\n    keep(tail.unwrap_or(0));\n}";
    assert_eq!(coercions(rest_tuple), vec![3]);

    // 3. Tuple `let` classifies later elements before overwriting an outer binding.
    let shadow_tuple = "fn f() {\n    let x = row.get::<_, Option<u32>>(0)?;\n    let (x, y) = (other(), x);\n    keep(x.unwrap_or(0));\n    keep(y.unwrap_or(0));\n}";
    assert_eq!(coercions(shadow_tuple), vec![5]);

    // 4. `if let Ok(x)` preserves row origin while `if let Some(x)` unwraps Option.
    let if_let = "fn f() {\n    if let Ok(x) = row.get::<_, Option<u32>>(0) {\n        keep(x.unwrap_or(0));\n    }\n    if let Some(y) = row.get::<_, Option<u32>>(1)? {\n        keep(y.checked_sub(1).unwrap_or(0));\n    }\n}";
    assert_eq!(coercions(if_let), vec![3]);

    // 5. Post-`let` assignment updates binding origin.
    let assigned = "fn f() {\n    let mut x = None;\n    x = row.get::<_, Option<u32>>(0)?;\n    keep(x.unwrap_or(0));\n    x = other();\n    keep(x.unwrap_or(0));\n}";
    assert_eq!(coercions(assigned), vec![4]);

    // 6. `// null-ok:` inside a string literal does not suppress a finding.
    let string_comment = "fn f() {\n    let msg = \"// null-ok: inside string\";\n    let x = row.get::<_, Option<u32>>(0)?.unwrap_or(0);\n    keep(msg);\n}";
    assert_eq!(coercions(string_comment), vec![3]);
    let trailing_real_comment = "fn f() {\n    let x = row.get::<_, Option<u32>>(0)?.unwrap_or(0); let s = \"ok\"; // null-ok: retail default\n}";
    assert!(coercions(trailing_real_comment).is_empty());

    // 7. `or`, `or_else`, and `xor` do not keep row origin when another value is supplied.
    let combinators = "fn f() {\n    let fallback = config_opt();\n    keep(row.get::<_, Option<u32>>(0)?.or(fallback).unwrap_or(0));\n    keep(row.get::<_, Option<u32>>(1)?.or_else(|| config_opt()).unwrap_or(0));\n    keep(row.get::<_, Option<u32>>(2)?.xor(row.get(3)?).unwrap_or(0));\n    keep(row.get::<_, Option<u32>>(4)?.or(row.get(5)?).unwrap_or(0));\n}";
    assert_eq!(coercions(combinators), vec![6]);

    // 8. `#[cfg(test)]` associated item does not mark production struct fields as row-filled.
    let cfg_test_assoc = "
struct Entry { val: Option<u32> }
impl Entry {
    #[cfg(test)]
    fn from_test_row(row: &Row) -> Self { Self { val: row.get(0).unwrap() } }
}
fn use_prod(e: Entry) { keep(e.val.unwrap_or(0)); }
";
    assert!(coercions(cfg_test_assoc).is_empty());

    // 9. Same-named structs in distinct modules stay isolated.
    let same_name = "
mod a {
    pub struct RowData { pub val: Option<u32> }
    pub fn read(row: &Row) -> RowData { RowData { val: row.get(0)? } }
    pub fn use_a(r: RowData) { keep(r.val.unwrap_or(0)); }
}
mod b {
    pub struct RowData { pub val: Option<u32> }
    pub fn safe() -> RowData { RowData { val: Some(1) } }
    pub fn use_b(r: RowData) { keep(r.val.unwrap_or(0)); }
}
";
    assert_eq!(coercions(same_name), vec![5]);

    // 10. Known function key includes module and impl owner.
    let qualified = "mod inner { pub struct Foo; impl Foo { pub fn new() { keep(row.get::<_, Option<u32>>(0)?.unwrap_or(0)); } } }";
    let file = parse("snippet", qualified);
    let sites = scan_sources(&[("snippet", qualified, file)]);
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0].1.function, "inner::Foo::new");

    // 11. Block expressions in row readers, `or_else` blocks, reexports, `self as`, scoped
    // `use`, struct reassignments, and malformed raw-string prefixes.
    let block_and_reexport = "
mod model {
    pub struct Entry { pub val: Option<u32> }
    pub fn read(row: &Row) -> Entry {
        Entry { val: { log(); row.get::<_, Option<u32>>(0)?.or_else(|| { row.get(1)? }) } }
    }
}
mod api {
    pub use super::model::Entry;
    pub use super::model::{self as m};
}
fn use_reexport(r: api::Entry, m_entry: api::m::Entry) {
    keep(r.val.unwrap_or(0));
    keep(m_entry.val.unwrap_or(0));
}
fn scoped_import_a(row: &Row) {
    use model::Entry;
    let mut e: Entry = make_entry();
    e = reset_entry();
    keep(e.val.unwrap_or(0));
    let _ = row;
}
mod clean {
    pub struct Entry { pub val: Option<u32> }
    pub fn use_clean(e: Entry) { keep(e.val.unwrap_or(0)); }
}
use clean::Entry;
fn sibling_uses_clean(e: Entry) {
    keep(e.val.unwrap_or(0));
}
fn block_with_local(row: &Row) {
    let v = { let inner = row.get::<_, Option<u32>>(0)?; inner };
    keep(v.unwrap_or(0));
}
";
    assert_eq!(coercions(block_and_reexport), vec![13, 14, 20, 33]);

    assert!(!has_null_ok_comment("r#"));
    assert!(!has_null_ok_comment("br#foo"));
    assert!(has_null_ok_comment("r# // null-ok: retail default"));

    // 12. Receiver `block_nullable` must not mutate outer scopes before earlier statements run.
    let receiver_block_isolation = "
fn check(row: &Row) -> Result<(), Error> {
    let mut x: Option<u32> = None;
    let _ = {
        keep(x.unwrap_or(0));
        x = row.get(0)?;
        x
    }.unwrap_or(0);
    Ok(())
}
";
    // Line 4 is the `{ ... }.unwrap_or(0)` receiver span start; line 5 (`keep(x.unwrap_or(0))`)
    // must NOT be reported because `x` is still `None` before line 6.
    assert_eq!(coercions(receiver_block_isolation), vec![4]);

    // 13. File-level lexical tracking for multiline strings, raw strings, and nested block comments.
    let multiline_lex = r####"
fn multiline_comments(row: &Row) -> Result<(), Error> {
    let _s = "first line
// null-ok: inside multiline string";
    let a: u32 = row.get::<_, Option<u32>>(0)?.unwrap_or(0);
    let _b = "close line
"; // null-ok: real comment after closing multiline string
    let c: u32 = row.get::<_, Option<u32>>(1)?.unwrap_or(0);
    /* outer /* nested */ still comment
    // null-ok: inside nested block comment
    */
    let d: u32 = row.get::<_, Option<u32>>(2)?.unwrap_or(0);
    let _r = r#"raw
// null-ok: inside raw string
"#;
    let e: u32 = row.get::<_, Option<u32>>(3)?.unwrap_or(0);
    let _ = (a, c, d, e);
    Ok(())
}
"####;
    assert_eq!(coercions(multiline_lex), vec![5, 12, 16]);

    // 14. Block-local struct definitions, shadowed/late block-local `use`, nested `fn` seeing
    // enclosing block imports, struct initializer block locals, and >16 sibling glob candidates.
    let block_structs_and_imports = "
mod m_row {
    pub struct Item { pub v: Option<u32> }
    pub fn load(row: &Row) -> Item {
        Item { v: { let tmp = row.get::<_, Option<u32>>(0)?; tmp } }
    }
}
struct Item { v: Option<u32> }
fn block_local_struct(row: &Row) -> Result<(), Error> {
    struct LocalRow { v: Option<u32> }
    let r = LocalRow { v: row.get(0)? };
    keep(r.v.unwrap_or(0));
    Ok(())
}
fn shadowed_and_late_import() {
    let a: Item = make();
    keep(a.v.unwrap_or(0));
    fn nested(y: Item) {
        keep(y.v.unwrap_or(0));
    }
    let _ = nested;
    use m_row::Item;
}
";
    assert_eq!(coercions(block_structs_and_imports), vec![12, 17, 19]);

    let many_globs = "
mod g01 {} mod g02 {} mod g03 {} mod g04 {} mod g05 {} mod g06 {}
mod g07 {} mod g08 {} mod g09 {} mod g10 {} mod g11 {} mod g12 {}
mod g13 {} mod g14 {} mod g15 {} mod g16 {} mod g17 {} mod g18 {}
mod target {
    pub struct Found { pub v: Option<u32> }
    pub fn read(row: &Row) -> Found { Found { v: row.get(0)? } }
}
use g01::*; use g02::*; use g03::*; use g04::*; use g05::*; use g06::*;
use g07::*; use g08::*; use g09::*; use g10::*; use g11::*; use g12::*;
use g13::*; use g14::*; use g15::*; use g16::*; use g17::*; use g18::*;
use target::*;
fn use_found(f: Found) {
    keep(f.v.unwrap_or(0));
}
";
    assert_eq!(coercions(many_globs), vec![14]);

    // 15. Unused/move closures must not mutate enclosing function bindings, and a local struct
    // in one function must not shadow a module import in another function.
    let unused_closure = "
fn check(row: &Row) -> Result<(), Error> {
    let mut x = None::<u32>;
    let _unused = move || { x = row.get::<_, Option<u32>>(0).unwrap(); };
    keep(x.unwrap_or(0));
    Ok(())
}
";
    assert_eq!(coercions(unused_closure), Vec::<usize>::new());

    let local_struct_no_shadow = "
mod model {
    pub struct Entry { pub v: Option<u32> }
    pub fn read(row: &Row) -> Entry { Entry { v: row.get(0)? } }
}
use model::Entry;
fn unrelated() {
    struct Entry;
    let _ = Entry;
}
fn uses_import(e: Entry) {
    keep(e.v.unwrap_or(0));
}
";
    assert_eq!(coercions(local_struct_no_shadow), vec![12]);
}
