//! Composition and Naga validation of every first-party and vendored WGSL shader.
//!
//! Bevy's WGSL is not plain WGSL: it uses `#import`, `#define_import_path` and `#ifdef`
//! (naga_oil and Bevy shader defs). This test registers the real vendored and locked Bevy
//! modules, composes each shader with the shader defs the engine or Bevy uses for it, and
//! validates the result with `naga::valid::Validator`. It needs no GPU.
//!
//! A shader that cannot be composed this way is listed in [`KNOWN_EXCEPTIONS`] with the reason,
//! so a skipped shader stays visible. Every other `.wgsl` file under `crates/engine/src/shaders`
//! and `vendor/` must compose and validate, or the test fails and names the file, the shader-def
//! set and the Naga message with its line.

use naga_oil::compose::{
    ComposableModuleDescriptor, Composer, NagaModuleDescriptor, ShaderDefValue, ShaderLanguage,
    ShaderType, get_preprocessor_data,
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::OnceLock,
};
use wgpu::naga::valid::{Capabilities, ValidationFlags, Validator};

type Definitions = HashMap<String, ShaderDefValue>;
type Sources = HashMap<String, (PathBuf, String)>;

/// Shaders that cannot be composed outside the full Bevy app. Each entry is the workspace-relative
/// path and the reason it is not composed here. A skipped shader must be visible, so an entry is
/// checked against the files on disk and the reason must not be empty.
const KNOWN_EXCEPTIONS: &[(&str, &str)] = &[];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The workspace-relative path with forward slashes, for stable keys and messages on Windows.
fn relative_path(path: &Path) -> String {
    path.strip_prefix(workspace_root())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn registry_roots() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    if let Some(home) = std::env::var_os("CARGO_HOME").filter(|home| !home.is_empty()) {
        homes.push(PathBuf::from(home));
    }
    for variable in ["HOME", "USERPROFILE"] {
        if let Some(home) = std::env::var_os(variable).filter(|home| !home.is_empty()) {
            let home = PathBuf::from(home).join(".cargo");
            if !homes.contains(&home) {
                homes.push(home);
            }
        }
    }
    homes
        .into_iter()
        .map(|home| home.join("registry/src"))
        .collect()
}

fn index_sources(directory: &Path, sources: &mut Sources) {
    let mut entries: Vec<_> = std::fs::read_dir(directory)
        .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()))
        .map(|entry| entry.expect("shader source directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            index_sources(&path, sources);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "wgsl")
        {
            // PbrPlugin loads the shipped dummy library and only MeshletPlugin replaces it with
            // the real one. Mudcrab does not enable Bevy's `meshlet` feature, but the meshlet
            // shaders under `vendor/` still need the real module to compose, so index the real
            // module here and validate the dummy as a top-level shader.
            if path.ends_with(Path::new("meshlet/dummy_visibility_buffer_resolve.wgsl")) {
                continue;
            }
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            if let Some(name) = get_preprocessor_data(&source).0 {
                assert!(
                    sources
                        .insert(name.clone(), (path.clone(), source))
                        .is_none(),
                    "duplicate shader import {name} at {}",
                    path.display()
                );
            }
        }
    }
}

fn locked_package(lock: &str, name: &str) -> (String, Option<String>) {
    let document = lock
        .parse::<toml_edit::Document<String>>()
        .expect("parse Cargo.lock");
    let packages = document
        .get("package")
        .and_then(toml_edit::Item::as_array_of_tables)
        .expect("Cargo.lock package tables");
    let package = packages
        .iter()
        .find(|package| package.get("name").and_then(|value| value.as_str()) == Some(name))
        .unwrap_or_else(|| panic!("Cargo.lock is missing {name}"));
    (
        package
            .get("version")
            .and_then(|value| value.as_str())
            .unwrap_or_else(|| panic!("Cargo.lock has no version for {name}"))
            .to_owned(),
        package
            .get("source")
            .and_then(|value| value.as_str())
            .map(ToOwned::to_owned),
    )
}

/// Every composable shader module this build can load: the three Bevy crates whose sources the
/// engine composes against, and the engine's own shader libraries.
fn real_sources() -> &'static Sources {
    static SOURCES: OnceLock<Sources> = OnceLock::new();
    SOURCES.get_or_init(|| {
        let root = workspace_root();
        let lock = std::fs::read_to_string(root.join("Cargo.lock"))
            .expect("read Cargo.lock for the locked Bevy shader crates");
        let mut sources = Sources::new();
        index_sources(&root.join("crates/engine/src/shaders"), &mut sources);
        let mut registry_crates = Vec::new();
        for name in ["bevy_pbr", "bevy_render", "bevy_core_pipeline"] {
            let (version, source) = locked_package(&lock, name);
            if source.is_some() {
                registry_crates.push(format!("{name}-{version}"));
            } else {
                index_sources(&root.join("vendor").join(name).join("src"), &mut sources);
            }
        }
        let mut found = false;
        for registry_root in registry_roots() {
            let Ok(entries) = std::fs::read_dir(&registry_root) else {
                continue;
            };
            for registry in entries.map(|entry| entry.expect("registry entry").path()) {
                let directories: Vec<_> = registry_crates
                    .iter()
                    .map(|name| registry.join(name).join("src"))
                    .collect();
                if directories.iter().all(|directory| directory.is_dir()) {
                    for directory in directories {
                        index_sources(&directory, &mut sources);
                    }
                    found = true;
                    break;
                }
            }
            if found {
                break;
            }
        }
        assert!(
            found,
            "locked Bevy shader sources are missing; fetch the locked registry crates"
        );
        sources
    })
}

fn add_import(
    name: &str,
    composer: &mut Composer,
    defs: &Definitions,
    visiting: &mut HashSet<String>,
) -> Result<(), String> {
    if composer.contains_module(name) {
        return Ok(());
    }
    if !visiting.insert(name.to_owned()) {
        return Err(format!("cycle in import graph at {name}"));
    }
    let sources = real_sources();
    let Some((path, source)) = sources.get(name) else {
        return Err(format!("no source for import {name}"));
    };
    for import in get_preprocessor_data(source).1 {
        add_import(&import.import, composer, defs, visiting)?;
    }
    if let Err(error) = composer.add_composable_module(ComposableModuleDescriptor {
        source,
        file_path: &path.to_string_lossy(),
        language: ShaderLanguage::Wgsl,
        shader_defs: defs.clone(),
        ..Default::default()
    }) {
        return Err(error.emit_to_string(composer));
    }
    visiting.remove(name);
    Ok(())
}

fn defs_value(value: &ShaderDefValue) -> String {
    match value {
        ShaderDefValue::Bool(value) => value.to_string(),
        ShaderDefValue::Int(value) => value.to_string(),
        ShaderDefValue::UInt(value) => value.to_string(),
    }
}

/// A stable, sorted `NAME=value` list for an error message.
fn format_defs(defs: &Definitions) -> String {
    let mut entries: Vec<_> = defs
        .iter()
        .map(|(name, value)| format!("{name}={}", defs_value(value)))
        .collect();
    entries.sort();
    if entries.is_empty() {
        "<none>".to_owned()
    } else {
        entries.join(", ")
    }
}

pub(crate) fn compose(
    source: &str,
    file_path: &str,
    defs: Definitions,
) -> Result<wgpu::naga::Module, String> {
    // Bevy composes with the capabilities the device reports. Use all of them: this test checks
    // WGSL, not which device feature happens to be on.
    let mut composer = Composer::default().with_capabilities(Capabilities::all());
    let mut visiting = HashSet::new();
    for import in get_preprocessor_data(source).1 {
        add_import(&import.import, &mut composer, &defs, &mut visiting)?;
    }
    let module = composer
        .make_naga_module(NagaModuleDescriptor {
            source,
            file_path,
            shader_type: ShaderType::Wgsl,
            shader_defs: defs,
            additional_imports: &[],
        })
        .map_err(|error| error.emit_to_string(&composer))?;
    Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&module)
        .map_err(|error| format!("{error:?}"))?;
    Ok(module)
}

fn base_defs() -> Definitions {
    let mut defs = Definitions::new();
    for (name, value) in [
        ("SAMPLES", 4),
        (
            "MAX_DIRECTIONAL_LIGHTS",
            bevy::pbr::MAX_DIRECTIONAL_LIGHTS as u32,
        ),
        (
            "MAX_CASCADES_PER_LIGHT",
            bevy::pbr::MAX_CASCADES_PER_LIGHT as u32,
        ),
        ("MAX_RECT_LIGHTS", bevy::pbr::MAX_RECT_LIGHTS as u32),
        ("AVAILABLE_STORAGE_BUFFER_BINDINGS", 8),
        ("MATERIAL_BIND_GROUP", 3),
    ] {
        defs.insert(name.to_owned(), ShaderDefValue::UInt(value));
    }
    for name in [
        "VERTEX_POSITIONS",
        "VERTEX_NORMALS",
        "VERTEX_UVS",
        "VERTEX_UVS_A",
        "VERTEX_UVS_B",
        "VERTEX_TANGENTS",
        "VERTEX_COLORS",
        "VERTEX_OUTPUT_INSTANCE_INDEX",
        "STANDARD_MATERIAL_BASE_COLOR_UV_B",
        "STANDARD_MATERIAL_NORMAL_MAP",
    ] {
        defs.insert(name.to_owned(), ShaderDefValue::Bool(true));
    }
    defs
}

fn with_ints(mut defs: Definitions, entries: &[(&str, i32)]) -> Definitions {
    for (name, value) in entries {
        defs.insert((*name).to_owned(), ShaderDefValue::Int(*value));
    }
    defs
}

fn with_uints(mut defs: Definitions, entries: &[(&str, u32)]) -> Definitions {
    for (name, value) in entries {
        defs.insert((*name).to_owned(), ShaderDefValue::UInt(*value));
    }
    defs
}

fn with_flags(mut defs: Definitions, names: &[&str]) -> Definitions {
    for name in names {
        defs.insert((*name).to_owned(), ShaderDefValue::Bool(true));
    }
    defs
}

fn without_flags(mut defs: Definitions, names: &[&str]) -> Definitions {
    for name in names {
        defs.remove(*name);
    }
    defs
}

fn variant(label: &str, defs: Definitions) -> (String, Definitions) {
    (label.to_owned(), defs)
}

/// The shader-def sets each shader is composed with. The first-party cases name the engine loader
/// that sets the defs; the vendored cases use Bevy's pipeline defs from its own Rust code.
fn variants(relative: &str) -> Vec<(String, Definitions)> {
    let base = base_defs();
    match relative {
        // `grass_render.rs` sets GRASS_GROUP, the vertex flags, the sample count and, for a scene
        // pipeline, GRASS_SCENE, MULTISAMPLED and the tonemapping defs.
        "crates/engine/src/shaders/grass.wgsl" => vec![
            variant(
                "grass without scene",
                with_uints(base.clone(), &[("GRASS_GROUP", 1)]),
            ),
            variant(
                "grass scene, MSAA and ACES tonemapping",
                with_uints(
                    with_flags(
                        base,
                        &[
                            "GRASS_SCENE",
                            "MULTISAMPLED",
                            "TONEMAP_IN_SHADER",
                            "TONEMAP_METHOD_ACES_FITTED",
                            "SHADOW_FILTER_METHOD_HARDWARE_2X2",
                        ],
                    ),
                    &[
                        ("GRASS_GROUP", 2),
                        ("TONEMAPPING_LUT_TEXTURE_BINDING_INDEX", 18),
                        ("TONEMAPPING_LUT_SAMPLER_BINDING_INDEX", 19),
                    ],
                ),
            ),
        ],
        // `retail_fog.rs` sets DEPTH_SAMPLES and, above one sample, MULTISAMPLED.
        "crates/engine/src/shaders/retail_fog.wgsl" => vec![
            variant(
                "one depth sample",
                with_uints(base.clone(), &[("DEPTH_SAMPLES", 1)]),
            ),
            variant(
                "multisampled depth",
                with_flags(with_uints(base, &[("DEPTH_SAMPLES", 4)]), &["MULTISAMPLED"]),
            ),
        ],
        // `water_depth.rs` sets BED_DEPTH_SAMPLES and, above one sample, MULTISAMPLED.
        "crates/engine/src/shaders/water_depth.wgsl" => vec![
            variant(
                "one bed-depth sample",
                with_uints(base.clone(), &[("BED_DEPTH_SAMPLES", 1)]),
            ),
            variant(
                "multisampled bed depth",
                with_flags(
                    with_uints(base, &[("BED_DEPTH_SAMPLES", 4)]),
                    &["MULTISAMPLED"],
                ),
            ),
        ],
        // `nif_material.rs` renders the colour pass and the prepass with MAY_DISCARD for masked
        // effects. The prepass entry point exists only under PREPASS_FRAGMENT.
        "crates/engine/src/shaders/effect_palette_prepass.wgsl" => vec![variant(
            "normal prepass with alpha test",
            with_flags(
                base,
                &[
                    "MAY_DISCARD",
                    "PREPASS_FRAGMENT",
                    "NORMAL_PREPASS",
                    "NORMAL_PREPASS_OR_DEFERRED_PREPASS",
                ],
            ),
        )],
        "crates/engine/src/shaders/lod_tree_prepass.wgsl" => vec![
            variant(
                "depth prepass with alpha cutout and stipple fade (uv a)",
                with_flags(
                    without_flags(
                        base.clone(),
                        &["VERTEX_UVS_B", "STANDARD_MATERIAL_BASE_COLOR_UV_B"],
                    ),
                    &[
                        "MAY_DISCARD",
                        "PREPASS_FRAGMENT",
                        "NORMAL_PREPASS",
                        "NORMAL_PREPASS_OR_DEFERRED_PREPASS",
                        "VERTEX_COLORS",
                        "VERTEX_UVS_A",
                    ],
                ),
            ),
            variant(
                "depth prepass with alpha cutout and stipple fade (uv b)",
                with_flags(
                    base.clone(),
                    &[
                        "MAY_DISCARD",
                        "PREPASS_FRAGMENT",
                        "NORMAL_PREPASS",
                        "NORMAL_PREPASS_OR_DEFERRED_PREPASS",
                        "VERTEX_COLORS",
                        "VERTEX_UVS_B",
                        "STANDARD_MATERIAL_BASE_COLOR_UV_B",
                    ],
                ),
            ),
            variant(
                "shadow prepass without depth output",
                with_flags(
                    without_flags(base, &["VERTEX_UVS_B", "STANDARD_MATERIAL_BASE_COLOR_UV_B"]),
                    &["MAY_DISCARD", "VERTEX_COLORS", "VERTEX_UVS_A"],
                ),
            ),
        ],
        "crates/engine/src/shaders/lod_tree.wgsl" => vec![
            variant(
                "tree billboard uncoloured",
                without_flags(
                    base.clone(),
                    &[
                        "VERTEX_COLORS",
                        "VERTEX_UVS_B",
                        "STANDARD_MATERIAL_BASE_COLOR_UV_B",
                        "VERTEX_TANGENTS",
                        "STANDARD_MATERIAL_NORMAL_MAP",
                    ],
                ),
            ),
            variant(
                "tree billboard with uv and stipple fade",
                with_flags(
                    without_flags(
                        base,
                        &[
                            "VERTEX_UVS_B",
                            "STANDARD_MATERIAL_BASE_COLOR_UV_B",
                            "VERTEX_TANGENTS",
                            "STANDARD_MATERIAL_NORMAL_MAP",
                        ],
                    ),
                    &["VERTEX_COLORS", "VERTEX_UVS_A"],
                ),
            ),
        ],
        "crates/engine/src/shaders/effect_palette_functions.wgsl" => vec![
            variant("palette lookup", base.clone()),
            variant(
                "raw colour texels",
                with_flags(base, &["RAW_COLOUR_TEXELS"]),
            ),
        ],
        // `skin_material.rs` can add all of these to one pipeline: skinned and morphed actors,
        // OIT, visibility-range dithering, raw texels and the hair coverage ramp.
        "crates/engine/src/shaders/skyrim_skin.wgsl" => vec![
            variant(
                "static skin",
                with_flags(base.clone(), &["VISIBILITY_RANGE_DITHER"]),
            ),
            variant(
                "skinned, morphed, OIT, raw texels and hair coverage",
                with_flags(
                    base,
                    &[
                        "SKINNED",
                        "MORPH_TARGETS",
                        "OIT_ENABLED",
                        "VISIBILITY_RANGE_DITHER",
                        "RAW_COLOUR_TEXELS",
                        "SKYRIM_HAIR_ALPHA_TO_COVERAGE",
                    ],
                ),
            ),
        ],
        // `decal/forward_decal.wgsl` reads the depth prepass when the view has one.
        "vendor/bevy_pbr/src/decal/forward_decal.wgsl" => {
            vec![variant(
                "depth prepass",
                with_flags(base, &["DEPTH_PREPASS"]),
            )]
        }
        // `deferred_lighting.wgsl` runs after a deferred prepass that writes depth.
        "vendor/bevy_pbr/src/deferred/deferred_lighting.wgsl" => vec![variant(
            "deferred and depth prepass",
            with_flags(base, &["DEFERRED_PREPASS", "DEPTH_PREPASS"]),
        )],
        // `environment_map.wgsl` is the environment-map library; its bindings exist only when
        // Bevy's material pipeline sets ENVIRONMENT_MAP.
        "vendor/bevy_pbr/src/light_probe/environment_map.wgsl" => vec![
            variant(
                "environment map",
                with_flags(base.clone(), &["ENVIRONMENT_MAP"]),
            ),
            variant(
                "environment map with an array of light probes",
                with_flags(base, &["ENVIRONMENT_MAP", "MULTIPLE_LIGHT_PROBES_IN_ARRAY"]),
            ),
        ],
        // `ssao/mod.rs` sets SLICE_COUNT and SAMPLES_PER_SLICE_SIDE as Int shader defs.
        "vendor/bevy_pbr/src/ssao/ssao.wgsl" => vec![variant(
            "four SSAO slices",
            with_ints(base, &[("SLICE_COUNT", 4), ("SAMPLES_PER_SLICE_SIDE", 4)]),
        )],
        // `ssr` reads the depth prepass and the deferred gbuffer.
        "vendor/bevy_pbr/src/ssr/raymarch.wgsl" | "vendor/bevy_pbr/src/ssr/ssr.wgsl" => {
            vec![variant(
                "screen-space reflections with a depth and deferred prepass",
                with_flags(
                    base,
                    &[
                        "SCREEN_SPACE_REFLECTIONS",
                        "DEPTH_PREPASS",
                        "DEFERRED_PREPASS",
                    ],
                ),
            )]
        }
        // `meshlet/pipelines.rs` chooses one of these def sets for each of its pipelines.
        "vendor/bevy_pbr/src/meshlet/clear_visibility_buffer.wgsl"
        | "vendor/bevy_pbr/src/meshlet/resolve_render_targets.wgsl" => vec![variant(
            "visibility-buffer output",
            with_flags(base, &["MESHLET_VISIBILITY_BUFFER_RASTER_PASS_OUTPUT"]),
        )],
        "vendor/bevy_pbr/src/meshlet/cull_instances.wgsl" => vec![
            variant(
                "first instance cull",
                with_flags(
                    base.clone(),
                    &[
                        "MESHLET_INSTANCE_CULLING_PASS",
                        "MESHLET_FIRST_CULLING_PASS",
                    ],
                ),
            ),
            variant(
                "second instance cull",
                with_flags(
                    base,
                    &[
                        "MESHLET_INSTANCE_CULLING_PASS",
                        "MESHLET_SECOND_CULLING_PASS",
                    ],
                ),
            ),
        ],
        "vendor/bevy_pbr/src/meshlet/cull_bvh.wgsl" => vec![
            variant(
                "first BVH cull",
                with_flags(
                    base.clone(),
                    &["MESHLET_BVH_CULLING_PASS", "MESHLET_FIRST_CULLING_PASS"],
                ),
            ),
            variant(
                "second BVH cull",
                with_flags(
                    base,
                    &["MESHLET_BVH_CULLING_PASS", "MESHLET_SECOND_CULLING_PASS"],
                ),
            ),
        ],
        "vendor/bevy_pbr/src/meshlet/cull_clusters.wgsl" => vec![
            variant(
                "first cluster cull",
                with_flags(
                    base.clone(),
                    &["MESHLET_CLUSTER_CULLING_PASS", "MESHLET_FIRST_CULLING_PASS"],
                ),
            ),
            variant(
                "second cluster cull",
                with_flags(
                    base,
                    &[
                        "MESHLET_CLUSTER_CULLING_PASS",
                        "MESHLET_SECOND_CULLING_PASS",
                    ],
                ),
            ),
        ],
        "vendor/bevy_pbr/src/meshlet/meshlet_bindings.wgsl"
        | "vendor/bevy_pbr/src/meshlet/meshlet_cull_shared.wgsl" => vec![variant(
            "first instance cull bindings",
            with_flags(
                base,
                &[
                    "MESHLET_INSTANCE_CULLING_PASS",
                    "MESHLET_FIRST_CULLING_PASS",
                ],
            ),
        )],
        "vendor/bevy_pbr/src/meshlet/meshlet_mesh_material.wgsl"
        | "vendor/bevy_pbr/src/meshlet/visibility_buffer_resolve.wgsl" => vec![variant(
            "meshlet material pass",
            with_flags(base, &["MESHLET_MESH_MATERIAL_PASS"]),
        )],
        "vendor/bevy_pbr/src/meshlet/fill_counts.wgsl" => {
            vec![variant(
                "2D dispatch",
                with_flags(base, &["MESHLET_2D_DISPATCH"]),
            )]
        }
        "vendor/bevy_pbr/src/meshlet/remap_1d_to_2d_dispatch.wgsl" => {
            vec![variant("1D to 2D dispatch", base)]
        }
        "vendor/bevy_pbr/src/meshlet/visibility_buffer_hardware_raster.wgsl" => vec![variant(
            "hardware raster with visibility-buffer output",
            with_flags(
                base,
                &[
                    "MESHLET_VISIBILITY_BUFFER_RASTER_PASS",
                    "MESHLET_VISIBILITY_BUFFER_RASTER_PASS_OUTPUT",
                ],
            ),
        )],
        "vendor/bevy_pbr/src/meshlet/visibility_buffer_software_raster.wgsl" => vec![variant(
            "software raster with 2D dispatch and visibility-buffer output",
            with_flags(
                base,
                &[
                    "MESHLET_VISIBILITY_BUFFER_RASTER_PASS",
                    "MESHLET_VISIBILITY_BUFFER_RASTER_PASS_OUTPUT",
                    "MESHLET_2D_DISPATCH",
                ],
            ),
        )],
        _ => vec![variant("engine base", base)],
    }
}

/// Every `.wgsl` file the gate covers, in a stable order.
fn shader_files() -> Vec<PathBuf> {
    let root = workspace_root();
    let mut files = Vec::new();
    for directory in [root.join("crates/engine/src/shaders"), root.join("vendor")] {
        let mut stack = vec![directory];
        while let Some(directory) = stack.pop() {
            let mut entries: Vec<_> = std::fs::read_dir(&directory)
                .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()))
                .map(|entry| entry.expect("shader directory entry").path())
                .collect();
            entries.sort();
            for path in entries {
                if path.is_dir() {
                    stack.push(path);
                } else if path
                    .extension()
                    .is_some_and(|extension| extension == "wgsl")
                {
                    files.push(path);
                }
            }
        }
    }
    files.push(root.join("crates/engine/src/streaming/lod_object.wgsl"));
    files.sort();
    files
}

/// Compose and validate one shader for one def set, or describe why it did not.
fn check_one(relative: &str, label: &str, defs: &Definitions) -> Result<(), String> {
    let path = workspace_root().join(relative);
    let source =
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {relative}: {error}"));
    compose(&source, relative, defs.clone())
        .map(|_| ())
        .map_err(|error| {
            format!(
                "shader {relative} (variant: {label}; shader defs: {}) failed:\n{error}",
                format_defs(defs)
            )
        })
}

/// Every listed shader composes with the def sets its engine or Bevy pipeline uses and passes
/// Naga validation. A file may have several variants; all of them must pass.
#[test]
fn every_first_party_and_vendored_shader_composes_and_validates() {
    let exceptions: HashSet<&str> = KNOWN_EXCEPTIONS.iter().map(|(path, _)| *path).collect();
    let mut failures = Vec::new();
    let mut first_party_files = 0usize;
    let mut vendored_files = 0usize;
    let mut checked = 0usize;
    for path in shader_files() {
        let relative = relative_path(&path);
        if relative.starts_with("vendor/") {
            vendored_files += 1;
        } else {
            first_party_files += 1;
        }
        if exceptions.contains(relative.as_str()) {
            continue;
        }
        for (label, defs) in variants(&relative) {
            checked += 1;
            if let Err(error) = check_one(&relative, &label, &defs) {
                failures.push(error);
            }
        }
    }
    assert!(
        first_party_files > 0 && vendored_files > 0,
        "the shader walk found {first_party_files} first-party and {vendored_files} vendored \
         files; it must cover both trees"
    );
    assert!(
        checked >= (first_party_files + vendored_files).saturating_sub(exceptions.len()),
        "only {checked} shader variants were checked for {} files",
        first_party_files + vendored_files
    );
    assert!(
        failures.is_empty(),
        "{} shader variant(s) failed:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn object_lod_shader_uses_signed_rgb_without_reconstructing_blue() {
    let source = include_str!("streaming/lod_object.wgsl");
    let (_, decode) = source
        .split_once("fn decode_object_atlas(rgb: vec3<f32>) -> vec3<f32> {")
        .expect("object atlas decode function");
    let expression = decode
        .trim_start()
        .strip_prefix("return ")
        .and_then(|body| body.split_once(';'))
        .expect("object atlas decode expression")
        .0;
    for (blue, expected_z) in [("0.125", "-0.75"), ("0.875", "0.75")] {
        let fixture = format!(
            "const rgb = vec3(0.75, 0.25, {blue});
             const normal = {expression};
             const_assert normal.x == 0.5 && normal.y == -0.5 && normal.z == {expected_z};"
        );
        wgpu::naga::front::wgsl::parse_str(&fixture)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(&fixture)));
    }
    assert!(
        source
            .contains("decode_object_atlas(textureSample(normal_atlas, atlas_sampler, in.uv).rgb)")
    );
    let mut defs = base_defs();
    for name in [
        "VERTEX_UVS_B",
        "VERTEX_TANGENTS",
        "STANDARD_MATERIAL_BASE_COLOR_UV_B",
        "STANDARD_MATERIAL_NORMAL_MAP",
    ] {
        defs.remove(name);
    }
    let mut defs = with_flags(defs, &["MAY_DISCARD", "DISTANCE_FOG"]);
    compose(source, "lod_object.wgsl", defs.clone()).unwrap_or_else(|error| panic!("{error}"));
    defs.remove("VERTEX_COLORS");
    compose(source, "lod_object.wgsl", defs).unwrap_or_else(|error| panic!("{error}"));
}

/// Replace whole-word occurrences of `from`, so `x` does not change `max` or `x_ray`.
fn replace_word(text: &str, from: &str, to: &str) -> String {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(from) {
        let before = rest[..at].chars().next_back();
        let after = rest[at + from.len()..].chars().next();
        out.push_str(&rest[..at]);
        if before.is_some_and(is_word) || after.is_some_and(is_word) {
            out.push_str(from);
        } else {
            out.push_str(to);
        }
        rest = &rest[at + from.len()..];
    }
    out.push_str(rest);
    out
}

/// One call of a single-`return` WGSL function, as const declarations. Each parameter becomes
/// `const <prefix>_<name> = <argument>;` and the result `const <prefix>_result = <expression>;`.
/// Naga evaluates const expressions and `const_assert` at parse time, so a fixture built from these
/// checks the arithmetic of the shipped function body without a GPU.
fn const_call(source: &str, function: &str, prefix: &str, arguments: &[&str]) -> String {
    let (_, rest) = source
        .split_once(&format!("fn {function}("))
        .unwrap_or_else(|| panic!("{function} is not in the shader"));
    let (parameters, rest) = rest.split_once(") ->").expect("function signature");
    let body = rest.split_once('{').expect("function body").1;
    let expression = body
        .trim_start()
        .strip_prefix("return ")
        .and_then(|body| body.split_once(';'))
        .unwrap_or_else(|| panic!("{function} must be a single return"))
        .0;
    let names: Vec<&str> = parameters
        .split(',')
        .filter_map(|parameter| parameter.split(':').next())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    assert_eq!(names.len(), arguments.len(), "{function} parameters");
    let mut expression = expression.to_owned();
    let mut declarations = String::new();
    for (name, argument) in names.iter().zip(arguments) {
        expression = replace_word(&expression, name, &format!("{prefix}_{name}"));
        declarations.push_str(&format!("const {prefix}_{name} = {argument};\n"));
    }
    declarations.push_str(&format!("const {prefix}_result = {expression};\n"));
    declarations
}

fn assert_const_fixture(fixture: &str) {
    wgpu::naga::front::wgsl::parse_str(fixture)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(fixture)));
}

/// The uniform struct as a WGSL fixture value. Fields in order: mean, x, y, z, sun direction,
/// sun RGB, profile.
fn lighting_fixture(source: &str, fields: [&str; 7]) -> String {
    let declaration = source
        .split_once("struct ObjectLighting {")
        .and_then(|(_, rest)| rest.split_once("\n}\n"))
        .expect("ObjectLighting struct")
        .0;
    assert_eq!(
        declaration.matches("vec4<f32>").count(),
        7,
        "ObjectLighting fields changed"
    );
    format!(
        "struct ObjectLighting {{{declaration}\n}}\nconst lighting_value = ObjectLighting({});\n",
        fields.join(", ")
    )
}

/// The vertex stage builds the ambient rows with `retail_ambient_rows`: each channel's creation
/// slopes (`x`, `y`, `z` rows of that channel) become runtime axes (X,Z,-Y) and rotate into model
/// space with the normalised world columns. The fixture gives every channel and axis a different
/// value, so a swapped row, a swapped column or a dropped normalisation changes the result.
#[test]
fn object_lod_vertex_rows_follow_the_axis_map_and_the_model_rotation() {
    let source = include_str!("streaming/lod_object.wgsl");
    let mut fixture = lighting_fixture(
        source,
        [
            "vec4(0.0)",
            "vec4(0.1, 0.2, 0.3, 0.0)",
            "vec4(0.4, 0.5, 0.6, 0.0)",
            "vec4(0.7, 0.8, 0.9, 0.0)",
            "vec4(0.6, 0.8, 0.0, 0.0)",
            "vec4(0.0)",
            "vec4(1.0, 0.0, 0.0, 0.0)",
        ],
    );
    // Identity rotation. Red slopes (x, y, z) = (0.1, 0.4, 0.7) map to runtime (0.1, 0.7, -0.4).
    fixture.push_str(&const_call(
        source,
        "retail_ambient_rows",
        "id",
        &[
            "lighting_value",
            "vec3(1.0, 0.0, 0.0)",
            "vec3(0.0, 1.0, 0.0)",
            "vec3(0.0, 0.0, 1.0)",
        ],
    ));
    fixture.push_str(
        "const_assert id_result[0].x == 0.1 && id_result[0].y == 0.7 && id_result[0].z == -0.4;
         const_assert id_result[1].x == 0.2 && id_result[1].y == 0.8 && id_result[1].z == -0.5;
         const_assert id_result[2].x == 0.3 && id_result[2].y == 0.9 && id_result[2].z == -0.6;
",
    );
    // A model turned so its x axis points along world -Z and its z axis along world +X, with a
    // uniform scale of 2 on the columns. Normalisation makes the scale drop out. The red runtime
    // vector (0.1, 0.7, -0.4) reads as (0.4, 0.7, 0.1) in the model.
    fixture.push_str(&const_call(
        source,
        "retail_ambient_rows",
        "turn",
        &[
            "lighting_value",
            "vec3(0.0, 0.0, -2.0)",
            "vec3(0.0, 2.0, 0.0)",
            "vec3(2.0, 0.0, 0.0)",
        ],
    ));
    fixture.push_str(
        "const_assert turn_result[0].x == 0.4 && turn_result[0].y == 0.7 && turn_result[0].z == 0.1;
         const_assert turn_result[1].x == 0.5 && turn_result[1].y == 0.8 && turn_result[1].z == 0.2;
         const_assert turn_result[2].x == 0.6 && turn_result[2].y == 0.9 && turn_result[2].z == 0.3;
",
    );
    // The to-sun vector uses the same rotation. It is the `sun_direction` field, not a slope row.
    fixture.push_str(&const_call(
        source,
        "retail_sun_direction",
        "sun_id",
        &[
            "lighting_value",
            "vec3(1.0, 0.0, 0.0)",
            "vec3(0.0, 1.0, 0.0)",
            "vec3(0.0, 0.0, 1.0)",
        ],
    ));
    fixture.push_str(&const_call(
        source,
        "retail_sun_direction",
        "sun_turn",
        &[
            "lighting_value",
            "vec3(0.0, 0.0, -2.0)",
            "vec3(0.0, 2.0, 0.0)",
            "vec3(2.0, 0.0, 0.0)",
        ],
    ));
    fixture.push_str(
        "const_assert sun_id_result.x == 0.6 && sun_id_result.y == 0.8 && sun_id_result.z == 0.0;
         const_assert sun_turn_result.x == 0.0 && sun_turn_result.y == 0.8 && sun_turn_result.z == 0.6;
",
    );
    assert_const_fixture(&fixture);

    // The vertex stage routes the three columns of the rows and the sun vector to the interpolants,
    // and passes the world columns unnormalised (the helpers normalise).
    for line in [
        "let rows = retail_ambient_rows(\n            lighting, world[0].xyz, world[1].xyz, world[2].xyz,\n        );",
        "out.ambient_r = rows[0];",
        "out.ambient_g = rows[1];",
        "out.ambient_b = rows[2];",
        "out.sun_direction = retail_sun_direction(\n            lighting, world[0].xyz, world[1].xyz, world[2].xyz,\n        );",
    ] {
        assert!(source.contains(line), "vertex wiring changed: {line}");
    }
}

/// The ambient dot: the rows dot with the model-space normal and add the mean, with no clamp.
/// An upward normal at the identity rotation reads `mean + the z slope`.
#[test]
fn object_lod_ambient_is_mean_plus_the_rotated_slope_dot() {
    let source = include_str!("streaming/lod_object.wgsl");
    let mut fixture = lighting_fixture(
        source,
        [
            "vec4(0.5, 0.0, 0.0, 0.0)",
            "vec4(0.25, 0.0, 0.0, 0.0)",
            "vec4(0.5, 0.0, 0.0, 0.0)",
            "vec4(0.125, 0.0, 0.0, 0.0)",
            "vec4(0.0)",
            "vec4(0.0)",
            "vec4(1.0, 0.0, 0.0, 0.0)",
        ],
    );
    fixture.push_str(&const_call(
        source,
        "retail_ambient_rows",
        "id",
        &[
            "lighting_value",
            "vec3(1.0, 0.0, 0.0)",
            "vec3(0.0, 1.0, 0.0)",
            "vec3(0.0, 0.0, 1.0)",
        ],
    ));
    for (name, normal) in [
        ("up", "vec3(0.0, 1.0, 0.0)"),
        ("east", "vec3(1.0, 0.0, 0.0)"),
        ("south", "vec3(0.0, 0.0, 1.0)"),
    ] {
        fixture.push_str(&const_call(
            source,
            "object_ambient",
            name,
            &[
                "vec3(0.5, 0.0, 0.0)",
                "id_result[0]",
                "id_result[1]",
                "id_result[2]",
                normal,
            ],
        ));
    }
    // Runtime +Y is creation +Z (slope 0.125). Runtime +X is creation +X (0.25). Runtime +Z is
    // creation -Y, so it reads minus the creation Y slope (0.5).
    fixture.push_str(
        "const_assert up_result.x == 0.625 && up_result.y == 0.0 && up_result.z == 0.0;
         const_assert east_result.x == 0.75;
         const_assert south_result.x == 0.0;
",
    );
    // The dot is not clamped: a negative slope term can pull the ambient below the mean.
    fixture.push_str(&const_call(
        source,
        "object_ambient",
        "dark",
        &[
            "vec3(0.125)",
            "vec3(0.0, -0.5, 0.0)",
            "vec3(0.0)",
            "vec3(0.0)",
            "vec3(0.0, 1.0, 0.0)",
        ],
    ));
    fixture.push_str("const_assert dark_result.x == -0.375;\n");
    assert_const_fixture(&fixture);
}

/// The sun term is the saturated normal dot times the RGB. The light sum multiplies diffuse and
/// then vertex RGB. A mesh without vertex colour (technique 13) supplies white.
#[test]
fn object_lod_sun_and_lit_follow_the_retail_term_order() {
    let source = include_str!("streaming/lod_object.wgsl");
    let mut fixture = String::new();
    fixture.push_str(&const_call(
        source,
        "object_sun",
        "lit_face",
        &[
            "vec3(0.0, 1.0, 0.0)",
            "vec3(0.0, 0.5, 0.0)",
            "vec3(2.0, 1.0, 0.5)",
        ],
    ));
    fixture.push_str(&const_call(
        source,
        "object_sun",
        "back_face",
        &[
            "vec3(0.0, -1.0, 0.0)",
            "vec3(0.0, 1.0, 0.0)",
            "vec3(2.0, 1.0, 0.5)",
        ],
    ));
    fixture.push_str(&const_call(
        source,
        "object_sun",
        "over_unit",
        &["vec3(0.0, 1.0, 0.0)", "vec3(0.0, 2.0, 0.0)", "vec3(1.0)"],
    ));
    // Saturated: the dot never exceeds 1 (over-unit direction) and never goes below 0.
    fixture.push_str(
        "const_assert lit_face_result.x == 1.0 && lit_face_result.y == 0.5 && lit_face_result.z == 0.25;
         const_assert back_face_result.x == 0.0 && back_face_result.z == 0.0;
         const_assert over_unit_result.x == 1.0;
",
    );
    fixture.push_str(&const_call(
        source,
        "object_lit",
        "tinted",
        &[
            "vec3(1.0, 0.5, 0.0)",
            "vec3(0.25, 0.25, 0.25)",
            "vec3(0.5, 1.0, 0.5)",
            "vec3(0.5, 0.5, 1.0)",
        ],
    ));
    // (1.25, 0.75, 0.25) * (0.5, 1, 0.5) * (0.5, 0.5, 1) = (0.3125, 0.375, 0.125)
    fixture.push_str(
        "const_assert tinted_result.x == 0.3125 && tinted_result.y == 0.375 && tinted_result.z == 0.125;
",
    );
    fixture.push_str(&const_call(
        source,
        "object_lit",
        "white",
        &[
            "vec3(1.0, 0.5, 0.0)",
            "vec3(0.25, 0.25, 0.25)",
            "vec3(0.5, 1.0, 0.5)",
            "vec3(1.0)",
        ],
    ));
    fixture.push_str(
        "const_assert white_result.x == 0.625 && white_result.y == 0.75 && white_result.z == 0.125;
",
    );
    assert_const_fixture(&fixture);

    // Technique 13 has no vertex colour attribute. Without VERTEX_COLORS the fragment input has no
    // location 5, and the shader's white default is the multiplier.
    let mut defs = base_defs();
    for name in [
        "VERTEX_UVS_B",
        "VERTEX_TANGENTS",
        "STANDARD_MATERIAL_BASE_COLOR_UV_B",
        "STANDARD_MATERIAL_NORMAL_MAP",
    ] {
        defs.remove(name);
    }
    let with_colour = with_flags(defs, &["MAY_DISCARD", "DISTANCE_FOG"]);
    let mut without_colour = with_colour.clone();
    without_colour.remove("VERTEX_COLORS");
    let colour_inputs = |defs: &Definitions| {
        let module = compose(source, "lod_object.wgsl", defs.clone())
            .unwrap_or_else(|error| panic!("{error}"));
        let (_, fragment_input) = module
            .types
            .iter()
            .find(|(_, ty)| ty.name.as_deref() == Some("ObjectFragment"))
            .expect("ObjectFragment");
        let wgpu::naga::TypeInner::Struct { members, .. } = &fragment_input.inner else {
            panic!("ObjectFragment is a struct")
        };
        members
            .iter()
            .filter(|member| {
                matches!(
                    member.binding,
                    Some(wgpu::naga::Binding::Location { location: 5, .. })
                )
            })
            .count()
    };
    assert_eq!(colour_inputs(&with_colour), 1);
    assert_eq!(colour_inputs(&without_colour), 0);
    assert!(
        source.contains(
            "var vertex_rgb = vec3(1.0);\n#ifdef VERTEX_COLORS\n        vertex_rgb = in.color.rgb;\n#endif"
        ),
        "the vertex multiplier must default to white and take mesh colour only when present"
    );
}

/// Output uses Bevy's post-lighting processing, as near objects and terrain LOD do. The fragment
/// calls it once with the lit RGB and the diffuse alpha, with and without distance fog. Under the
/// `skyrim` profile the retail fog composite (#1004) fogs this draw and Bevy's shader skips it, so
/// the shader has no `apply_fog` call and no retail fog tail of its own: that would fog twice.
#[test]
fn object_lod_output_uses_bevy_post_lighting_and_adds_no_fog() {
    use wgpu::naga::Statement;
    let source = include_str!("streaming/lod_object.wgsl");
    assert!(
        !source.contains("apply_fog("),
        "the composite fogs object LOD"
    );
    assert!(!source.contains("retail_fog_tail"), "no second fog tail");
    assert!(source.contains("main_pass_post_lighting_processing(input, vec4(color, diffuse.a))"));
    let mut defs = base_defs();
    for name in [
        "VERTEX_UVS_B",
        "VERTEX_TANGENTS",
        "STANDARD_MATERIAL_BASE_COLOR_UV_B",
        "STANDARD_MATERIAL_NORMAL_MAP",
    ] {
        defs.remove(name);
    }
    for flags in [&["MAY_DISCARD"][..], &["MAY_DISCARD", "DISTANCE_FOG"][..]] {
        let module = compose(source, "lod_object.wgsl", with_flags(defs.clone(), flags))
            .unwrap_or_else(|error| panic!("{error}"));
        let post_lighting = module
            .functions
            .iter()
            .find(|(_, function)| {
                // naga_oil appends a module-specific suffix to imported function names.
                function
                    .name
                    .as_deref()
                    .is_some_and(|name| name.starts_with("main_pass_post_lighting_processing"))
            })
            .map(|(handle, _)| handle)
            .expect("the post-lighting function is composed into the shader");
        let fragment = module
            .entry_points
            .iter()
            .find(|entry| entry.name == "fragment")
            .expect("fragment entry point");
        let calls = fragment
            .function
            .body
            .iter()
            .filter(|statement| {
                matches!(statement, Statement::Call { function, .. } if *function == post_lighting)
            })
            .count();
        assert_eq!(calls, 1, "flags {flags:?}");
    }
}

/// A broken shader reports its file, its def set and the Naga message with a line. This is the
/// fail case of the gate: the same report the test prints for a real shader.
#[test]
fn a_broken_shader_names_the_file_defs_and_line() {
    let source = r#"
@fragment
fn fragment() -> @location(0) vec4<f32> {
    let colour = vec4<f32>(1.0, 0.0, 0.0, 1.0)
    return colour;
}
"#;
    let defs = with_flags(base_defs(), &["THIS_IS_A_TEST_DEF"]);
    let error = compose(source, "broken_test_shader.wgsl", defs.clone())
        .expect_err("the missing semicolon must fail");
    let report = format!(
        "shader broken_test_shader.wgsl (variant: test; shader defs: {}) failed:\n{error}",
        format_defs(&defs)
    );
    for needle in [
        "broken_test_shader.wgsl",
        "THIS_IS_A_TEST_DEF=true",
        "broken_test_shader.wgsl:5",
    ] {
        assert!(
            report.contains(needle),
            "the failure report does not name {needle:?}:\n{report}"
        );
    }
}

/// Every exception is a real file and states a reason, so a skip cannot hide a renamed or
/// deleted shader or become an unexplained "temporarily disabled" entry.
#[test]
fn known_exceptions_are_real_files_with_reasons() {
    for (relative, reason) in KNOWN_EXCEPTIONS {
        assert!(
            !reason.trim().is_empty(),
            "the exception for {relative} has no reason"
        );
        assert!(
            workspace_root().join(relative).is_file(),
            "the exception for {relative} names a file that does not exist"
        );
    }
}

/// Composes `power_ramp_fog` through `naga_oil` and verifies that `FOG_MODE_POWER_RAMP_BLENDED`
/// (`6u`) scales `fog_rgb` by `0.8333333` (`1 / FramebufferRange`) while `FOG_MODE_POWER_RAMP`
/// stays unscaled (#1091).
#[test]
fn power_ramp_blended_scales_fog_rgb_in_compiled_naga_ir() {
    use wgpu::naga::{BinaryOperator, Expression, Literal, Statement};

    fn expr_contains_u32(
        module: &wgpu::naga::Module,
        func: &wgpu::naga::Function,
        expr: wgpu::naga::Handle<Expression>,
        expected: u32,
    ) -> bool {
        match &func.expressions[expr] {
            Expression::Literal(Literal::U32(value)) => *value == expected,
            Expression::Constant(handle) => matches!(
                module.global_expressions[module.constants[*handle].init],
                Expression::Literal(Literal::U32(value)) if value == expected
            ),
            Expression::Binary { left, right, .. } => {
                expr_contains_u32(module, func, *left, expected)
                    || expr_contains_u32(module, func, *right, expected)
            }
            _ => false,
        }
    }

    fn expr_contains_approx_f32(
        module: &wgpu::naga::Module,
        func: &wgpu::naga::Function,
        expr: wgpu::naga::Handle<Expression>,
        expected: f32,
    ) -> bool {
        match &func.expressions[expr] {
            Expression::Literal(Literal::F32(value)) => (*value - expected).abs() < 1.0e-6,
            Expression::Constant(handle) => matches!(
                module.global_expressions[module.constants[*handle].init],
                Expression::Literal(Literal::F32(value)) if (value - expected).abs() < 1.0e-6
            ),
            Expression::Splat { value, .. } => {
                expr_contains_approx_f32(module, func, *value, expected)
            }
            Expression::Compose { components, .. } => components
                .iter()
                .any(|component| expr_contains_approx_f32(module, func, *component, expected)),
            Expression::Binary { left, right, .. } => {
                expr_contains_approx_f32(module, func, *left, expected)
                    || expr_contains_approx_f32(module, func, *right, expected)
            }
            _ => false,
        }
    }

    let source = r#"
#import bevy_pbr::{fog::power_ramp_fog, mesh_view_types::Fog}

@fragment
fn fragment() -> @location(0) vec4<f32> {
    var f: Fog;
    return power_ramp_fog(f, vec4<f32>(1.0), 100.0, vec3<f32>(0.0));
}
"#;
    let module = compose(source, "power_ramp_blended_probe.wgsl", base_defs())
        .unwrap_or_else(|error| panic!("{error}"));
    let (_, func) = module
        .functions
        .iter()
        .find(|(_, f)| {
            f.name
                .as_deref()
                .is_some_and(|name| name.starts_with("power_ramp_fog"))
        })
        .expect("power_ramp_fog in composed module");
    let has_scaled_blended_branch = func.body.iter().any(|statement| {
        let Statement::If {
            condition,
            accept,
            reject,
        } = statement
        else {
            return false;
        };
        let is_eq_6 = matches!(
            func.expressions[*condition],
            Expression::Binary {
                op: BinaryOperator::Equal,
                ..
            }
        ) && expr_contains_u32(&module, func, *condition, 6);
        let scales_k = accept.iter().any(|stmt| match stmt {
            Statement::Store { value, .. } => {
                matches!(
                    func.expressions[*value],
                    Expression::Binary {
                        op: BinaryOperator::Multiply,
                        ..
                    }
                ) && expr_contains_approx_f32(&module, func, *value, 0.833_333_3)
            }
            _ => false,
        });
        is_eq_6 && scales_k && reject.is_empty()
    });
    assert!(
        has_scaled_blended_branch,
        "power_ramp_fog must branch on FOG_MODE_POWER_RAMP_BLENDED (6u) and scale fog_rgb by 0.8333333"
    );
}
