//! Targeted repair of a published pack, including asset-aware database finalization.
use crate::{
    archive::{ArchiveExtractor, ArchiveSelection, archive_reader_version, safe_relative_path},
    asset_path::{
        AssetKind, canonical_asset_path, canonical_literal_asset_path, is_authoring_resource,
        is_authoring_source_name, resolve_asset_uri,
    },
    cache::{
        CONVERTER_SCHEMA_VERSION, CacheEntry, ConversionManifest, IngestedFile,
        IngestionCacheEntry, configuration_hash, hash_file, link_or_copy,
    },
    check::{CheckMode, CheckProblem, check_output},
    config::{PipelineConfig, TextureEncoder},
    esm::grass_cache::{validate_grass_cache, write_grass_cache},
    integration::finalize_world_database_with_sources,
    mesh::{MeshConverter, NifSnapshot},
    pipeline::{
        collect_texture_semantics, installed_archive_owners, mo2_archive_is_active,
        mo2_installed_archive_owners, non_mo2_archive_is_active, plugin_paths,
        publish_srgb_texture_aliases, sort_archives_by_load_order, source_texture_key,
        validate_artifact,
    },
    script::ScriptConverter,
    texture::{TextureConverter, TextureEncoding, publish_ktx2_file},
    texture_gpu::{self, GpuJob, GpuUastc, PreparedTexture},
};
use color_eyre::{
    Result,
    eyre::{WrapErr, bail, ensure},
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

#[derive(Debug, Serialize)]
pub struct RepairReport {
    pub directory: PathBuf,
    pub converted: usize,
    pub excluded: usize,
    pub published: bool,
    /// Record data was verified complete by its last authoritative conversion.
    /// False also covers historical manifests without that proof.
    pub record_data_complete: bool,
    /// Grass data-loss warnings and optional capability declarations dropped during repair.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Advisory grass omissions that do not affect the completeness proof.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
    pub failures: BTreeMap<String, String>,
}

#[derive(Clone)]
struct Source {
    path: PathBuf,
    archive: Option<(PathBuf, String)>,
    expected_hash: Option<String>,
}

/// Maps a supported source extension to its asset kind, source extension, and output extension.
pub(crate) fn kind_for_recovery_key(
    path: &Path,
) -> Option<(AssetKind, &'static str, &'static str)> {
    kind(&path.to_string_lossy())
}

fn kind(path: &str) -> Option<(AssetKind, &'static str, &'static str)> {
    match Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "nif" => Some((AssetKind::Mesh, "nif", "glb")),
        "dds" => Some((AssetKind::Texture, "dds", "ktx2")),
        "pex" => Some((AssetKind::Script, "pex", "luau")),
        _ => None,
    }
}

/// Shared conversion/repair ownership. Keep this guard alive through publication.
/// The lock lives beside the output, so renaming the output cannot change its identity.
pub struct OutputOwnership {
    output: PathBuf,
    _lock: fs::File,
}

impl OutputOwnership {
    /// Acquires exclusive ownership and recovers any interrupted repair before
    /// callers inspect the previous manifest. Also supports first-time outputs.
    /// Callers that must run guard checks between locking and any recovery mutation use
    /// [`Self::acquire_locked`] and [`Self::recover`] instead.
    pub fn acquire(output: &Path) -> Result<Self> {
        let ownership = Self::acquire_locked(output)?;
        ownership.recover()?;
        Ok(ownership)
    }

    /// [`Self::acquire`] with the registered-pack guard between locking and recovery, so a
    /// pack registered after the caller's first check is refused before recovery copies or
    /// removes any published file.
    pub fn acquire_guarded(output: &Path, registry: &PackRegistry) -> Result<Self> {
        let ownership = Self::acquire_locked(output)?;
        registry.check_output(output)?;
        registry.check_output(ownership.output())?;
        ownership.recover()?;
        Ok(ownership)
    }

    /// Acquires exclusive ownership without recovering an interrupted publication: it
    /// creates the parent directories and the sibling lock file, takes the lock and
    /// rejects symlink outputs. Recovery is a separate step ([`Self::recover`]) so a
    /// caller can check its guards after every lock is held and before recovery copies
    /// or removes any published file.
    pub fn acquire_locked(output: &Path) -> Result<Self> {
        let name = output
            .file_name()
            .ok_or_else(|| color_eyre::eyre::eyre!("output must name a directory"))?;
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        // Never canonicalize the leaf: it may be temporarily absent during a
        // conversion's directory swap, while its sibling lock remains held.
        let output = fs::canonicalize(parent)?.join(name);
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(sibling_path(&output, "repair.lock"))?;
        lock.try_lock()
            .wrap_err("another conversion or repair is using this output")?;
        if let Ok(metadata) = fs::symlink_metadata(&output) {
            ensure!(
                !metadata.file_type().is_symlink(),
                "output directory cannot be a symlink"
            );
        }
        Ok(Self {
            output,
            _lock: lock,
        })
    }

    /// Recovers any interrupted publication under the held lock. Split from
    /// [`Self::acquire_locked`] so guard checks can run between locking and recovery.
    pub fn recover(&self) -> Result<()> {
        recover_publication(&self.output)
    }

    pub fn output(&self) -> &Path {
        &self.output
    }
}

/// One `packs.json` entry, as the write guard reads it. Only the path matters here; the
/// manifest hashes and any converter provenance identity are recorded for other tools and are
/// ignored by this guard.
#[derive(Debug, Deserialize)]
struct RegisteredPackEntry {
    path: PathBuf,
}

/// The override flag every registered-pack refusal names.
pub const ALLOW_REGISTERED_OUTPUT_FLAG: &str = "--allow-registered-output";

/// Registered-pack protection shared by conversion publish and repair.
///
/// `packs.json` of the shared storage names packs that must stay immutable: the storage guide
/// forbids converting, repairing or writing runtime outputs into a registered pack, and only
/// the derive tools used to read that registry. This guard makes the converter enforce it.
/// Every refusal names the explicit override, [`ALLOW_REGISTERED_OUTPUT_FLAG`].
#[derive(Debug, Clone, Default)]
pub struct PackRegistry {
    /// The resolved `packs.json` path. `None` means the guard is vacuous: no storage root could
    /// be determined, which is reported at resolution time, never silently assumed.
    pub path: Option<PathBuf>,
    /// Whether a missing registry file means nothing is registered yet, as for the default
    /// shared-storage path. A missing explicit `--registry` file stays an error.
    pub absent_is_empty: bool,
    /// The explicit [`ALLOW_REGISTERED_OUTPUT_FLAG`] override: permit writing into a
    /// registered pack anyway.
    pub allow_registered_output: bool,
}

impl PackRegistry {
    /// The guard for the shared storage: the registry resolved by the shared-storage rule
    /// ([`resolve_pack_registry`]) with the given override. The library entry points use this
    /// so every conversion and repair is protected by default; a caller that explicitly wants
    /// no guard passes [`PackRegistry::default`] to the `*_with_registry` entry points.
    /// When no storage root can be determined, protection is inactive and a warning is logged
    /// rather than silently assumed.
    pub fn shared_storage(explicit: Option<&Path>, allow_registered_output: bool) -> Self {
        let resolution = resolve_pack_registry(explicit);
        if matches!(resolution, RegistryResolution::Unresolvable) {
            log::warn!(
                "registered-pack protection is inactive: no shared storage could be resolved from the current directory; pass --registry <packs.json> to enforce it"
            );
        }
        Self::from_resolution(resolution, allow_registered_output)
    }

    /// The guard for an already-resolved registry outcome. [`RegistryResolution::Empty`] and
    /// [`RegistryResolution::Unresolvable`] differ: only the former keeps a path to read later,
    /// and callers are expected to have reported the latter.
    pub fn from_resolution(resolution: RegistryResolution, allow_registered_output: bool) -> Self {
        let (path, absent_is_empty) = match resolution {
            RegistryResolution::Enforced(path) => (Some(path), false),
            RegistryResolution::Empty(path) => (Some(path), true),
            RegistryResolution::Unresolvable => (None, false),
        };
        Self {
            path,
            absent_is_empty,
            allow_registered_output,
        }
    }

    /// Refuse an `output` that is, lies inside, or contains a registered pack, unless the
    /// caller supplied the explicit override. A registry that cannot be read or parsed is an
    /// error either way: the guard fails closed rather than guessing what is registered.
    ///
    /// A registered pack missing on disk still protects its path: recreating content under a
    /// registered name can satisfy `pack-path`'s manifest hashes while the assets differ, so
    /// the write guard fails closed on the registry entry itself rather than on what happens
    /// to be on disk. The explicit override, or removing the stale entry, is the remedy.
    pub fn check_output(&self, output: &Path) -> Result<()> {
        // Windows and macOS filesystems usually alias paths that differ only in case, so the
        // guard folds case there, also on a case-sensitive volume (the override remains);
        // everywhere else the comparison stays exact and case-sensitive.
        self.check_output_folded(output, cfg!(any(windows, target_os = "macos")))
    }

    /// The guard with an explicit case-folding choice, so the Windows alias behavior is
    /// testable on any host. `fold_case` false keeps the native, case-sensitive
    /// `Path` comparison untouched.
    fn check_output_folded(&self, output: &Path, fold_case: bool) -> Result<()> {
        let Some(registry_path) = &self.path else {
            return Ok(());
        };
        let registry_bytes = match fs::read(registry_path) {
            Err(error) if self.absent_is_empty && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(());
            }
            read => read.wrap_err_with(|| {
                format!("cannot read pack registry {}", registry_path.display())
            })?,
        };
        let registry: BTreeMap<String, RegisteredPackEntry> =
            serde_json::from_slice(&registry_bytes).wrap_err_with(|| {
                format!("pack registry {} is not valid", registry_path.display())
            })?;
        if self.allow_registered_output {
            return Ok(());
        }
        // Both sides resolve existing prefixes and keep missing final components, so a
        // first-time output, a temporarily renamed one and a deleted registered pack compare
        // the same way `OutputOwnership` names them.
        let candidate = shared::asset_lock::resolve_asset_path(output)
            .wrap_err_with(|| format!("refused: cannot resolve output {}", output.display()))?;
        for (name, registered) in &registry {
            let path = shared::asset_lock::resolve_asset_path(&registered.path)
                .wrap_err_with(|| format!("refused: cannot resolve registered pack `{name}`"))?;
            ensure!(
                !guard_eq(&candidate, &path, fold_case),
                "refused: output {} is the registered pack `{name}` ({}); registered packs are immutable, so convert to a different folder or pass {ALLOW_REGISTERED_OUTPUT_FLAG} to write into it anyway",
                output.display(),
                path.display()
            );
            ensure!(
                !guard_starts_with(&candidate, &path, fold_case),
                "refused: output {} lies inside the registered pack `{name}` ({}); registered packs are immutable, so convert to a different folder or pass {ALLOW_REGISTERED_OUTPUT_FLAG} to write into it anyway",
                output.display(),
                path.display()
            );
            ensure!(
                !guard_starts_with(&path, &candidate, fold_case),
                "refused: output {} contains the registered pack `{name}` ({}); publishing there would move the registered pack aside, so choose a different folder or pass {ALLOW_REGISTERED_OUTPUT_FLAG}",
                output.display(),
                path.display()
            );
        }
        Ok(())
    }

    /// Test-only: add an entry to the registry file, simulating a pack registered while a
    /// repair holds its locks.
    #[cfg(test)]
    fn register_for_test(&self, name: &str, path: &Path) -> Result<()> {
        let Some(registry_path) = &self.path else {
            bail!("test registry has no file to register into");
        };
        let mut document: serde_json::Value = serde_json::from_slice(&fs::read(registry_path)?)?;
        document
            .as_object_mut()
            .ok_or_else(|| color_eyre::eyre::eyre!("test registry is not an object"))?
            .insert(
                name.to_owned(),
                serde_json::json!({ "path": path.to_string_lossy() }),
            );
        fs::write(registry_path, serde_json::to_vec(&document)?)?;
        Ok(())
    }
}

/// Case-folded components for guard comparison. On a case-insensitive
/// filesystem two paths that differ only in case name the same directory, so equality and
/// containment must fold case there. Missing final components keep the case they were
/// given, which is exactly where an alias would otherwise slip through; folding the
/// components catches it. Sibling prefixes still never match, because the comparison stays
/// component-wise.
fn guard_components(path: &Path, fold_case: bool) -> Vec<String> {
    path.components()
        .map(|component| {
            let text = component.as_os_str().to_string_lossy();
            if fold_case {
                // macOS also treats composed and decomposed spellings as one name.
                text.nfd().collect::<String>().to_lowercase()
            } else {
                text.into_owned()
            }
        })
        .collect()
}

/// Path equality for the guard: folded per component when `fold_case`, and the native,
/// case-sensitive `Path` equality otherwise, so other hosts are not weakened.
fn guard_eq(a: &Path, b: &Path, fold_case: bool) -> bool {
    if fold_case {
        guard_components(a, true) == guard_components(b, true)
    } else {
        a == b
    }
}

/// Component-wise containment for the guard: folded when `fold_case`, and the native
/// `Path::starts_with` otherwise.
fn guard_starts_with(path: &Path, base: &Path, fold_case: bool) -> bool {
    if fold_case {
        let path = guard_components(path, true);
        let base = guard_components(base, true);
        path.as_slice().starts_with(base.as_slice())
    } else {
        path.starts_with(base)
    }
}

/// The storage root for the process run directory; `None` when no checkout can be found.
fn run_directory_storage_root() -> Option<PathBuf> {
    // silent-ok: an unreadable cwd means no storage root, reported as Unresolvable so the CLI warns protection is inactive.
    let dir = std::env::current_dir().ok()?;
    crate::cache::shared_storage_root(&dir)
}

/// How shared-storage registry resolution ended. Protection is never silently inactive:
/// [`RegistryResolution::Unresolvable`] is reported by the caller (the command line prints a
/// warning, library entry points log one) instead of returning a quiet ok.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryResolution {
    /// A registry file exists at this path; the guard enforces it.
    Enforced(PathBuf),
    /// The storage root holds no `packs.json` yet. The guard keeps the path, so a first
    /// registration made during a run is still honored.
    Empty(PathBuf),
    /// No storage root could be determined (outside any checkout, no `MUDCRAB_WORKSPACE_ROOT`,
    /// unreadable git files): protection is inactive and must be reported, not assumed.
    Unresolvable,
}

/// Resolve the pack registry by the same shared-storage rule as `scripts/workspace.py`: an explicit
/// `--registry` path wins; otherwise `MUDCRAB_WORKSPACE_ROOT`, then the
/// `.mudcrab-local` directory beside the common git directory of the checkout the process
/// runs in. The git files are read directly — no git subprocess, so no PATH lookup can forge
/// a result or execute anything. An explicit path is always [`RegistryResolution::Enforced`]
/// as given; the guard reports it when it cannot be read.
pub fn resolve_pack_registry(explicit: Option<&Path>) -> RegistryResolution {
    if let Some(path) = explicit {
        return RegistryResolution::Enforced(path.to_path_buf());
    }
    let root = match std::env::var_os("MUDCRAB_WORKSPACE_ROOT") {
        Some(value) if !value.is_empty() => Some(PathBuf::from(value)),
        _ => run_directory_storage_root(),
    };
    let Some(root) = root else {
        return RegistryResolution::Unresolvable;
    };
    let registry = root.join("packs.json");
    if registry.is_file() {
        RegistryResolution::Enforced(registry)
    } else {
        RegistryResolution::Empty(registry)
    }
}

/// Load the published manifest for a re-save and re-record producer identity.
/// A repair re-saves a manifest it did not produce, so the source producer's identity must
/// never stay presented as the current one: the current fields are stamped with `identity`
/// when the route has one and cleared otherwise, and the source producer moves into the
/// source fields. The published bytes are returned unchanged for the tamper check that
/// compares them after the repair ran.
fn load_manifest_for_resave(
    output: &Path,
    identity: Option<&crate::cache::ConverterIdentity>,
) -> Result<(Vec<u8>, ConversionManifest)> {
    let original_bytes = fs::read(output.join("conversion-manifest.json"))?;
    let mut manifest: ConversionManifest = serde_json::from_slice(&original_bytes)?;
    manifest.restamp_producer_identity(identity);
    Ok((original_bytes, manifest))
}

/// Without `apply`, only a repair directory inside the output is written. Keep it for inspection.
/// The guard resolves the shared-storage registry, so a repair refuses a registered output
/// unless the caller uses [`repair_failed_with_registry`] with an explicit scope.
pub fn repair_failed(config: &PipelineConfig, apply: bool) -> Result<RepairReport> {
    repair_failed_with_registry(config, apply, &PackRegistry::shared_storage(None, false))
}

/// Repair with the registered-pack guard: refuses an output registered in `packs.json`
/// before any lock is taken for writing, checks again under the output locks before any repair
/// write, and once more at publication, unless the explicit override was supplied.
/// A library route has no producer identity, so the re-saved manifest clears the current
/// identity fields and preserves the source producer in the source fields rather than
/// presenting a stale producer as current.
pub fn repair_failed_with_registry(
    config: &PipelineConfig,
    apply: bool,
    registry: &PackRegistry,
) -> Result<RepairReport> {
    repair_failed_with_provenance(config, apply, registry, None)
}

/// Repair with the registered-pack guard and the producer identity.
///
/// The guard is checked before any lock is taken, again after each lock is acquired, and
/// once more at publication. Lock acquisition is split from publication recovery, so no
/// recovery mutation can run before the guard has checked the output under every lock,
/// on the requested path and on the resolved alternate path. The re-saved
/// manifest stamps `identity` as the current producer when the route has one and clears
/// the current fields otherwise, preserving the source producer in the source fields
/// either way.
pub fn repair_failed_with_provenance(
    config: &PipelineConfig,
    apply: bool,
    registry: &PackRegistry,
    identity: Option<&crate::cache::ConverterIdentity>,
) -> Result<RepairReport> {
    config.validate()?;
    ensure!(
        config.resume_staging.is_none() && !config.invalidate_cache,
        "repair cannot resume staging or invalidate the pack"
    );
    // Refuse a registered output before any lock or directory is created.
    registry.check_output(&config.output_dir)?;
    crate::pipeline::check_work_folders(config, registry)?;
    let _asset_lock = shared::asset_lock::AssetLock::acquire_exclusive(&config.output_dir)
        .wrap_err("cannot repair an asset directory in use")?;
    // The registry can change while the first lock is taken; check again before the
    // ownership lock creates its parent directories and lock file.
    registry.check_output(&config.output_dir)?;
    let ownership = OutputOwnership::acquire_locked(&config.output_dir)?;
    let output = ownership.output().to_path_buf();
    #[cfg(test)]
    if REGISTER_BEFORE_RECOVERY.with(|flag| flag.replace(false)) {
        registry.register_for_test("mid-repair registration", &output)?;
    }
    // Check again under the ownership lock, on the requested path and on the resolved
    // alternate path, before recovery copies or removes any published file.
    registry.check_output(&config.output_dir)?;
    registry.check_output(&output)?;
    ownership.recover()?;
    let mut pinned_config = config.clone();
    pinned_config.output_dir = output.clone();
    let config = &pinned_config;
    let manifest_path = config.output_dir.join("conversion-manifest.json");
    let (original_bytes, mut manifest) = load_manifest_for_resave(&config.output_dir, identity)?;
    ensure!(
        manifest.schema_version == CONVERTER_SCHEMA_VERSION,
        "repair requires the current manifest schema"
    );
    ensure!(
        !manifest.failures.is_empty(),
        "manifest has no failed inputs to repair"
    );
    if manifest.configuration_hash != configuration_hash(config)? {
        if config.mo2.is_some() {
            bail!(
                "repair configuration differs from the original conversion; the enabled-mod list may have changed or the pack may come from a \
                converter with the old MO2 identity; run a normal conversion before repair or use the same Data, MO2 profile, enabled mods and encoding settings"
            );
        }
        bail!(
            "repair configuration differs from the original conversion; use the same Data, MO2 instance/profile and encoding settings"
        );
    }
    ensure!(
        manifest.asset_configuration_hashes.get("nif")
            == Some(&crate::cache::asset_configuration_hash_for_schema(
                config,
                CONVERTER_SCHEMA_VERSION,
                "nif"
            )?),
        "repair mesh output contract is stale or missing; run normal conversion to regenerate models"
    );
    check_existing(
        &config.output_dir,
        if apply {
            CheckMode::Full
        } else {
            CheckMode::Quick
        },
    )?;

    let directory = output.join(format!(
        ".repair-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    fs::create_dir(&directory).wrap_err_with(|| {
        format!(
            "repair directory already exists or cannot be created: {}",
            directory.display()
        )
    })?;
    let staged = directory.join("assets");
    fs::create_dir(&staged)?;
    // Discover semantics from a pack-only snapshot, never earlier repair previews.
    let published = directory.join("published");
    fs::create_dir(&published)?;
    for entry in WalkDir::new(&output)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0 || !entry.file_name().to_string_lossy().starts_with(".repair-")
        })
    {
        let entry = entry?;
        if entry.file_type().is_file() {
            let relative = entry.path().strip_prefix(&output)?;
            let destination = checked_destination(&published, &relative.to_string_lossy())?;
            fs::create_dir_all(destination.parent().unwrap())?;
            link_or_copy(entry.path(), &destination)?;
        }
    }
    let mut report = RepairReport {
        directory: directory.clone(),
        converted: 0,
        excluded: 0,
        published: false,
        record_data_complete: manifest.record_data_complete == Some(true),
        warnings: Vec::new(),
        notices: Vec::new(),
        failures: BTreeMap::new(),
    };

    let mut selection_notices = Vec::new();
    let (resolved, plugins) = if let Some(selection) = &config.mo2 {
        let resolved = mo2::Instance::open(&selection.instance_path)?
            .resolve(&config.data_dir, &selection.profile)?;
        selection_notices.extend(resolved.notices);
        selection_notices.extend(
            resolved
                .selection_warnings
                .into_iter()
                .map(|warning| warning.to_string()),
        );
        let plugins = resolved
            .plugins
            .iter()
            .map(|key| resolved.files[key].clone())
            .collect();
        let plugins = crate::esm::plugins_txt::recover_with_diagnostics(
            plugins,
            &mut selection_notices,
            &mut Vec::new(),
        )?;
        (resolved.files, plugins)
    } else {
        let mut resolved = BTreeMap::new();
        for entry in WalkDir::new(&config.data_dir).follow_links(false) {
            let entry = entry?;
            if entry.file_type().is_file() {
                let key = entry
                    .path()
                    .strip_prefix(&config.data_dir)?
                    .to_string_lossy()
                    .replace('\\', "/")
                    .to_ascii_lowercase();
                ensure!(
                    resolved.insert(key.clone(), entry.into_path()).is_none(),
                    "source collision: {key}"
                );
            }
        }
        let files = resolved.values().cloned().collect::<Vec<_>>();
        let plugins = plugin_paths(config, &files, &mut selection_notices)?;
        (resolved, plugins)
    };
    for notice in selection_notices {
        eprintln!("Repair input: {notice}");
    }
    // Repair uses the same installed-root ownership and recovered selection as conversion.
    // Retain omitted owners so a shorter active stem cannot supply their companion bytes.
    let archive_owners = if config.mo2.is_some() {
        mo2_installed_archive_owners(&resolved, &plugins)
    } else {
        let files = resolved.values().cloned().collect::<Vec<_>>();
        installed_archive_owners(&config.data_dir, &files, &plugins)
    };
    let mut archives: Vec<_> = resolved
        .iter()
        .filter(|(key, path)| {
            (key.ends_with(".bsa") || (config.enable_ba2 && key.ends_with(".ba2")))
                && if config.mo2.is_some() {
                    mo2_archive_is_active(path, &plugins)
                        && non_mo2_archive_is_active(path, &archive_owners)
                } else {
                    non_mo2_archive_is_active(path, &archive_owners)
                }
        })
        .map(|(_, path)| path.clone())
        .collect();
    sort_archives_by_load_order(&mut archives, &plugins);
    let archive_keys: BTreeMap<_, _> = resolved
        .iter()
        .map(|(key, path)| (path.clone(), key.clone()))
        .collect();
    let active_archive_keys: BTreeSet<String> = archives
        .iter()
        .filter_map(|archive| archive_keys.get(archive).cloned())
        .collect();
    let original_failures = manifest.failures.clone();
    let resolved_loose_keys = resolved_loose_asset_keys(&resolved);
    let mut legacy_asset_failures = BTreeMap::<String, String>::new();
    let mut directory_targets = BTreeMap::<String, (BTreeSet<String>, BTreeSet<String>)>::new();
    let mut targets = BTreeSet::<String>::new();
    for failure_key in original_failures.keys() {
        let physical = resolve_data_path(failure_key, &config.data_dir);
        if let Some(directory_path) = physical.as_deref().filter(|path| path.is_dir()) {
            let Some(relative_directory) = directory_path.strip_prefix(&config.data_dir).ok()
            else {
                continue;
            };
            let prefixes = directory_canonical_prefixes(relative_directory)?;
            if prefixes.is_empty() {
                manifest.failures.insert(
                    failure_key.clone(),
                    "directory path cannot be mapped to a supported source namespace".into(),
                );
                continue;
            }
            if config.mo2.is_none()
                && let Some(loose_targets) = directory_subtree_targets(directory_path, &resolved)?
            {
                directory_targets.insert(failure_key.clone(), (prefixes, loose_targets));
            } else {
                manifest.failures.insert(
                    failure_key.clone(),
                    "directory rescan is incomplete or includes inputs that require normal conversion".into(),
                );
            }
            continue;
        }
        if let Some(key) = recoverable_failure_asset_key(failure_key, &config.data_dir) {
            let message = original_failures
                .get(failure_key)
                .map(String::as_str)
                .unwrap_or_default();
            let requires_loose_source = Path::new(failure_key).is_absolute()
                || message.starts_with("skipped input ")
                || message.starts_with("skipped loose asset ");
            if requires_loose_source {
                let has_loose_source =
                    if Path::new(failure_key).is_absolute() && config.mo2.is_none() {
                        physical
                            .filter(|path| path.is_file())
                            .is_some_and(|physical_file| {
                                resolved.values().any(|source| source == &physical_file)
                            })
                    } else {
                        resolved_loose_keys.contains(&key)
                    };
                if !has_loose_source {
                    // A known loose failure must not fall back to an archive winner.
                    continue;
                }
            }
            targets.insert(key.clone());
            if key != *failure_key {
                legacy_asset_failures.insert(failure_key.clone(), key);
            }
        }
    }
    let mut sources = BTreeMap::<String, Source>::new();
    let cache = config.ingestion_cache_dir().join(".ingestion-cache");
    let new_cache = directory.join(".ingestion-cache");
    let mut repaired_archives = BTreeSet::new();
    for archive in archives {
        let archive_key = &archive_keys[&archive];
        let failure_key = manifest
            .failures
            .keys()
            .find(|key| {
                key.replace('\\', "/")
                    .eq_ignore_ascii_case(&archive.to_string_lossy().replace('\\', "/"))
            })
            .cloned();
        let fresh = failure_key.is_some();
        if let Some(failure_key) = failure_key {
            eprintln!("Repair archive: {}", archive.display());
            match ArchiveExtractor::extract_cached(
                &archive,
                &directory.join("extracted").join(archive_key),
                &cache,
                &new_cache,
                None,
                true,
                None,
                None,
            ) {
                Ok(outcome) => {
                    targets.extend(unique_archive_asset_keys(&outcome.cache_entry, &archive)?);
                    manifest
                        .archives
                        .insert(archive_key.clone(), outcome.cache_entry);
                    manifest.failures.remove(&failure_key);
                    repaired_archives.insert(archive_key.clone());
                }
                Err(error) => {
                    manifest.failures.insert(failure_key, format!("{error:#}"));
                    continue;
                }
            }
        }
        let Some(entry) = manifest.archives.get(archive_key) else {
            continue;
        };
        let mut magic = [0u8; 4];
        fs::File::open(&archive)
            .wrap_err_with(|| format!("cannot read archive header {}", archive.display()))?
            .read_exact(&mut magic)
            .wrap_err_with(|| format!("cannot read archive header {}", archive.display()))?;
        let current_reader_version = archive_reader_version(&magic);
        if entry.reader_version != current_reader_version {
            fs::remove_dir_all(&directory)
                .wrap_err("cannot discard repair staging for a stale archive reader entry")?;
            bail!(
                "archive {} was ingested with reader version {} but current archive requires {}; run a normal conversion before repair",
                archive.display(),
                entry.reader_version,
                current_reader_version
            );
        }
        unique_archive_asset_keys(entry, &archive)?;
        if let Err(error) = validate_legacy_archive_paths(entry, &archive) {
            fs::remove_dir_all(&directory)
                .wrap_err("cannot discard repair staging for a stale archive path")?;
            return Err(error).wrap_err_with(|| {
                format!(
                    "cannot verify cached paths for {}; run a normal conversion before repair",
                    archive.display()
                )
            });
        }
        for file in runtime_archive_files(entry) {
            let Some((asset_kind, ext, _)) = kind(&file.path) else {
                continue;
            };
            let source_key = canonical_asset_path(&file.path, asset_kind, ext)?;
            let hash = &file.hash;
            ensure!(
                hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "invalid ingestion hash"
            );
            let blob = (if fresh { &new_cache } else { &cache })
                .join("sha256")
                .join(&hash[..2])
                .join(hash);
            sources.insert(
                source_key,
                Source {
                    path: blob,
                    archive: Some((archive.clone(), entry.source_hash.clone())),
                    expected_hash: Some(hash.clone()),
                },
            );
        }
    }
    // Loose files override archives, just as in the main conversion pipeline.
    for (relative, path) in &resolved {
        if let Some(key) = runtime_loose_asset_key(relative) {
            ensure!(
                !sources
                    .get(&key)
                    .is_some_and(|source| source.archive.is_none()),
                "normalized loose-source collision: {key}"
            );
            sources.insert(
                key,
                Source {
                    path: path.clone(),
                    archive: None,
                    expected_hash: None,
                },
            );
        }
    }
    let directory_checks = directory_targets.clone();
    for (failure_key, (prefixes, loose_targets)) in directory_checks {
        let failed_archive = active_archive_keys.iter().any(|archive_key| {
            let path = resolved.get(archive_key);
            path.is_some_and(|archive| {
                manifest.failures.keys().any(|failure| {
                    failure
                        .replace('\\', "/")
                        .eq_ignore_ascii_case(&archive.to_string_lossy().replace('\\', "/"))
                })
            })
        });
        let unsupported_archive_member = active_archive_keys.iter().any(|archive_key| {
            manifest.archives.get(archive_key).is_some_and(|entry| {
                runtime_archive_files(entry).any(|file| {
                    key_matches_prefixes(&file.path, &prefixes) && kind(&file.path).is_none()
                })
            })
        });
        let unavailable_archive_member = manifest.archives.iter().any(|(archive_key, entry)| {
            !active_archive_keys.contains(archive_key)
                && runtime_archive_files(entry).any(|file| {
                    key_matches_prefixes(&file.path, &prefixes)
                        && !archive_file_has_current_winner(&file.path, &sources)
                })
        });
        let missing_archive_inventory = active_archive_keys
            .iter()
            .any(|archive_key| !manifest.archives.contains_key(archive_key));
        if failed_archive
            || unsupported_archive_member
            || unavailable_archive_member
            || missing_archive_inventory
        {
            manifest.failures.insert(
                failure_key.clone(),
                "directory subtree includes unresolved archive or metadata inputs; run normal conversion".into(),
            );
            directory_targets.remove(&failure_key);
            continue;
        }
        let mut children: BTreeSet<_> = sources
            .keys()
            .filter(|key| key_matches_prefixes(key, &prefixes))
            .cloned()
            .collect();
        children.extend(
            loose_targets
                .into_iter()
                .filter(|key| sources.contains_key(key)),
        );
        targets.extend(children);
    }
    // Keys stay logical so the resolver returns a source identity, not a
    // content-addressed blob two archives may share; values are readable paths
    // so the skeleton index can parse them.
    let mesh_sources = sources
        .iter()
        .map(|(key, source)| (PathBuf::from(key), source.path.clone()))
        .collect();
    // Parsing every skeleton is costly, so it happens at most once per run and
    // only if a mesh needs repair.
    let skeletons = OnceCell::new();
    for extension in ["nif", "dds", "pex"] {
        let count = sources
            .keys()
            .filter(|key| {
                !is_authoring_resource(key)
                    && Path::new(key)
                        .extension()
                        .is_some_and(|ext| ext == extension)
            })
            .count();
        manifest
            .inputs_by_kind
            .insert(extension.into(), count as u64);
    }
    let gpu = match config.texture_encoder {
        TextureEncoder::Gpu { quality, batch_mb } => match GpuUastc::new(quality, batch_mb) {
            Ok(mut gpu) => {
                gpu.zstd_level = config.texture_zstd_level;
                Some(gpu)
            }
            Err(error) => {
                eprintln!("GPU texture encoder unavailable ({error:#}); using CPU encoder");
                None
            }
        },
        TextureEncoder::Cpu => None,
    };
    let mut verified_archives = BTreeSet::new();
    let mut changed = BTreeSet::<String>::new();
    eprintln!(
        "Resolved {} runtime sources; inspecting published texture semantics",
        sources.len()
    );
    let source_textures = sources
        .keys()
        .filter(|key| key.starts_with("textures/") && key.ends_with(".dds"))
        .cloned()
        .collect();
    let mut semantics = collect_texture_semantics(&published, &source_textures)?;
    for key in targets
        .clone()
        .into_iter()
        .filter(|key| !key.ends_with(".dds"))
    {
        if is_authoring_resource(&key) {
            manifest.failures.remove(&key);
            manifest.excluded_inputs.insert(
                key,
                "BodySlide/Outfit Studio authoring resource, not runtime data".into(),
            );
            report.excluded += 1;
            continue;
        }
        attempt(
            config,
            gpu.as_ref(),
            &staged,
            &key,
            &sources,
            &mesh_sources,
            &skeletons,
            &mut verified_archives,
            &semantics,
            &mut manifest,
            &mut changed,
            &mut report,
        );
    }
    // Alias discovery and pruning need retained as well as repaired GLBs. Copy
    // mutable artifacts so a preview cannot rewrite the published pack through links.
    for entry in WalkDir::new(&published).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_file() {
            let relative = entry.path().strip_prefix(&published)?;
            let destination = checked_destination(&staged, &relative.to_string_lossy())?;
            if !destination.exists() {
                fs::create_dir_all(destination.parent().unwrap())?;
                if relative
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("glb"))
                    || matches!(
                        relative.to_str(),
                        Some(
                            "skyrim_world.db"
                                | "integration-report.json"
                                | "conversion-manifest.json"
                        )
                    )
                {
                    fs::copy(entry.path(), &destination)?;
                } else {
                    link_or_copy(entry.path(), &destination)?;
                }
            }
        }
    }
    for (key, values) in collect_texture_semantics(&staged, &source_textures)? {
        semantics.entry(key).or_default().extend(values);
    }
    // Stage existing texture dependencies by link, and repair missing dependencies
    // from their winning DDS sources. Never prune a texture that actually exists in Data.
    let mut meshes = Vec::new();
    for entry in WalkDir::new(&staged).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("glb"))
        {
            meshes.push(
                entry
                    .path()
                    .strip_prefix(&staged)?
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
    meshes.sort();
    for mesh in &meshes {
        for dependency in MeshConverter::glb_texture_dependencies(&staged.join(mesh))? {
            let destination = resolve_asset_uri(&staged, &staged.join(mesh), &dependency.uri)?;
            let relative = destination
                .strip_prefix(&staged)?
                .to_string_lossy()
                .replace('\\', "/");
            let base = source_texture_key(&relative)?;
            let old = checked_destination(&config.output_dir, &base)?;
            let encoding = TextureEncoding::from_semantics(
                &semantics.get(&base).cloned().unwrap_or_default(),
            )?;
            let compatible =
                old.is_file() && crate::texture::inspect_ktx2(&fs::read(&old)?, encoding).is_ok();
            if compatible {
                let to = checked_destination(&staged, &base)?;
                if !to.exists() {
                    fs::create_dir_all(to.parent().unwrap())?;
                    link_or_copy(&old, &to)?;
                }
            } else {
                let source = base
                    .strip_suffix(".ktx2")
                    .map(|stem| format!("{stem}.dds"))
                    .unwrap();
                if sources.contains_key(&source) {
                    targets.insert(source);
                } else {
                    ensure!(
                        !old.is_file(),
                        "texture {base} needs a new encoding, but its DDS source is unavailable"
                    );
                }
            }
        }
    }
    for key in targets.into_iter().filter(|key| key.ends_with(".dds")) {
        attempt(
            config,
            gpu.as_ref(),
            &staged,
            &key,
            &sources,
            &mesh_sources,
            &skeletons,
            &mut verified_archives,
            &semantics,
            &mut manifest,
            &mut changed,
            &mut report,
        );
    }
    let aliases = publish_srgb_texture_aliases(&staged)?;
    for alias in aliases {
        let key = alias.to_string_lossy().replace('\\', "/");
        let base = source_texture_key(&key)?;
        // Publish new aliases or refresh an alias whose underlying texture was repaired.
        if changed.contains(&base) || !config.output_dir.join(&key).is_file() {
            changed.insert(key.clone());
            record_output(
                &mut manifest,
                format!("alias:{key}"),
                key.clone(),
                hash_file(&staged.join(&base))?,
                &staged,
            )?;
        }
    }

    for file in MeshConverter::prune_dangling_texture_uris_with_sources(&staged, &source_textures)?
    {
        if !file.removed_uris.is_empty() {
            changed.insert(file.glb.clone());
            let references = manifest
                .pruned_texture_references
                .entry(file.glb.clone())
                .or_default();
            for uri in file.removed_uris {
                let resolved = resolve_asset_uri(&staged, &staged.join(&file.glb), &uri)?;
                references.insert(
                    resolved
                        .strip_prefix(&staged)?
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    for mesh in &meshes {
        for dependency in MeshConverter::glb_texture_dependencies(&staged.join(mesh))? {
            let target = resolve_asset_uri(&staged, &staged.join(mesh), &dependency.uri)?;
            // A failed DDS remains in the failure list, not a silent material prune.
            if !target.is_file() {
                let relative = target
                    .strip_prefix(&staged)?
                    .to_string_lossy()
                    .replace('\\', "/");
                let base = source_texture_key(&relative)?;
                let key = format!("{}.dds", base.strip_suffix(".ktx2").unwrap());
                ensure!(
                    manifest.failures.contains_key(&key),
                    "unresolved texture {} in final {mesh}",
                    dependency.uri
                );
            }
        }
    }
    let mut lua = None;
    for relative in &changed {
        validate_artifact(&staged, Path::new(relative), &semantics, &mut lua)?;
    }
    for entry in manifest
        .entries
        .values_mut()
        .filter(|entry| changed.contains(&entry.output))
    {
        entry.output_size = fs::metadata(staged.join(&entry.output))?.len();
        entry.output_hash = hash_file(&staged.join(&entry.output))?;
    }

    let integration_sources = sources
        .iter()
        .map(|(key, source)| (key.clone(), source.path.clone()))
        .collect();
    if let Some(integration) = finalize_world_database_with_sources(&staged, &integration_sources)?
    {
        ensure!(
            !apply || integration.passed,
            "repaired pack failed asset integration"
        );
        changed.insert("skyrim_world.db".into());
        changed.insert("integration-report.json".into());
        let grass_path = staged.join("grass_cache.rkyv");
        let terrain_path = staged.join("cell_cache_preserved.rkyv");
        let grass = write_grass_cache(
            &Connection::open(staged.join("skyrim_world.db"))?,
            &staged,
            &terrain_path,
            Some(&config.output_dir.join("grass_cache.rkyv")),
            &grass_path,
        )
        .wrap_err_with(|| {
            if terrain_path.try_exists().is_ok_and(|exists| !exists) {
                "failed to rebuild staged grass cache; missing cell_cache_preserved.rkyv requires normal conversion, or metadata rebuild from complete verified assets"
            } else {
                "failed to rebuild staged grass cache"
            }
        })?;
        crate::cache::record_grass_artifact(&mut manifest, &staged)?;
        validate_grass_cache(&grass_path)?;
        report.notices.extend(grass.notices());
        let grass_warnings = grass.warnings();
        let grass_data_lost = !grass_warnings.is_empty();
        report.warnings.extend(grass_warnings);
        if grass_data_lost {
            // Grass loss can clear the proof, but a healthy bake cannot certify prior record loss.
            manifest.record_data_complete = Some(false);
            report.record_data_complete = false;
        }
        changed.insert("grass_cache.rkyv".into());
        for entry in manifest
            .entries
            .values_mut()
            .filter(|entry| changed.contains(&entry.output))
        {
            entry.output_size = fs::metadata(staged.join(&entry.output))?.len();
            entry.output_hash = hash_file(&staged.join(&entry.output))?;
        }
    }
    for (legacy_key, canonical_key) in legacy_asset_failures {
        if !manifest.failures.contains_key(&canonical_key)
            && (manifest.entries.contains_key(&canonical_key)
                || manifest.excluded_inputs.contains_key(&canonical_key))
        {
            manifest.failures.remove(&legacy_key);
        }
    }
    for (directory_key, (prefixes, loose_targets)) in directory_targets {
        let unresolved_child = manifest.failures.keys().any(|key| {
            prefixes
                .iter()
                .any(|prefix| failure_key_under_prefix(key, &config.data_dir, prefix))
                || canonical_failure_asset_key(key, &config.data_dir)
                    .ok()
                    .flatten()
                    .is_some_and(|asset| loose_targets.contains(&asset))
        });
        if !unresolved_child {
            manifest.failures.remove(&directory_key);
        }
    }
    report.failures = manifest.failures.clone();
    manifest.complete = false;
    report
        .warnings
        .extend(crate::extensions::refresh_manifest_with_notices(
            &mut manifest,
            &staged,
        )?);
    manifest.save(&staged.join("conversion-manifest.json"))?;
    fs::write(
        directory.join("repair-report.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    if apply {
        ensure!(
            manifest.failures.is_empty(),
            "repair still has {} failed inputs; original pack unchanged: {}; see {}",
            manifest.failures.len(),
            manifest
                .failures
                .values()
                .cloned()
                .collect::<Vec<_>>()
                .join("; "),
            directory.display()
        );
        ensure!(
            fs::read(&manifest_path)? == original_bytes,
            "published manifest changed while repair ran"
        );
        ensure!(
            configuration_hash(config)? == manifest.configuration_hash,
            "MO2 configuration changed while repair ran"
        );
        check_existing(&config.output_dir, CheckMode::Full)?;
        // New ingestion blobs are content-addressed; persisting them does not alter
        // any existing blob or runtime artifact.
        for archive_key in repaired_archives {
            for file in &manifest.archives[&archive_key].files {
                let relative = PathBuf::from("sha256")
                    .join(&file.hash[..2])
                    .join(&file.hash);
                let destination = cache.join(&relative);
                if !destination.exists() {
                    fs::create_dir_all(destination.parent().unwrap())?;
                    link_or_copy(&new_cache.join(relative), &destination)?;
                }
            }
        }
        // Asset repair cannot establish a missing proof or clear prior record or grass loss.
        manifest.complete = report.record_data_complete;
        manifest.save(&staged.join("conversion-manifest.json"))?;
        changed.insert("conversion-manifest.json".into());
        let check = check_output(&staged, CheckMode::Full, |_, _| {})?;
        ensure!(
            check.problems.iter().all(|problem| {
                !manifest.complete && matches!(problem, CheckProblem::Incomplete)
            }),
            "repaired pack failed full validation: {:?}",
            check.problems
        );
        publish(
            &output,
            &staged,
            &directory.join("backup"),
            &changed,
            registry,
        )?;
        report.published = true;
        fs::write(
            directory.join("repair-report.json"),
            serde_json::to_vec_pretty(&report)?,
        )?;
    }
    Ok(report)
}

fn runtime_archive_files(entry: &IngestionCacheEntry) -> impl Iterator<Item = &IngestedFile> {
    entry
        .files
        .iter()
        .filter(|file| !is_authoring_source_name(&file.path))
}

/// Older all-files inventories could flatten an authoring path to a runtime name.
fn validate_legacy_archive_paths(entry: &IngestionCacheEntry, archive: &Path) -> Result<()> {
    if entry.selection != ArchiveSelection::All || entry.recipe == ArchiveSelection::All.recipe() {
        return Ok(());
    }
    let runtime_paths: HashSet<_> = ArchiveExtractor::list_runtime_paths(archive)?
        .into_iter()
        .collect();
    for file in runtime_archive_files(entry) {
        if let Some((asset_kind, ext, _)) = kind(&file.path) {
            let stored = canonical_literal_asset_path(&file.path, asset_kind, ext)?;
            ensure!(
                runtime_paths.contains(Path::new(&stored)),
                "no runtime archive member for cached path {}",
                file.path
            );
        }
    }
    Ok(())
}

fn unique_archive_asset_keys(
    entry: &IngestionCacheEntry,
    archive: &Path,
) -> Result<BTreeSet<String>> {
    let mut keys = BTreeSet::new();
    for file in runtime_archive_files(entry) {
        if let Some((asset_kind, ext, _)) = kind(&file.path)
            && let Ok(key) = canonical_asset_path(&file.path, asset_kind, ext)
        {
            ensure!(
                keys.insert(key.clone()),
                "archive {} contains duplicate canonical source key {key}",
                archive.display()
            );
        }
    }
    Ok(keys)
}

fn directory_subtree_targets(
    directory: &Path,
    resolved: &BTreeMap<String, PathBuf>,
) -> Result<Option<BTreeSet<String>>> {
    let mut observed = BTreeMap::<PathBuf, String>::new();
    for (key, source) in resolved {
        if source.starts_with(directory) {
            let Some((asset_kind, ext, _)) = kind(key) else {
                return Ok(None);
            };
            observed.insert(source.clone(), canonical_asset_path(key, asset_kind, ext)?);
        }
    }
    let mut targets = BTreeSet::new();
    for entry in WalkDir::new(directory).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_symlink() {
            return Ok(None);
        }
        if entry.file_type().is_file() {
            let Some(key) = observed.get(entry.path()) else {
                return Ok(None);
            };
            targets.insert(key.clone());
        }
    }
    Ok(Some(targets))
}

fn archive_file_has_current_winner(path: &str, sources: &BTreeMap<String, Source>) -> bool {
    let Some((asset_kind, ext, _)) = kind(path) else {
        return false;
    };
    canonical_asset_path(path, asset_kind, ext)
        .ok()
        .is_some_and(|key| sources.contains_key(&key))
}

fn directory_canonical_prefixes(relative: &Path) -> Result<BTreeSet<String>> {
    let mut prefixes = BTreeSet::from([normalize_key_path(relative)]);
    for (kind, ext) in [
        (AssetKind::Texture, "dds"),
        (AssetKind::Mesh, "nif"),
        (AssetKind::Script, "pex"),
        (AssetKind::LodSettings, "lod"),
        (AssetKind::Animation, "hkx"),
    ] {
        let candidate = relative.join(format!("__unreadable__.{ext}"));
        if let Ok(key) = canonical_asset_path(&candidate.to_string_lossy(), kind, ext)
            && let Some(parent) = Path::new(&key).parent()
        {
            prefixes.insert(normalize_key_path(parent));
        }
    }
    Ok(prefixes)
}

fn key_matches_prefixes(key: &str, prefixes: &BTreeSet<String>) -> bool {
    let normalized = normalize_key_path(Path::new(key));
    if prefixes
        .iter()
        .any(|prefix| normalized.starts_with(&format!("{prefix}/")))
    {
        return true;
    }
    let components = normalized.split('/').collect::<Vec<_>>();
    ["textures", "meshes", "scripts", "lodsettings"]
        .iter()
        .any(|folder| {
            components
                .iter()
                .rposition(|component| *component == *folder)
                .is_some_and(|index| {
                    let canonical = format!("{folder}/{}", components[index + 1..].join("/"));
                    prefixes
                        .iter()
                        .any(|prefix| canonical.starts_with(&format!("{prefix}/")))
                })
        })
}

fn normalize_key_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_matches('/')
        .to_ascii_lowercase()
}

fn failure_key_under_prefix(key: &str, data_root: &Path, prefix: &str) -> bool {
    resolve_data_path(key, data_root)
        .and_then(|path| path.strip_prefix(data_root).ok().map(Path::to_path_buf))
        .is_some_and(|relative| normalize_key_path(&relative).starts_with(&format!("{prefix}/")))
}

fn resolve_data_path(key: &str, data_root: &Path) -> Option<PathBuf> {
    let path = Path::new(key);
    let relative = if path.is_absolute() {
        path.strip_prefix(data_root).ok()?
    } else {
        path
    };
    let mut current = data_root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return None;
        };
        let requested = name.to_string_lossy();
        if !current.is_dir() {
            current.push(name);
            for tail in components {
                current.push(tail.as_os_str());
            }
            break;
        }
        let mut matches = fs::read_dir(&current)
            .ok()?
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&requested)
            });
        let first = matches.next();
        if matches.next().is_some() {
            return None;
        }
        if let Some(entry) = first {
            if fs::symlink_metadata(entry.path())
                .ok()?
                .file_type()
                .is_symlink()
            {
                return None;
            }
            current = entry.path();
        } else {
            current.push(name);
            for tail in components {
                current.push(tail.as_os_str());
            }
            break;
        }
    }
    Some(current)
}

fn recoverable_failure_asset_key(key: &str, data_root: &Path) -> Option<String> {
    canonical_failure_asset_key(key, data_root).ok().flatten()
}

fn resolved_loose_asset_keys(resolved: &BTreeMap<String, PathBuf>) -> BTreeSet<String> {
    resolved
        .keys()
        .filter_map(|relative| runtime_loose_asset_key(relative))
        .collect()
}

fn runtime_loose_asset_key(relative: &str) -> Option<String> {
    if is_authoring_source_name(relative) {
        return None;
    }
    let (asset_kind, ext, _) = kind(relative)?;
    canonical_asset_path(relative, asset_kind, ext).ok()
}

fn canonical_failure_asset_key(key: &str, data_root: &Path) -> Result<Option<String>> {
    let path = PathBuf::from(key);
    let relative = if path.is_absolute() {
        let Ok(relative) = path.strip_prefix(data_root) else {
            return Ok(None);
        };
        relative
    } else {
        path.as_path()
    };
    let Some((asset_kind, ext, _)) = kind(&relative.to_string_lossy()) else {
        return Ok(None);
    };
    Ok(Some(canonical_asset_path(
        &normalize_key_path(relative),
        asset_kind,
        ext,
    )?))
}

/// Attempts one staged repair, updating manifest entries and counts or recording the failure.
#[allow(clippy::too_many_arguments)]
fn attempt(
    config: &PipelineConfig,
    gpu: Option<&GpuUastc>,
    staged: &Path,
    key: &str,
    sources: &BTreeMap<String, Source>,
    mesh_sources: &BTreeMap<PathBuf, PathBuf>,
    skeletons: &OnceCell<crate::mesh::SkeletonIndex>,
    verified: &mut BTreeSet<PathBuf>,
    semantics: &BTreeMap<String, BTreeSet<crate::texture::TextureSemantic>>,
    manifest: &mut ConversionManifest,
    changed: &mut BTreeSet<String>,
    report: &mut RepairReport,
) {
    eprintln!("Repair input: {key}");
    let result = (|| -> Result<()> {
        let source = sources
            .get(key)
            .ok_or_else(|| color_eyre::eyre::eyre!("winning source is missing: {key}"))?;
        let (asset_kind, ext, target_ext) =
            kind(key).ok_or_else(|| color_eyre::eyre::eyre!("unsupported repair target: {key}"))?;
        let skeletons = (ext == "nif").then(|| {
            skeletons.get_or_init(|| crate::mesh::SkeletonIndex::from_sources(mesh_sources))
        });
        let nif = skeletons
            .map(|index| index.input_snapshot(Path::new(key), &source.path))
            .transpose()?;
        let mut source_hash = verified_source_hash(source, key, verified, nif.as_deref())?;
        let output = canonical_asset_path(key, asset_kind, target_ext)?;
        let target = checked_destination(staged, &output)?;
        if let (Some(nif), Some(skeletons)) = (&nif, skeletons) {
            let resolution =
                crate::mesh::resolve_skeleton_from_snapshot(Path::new(key), nif, skeletons);
            let mut unresolved_skin = None;
            let skeleton = match resolution {
                crate::mesh::SkeletonResolution::Skeleton(entry) => {
                    let dependency_key = entry.path.to_string_lossy();
                    let dependency_source =
                        sources.get(dependency_key.as_ref()).ok_or_else(|| {
                            color_eyre::eyre::eyre!(
                                "resolved skeleton {dependency_key} has no winning source"
                            )
                        })?;
                    source_hash.push(':');
                    let dependency = entry.snapshot()?;
                    source_hash.push_str(&verified_source_hash(
                        dependency_source,
                        &dependency_key,
                        verified,
                        Some(&dependency),
                    )?);
                    Some(dependency)
                }
                crate::mesh::SkeletonResolution::SelfContained => None,
                crate::mesh::SkeletonResolution::Unresolved { best_coverage } => {
                    source_hash.push_str(crate::mesh::UNRESOLVED_SKIN_HASH_SUFFIX);
                    unresolved_skin = Some(crate::mesh::unresolved_skeleton_diagnostic(
                        format_args!("NIF {key}"),
                        best_coverage,
                    ));
                    None
                }
            };
            MeshConverter::convert_nif_snapshot(
                nif,
                &target,
                skeleton.as_deref(),
                unresolved_skin.as_deref(),
            )?;
            MeshConverter::glb_texture_dependencies(&target)?;
            if nif.is_geometry_template()? {
                manifest.excluded_inputs.insert(key.into(), "Geometryless overlay template; standalone mesh is empty, runtime overlays are not implemented".into());
                report.excluded += 1;
            } else {
                MeshConverter::drawable_bounds(&target)?;
            }
        } else if ext == "pex" {
            ScriptConverter::convert_pex_to_luau(&source.path, &target)?;
        } else {
            let encoding = TextureEncoding::from_semantics(
                &semantics.get(&output).cloned().unwrap_or_default(),
            )?;
            source_hash.push_str(&format!(":texture-encoding:{encoding:?}"));
            if let Some(label) = convert_texture(config, gpu, &source.path, &target, encoding)? {
                source_hash.push_str(&label);
            }
        }
        record_output(manifest, key.into(), output.clone(), source_hash, staged)?;
        changed.insert(output);
        manifest.failures.remove(key);
        report.converted += 1;
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!("Repair failed: {key}: {error:#}");
        manifest.failures.insert(key.into(), format!("{error:#}"));
    }
}

/// Uses the normal GPU worker and labels only successfully published GPU output.
fn convert_texture(
    config: &PipelineConfig,
    gpu: Option<&GpuUastc>,
    source: &Path,
    target: &Path,
    encoding: TextureEncoding,
) -> Result<Option<String>> {
    if let Some(gpu) = gpu
        && let Ok(bytes) = fs::read(source)
        && let Ok(texture) = PreparedTexture::from_dds(bytes, encoding)
    {
        let (sender, receiver) = texture_gpu::job_channel(gpu);
        let queued = sender
            .send(GpuJob {
                texture,
                encoding,
                tag: (),
            })
            .is_ok();
        drop(sender);
        if queued {
            let result = std::sync::Mutex::new(None);
            texture_gpu::run_batcher(
                gpu,
                receiver,
                config.cpu_jobs,
                || false,
                |(), encoded| {
                    *result.lock().unwrap() =
                        Some(encoded.and_then(|encoded| publish_ktx2_file(target, &encoded.bytes)));
                },
            );
            match result.into_inner().unwrap() {
                Some(Ok(())) => return Ok(Some(texture_gpu::cache_label(gpu.quality))),
                failure => {
                    eprintln!(
                        "GPU texture conversion failed for {} ({failure:?}); using CPU encoder",
                        source.display()
                    );
                    if target.exists() {
                        fs::remove_file(target)?;
                    }
                }
            }
        }
    }
    TextureConverter::convert_dds_to_ktx2_with_options(
        source,
        target,
        encoding,
        config.texture_fallback_quality,
        config.texture_uastc_level,
        config.texture_zstd_level,
    )?;
    Ok(None)
}

/// Verifies both repaired inputs and their winning archive-backed dependencies.
fn verified_source_hash(
    source: &Source,
    key: &str,
    verified: &mut BTreeSet<PathBuf>,
    snapshot: Option<&NifSnapshot>,
) -> Result<String> {
    if let Some((archive, expected)) = &source.archive
        && !verified.contains(archive)
    {
        ensure!(
            hash_file(archive)? == *expected,
            "archive changed since conversion: {}",
            archive.display()
        );
        verified.insert(archive.clone());
    }
    let hash = match snapshot {
        Some(nif) => nif.hash().to_owned(),
        None => hash_file(&source.path)?,
    };
    if let Some(expected) = &source.expected_hash {
        ensure!(hash == *expected, "ingestion blob hash mismatch for {key}");
    }
    Ok(hash)
}

/// Records a staged output with its source hash, output hash, and size in the manifest.
fn record_output(
    manifest: &mut ConversionManifest,
    key: String,
    output: String,
    source_hash: String,
    root: &Path,
) -> Result<()> {
    let path = checked_destination(root, &output)?;
    manifest.entries.insert(
        key,
        CacheEntry {
            source_hash,
            output,
            output_size: fs::metadata(&path)?.len(),
            output_hash: hash_file(&path)?,
        },
    );
    Ok(())
}

/// Checks a published pack, allowing only incomplete-conversion and recorded-input-failure problems.
fn check_existing(output: &Path, mode: CheckMode) -> Result<()> {
    let check = check_output(output, mode, |_, _| {})?;
    for problem in check.problems {
        ensure!(
            matches!(
                problem,
                CheckProblem::Incomplete | CheckProblem::RecordedFailures { .. }
            ),
            "existing pack cannot be repaired safely: {problem}"
        );
    }
    Ok(())
}

/// Validates a relative repair path and ensures its nearest existing ancestor remains inside the root.
fn checked_destination(root: &Path, relative: &str) -> Result<PathBuf> {
    let relative = safe_relative_path(relative)?;
    let path = root.join(relative);
    let canonical_root = fs::canonicalize(root)?;
    let mut ancestor = path.as_path();
    while !ancestor.exists() {
        ancestor = ancestor
            .parent()
            .ok_or_else(|| color_eyre::eyre::eyre!("invalid repair path"))?;
    }
    ensure!(
        fs::canonicalize(ancestor)?.starts_with(canonical_root),
        "repair path escapes output: {}",
        path.display()
    );
    Ok(path)
}

fn sync_file(path: &Path) -> Result<()> {
    fs::OpenOptions::new().write(true).open(path)?.sync_all()?;
    Ok(())
}

fn sibling_path(output: &Path, suffix: &str) -> PathBuf {
    output.with_file_name(format!(
        "{}.{}",
        output.file_name().unwrap().to_string_lossy(),
        suffix
    ))
}

#[derive(Serialize, Deserialize)]
struct PublicationJournal {
    backup: PathBuf,
    paths: Vec<(String, bool)>,
}

/// Restore every path, retaining backups and the journal until all restores succeed.
/// Copying backups makes recovery repeatable even if recovery itself is interrupted.
fn recover_publication(output: &Path) -> Result<()> {
    let path = sibling_path(output, "repair-journal.json");
    if !path.exists() {
        return Ok(());
    }
    let journal: PublicationJournal = serde_json::from_slice(&fs::read(&path)?)?;
    let mut errors = Vec::new();
    for (relative, existed) in journal.paths.iter().rev() {
        let result = (|| -> Result<()> {
            let destination = checked_destination(output, relative)?;
            if *existed {
                let old = checked_destination(&journal.backup, relative)?;
                fs::copy(old, &destination)?;
                sync_file(&destination)?;
            } else if destination.exists() {
                fs::remove_file(destination)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            errors.push(format!("{relative}: {error:#}"));
        }
    }
    ensure!(
        errors.is_empty(),
        "repair rollback failed (journal retained): {}",
        errors.join("; ")
    );
    fs::remove_file(path)?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAIL_PUBLICATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test hook: when set, the next repair registers its output in the guard's registry
    /// after the output locks are held and before recovery, simulating a registration that
    /// lands mid-repair.
    static REGISTER_BEFORE_RECOVERY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Write and sync all backups and rollback intents before changing any published path.
/// The caller holds the output lock; an interrupted transaction is recovered on next repair.
/// The registry is checked once more here, under the lock and before any published path
/// changes, so a pack registered while the repair ran is still protected.
fn publish(
    output: &Path,
    staged: &Path,
    backup: &Path,
    changed: &BTreeSet<String>,
    registry: &PackRegistry,
) -> Result<()> {
    registry.check_output(output)?;
    fs::create_dir(backup)?;
    let mut paths: Vec<_> = changed
        .iter()
        .filter(|path| path.as_str() != "conversion-manifest.json")
        .cloned()
        .collect();
    paths.push("conversion-manifest.json".into());
    let mut journal = PublicationJournal {
        backup: fs::canonicalize(backup)?,
        paths: Vec::new(),
    };
    for relative in paths {
        let destination = checked_destination(output, &relative)?;
        let source = checked_destination(staged, &relative)?;
        ensure!(source.is_file(), "missing staged repair: {relative}");
        sync_file(&source)?;
        let existed = destination.exists();
        if existed {
            let old = checked_destination(backup, &relative)?;
            fs::create_dir_all(old.parent().unwrap())?;
            fs::copy(&destination, &old)?;
            sync_file(&old)?;
        }
        journal.paths.push((relative, existed));
    }
    let journal_path = sibling_path(output, "repair-journal.json");
    ensure!(!journal_path.exists(), "unrecovered repair journal exists");
    let temporary = sibling_path(output, "repair-journal.tmp");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)?;
    use std::io::Write;
    file.write_all(&serde_json::to_vec(&journal)?)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, &journal_path)?;
    let result = (|| -> Result<()> {
        for (relative, _) in &journal.paths {
            let destination = checked_destination(output, relative)?;
            fs::create_dir_all(destination.parent().unwrap())?;
            if destination.exists() {
                fs::remove_file(&destination)?;
            }
            fs::rename(checked_destination(staged, relative)?, destination)?;
            #[cfg(test)]
            ensure!(
                !FAIL_PUBLICATION.with(std::cell::Cell::get),
                "injected publication failure"
            );
        }
        fs::remove_file(&journal_path)?;
        Ok(())
    })();
    if let Err(error) = result {
        return match recover_publication(output) {
            Ok(()) => Err(error),
            Err(rollback) => Err(error.wrap_err(format!("also failed to roll back: {rollback:#}"))),
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A registry file naming one existing pack, and the guard that reads it.
    fn registry_naming(pack: &Path, root: &Path) -> PackRegistry {
        let registry_path = root.join("packs.json");
        fs::write(
            &registry_path,
            serde_json::to_vec(&serde_json::json!({
                "base": { "path": pack, "manifests": { "conversion-manifest.json": "abc" } },
            }))
            .unwrap(),
        )
        .unwrap();
        PackRegistry {
            path: Some(registry_path),
            allow_registered_output: false,
            ..Default::default()
        }
    }

    /// An existing pack directory with a manifest that passes the repair schema gate.
    fn write_pack(pack: &Path) {
        fs::create_dir_all(pack).unwrap();
        fs::write(
            pack.join("conversion-manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": CONVERTER_SCHEMA_VERSION,
                "complete": false,
                "failures": { "meshes/one.nif": "synthetic failure" },
                "entries": {},
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn registered_output_is_refused_and_every_refusal_names_the_override() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        write_pack(&pack);
        let registry = registry_naming(&pack, root.path());
        // The pack itself, a folder inside it, and a folder containing it are all refused.
        for output in [pack.clone(), pack.join("inner"), root.path().to_path_buf()] {
            let error = registry.check_output(&output).unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains(ALLOW_REGISTERED_OUTPUT_FLAG),
                "refusal must name the override: {message}"
            );
            assert!(message.contains("registered pack"), "{message}");
        }
        // An unrelated output passes, and the explicit override permits the registered one.
        assert!(registry.check_output(&root.path().join("other")).is_ok());
        let override_registry = PackRegistry {
            allow_registered_output: true,
            ..registry
        };
        assert!(override_registry.check_output(&pack).is_ok());
    }

    #[test]
    fn no_registry_leaves_the_output_alone_but_a_missing_registered_pack_still_protects_its_path() {
        let root = tempfile::tempdir().unwrap();
        // No registry resolved: the guard is vacuous.
        assert!(
            PackRegistry::default()
                .check_output(&root.path().join("anything"))
                .is_ok()
        );
        // A registered pack missing on disk still protects its path: recreating content under
        // a registered name can satisfy pack-path's manifest hashes while the assets differ,
        // so the write guard fails closed on the registry entry itself.
        let registry_path = root.path().join("packs.json");
        fs::write(
            &registry_path,
            serde_json::to_vec(&serde_json::json!({
                "gone": { "path": root.path().join("missing"), "manifests": {} },
            }))
            .unwrap(),
        )
        .unwrap();
        let registry = PackRegistry {
            path: Some(registry_path),
            allow_registered_output: false,
            ..Default::default()
        };
        for output in [
            root.path().join("missing"),
            root.path().join("missing/inner"),
            root.path().to_path_buf(),
        ] {
            let error = registry.check_output(&output).unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains(ALLOW_REGISTERED_OUTPUT_FLAG),
                "refusal must name the override: {message}"
            );
        }
        // An unrelated output still passes, and the explicit override permits the registered path.
        assert!(registry.check_output(&root.path().join("other")).is_ok());
        let override_registry = PackRegistry {
            allow_registered_output: true,
            ..registry
        };
        assert!(
            override_registry
                .check_output(&root.path().join("missing"))
                .is_ok()
        );
    }

    #[test]
    fn an_explicit_registry_path_wins_over_the_shared_storage_rule() {
        let root = tempfile::tempdir().unwrap();
        let explicit = root.path().join("elsewhere.json");
        assert_eq!(
            resolve_pack_registry(Some(&explicit)),
            RegistryResolution::Enforced(explicit.clone())
        );
        // The explicit path is enforced as given, even when the file does not exist: the
        // guard reports an unreadable explicit registry instead of silently ignoring it.
        assert!(!explicit.exists());
    }

    #[test]
    fn shared_storage_root_reads_the_git_files_directly() {
        let root = tempfile::tempdir().unwrap();
        // Main checkout: a .git directory; the root is its parent's .mudcrab-local.
        let main = root.path().join("main");
        fs::create_dir_all(main.join(".git")).unwrap();
        let nested = main.join("crates/converter");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            crate::cache::shared_storage_root(&nested),
            Some(main.join(".mudcrab-local"))
        );
        // Linked worktree: a .git file naming the worktree git dir, whose commondir file
        // points at the common dir; the root is the common dir's parent's .mudcrab-local.
        let common = root.path().join("common/.git");
        fs::create_dir_all(common.join("worktrees/wt")).unwrap();
        fs::write(common.join("worktrees/wt/commondir"), "../..\n").unwrap();
        let linked = root.path().join("linked");
        fs::create_dir_all(&linked).unwrap();
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", common.join("worktrees/wt").display()),
        )
        .unwrap();
        assert_eq!(
            crate::cache::shared_storage_root(&linked),
            Some(root.path().join("common/.mudcrab-local"))
        );
        // No checkout anywhere above: unresolvable, never a silent guess.
        let plain = root.path().join("plain");
        fs::create_dir(&plain).unwrap();
        assert_eq!(crate::cache::shared_storage_root(&plain), None);
    }

    #[test]
    fn repair_publication_refuses_a_pack_registered_while_the_repair_ran() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("pack");
        let staged = root.path().join("staged");
        fs::create_dir(&output).unwrap();
        fs::create_dir(&staged).unwrap();
        fs::write(output.join("a.luau"), "original").unwrap();
        fs::write(staged.join("a.luau"), "repaired").unwrap();
        fs::write(output.join("conversion-manifest.json"), "original manifest").unwrap();
        fs::write(staged.join("conversion-manifest.json"), "repaired manifest").unwrap();
        let changed = BTreeSet::from(["a.luau".into(), "conversion-manifest.json".into()]);
        // The pack was registered after the repair's earlier checks; publication re-checks
        // under the lock and refuses before any published path changes.
        let registry = registry_naming(&output, root.path());
        let error = publish(
            &output,
            &staged,
            &root.path().join("backup"),
            &changed,
            &registry,
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains(ALLOW_REGISTERED_OUTPUT_FLAG),
            "refusal must name the override: {message}"
        );
        assert_eq!(
            fs::read_to_string(output.join("a.luau")).unwrap(),
            "original"
        );
        assert!(!root.path().join("backup").exists());
    }

    #[test]
    fn an_unreadable_or_invalid_registry_fails_closed_even_with_the_override() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("out");
        let missing = PackRegistry {
            path: Some(root.path().join("absent.json")),
            allow_registered_output: false,
            ..Default::default()
        };
        let error = missing.check_output(&output).unwrap_err();
        assert!(
            format!("{error:#}").contains("cannot read pack registry"),
            "{error:#}"
        );
        let registry_path = root.path().join("packs.json");
        fs::write(&registry_path, b"not json").unwrap();
        let invalid = PackRegistry {
            path: Some(registry_path),
            allow_registered_output: false,
            ..Default::default()
        };
        let error = invalid.check_output(&output).unwrap_err();
        assert!(format!("{error:#}").contains("is not valid"), "{error:#}");
        // The override permits writing into a registered pack; it does not excuse a registry
        // that cannot be read, because then nothing is known about what is registered.
        let override_registry = PackRegistry {
            allow_registered_output: true,
            ..invalid
        };
        assert!(override_registry.check_output(&output).is_err());
    }

    #[test]
    fn repair_refuses_a_registered_output_before_taking_any_lock() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        write_pack(&pack);
        let registry = registry_naming(&pack, root.path());
        let data = root.path().join("Data");
        fs::create_dir(&data).unwrap();
        let config = PipelineConfig::new(&data, &pack);
        let error = repair_failed_with_registry(&config, true, &registry).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains(ALLOW_REGISTERED_OUTPUT_FLAG),
            "refusal must name the override: {message}"
        );
        assert!(message.contains("registered pack"), "{message}");
        // The refusal precedes any lock or write: only Data, the pack and the registry exist.
        let mut names: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["Data", "pack", "packs.json"]);
        // Missing intermediate parents inside the pack are refused before any creation too:
        // no directory and no lock may appear inside the pack.
        let nested = pack.join("a/b/out");
        let nested_config = PipelineConfig::new(&data, &nested);
        let error = repair_failed_with_registry(&nested_config, true, &registry).unwrap_err();
        assert!(
            format!("{error:#}").contains(ALLOW_REGISTERED_OUTPUT_FLAG),
            "{error:#}"
        );
        assert!(!pack.join("a").exists());
        let mut names: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["Data", "pack", "packs.json"]);
        // The explicit override gets past the guard and fails on the pack's own merits.
        let override_registry = PackRegistry {
            allow_registered_output: true,
            ..registry
        };
        let error = repair_failed_with_registry(&config, true, &override_registry).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            !message.contains(ALLOW_REGISTERED_OUTPUT_FLAG),
            "the override passed the guard: {message}"
        );
        assert!(
            message.contains("repair configuration differs"),
            "{message}"
        );
    }

    #[test]
    fn invalid_asset_failure_key_does_not_abort_repair_selection() {
        let root = Path::new("/data");
        assert!(recoverable_failure_asset_key("textures/bad%.dds", root).is_none());
    }

    #[test]
    fn registration_before_recovery_is_refused_without_recovery_mutations() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        write_pack(&pack);
        // An interrupted publication waits beside the pack: recovery would restore `a`
        // from the backup, remove `new`, and drop the journal.
        let backup = root.path().join("backup");
        fs::create_dir(&backup).unwrap();
        fs::write(backup.join("a"), "original").unwrap();
        fs::write(pack.join("a"), "repaired").unwrap();
        fs::write(pack.join("new"), "new").unwrap();
        let journal = PublicationJournal {
            backup: backup.clone(),
            paths: vec![("a".into(), true), ("new".into(), false)],
        };
        let journal_path = sibling_path(&pack, "repair-journal.json");
        fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
        // The registry does not name the pack yet; the test hook registers it after the
        // output locks are held and before recovery, simulating a registration that lands
        // mid-repair.
        let registry_path = root.path().join("packs.json");
        fs::write(
            &registry_path,
            serde_json::to_vec(&serde_json::json!({})).unwrap(),
        )
        .unwrap();
        let registry = PackRegistry {
            path: Some(registry_path),
            allow_registered_output: false,
            ..Default::default()
        };
        let data = root.path().join("Data");
        fs::create_dir(&data).unwrap();
        let config = PipelineConfig::new(&data, &pack);
        REGISTER_BEFORE_RECOVERY.with(|flag| flag.set(true));
        let error = repair_failed_with_registry(&config, true, &registry).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains(ALLOW_REGISTERED_OUTPUT_FLAG),
            "refusal must name the override: {message}"
        );
        assert!(message.contains("registered pack"), "{message}");
        // No recovery mutation followed the registration: the journal, the backup and the
        // published bytes are exactly as they were.
        assert!(journal_path.exists(), "journal must survive the refusal");
        assert_eq!(fs::read_to_string(backup.join("a")).unwrap(), "original");
        assert_eq!(fs::read_to_string(pack.join("a")).unwrap(), "repaired");
        assert!(
            pack.join("new").exists(),
            "recovery must not remove published files after a refusal"
        );
        // Control: the same fixture recovers when the guard is not tripped, proving the
        // recovery above was live and would have mutated the pack.
        let ownership = OutputOwnership::acquire_locked(&pack).unwrap();
        ownership.recover().unwrap();
        assert_eq!(fs::read_to_string(pack.join("a")).unwrap(), "original");
        assert!(!pack.join("new").exists());
        assert!(!journal_path.exists());
    }

    #[test]
    fn a_registry_created_after_the_guard_is_honored() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        let path = root.path().join("packs.json");
        let guard = PackRegistry::from_resolution(RegistryResolution::Empty(path.clone()), false);
        guard.check_output(&pack).unwrap();
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({ "first": { "path": pack } })).unwrap(),
        )
        .unwrap();
        assert!(guard.check_output(&pack).is_err());
    }

    #[test]
    fn decomposed_spellings_match_when_paths_are_folded() {
        let root = tempfile::tempdir().unwrap();
        let registry = registry_naming(&root.path().join("Caf\u{e9}"), root.path());
        let alias = root.path().join("cafe\u{301}");
        assert!(registry.check_output_folded(&alias, true).is_err());
        assert!(registry.check_output_folded(&alias, false).is_ok());
    }

    #[test]
    fn guarded_ownership_refuses_a_registered_pack_without_recovering_it() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        write_pack(&pack);
        // An interrupted publication that recovery would roll back.
        let backup = root.path().join("backup");
        fs::create_dir(&backup).unwrap();
        fs::write(backup.join("a"), "original").unwrap();
        fs::write(pack.join("a"), "repaired").unwrap();
        let journal = PublicationJournal {
            backup,
            paths: vec![("a".into(), true)],
        };
        let journal_path = sibling_path(&pack, "repair-journal.json");
        fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

        let registry = registry_naming(&pack, root.path());
        let error = OutputOwnership::acquire_guarded(&pack, &registry)
            .err()
            .expect("a registered pack is refused");
        assert!(
            format!("{error:#}").contains(ALLOW_REGISTERED_OUTPUT_FLAG),
            "{error:#}"
        );
        assert!(journal_path.exists());
        assert_eq!(fs::read_to_string(pack.join("a")).unwrap(), "repaired");

        // Control: without a registration the same call recovers.
        OutputOwnership::acquire_guarded(&pack, &PackRegistry::default()).unwrap();
        assert_eq!(fs::read_to_string(pack.join("a")).unwrap(), "original");
        assert!(!journal_path.exists());
    }

    #[test]
    fn guard_folds_case_only_where_the_filesystem_aliases_it() {
        let root = tempfile::tempdir().unwrap();
        // A registered pack missing on disk keeps the case it was named with; an output
        // that differs only in case aliases it on a case-insensitive filesystem.
        let registered = root.path().join("Packs").join("Foo");
        let registry_path = root.path().join("packs.json");
        fs::write(
            &registry_path,
            serde_json::to_vec(&serde_json::json!({ "base": { "path": registered } })).unwrap(),
        )
        .unwrap();
        let registry = PackRegistry {
            path: Some(registry_path),
            allow_registered_output: false,
            ..Default::default()
        };
        let aliased_same = root.path().join("packs").join("FOO");
        let aliased_child = root.path().join("packs").join("foo").join("bar");
        let aliased_container = root.path().join("packs");
        // Folded comparison (the Windows and macOS rule) refuses every alias, with the pack and the
        // outputs missing on disk so their final components keep the case they were given.
        for output in [&aliased_same, &aliased_child, &aliased_container] {
            let error = registry.check_output_folded(output, true).unwrap_err();
            assert!(
                format!("{error:#}").contains(ALLOW_REGISTERED_OUTPUT_FLAG),
                "folded refusal must name the override for {}: {error:#}",
                output.display()
            );
        }
        // Case-sensitive comparison keeps the historical behavior on hosts whose filesystem
        // does not alias case: distinct spellings compare unrelated.
        for output in [&aliased_same, &aliased_child, &aliased_container] {
            assert!(
                registry.check_output_folded(output, false).is_ok(),
                "case-sensitive comparison must not refuse {}",
                output.display()
            );
        }
        // Sibling prefixes never match, folded or not: `foobar` is not inside `Foo`.
        for output in [
            root.path().join("packs").join("foobar").join("baz"),
            root.path().join("packs").join("Foobar"),
        ] {
            assert!(
                registry.check_output_folded(&output, true).is_ok(),
                "sibling prefix refused when folded: {}",
                output.display()
            );
            assert!(
                registry.check_output_folded(&output, false).is_ok(),
                "sibling prefix refused: {}",
                output.display()
            );
        }
        // The public entry point applies the host rule: case-sensitive here, folded on
        // Windows and macOS.
        assert_eq!(
            registry.check_output(&aliased_child).is_err(),
            cfg!(any(windows, target_os = "macos"))
        );
    }

    #[test]
    fn repair_resave_never_presents_the_source_producer_as_current() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        fs::create_dir(&pack).unwrap();
        fs::write(
            pack.join("conversion-manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": CONVERTER_SCHEMA_VERSION,
                "complete": false,
                "configuration_hash": "configuration",
                "inputs_by_kind": {},
                "failures": {},
                "archives": {},
                "entries": {},
                "converter_revision": "source-rev",
                "converter_program_sha256": "source-sha",
            }))
            .unwrap(),
        )
        .unwrap();
        let identity = crate::cache::ConverterIdentity {
            revision: Some("current-rev".to_owned()),
            program_sha256: Some("current-sha".to_owned()),
        };
        // A route with its own identity stamps it as current and preserves the source
        // producer in the source fields.
        let (original_bytes, manifest) = load_manifest_for_resave(&pack, Some(&identity)).unwrap();
        assert_eq!(manifest.converter_revision.as_deref(), Some("current-rev"));
        assert_eq!(
            manifest.converter_program_sha256.as_deref(),
            Some("current-sha")
        );
        assert_eq!(
            manifest.source_converter_revision.as_deref(),
            Some("source-rev")
        );
        assert_eq!(
            manifest.source_converter_program_sha256.as_deref(),
            Some("source-sha")
        );
        // The tamper check still compares against the untouched published bytes.
        assert_eq!(
            original_bytes,
            fs::read(pack.join("conversion-manifest.json")).unwrap()
        );
        // A library route has no identity: the current fields are cleared rather than left
        // presenting the source producer as current, and the source identity is preserved.
        let (_, manifest) = load_manifest_for_resave(&pack, None).unwrap();
        assert_eq!(manifest.converter_revision, None);
        assert_eq!(manifest.converter_program_sha256, None);
        assert_eq!(
            manifest.source_converter_revision.as_deref(),
            Some("source-rev")
        );
        assert_eq!(
            manifest.source_converter_program_sha256.as_deref(),
            Some("source-sha")
        );
    }

    #[test]
    fn resolved_loose_asset_keys_canonicalize_nested_source_paths() {
        let resolved = std::collections::BTreeMap::from([(
            "Data/Authoring/Scripts/x.pex".to_string(),
            PathBuf::from("/data/Authoring/Scripts/x.pex"),
        )]);
        let keys = resolved_loose_asset_keys(&resolved);
        assert!(keys.contains("scripts/x.pex"));
        assert!(!keys.contains("scripts/missing.pex"));
    }

    fn texture_source(root: &Path, format: ddsfile::D3DFormat) -> PathBuf {
        let mut dds = ddsfile::Dds::new_d3d(ddsfile::NewD3dParams {
            height: 4,
            width: 4,
            depth: None,
            format,
            mipmap_levels: Some(1),
            caps2: None,
        })
        .unwrap();
        dds.data.fill(127);
        let source = root.join(format!("{format:?}.dds"));
        dds.write(&mut fs::File::create(&source).unwrap()).unwrap();
        source
    }

    #[test]
    fn unavailable_gpu_repair_uses_cpu_options_without_gpu_label() {
        let root = tempfile::tempdir().unwrap();
        let source = texture_source(root.path(), ddsfile::D3DFormat::A8R8G8B8);
        let mut config = PipelineConfig::new(root.path(), root.path());
        config.texture_encoder = TextureEncoder::Gpu {
            quality: 3,
            batch_mb: 1,
        };
        config.texture_uastc_level = 0;
        config.texture_zstd_level = 0;
        let repaired = root.path().join("repaired.ktx2");
        let normal = root.path().join("normal.ktx2");
        assert_eq!(
            convert_texture(
                &config,
                None,
                &source,
                &repaired,
                TextureEncoding::ColorSrgb
            )
            .unwrap(),
            None
        );
        TextureConverter::convert_dds_to_ktx2_with_options(
            &source,
            &normal,
            TextureEncoding::ColorSrgb,
            config.texture_fallback_quality,
            config.texture_uastc_level,
            config.texture_zstd_level,
        )
        .unwrap();
        assert_eq!(fs::read(repaired).unwrap(), fs::read(normal).unwrap());
    }

    #[test]
    fn hardware_repair_labels_gpu_output_but_not_native_blocks() {
        let root = tempfile::tempdir().unwrap();
        let mut gpu = match GpuUastc::new(3, 1) {
            Ok(gpu) => gpu,
            Err(error) => {
                eprintln!("SKIP hardware repair encoding: {error:#}");
                return;
            }
        };
        gpu.zstd_level = 6;
        let config = PipelineConfig::new(root.path(), root.path());
        for (format, expected) in [
            (
                ddsfile::D3DFormat::A8R8G8B8,
                Some(texture_gpu::cache_label(3)),
            ),
            (ddsfile::D3DFormat::DXT1, None),
        ] {
            let source = texture_source(root.path(), format);
            let target = source.with_extension("ktx2");
            assert_eq!(
                convert_texture(
                    &config,
                    Some(&gpu),
                    &source,
                    &target,
                    TextureEncoding::ColorSrgb
                )
                .unwrap(),
                expected
            );
            crate::texture::inspect_ktx2(&fs::read(target).unwrap(), TextureEncoding::ColorSrgb)
                .unwrap();
        }
    }

    /// Verifies failed publication restores original files and repair paths cannot traverse outside the pack.
    #[test]
    fn publication_rolls_back_and_rejects_escaping_paths() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("output");
        let staged = root.path().join("staged");
        fs::create_dir(&output).unwrap();
        fs::create_dir(&staged).unwrap();
        fs::write(output.join("a.luau"), "original").unwrap();
        fs::write(output.join("conversion-manifest.json"), "original manifest").unwrap();
        fs::write(staged.join("a.luau"), "repaired").unwrap();
        let changed = BTreeSet::from(["a.luau".into(), "missing.luau".into()]);
        assert!(
            publish(
                &output,
                &staged,
                &root.path().join("backup"),
                &changed,
                &PackRegistry::default(),
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(output.join("a.luau")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(output.join("conversion-manifest.json")).unwrap(),
            "original manifest"
        );
        assert!(checked_destination(&output, "../outside").is_err());
    }

    /// A failed grass replacement restores every artifact in the repair transaction.
    #[test]
    fn failed_publication_preserves_error_and_restores_pack() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("output");
        let staged = root.path().join("staged");
        fs::create_dir(&output).unwrap();
        fs::create_dir(&staged).unwrap();
        let artifacts = [
            "grass_cache.rkyv",
            "meshes/obstruction.glb",
            "skyrim_world.db",
            "conversion-manifest.json",
        ];
        for relative in artifacts {
            fs::create_dir_all(output.join(relative).parent().unwrap()).unwrap();
            fs::create_dir_all(staged.join(relative).parent().unwrap()).unwrap();
            fs::write(output.join(relative), format!("original {relative}")).unwrap();
            fs::write(staged.join(relative), format!("repaired {relative}")).unwrap();
        }
        FAIL_PUBLICATION.with(|flag| flag.set(true));
        let error = publish(
            &output,
            &staged,
            &root.path().join("backup"),
            &artifacts.into_iter().map(str::to_owned).collect(),
            &PackRegistry::default(),
        )
        .unwrap_err();
        FAIL_PUBLICATION.with(|flag| flag.set(false));
        assert!(format!("{error:#}").contains("injected publication failure"));
        for relative in artifacts {
            assert_eq!(
                fs::read_to_string(output.join(relative)).unwrap(),
                format!("original {relative}")
            );
        }
        assert!(!sibling_path(&output, "repair-journal.json").exists());
    }

    #[test]
    fn recovery_attempts_every_restore_and_is_repeatable() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("output");
        let backup = root.path().join("backup");
        fs::create_dir(&output).unwrap();
        fs::create_dir(&backup).unwrap();
        fs::write(backup.join("a"), "original").unwrap();
        fs::write(output.join("a"), "repaired").unwrap();
        fs::write(output.join("new"), "new").unwrap();
        let journal = PublicationJournal {
            backup: backup.clone(),
            paths: vec![
                ("a".into(), true),
                ("new".into(), false),
                ("missing-backup".into(), true),
            ],
        };
        let path = sibling_path(&output, "repair-journal.json");
        fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
        assert!(recover_publication(&output).is_err());
        assert_eq!(fs::read_to_string(output.join("a")).unwrap(), "original");
        assert!(!output.join("new").exists());
        assert!(path.exists());
        fs::write(backup.join("missing-backup"), "restored").unwrap();
        recover_publication(&output).unwrap();
        recover_publication(&output).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn ownership_identity_survives_missing_and_renamed_output() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("new-parent/output");
        let owner = OutputOwnership::acquire(&output).unwrap();
        assert!(!output.exists());
        assert!(OutputOwnership::acquire(&output).is_err());
        fs::create_dir(&output).unwrap();
        fs::rename(&output, output.with_file_name("backup")).unwrap();
        let alternate = output.parent().unwrap().join(".").join("output");
        assert!(OutputOwnership::acquire(&alternate).is_err());
        drop(owner);
        OutputOwnership::acquire(&alternate).unwrap();
    }

    #[test]
    fn repair_hashes_and_verifies_winning_archive_or_loose_skeleton() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("Data");
        dummy_content::layout::prepare_directory(&data, false).unwrap();
        dummy_content::layout::generate(
            &data,
            dummy_content::layout::DEFAULT_SEED,
            dummy_content::layout::Formats::all(),
        )
        .unwrap();
        let mesh = data.join("meshes/generated.nif");
        // Cache blobs have no useful physical neighbors; resolution must use
        // logical archive paths rather than their content-addressed filenames.
        let blob = root.path().join("opaque-blob");
        fs::copy(&mesh, &blob).unwrap();
        let archive = root.path().join("source.bsa");
        fs::write(&archive, "archive provenance fixture").unwrap();
        let key = "meshes/actors/character/armor/body.nif";
        // Candidate lookup is case-insensitive, but provenance uses this exact archive key.
        let skeleton_key = "meshes/actors/character/Character Assets/skeleton.nif";
        let skeleton = Source {
            path: blob.clone(),
            archive: Some((archive.clone(), hash_file(&archive).unwrap())),
            expected_hash: Some(hash_file(&blob).unwrap()),
        };
        let mut sources = BTreeMap::from([
            (
                key.into(),
                Source {
                    path: mesh.clone(),
                    archive: None,
                    expected_hash: None,
                },
            ),
            (skeleton_key.into(), skeleton),
        ]);
        let config = PipelineConfig::new(&data, root.path().join("output"));
        for loose in [false, true] {
            if loose {
                sources.insert(
                    skeleton_key.into(),
                    Source {
                        path: mesh.clone(),
                        archive: None,
                        expected_hash: None,
                    },
                );
                // A losing archive must not be inspected after the loose overlay wins.
                fs::remove_file(&archive).unwrap();
            }
            let staged = root.path().join(if loose { "loose" } else { "archived" });
            fs::create_dir(&staged).unwrap();
            let mesh_sources = sources
                .iter()
                .map(|(key, source)| (PathBuf::from(key), source.path.clone()))
                .collect();
            let mut manifest = ConversionManifest::default();
            let mut report = RepairReport {
                directory: staged.clone(),
                converted: 0,
                excluded: 0,
                published: false,
                record_data_complete: false,
                warnings: Vec::new(),
                notices: Vec::new(),
                failures: BTreeMap::new(),
            };
            attempt(
                &config,
                None,
                &staged,
                key,
                &sources,
                &mesh_sources,
                &OnceCell::new(),
                &mut BTreeSet::new(),
                &BTreeMap::new(),
                &mut manifest,
                &mut BTreeSet::new(),
                &mut report,
            );
            assert!(manifest.failures.is_empty(), "{:?}", manifest.failures);
            assert_eq!(
                manifest.entries[key].source_hash,
                format!(
                    "{}:{}",
                    hash_file(&mesh).unwrap(),
                    hash_file(&sources[skeleton_key].path).unwrap()
                )
            );
            assert_eq!(report.converted, 1);
        }
    }

    /// A source key with no repair kind is recorded as a failure of that key. It must not
    /// panic the repair pass.
    #[test]
    fn attempt_records_a_failure_for_an_unsupported_source_key() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("Data");
        fs::create_dir(&data).unwrap();
        let file = data.join("notes.txt");
        fs::write(&file, "not an asset").unwrap();
        let key = "meshes/notes.txt";
        let sources = BTreeMap::from([(
            key.to_owned(),
            Source {
                path: file,
                archive: None,
                expected_hash: None,
            },
        )]);
        let staged = root.path().join("staged");
        fs::create_dir(&staged).unwrap();
        let config = PipelineConfig::new(&data, root.path().join("output"));
        let mut manifest = ConversionManifest::default();
        let mut report = RepairReport {
            directory: staged.clone(),
            converted: 0,
            excluded: 0,
            published: false,
            record_data_complete: false,
            warnings: Vec::new(),
            notices: Vec::new(),
            failures: BTreeMap::new(),
        };

        attempt(
            &config,
            None,
            &staged,
            key,
            &sources,
            &BTreeMap::new(),
            &OnceCell::new(),
            &mut BTreeSet::new(),
            &BTreeMap::new(),
            &mut manifest,
            &mut BTreeSet::new(),
            &mut report,
        );

        assert!(
            manifest.failures[key].contains("unsupported repair target"),
            "{:?}",
            manifest.failures
        );
        assert_eq!(report.converted, 0);
    }

    #[test]
    fn archive_dependency_hash_rejects_modified_blob_and_archive() {
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("source.bsa");
        let blob = root.path().join("blob");
        fs::write(&archive, "archive").unwrap();
        fs::write(&blob, "skeleton").unwrap();
        let source = Source {
            path: blob.clone(),
            archive: Some((archive.clone(), hash_file(&archive).unwrap())),
            expected_hash: Some(hash_file(&blob).unwrap()),
        };
        let captured = NifSnapshot::read(&blob).unwrap();
        fs::write(&blob, "modified skeleton").unwrap();
        let modified = NifSnapshot::read(&blob).unwrap();
        let verify =
            |snapshot| verified_source_hash(&source, "skeleton", &mut BTreeSet::new(), snapshot);
        assert_eq!(verify(Some(&captured)).unwrap(), captured.hash());
        for snapshot in [None, Some(&modified)] {
            assert!(
                verify(snapshot)
                    .unwrap_err()
                    .to_string()
                    .contains("blob hash mismatch")
            );
        }
        fs::write(&archive, "modified archive").unwrap();
        for snapshot in [None, Some(&captured)] {
            assert!(
                verify(snapshot)
                    .unwrap_err()
                    .to_string()
                    .contains("archive changed")
            );
        }
    }

    #[test]
    fn output_lock_excludes_another_handle_and_releases_on_drop() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("repair.lock");
        let open = || {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap()
        };
        let first = open();
        first.try_lock().unwrap();
        let second = open();
        assert!(second.try_lock().is_err());
        drop(first);
        second.try_lock().unwrap();
    }

    /// Repairs an installed failed pack into a sibling directory and verifies its manifest stays unchanged.
    #[test]
    #[ignore = "requires MUDCRAB_REPAIR_DATA, OUTPUT, INSTANCE and PROFILE for an installed failed pack"]
    fn repairs_installed_profile_without_publishing() {
        let value = |name: &str| {
            std::env::var_os(format!("MUDCRAB_REPAIR_{name}"))
                .expect("set repair fixture environment")
        };
        let mut config = PipelineConfig::new(value("DATA"), value("OUTPUT"));
        config.mo2 = Some(mo2::Selection {
            instance_path: value("INSTANCE").into(),
            profile: value("PROFILE").to_string_lossy().into_owned(),
        });
        let before = fs::read(config.output_dir.join("conversion-manifest.json")).unwrap();
        let report = repair_failed(&config, false).unwrap();
        eprintln!("{}", serde_json::to_string_pretty(&report).unwrap());
        assert!(!report.published);
        assert_eq!(
            fs::read(config.output_dir.join("conversion-manifest.json")).unwrap(),
            before
        );
        assert!(
            report.failures.is_empty(),
            "unresolved real inputs: {:?}",
            report.failures
        );
    }
}
