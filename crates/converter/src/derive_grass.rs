//! Derive `grass_cache.rkyv` into a writable clone of a registered pack, without a conversion.
//!
//! The grass bake reads only data that the pack already holds: its world database
//! (`skyrim_world.db`), its preserved land cache (`cell_cache_preserved.rkyv`) and its GLB
//! models. This command reads nothing from the Skyrim game data. On macOS, create the target as
//! an APFS clone (`cp -c -R`); on Windows and Linux, a full copy works the same way.
//!
//! The command writes only `grass_cache.rkyv` and `grass-overlay-receipt.json` into the clone.
//! Both files are staged inside a private temporary directory under the target and published
//! together under the pack's exclusive lock. Any existing cache and receipt are copied into a
//! private backup (never renamed away or hard-linked) before atomic `fs::rename` replacement, so
//! the public cache stays live throughout replacement and rollback restores it with a rename.
//!
//! `conversion-manifest.json` is left unchanged so later derive commands still recognize the exact
//! clone. When that manifest already lists `derived/grass-cache` (the `--force` replacement case),
//! that entry still records the base pack's previous size and hash, so `converter check` can
//! report a size or hash mismatch on `grass_cache.rkyv`.
//!
//! Land cache provenance: if `conversion-manifest.json` records a size and hash for
//! `cell_cache_preserved.rkyv`, this command checks them and refuses any mismatch. If the manifest
//! does not record `cell_cache_preserved.rkyv`, this command trusts the clone's land cache after
//! verifying its archive structure and exterior cell overlap with `skyrim_world.db`, and records
//! its SHA-256 in the receipt.
//!
//! Scope: this command re-bakes grass for the pack's existing world database. It does not yet
//! include grass from mods added after conversion or from MudCrab-native mods.
//!
//! The command fails closed. It refuses a target that is a registered pack, that is inside or
//! contains one, that is not an exact copy of the named registered pack's manifests, that is
//! locked by another process, that has hard-linked or symlinked output files, that has an
//! unsettled SQLite WAL or rollback journal, whose database lacks any required grass-bake table
//! or column, whose land cache does not match, or whose bake produces zero cells. Every refusal
//! names its reason.

use crate::{
    cache::{CONVERTER_SCHEMA_VERSION, ConversionManifest, hash_file},
    esm::{
        cell_cache::validate_cell_cache,
        grass_cache::{GrassBakeReport, validate_grass_cache, write_grass_cache},
    },
    pack_clone::{CloneFacts, check_clone, lock_for_derive, require_private_output},
};
use color_eyre::{
    Result,
    eyre::{WrapErr, ensure},
};
use rkyv::rancor::Error as RkyvError;
use rusqlite::{Connection, OpenFlags};
use shared::asset_lock::AssetLock;
use std::{
    collections::BTreeSet,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::Instant,
};

/// Name of the grass cache that the engine reads from the asset directory.
pub const GRASS_CACHE_FILE: &str = "grass_cache.rkyv";
/// Name of the preserved terrain cache that feeds the grass bake.
pub const PRESERVED_LAND_CACHE_FILE: &str = "cell_cache_preserved.rkyv";
/// Name of the receipt written beside the cache.
pub const RECEIPT_FILE: &str = "grass-overlay-receipt.json";
/// Receipt format name, so a reader can recognise the file.
pub const RECEIPT_FORMAT: &str = "grass-overlay-receipt/1";

/// Inputs of `derive-grass`.
#[derive(Debug, Clone)]
pub struct DeriveGrassOptions {
    /// The writable clone (or copy) of a registered pack that receives the overlay.
    pub target: PathBuf,
    /// `packs.json` of the shared storage. The command only reads it.
    pub registry: PathBuf,
    /// Registered pack that `target` must be a clone of.
    pub clone_of: String,
    /// Replace an existing `grass_cache.rkyv` and receipt in the target.
    pub force: bool,
    /// Git head of the converter build, recorded in the receipt. The caller supplies it.
    pub converter_head: Option<String>,
    /// The command line as the caller ran it, recorded in the receipt.
    pub command: Vec<String>,
}

/// What a successful run produced.
#[derive(Debug)]
pub struct DeriveGrassReport {
    pub cache: PathBuf,
    pub receipt: PathBuf,
    pub bytes_added: u64,
    pub elapsed_ms: u128,
    pub bake: GrassBakeReport,
}

/// Tables and columns the grass bake requires for parity with normal conversion.
///
/// Only `landscape_texture_grasses.ordinal` stays optional because `links::read_links` recovers
/// exact `LTEX` `GNAM` order from `records.data` when that column is absent. Every other table
/// and column used by `write_grass_cache` is required here so missing schema data is refused
/// instead of silently filled with defaults.
const REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    (
        "grass_types",
        &[
            "id",
            "model_path",
            "density",
            "min_slope",
            "max_slope",
            "units_from_water",
            "water_comparison",
            "position_range",
            "height_range",
            "color_range",
            "wave_period",
            "flags",
        ],
    ),
    (
        "cells",
        &["id", "worldspace_id", "grid_x", "grid_y", "flags"],
    ),
    (
        "references",
        &[
            "id",
            "base_form_id",
            "worldspace_id",
            "cell_id",
            "is_exterior",
            "pos_x",
            "pos_y",
            "pos_z",
            "rot_x",
            "rot_y",
            "rot_z",
            "scale",
            "header_flags",
            "enable_parent_id",
            "enable_parent_flags",
        ],
    ),
    (
        "statics",
        &[
            "id",
            "model_path",
            "flags",
            "bounds_valid",
            "bounds_min_x",
            "bounds_min_y",
            "bounds_min_z",
            "bounds_max_x",
            "bounds_max_y",
            "bounds_max_z",
        ],
    ),
    (
        "records",
        &["form_id", "record_type", "cell_id", "data", "load_order"],
    ),
    ("landscape_textures", &["id", "texture_set_id"]),
    ("texture_sets", &["id"]),
    ("landscape_texture_grasses", &["ltex_id", "gras_id"]),
    (
        "base_texture_swaps",
        &["base_id", "position", "shape_index", "disposition"],
    ),
    (
        "inhouse_terrain_source_order",
        &["form_id", "source_record_offset"],
    ),
];

/// Derive the grass cache into `options.target`. See the module documentation for the rules.
pub fn run(options: &DeriveGrassOptions) -> Result<DeriveGrassReport> {
    run_with_hooks(
        options,
        |connection, target, terrain, staged_cache| {
            write_grass_cache(connection, target, terrain, None, staged_cache)
        },
        hash_file,
        |source, destination| {
            fs::rename(source, destination)
                .wrap_err_with(|| format!("cannot install {}", destination.display()))
        },
    )
}

fn run_with_hooks(
    options: &DeriveGrassOptions,
    bake_fn: impl FnOnce(&Connection, &Path, &Path, &Path) -> Result<GrassBakeReport>,
    hash_cache_fn: impl FnOnce(&Path) -> Result<String>,
    install_fn: impl FnMut(&Path, &Path) -> Result<()>,
) -> Result<DeriveGrassReport> {
    let started = Instant::now();
    let (pack, _lock) = check_target(options)?;
    let target = &pack.clone.target;
    let database = target.join("skyrim_world.db");
    let terrain = target.join(PRESERVED_LAND_CACHE_FILE);
    require_settled_database(&database)?;
    let connection = open_database_read_only(&database)?;
    let land = check_world_inputs(&connection, &terrain, pack.land_cache_proof.as_ref())?;

    let protected = protected_files(target)?;
    let before = top_level_names(target)?;
    let staging = tempfile::Builder::new()
        .prefix(".grass-derive-")
        .tempdir_in(target)
        .wrap_err("failed to create a staging folder inside the clone")?;
    let staging_name = staging
        .path()
        .file_name()
        .ok_or_else(|| color_eyre::eyre::eyre!("staging folder has no name"))?
        .to_string_lossy()
        .into_owned();
    let staged_new = staging.path().join("new");
    fs::create_dir(&staged_new).wrap_err("failed to prepare staged grass output folder")?;
    let staged_cache = staged_new.join(GRASS_CACHE_FILE);
    let staged_receipt = staged_new.join(RECEIPT_FILE);

    let bake = bake_fn(&connection, target, &terrain, &staged_cache)
        .wrap_err("grass bake failed; the clone was not modified")?;
    let (cache_bytes, cache_facts) = verify_after_bake(
        target,
        &staged_cache,
        &staging_name,
        &before,
        &protected,
        &bake,
    )?;
    let cache_sha256 =
        hash_cache_fn(&staged_cache).wrap_err("failed to hash the staged grass cache")?;

    let elapsed_ms = started.elapsed().as_millis();
    let document = receipt_document(
        options,
        &pack,
        &land,
        &bake,
        cache_bytes,
        cache_facts,
        &cache_sha256,
        elapsed_ms,
    );
    let text = serde_json::to_string_pretty(&document)? + "\n";
    let mut receipt_file =
        fs::File::create(&staged_receipt).wrap_err("failed to stage the overlay receipt")?;
    receipt_file
        .write_all(text.as_bytes())
        .wrap_err("failed to stage the overlay receipt")?;
    receipt_file
        .sync_all()
        .wrap_err("failed to sync the staged overlay receipt")?;
    drop(receipt_file);

    // The registered manifests are untouched by this command; prove it before publishing.
    for (file, expected) in &pack.clone.manifests {
        ensure!(
            &hash_file(&target.join(file))? == expected,
            "the derive changed {file}, which it must not touch"
        );
    }

    publish_staged(target, staging, &staged_new, install_fn)?;
    let receipt_bytes = u64::try_from(text.len())
        .wrap_err("receipt length exceeds 64-bit file size representation")?;
    Ok(DeriveGrassReport {
        cache: target.join(GRASS_CACHE_FILE),
        receipt: target.join(RECEIPT_FILE),
        bytes_added: cache_bytes + receipt_bytes,
        elapsed_ms,
        bake,
    })
}

/// Copy any existing cache and receipt into private backups (keeping the public files live and
/// `nlink == 1`), replace each with an atomic rename, and roll back with rename if either install
/// fails.
fn publish_staged(
    target: &Path,
    staging: tempfile::TempDir,
    staged_new: &Path,
    mut install_fn: impl FnMut(&Path, &Path) -> Result<()>,
) -> Result<()> {
    for name in [GRASS_CACHE_FILE, RECEIPT_FILE] {
        require_private_output(target, Path::new(name))?;
    }
    let backup = staging.path().join("previous");
    fs::create_dir(&backup).wrap_err("failed to prepare grass backup folder")?;
    let mut moved: Vec<(&str, bool, bool)> = Vec::new();
    let result = (|| -> Result<()> {
        for name in [GRASS_CACHE_FILE, RECEIPT_FILE] {
            let destination = target.join(name);
            let saved = backup.join(name);
            // Copy (never hard-link or rename away) any prior file so the live file remains
            // readable with `nlink == 1` until `install_fn` replaces it atomically.
            let had_previous = match fs::copy(&destination, &saved) {
                Ok(_) => true,
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(error) => {
                    return Err(error)
                        .wrap_err_with(|| format!("cannot back up {}", destination.display()));
                }
            };
            moved.push((name, had_previous, false));
            install_fn(&staged_new.join(name), &destination)?;
            if let Some((_, _, installed)) = moved.last_mut() {
                *installed = true;
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut failures = Vec::new();
        for (name, had_previous, installed) in moved.into_iter().rev() {
            let destination = target.join(name);
            let restore = restore_entry(&backup.join(name), &destination, had_previous, installed);
            if let Err(restore_error) = restore {
                failures.push(format!("{}: {restore_error}", destination.display()));
            }
        }
        if !failures.is_empty() {
            let retained = staging.keep();
            return Err(error.wrap_err(format!(
                "grass overlay rollback failed ({}); backups remain in {}",
                failures.join(", "),
                retained.display(),
            )));
        }
        if let Err(close_error) = staging.close() {
            eprintln!("Warning: could not remove grass derive staging files: {close_error}");
        }
        return Err(error.wrap_err("publishing the grass overlay failed; the clone was restored"));
    }
    if let Err(close_error) = staging.close() {
        eprintln!("Warning: could not remove grass derive staging files: {close_error}");
    }
    Ok(())
}

fn restore_entry(
    backup: &Path,
    destination: &Path,
    had_previous: bool,
    installed: bool,
) -> std::io::Result<()> {
    if had_previous {
        if installed {
            // `fs::rename` atomically replaces an existing file on Unix and Windows.
            fs::rename(backup, destination)
        } else {
            // The prior file was copied, never removed, so `destination` still holds it.
            Ok(())
        }
    } else if installed {
        fs::remove_file(destination)
    } else {
        Ok(())
    }
}

/// Check the clone after the bake: the protected files are unchanged, the staging folder is the
/// only new top-level entry, the staged cache validates, and the bake produced at least one cell.
/// Returns its size and a summary.
fn verify_after_bake(
    target: &Path,
    staged_cache: &Path,
    staging_name: &str,
    before: &BTreeSet<String>,
    protected: &[(PathBuf, u64, std::time::SystemTime)],
    bake: &GrassBakeReport,
) -> Result<(u64, serde_json::Value)> {
    ensure_unchanged(protected)?;
    let after = top_level_names(target)?;
    let added: BTreeSet<_> = after.difference(before).cloned().collect();
    let allowed: BTreeSet<_> = [staging_name.to_owned()].into();
    ensure!(
        added.is_subset(&allowed),
        "the bake changed the clone beyond {GRASS_CACHE_FILE}: new entries {added:?}"
    );
    let map = validate_grass_cache(staged_cache).wrap_err("the new grass cache is invalid")?;
    let archived = rkyv::access::<shared::grass::ArchivedGrassCache, RkyvError>(&map)?;
    ensure!(
        bake.baked_cells > 0 && !archived.cells.is_empty(),
        "refused: grass bake produced 0 cells (skipped {} cells, warnings: {:?}); refusing to publish an empty cache",
        bake.skipped_cells,
        bake.warnings()
    );
    let facts = serde_json::json!({
        "version": archived.version.to_native(),
        "types": archived.types.len(),
        "cells": archived.cells.len(),
    });
    Ok((fs::metadata(staged_cache)?.len(), facts))
}

/// Manifest-recorded size and SHA-256 for `cell_cache_preserved.rkyv`, when present.
struct RecordedFileProof {
    output_size: u64,
    output_hash: String,
}

/// Facts about the registered pack that the target copies, recorded in the receipt.
struct PackFacts {
    clone: CloneFacts,
    schema_version: u32,
    manifest_lists_grass_cache: bool,
    land_cache_proof: Option<RecordedFileProof>,
    nif_configuration_hash: Option<String>,
}

/// Facts about the land and world inputs, recorded in the receipt.
struct LandFacts {
    world_database_schema: u32,
    terrain_cells: usize,
    terrain_cells_in_database: usize,
    land_cache_sha256: String,
    land_cache_verified_against_manifest: bool,
    grass_types: i64,
    landscape_textures: i64,
    texture_sets: i64,
    bounded_statics: i64,
    exterior_references: i64,
    land_records: i64,
}

/// Refuse a target that is not an exact clone of the named registered pack, that is a registered
/// pack, that is locked, or that lacks the inputs needed to bake grass.
fn check_target(options: &DeriveGrassOptions) -> Result<(PackFacts, AssetLock)> {
    let clone = check_clone(&options.registry, &options.clone_of, &options.target)?;
    let lock = lock_for_derive(&clone.target)?;
    for name in [GRASS_CACHE_FILE, RECEIPT_FILE] {
        require_private_output(&clone.target, Path::new(name))?;
    }

    // Read `conversion-manifest.json` directly instead of `ConversionManifest::load`, which clears
    // `complete` and drops `derived/grass-cache` on schema-28 metadata-rebuilt packs that retained
    // meshes from an earlier schema.
    let manifest_path = clone.target.join("conversion-manifest.json");
    let manifest_bytes = fs::read(&manifest_path)
        .wrap_err("refused: the target conversion manifest cannot be read")?;
    let manifest: ConversionManifest = serde_json::from_slice(&manifest_bytes)
        .wrap_err("refused: the target conversion manifest is not valid")?;
    ensure!(
        manifest.schema_version == CONVERTER_SCHEMA_VERSION,
        "refused: the target manifest has schema {}, this converter writes schema {CONVERTER_SCHEMA_VERSION}",
        manifest.schema_version
    );
    ensure!(
        manifest.complete,
        "refused: the target conversion manifest is not complete"
    );
    ensure!(
        manifest.failures.is_empty(),
        "refused: the target conversion manifest records {} failed assets",
        manifest.failures.len()
    );
    for name in ["skyrim_world.db", PRESERVED_LAND_CACHE_FILE] {
        ensure!(
            clone.target.join(name).is_file(),
            "refused: the target has no {name}, which the grass bake needs"
        );
    }
    for name in [GRASS_CACHE_FILE, RECEIPT_FILE] {
        let existing = match fs::symlink_metadata(clone.target.join(name)) {
            Ok(_) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) => {
                return Err(error).wrap_err_with(|| {
                    format!(
                        "refused: cannot inspect {}",
                        clone.target.join(name).display()
                    )
                });
            }
        };
        ensure!(
            options.force || !existing,
            "refused: the target already has {name}; pass --force to overwrite it"
        );
    }
    let manifest_lists_grass_cache = manifest.entries.contains_key("derived/grass-cache")
        || manifest
            .entries
            .values()
            .any(|entry| entry.output == GRASS_CACHE_FILE);
    let land_cache_proof = recorded_land_cache_proof(&manifest);
    Ok((
        PackFacts {
            clone,
            schema_version: manifest.schema_version,
            manifest_lists_grass_cache,
            land_cache_proof,
            nif_configuration_hash: manifest.asset_configuration_hashes.get("nif").cloned(),
        },
        lock,
    ))
}

/// Find a manifest-recorded size and hash for `cell_cache_preserved.rkyv`, if one exists.
fn recorded_land_cache_proof(manifest: &ConversionManifest) -> Option<RecordedFileProof> {
    if let Some(entry) = manifest
        .entries
        .values()
        .find(|entry| entry.output == PRESERVED_LAND_CACHE_FILE)
    {
        return Some(RecordedFileProof {
            output_size: entry.output_size,
            output_hash: entry.output_hash.clone(),
        });
    }
    manifest
        .derived_outputs
        .get(PRESERVED_LAND_CACHE_FILE)
        .map(|entry| RecordedFileProof {
            output_size: entry.output_size,
            output_hash: entry.output_hash.clone(),
        })
}

/// Refuse a database that still has an active SQLite WAL or rollback journal. Opening with
/// `?immutable=1` skips recovery, so an unsettled database would silently read stale pages.
fn require_settled_database(database: &Path) -> Result<()> {
    for (suffix, name) in [("-wal", "WAL"), ("-journal", "rollback journal")] {
        let mut sidecar = database.as_os_str().to_owned();
        sidecar.push(suffix);
        let sidecar_path = Path::new(&sidecar);
        match fs::symlink_metadata(sidecar_path) {
            Ok(metadata) => ensure!(
                metadata.is_file() && metadata.len() == 0,
                "refused: {} has an unsettled {name} ({}); settle the database before deriving grass",
                database.display(),
                sidecar_path.display()
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).wrap_err_with(|| {
                    format!("refused: cannot inspect {}", sidecar_path.display())
                });
            }
        }
    }
    Ok(())
}

/// Build an immutable SQLite `file:` URI for `path`, percent-encoding URI delimiters and
/// non-ASCII UTF-8 bytes so paths outside ASCII stay intact.
fn read_only_database_uri(path: &Path) -> Result<String> {
    let text = path
        .to_str()
        .ok_or_else(|| color_eyre::eyre::eyre!("refused: database path is not UTF-8"))?;
    Ok(format_database_uri(text, cfg!(windows)))
}

fn format_database_uri(text: &str, windows_paths: bool) -> String {
    let mut uri = String::from("file:");
    let body = if windows_paths {
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            uri.push_str("//");
            unc
        } else if let Some(stripped) = text.strip_prefix(r"\\?\") {
            if stripped.as_bytes().get(1) == Some(&b':') {
                uri.push_str("///");
            }
            stripped
        } else if let Some(unc) = text.strip_prefix(r"\\") {
            uri.push_str("//");
            unc
        } else {
            if text.as_bytes().get(1) == Some(&b':') {
                uri.push_str("///");
            }
            text
        }
    } else {
        text
    };
    for byte in body.bytes() {
        let byte = if windows_paths && byte == b'\\' {
            b'/'
        } else {
            byte
        };
        match byte {
            b'%' | b'?' | b'#' | b' ' | 0x00..=0x1F | 0x7F..=0xFF => {
                uri.push_str(&format!("%{byte:02X}"));
            }
            _ => uri.push(char::from(byte)),
        }
    }
    uri.push_str("?immutable=1");
    uri
}

/// Open the database without any chance to write, or to create `-wal`, `-shm` or journal files.
fn open_database_read_only(path: &Path) -> Result<Connection> {
    let uri = read_only_database_uri(path)?;
    Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .wrap_err_with(|| format!("refused: cannot open {} read-only", path.display()))
}

/// Refuse a database or land cache that cannot feed the grass bake. Each failure names its cause.
fn check_world_inputs(
    connection: &Connection,
    terrain: &Path,
    land_cache_proof: Option<&RecordedFileProof>,
) -> Result<LandFacts> {
    let world_database_schema: u32 = connection
        .query_row("SELECT version FROM schema_info LIMIT 1", [], |row| {
            row.get(0)
        })
        .wrap_err("refused: the world database has no schema_info version")?;
    ensure!(
        shared::supports_runtime_world_database_schema(world_database_schema),
        "refused: world database schema {world_database_schema} is outside the runtime range {} to {}",
        shared::MIN_RUNTIME_WORLD_DATABASE_SCHEMA_VERSION,
        shared::WORLD_DATABASE_SCHEMA_VERSION
    );
    for (table, columns) in REQUIRED_COLUMNS {
        let mut statement = connection.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let present: BTreeSet<String> = statement
            .query_map([table], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        ensure!(
            !present.is_empty(),
            "refused: the world database has no `{table}` table, which the grass bake needs; this pack needs a metadata rebuild (--reuse-assets)"
        );
        let missing: Vec<_> = columns
            .iter()
            .filter(|column| !present.contains(**column))
            .collect();
        ensure!(
            missing.is_empty(),
            "refused: world database table `{table}` lacks columns {missing:?}, which the grass bake needs; this pack needs a metadata rebuild (--reuse-assets)"
        );
    }
    let count = |sql: &str| -> Result<i64> { Ok(connection.query_row(sql, [], |row| row.get(0))?) };
    let grass_types = count(
        "SELECT count(*) FROM grass_types WHERE model_path IS NOT NULL AND model_path <> ''",
    )?;
    ensure!(
        grass_types > 0,
        "refused: the world database has no grass type with a model, so no grass can be placed"
    );
    let landscape_textures = count("SELECT count(*) FROM landscape_textures")?;
    ensure!(
        landscape_textures > 0,
        "refused: the world database has no landscape_textures rows"
    );
    let texture_sets = count("SELECT count(*) FROM texture_sets")?;
    ensure!(
        texture_sets > 0,
        "refused: the world database has no texture_sets rows"
    );
    let links = count("SELECT count(*) FROM landscape_texture_grasses")?;
    ensure!(
        links > 0,
        "refused: the world database has no landscape texture to grass links"
    );
    let bounded_statics = count("SELECT count(*) FROM statics WHERE bounds_valid = 1")?;
    ensure!(
        bounded_statics > 0,
        "refused: the world database has no statics with validated bounds (bounds_valid = 1)"
    );
    let exterior_references = count("SELECT count(*) FROM \"references\" WHERE is_exterior=1")?;
    ensure!(
        exterior_references > 0,
        "refused: the world database has no exterior references"
    );
    let land_records = count("SELECT count(*) FROM records WHERE record_type='LAND'")?;
    ensure!(
        land_records > 0,
        "refused: the world database has no LAND records"
    );

    let land_cache_sha256 = hash_file(terrain).wrap_err_with(|| {
        format!(
            "refused: cannot read land input {} for hashing",
            terrain.display()
        )
    })?;
    let land_cache_verified_against_manifest = if let Some(proof) = land_cache_proof {
        let actual_size = fs::metadata(terrain)?.len();
        ensure!(
            actual_size == proof.output_size,
            "refused: {PRESERVED_LAND_CACHE_FILE} size {actual_size} differs from conversion-manifest.json ({})",
            proof.output_size
        );
        ensure!(
            land_cache_sha256 == proof.output_hash,
            "refused: {PRESERVED_LAND_CACHE_FILE} hash {land_cache_sha256} differs from conversion-manifest.json ({})",
            proof.output_hash
        );
        true
    } else {
        false
    };

    let map = validate_cell_cache(terrain).wrap_err_with(|| {
        format!(
            "refused: land input {} is not a valid cell cache",
            terrain.display()
        )
    })?;
    let cache = rkyv::access::<shared::ArchivedCellCache, RkyvError>(&map)
        .wrap_err("refused: the land cache cannot be read")?;
    let terrain_cells = cache.cells.len();
    ensure!(terrain_cells > 0, "refused: the land cache has no cells");
    let known: BTreeSet<u32> = {
        let mut statement = connection.prepare(
            "SELECT id FROM cells WHERE worldspace_id IS NOT NULL AND grid_x IS NOT NULL AND grid_y IS NOT NULL AND (flags & 1)=0",
        )?;
        statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    let terrain_cells_in_database = cache
        .cells
        .iter()
        .filter(|land| known.contains(&land.cell_id.to_native()))
        .count();
    ensure!(
        terrain_cells_in_database > 0,
        "refused: none of the {terrain_cells} land cache cells has an exterior cell row in the world database, so the land cache does not belong to this database"
    );
    // A small mismatch is normal (interior or unplaced land). A large one means the files differ.
    ensure!(
        terrain_cells_in_database * 10 >= terrain_cells * 9,
        "refused: only {terrain_cells_in_database} of {terrain_cells} land cache cells have an exterior cell row in the world database; the land cache and database do not match"
    );
    Ok(LandFacts {
        world_database_schema,
        terrain_cells,
        terrain_cells_in_database,
        land_cache_sha256,
        land_cache_verified_against_manifest,
        grass_types,
        landscape_textures,
        texture_sets,
        bounded_statics,
        exterior_references,
        land_records,
    })
}

/// Files that the bake itself must leave as they are: length and modification time before and
/// after the staged bake. Includes any prior grass cache and receipt because replacement happens
/// only in `publish_staged`.
fn protected_files(target: &Path) -> Result<Vec<(PathBuf, u64, std::time::SystemTime)>> {
    let mut files = Vec::new();
    for name in [
        "skyrim_world.db",
        PRESERVED_LAND_CACHE_FILE,
        "conversion-manifest.json",
        "integration-report.json",
        GRASS_CACHE_FILE,
        RECEIPT_FILE,
    ] {
        let path = target.join(name);
        match fs::metadata(&path) {
            Ok(metadata) => files.push((path, metadata.len(), metadata.modified()?)),
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).wrap_err_with(|| format!("cannot inspect {}", path.display()));
            }
        }
    }
    Ok(files)
}

fn ensure_unchanged(files: &[(PathBuf, u64, std::time::SystemTime)]) -> Result<()> {
    for (path, length, modified) in files {
        let now = fs::metadata(path)
            .wrap_err_with(|| format!("{} vanished during the bake", path.display()))?;
        ensure!(
            now.len() == *length && now.modified()? == *modified,
            "{} changed during the bake",
            path.display()
        );
    }
    Ok(())
}

fn top_level_names(target: &Path) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(target)? {
        names.insert(entry?.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

#[allow(clippy::too_many_arguments)]
fn receipt_document(
    options: &DeriveGrassOptions,
    pack: &PackFacts,
    land: &LandFacts,
    bake: &GrassBakeReport,
    cache_bytes: u64,
    cache_facts: serde_json::Value,
    cache_sha256: &str,
    elapsed_ms: u128,
) -> serde_json::Value {
    let manifest_note = if pack.manifest_lists_grass_cache {
        "conversion-manifest.json is not changed; its existing derived/grass-cache entry still describes the base pack's previous grass_cache.rkyv, so converter check can report a size or hash mismatch on grass_cache.rkyv."
    } else {
        "conversion-manifest.json is not changed and does not list grass_cache.rkyv."
    };
    let land_cache_note = if land.land_cache_verified_against_manifest {
        "cell_cache_preserved.rkyv matched the size and hash recorded in conversion-manifest.json."
    } else {
        "conversion-manifest.json does not record cell_cache_preserved.rkyv; derive-grass trusted the clone's validated land cache and recorded its SHA-256 in inputs."
    };
    serde_json::json!({
        "format": RECEIPT_FORMAT,
        "command": options.command,
        "converter_head": options.converter_head,
        "converter_crate_version": env!("CARGO_PKG_VERSION"),
        "converter_schema": CONVERTER_SCHEMA_VERSION,
        "grass_cache_format": shared::grass::GRASS_CACHE_VERSION,
        "elapsed_ms": elapsed_ms,
        "clone_of": {
            "name": pack.clone.name,
            "manifests": pack.clone.manifests,
            "manifest_schema": pack.schema_version,
            "manifest_lists_grass_cache": pack.manifest_lists_grass_cache,
            "nif_asset_configuration_hash": pack.nif_configuration_hash,
        },
        "game_data_read": false,
        "inputs": {
            "world_database_schema": land.world_database_schema,
            "terrain_cells": land.terrain_cells,
            "terrain_cells_in_database": land.terrain_cells_in_database,
            "cell_cache_preserved_sha256": land.land_cache_sha256,
            "land_cache_verified_against_manifest": land.land_cache_verified_against_manifest,
            "grass_types_with_model": land.grass_types,
            "landscape_textures": land.landscape_textures,
            "texture_sets": land.texture_sets,
            "bounded_statics": land.bounded_statics,
            "exterior_references": land.exterior_references,
            "land_records": land.land_records,
        },
        "grass_cache": {
            "file": GRASS_CACHE_FILE,
            "bytes": cache_bytes,
            "sha256": cache_sha256,
            "contents": cache_facts,
        },
        "bake": {
            "baked_cells": bake.baked_cells,
            "reused_cells": bake.reused_cells,
            "skipped_cells": bake.skipped_cells,
            "skipped_rules": bake.skipped_rules,
            "modelless_rules": bake.modelless_rules,
            "skipped_texture_lists": bake.skipped_texture_lists,
            "omitted_selection_items": bake.omitted_selection_items,
            "unbounded_references": bake.unbounded_references,
            "skipped_obstruction_models": bake.skipped_obstruction_models,
            "expanded_sampling_cells": bake.expanded_sampling_cells,
            "expanded_sampling_quadrants": bake.expanded_sampling_quadrants,
            "initially_hidden_references": bake.initially_hidden_references,
            "unresolved_enable_references": bake.unresolved_enable_references,
            "notices": bake.notices(),
            "warnings": bake.warnings(),
        },
        "scope": [
            "Re-bakes grass placement inputs from the pack's existing world database, land cache and models. It does not yet include mods added after conversion or MudCrab-native mods.",
            "The clone keeps the base pack's models and textures unchanged.",
            land_cache_note,
            manifest_note,
            "This is a derived overlay. It is not a conversion and it is not a registered pack.",
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CacheEntry;
    use std::collections::HashMap;

    /// Build a registered pack, an exact clone of it, and a registry that names the pack `base`.
    /// The clone files are copies, so they are different inodes from the registered files.
    fn fixture() -> (tempfile::TempDir, DeriveGrassOptions) {
        let root = tempfile::tempdir().unwrap();
        let registered = root.path().join("registered");
        let clone = root.path().join("clone");
        fs::create_dir_all(&registered).unwrap();
        fs::create_dir_all(&clone).unwrap();
        let manifest = ConversionManifest {
            schema_version: CONVERTER_SCHEMA_VERSION,
            complete: true,
            ..Default::default()
        };
        manifest
            .save(&registered.join("conversion-manifest.json"))
            .unwrap();
        fs::write(registered.join("integration-report.json"), b"report\n").unwrap();
        for name in ["conversion-manifest.json", "integration-report.json"] {
            fs::copy(registered.join(name), clone.join(name)).unwrap();
        }
        fs::write(clone.join("skyrim_world.db"), b"").unwrap();
        fs::write(clone.join(PRESERVED_LAND_CACHE_FILE), b"").unwrap();
        let registry = root.path().join("packs.json");
        record_hashes(&registry, &registered, &registered);
        let options = DeriveGrassOptions {
            target: clone,
            registry,
            clone_of: "base".to_string(),
            force: false,
            converter_head: None,
            command: Vec::new(),
        };
        (root, options)
    }

    /// Build a complete small fixture pack that `run()` can bake end to end.
    fn runnable_fixture(
        clone_dir_name: &str,
        manifest_lists_grass_cache: bool,
    ) -> (tempfile::TempDir, PathBuf, DeriveGrassOptions) {
        let root = tempfile::tempdir().unwrap();
        let registered = root.path().join("registered");
        let clone = root.path().join(clone_dir_name);
        fs::create_dir_all(&registered).unwrap();
        fs::create_dir_all(&clone).unwrap();

        let mut manifest = ConversionManifest {
            schema_version: CONVERTER_SCHEMA_VERSION,
            complete: true,
            ..Default::default()
        };
        if manifest_lists_grass_cache {
            manifest.entries.insert(
                "derived/grass-cache".to_string(),
                CacheEntry {
                    source_hash: format!("grass-producer:{}", shared::grass::GRASS_CACHE_VERSION),
                    output: GRASS_CACHE_FILE.to_string(),
                    output_size: 42,
                    output_hash: "0".repeat(64),
                },
            );
        }
        manifest
            .save(&registered.join("conversion-manifest.json"))
            .unwrap();
        fs::write(
            registered.join("integration-report.json"),
            b"{\"passed\":true}\n",
        )
        .unwrap();

        populate_world_pack(&registered);
        copy_dir_recursive(&registered, &clone);

        let registry = root.path().join("packs.json");
        record_hashes(&registry, &registered, &registered);
        let options = DeriveGrassOptions {
            target: clone,
            registry,
            clone_of: "base".to_string(),
            force: false,
            converter_head: Some("deadbeef".to_string()),
            command: vec![
                "converter".to_string(),
                "derive-grass".to_string(),
                clone_dir_name.to_string(),
            ],
        };
        (root, registered, options)
    }

    /// Populate a small valid world database, preserved cell cache, and converted blocker GLB.
    fn populate_world_pack(pack_dir: &Path) {
        use crate::esm::records::RawRecord;
        let nif = dummy_content::nif::static_shape(&dummy_content::nif::StaticShape {
            name: "GrassBlocker",
            positions: &[
                [-64.0, -64.0, 0.0],
                [64.0, -64.0, 0.0],
                [64.0, 64.0, 0.0],
                [-64.0, 64.0, 0.0],
            ],
            normals: &[[0.0, 0.0, 1.0]; 4],
            uvs: &[[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]],
            indices: &[[0, 1, 2], [0, 2, 3]],
            diffuse: "textures/generated_color.dds",
            normal_texture: "textures/generated_normal.dds",
        })
        .unwrap();
        let nif_path = pack_dir.join(".tmp-blocker.nif");
        fs::write(&nif_path, nif).unwrap();
        let blocker_glb = pack_dir.join("meshes/blocker.glb");
        crate::mesh::MeshConverter::convert_nif_to_glb(&nif_path, &blocker_glb).unwrap();
        fs::remove_file(&nif_path).unwrap();

        let mut btxt = 30u32.to_le_bytes().to_vec();
        btxt.extend([0, 0, 0, 0]);
        let land_subs = vec![
            (b"VHGT".to_vec(), crate::esm::cell_cache::flat_test_vhgt()),
            (b"BTXT".to_vec(), btxt),
        ];
        let land_blob = crate::esm::extractors::serialize_subrecords(&land_subs);
        let db_path = pack_dir.join("skyrim_world.db");
        let connection = Connection::open(&db_path).unwrap();
        crate::esm::exporter::create_tables(&connection).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS base_texture_swaps (
                     base_id INTEGER NOT NULL,
                     position INTEGER NOT NULL,
                     shape_name TEXT NOT NULL,
                     shape_index INTEGER,
                     texture_set_id INTEGER,
                     disposition TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS inhouse_terrain_source_order (
                     form_id INTEGER PRIMARY KEY,
                     source_record_offset INTEGER NOT NULL
                 );
                 INSERT INTO cells(id,worldspace_id,grid_x,grid_y,flags)
                     VALUES (10,1,0,0,0), (11,1,1,0,0);
                 INSERT INTO grass_types(id,model_path,density,min_slope,max_slope,units_from_water,water_comparison,position_range,height_range,color_range,wave_period,flags,load_order)
                     VALUES (21,'meshes/grass.glb',50,0,60,0,0,4,0.2,0.1,1.2,1,0);
                 INSERT INTO texture_sets(id) VALUES (2);
                 INSERT INTO landscape_textures(id,texture_set_id) VALUES (30,2);
                 INSERT INTO landscape_texture_grasses(ltex_id,gras_id) VALUES (30,21);
                 INSERT INTO records(form_id,record_type,cell_id,load_order,data)
                     VALUES (21,'GRAS',NULL,0,x'0102'),
                            (30,'LTEX',NULL,0,x'0506'),
                            (40,'STAT',NULL,0,x'00');
                 INSERT INTO statics(id,model_path,flags,bounds_min_x,bounds_min_y,bounds_min_z,bounds_max_x,bounds_max_y,bounds_max_z,bounds_valid)
                     VALUES (40,'meshes/blocker.glb',0,-64,-64,-16,64,64,16,1);
                 INSERT INTO \"references\"(id,cell_id,worldspace_id,base_form_id,is_exterior,pos_x,pos_y,pos_z,rot_x,rot_y,rot_z,scale,header_flags,enable_parent_id,enable_parent_flags)
                     VALUES (50,10,1,40,1,2048,2048,0,0,0,0,1,0,NULL,0);",
            )
            .unwrap();
        for (form_id, cell_id) in [(100u32, 10u32), (101, 11)] {
            connection
                .execute(
                    "INSERT INTO records(form_id,record_type,cell_id,load_order,data) VALUES (?1,'LAND',?2,0,?3)",
                    rusqlite::params![form_id, cell_id, &land_blob],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO inhouse_terrain_source_order(form_id,source_record_offset) VALUES (?1,?2)",
                    rusqlite::params![form_id, form_id],
                )
                .unwrap();
        }
        drop(connection);

        let records: HashMap<u32, RawRecord> = [(100u32, 10u32), (101, 11)]
            .into_iter()
            .map(|(id, cell)| {
                (
                    id,
                    RawRecord {
                        form_id: id,
                        record_type: *b"LAND",
                        flags: 0,
                        subrecords: land_subs.clone(),
                        cell_form_id: Some(cell),
                        worldspace_form_id: Some(1),
                        load_order: 0,
                    },
                )
            })
            .collect();
        crate::esm::cell_cache::write_cell_cache(
            &records,
            &pack_dir.join(PRESERVED_LAND_CACHE_FILE),
        )
        .unwrap();
    }

    fn copy_dir_recursive(source: &Path, destination: &Path) {
        fs::create_dir_all(destination).unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let from = entry.path();
            let to = destination.join(entry.file_name());
            if from.is_dir() {
                copy_dir_recursive(&from, &to);
            } else {
                fs::copy(&from, &to).unwrap();
            }
        }
    }

    /// Write a one-entry registry: `base` lives at `registered`, and its recorded manifest
    /// hashes are those of the files in `hashes_from`.
    fn record_hashes(registry: &Path, registered: &Path, hashes_from: &Path) {
        let manifests = serde_json::json!({
            "conversion-manifest.json": hash_file(&hashes_from.join("conversion-manifest.json")).unwrap(),
            "integration-report.json": hash_file(&hashes_from.join("integration-report.json")).unwrap(),
        });
        let document = serde_json::json!({
            "base": {"path": registered.display().to_string(), "manifests": manifests}
        });
        fs::write(registry, serde_json::to_vec_pretty(&document).unwrap()).unwrap();
    }

    /// Refusal reason of `check_target`, or a panic when the target was accepted.
    fn refusal(options: &DeriveGrassOptions) -> String {
        match check_target(options) {
            Ok(_) => panic!("check_target accepted a target that it must refuse"),
            Err(error) => format!("{error:#}"),
        }
    }

    /// Refusal reason of `check_world_inputs`, or a panic when the inputs were accepted.
    fn world_refusal(
        connection: &Connection,
        terrain: &Path,
        proof: Option<&RecordedFileProof>,
    ) -> String {
        match check_world_inputs(connection, terrain, proof) {
            Ok(_) => panic!("check_world_inputs accepted inputs that it must refuse"),
            Err(error) => format!("{error:#}"),
        }
    }

    /// An in-memory world database with the current schema and every required table and column.
    fn world_database() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE schema_info(version INTEGER); INSERT INTO schema_info VALUES ({});",
                shared::WORLD_DATABASE_SCHEMA_VERSION
            ))
            .unwrap();
        for (table, columns) in REQUIRED_COLUMNS {
            connection
                .execute_batch(&format!("CREATE TABLE \"{table}\"({})", columns.join(",")))
                .unwrap();
        }
        connection
    }

    /// Populate minimal non-empty rows for all preflight row-count checks except `cells`.
    fn populate_minimal_rows(connection: &Connection) {
        connection
            .execute_batch(
                "INSERT INTO grass_types(id, model_path) VALUES (1, 'x');
                 INSERT INTO texture_sets(id) VALUES (2);
                 INSERT INTO landscape_textures(id, texture_set_id) VALUES (30, 2);
                 INSERT INTO landscape_texture_grasses(ltex_id, gras_id) VALUES (30, 1);
                 INSERT INTO statics(id, model_path, bounds_valid) VALUES (40, 'm', 1);
                 INSERT INTO \"references\"(id, is_exterior) VALUES (1, 1);
                 INSERT INTO records(form_id, record_type, load_order) VALUES (1, 'LAND', 0);",
            )
            .unwrap();
    }

    #[test]
    fn accepts_an_exact_clone() {
        let (_root, options) = fixture();
        let (facts, _lock) = check_target(&options).expect("the exact clone was refused");
        assert_eq!(facts.clone.name, "base");
    }

    #[test]
    fn accepts_complete_metadata_rebuilt_pack_with_older_retained_mesh_schema() {
        let (root, options) = fixture();
        let registered = root.path().join("registered");
        let mut manifest = ConversionManifest {
            schema_version: CONVERTER_SCHEMA_VERSION,
            retained_mesh_schema_version: Some(CONVERTER_SCHEMA_VERSION.saturating_sub(1)),
            complete: true,
            ..Default::default()
        };
        manifest.entries.insert(
            "derived/grass-cache".to_string(),
            CacheEntry {
                source_hash: format!("grass-producer:{}", shared::grass::GRASS_CACHE_VERSION),
                output: GRASS_CACHE_FILE.to_string(),
                output_size: 16,
                output_hash: "a".repeat(64),
            },
        );
        for dir in [&registered, &options.target] {
            manifest
                .save(&dir.join("conversion-manifest.json"))
                .unwrap();
            fs::write(dir.join("metadata-rebuild.json"), b"{\"rebuilt\":true}\n").unwrap();
        }
        record_hashes(&options.registry, &registered, &registered);

        let (facts, _lock) =
            check_target(&options).expect("complete metadata-rebuilt pack was refused");
        assert!(facts.manifest_lists_grass_cache);
    }

    #[test]
    fn manifest_with_recorded_failures_is_refused() {
        let (root, options) = fixture();
        let registered = root.path().join("registered");
        let mut manifest = ConversionManifest {
            schema_version: CONVERTER_SCHEMA_VERSION,
            complete: true,
            ..Default::default()
        };
        manifest
            .failures
            .insert("meshes/broken.nif".to_string(), "parse error".to_string());
        for dir in [&registered, &options.target] {
            manifest
                .save(&dir.join("conversion-manifest.json"))
                .unwrap();
        }
        record_hashes(&options.registry, &registered, &registered);

        let error = refusal(&options);
        assert!(error.contains("failed assets"), "{error}");
    }

    #[test]
    fn unknown_pack_name() {
        let (_root, mut options) = fixture();
        options.clone_of = "nope".to_string();
        assert!(refusal(&options).contains("is not a registered pack"));
    }

    #[test]
    fn target_is_the_registered_pack() {
        let (root, mut options) = fixture();
        options.target = root.path().join("registered");
        assert!(refusal(&options).contains("is the registered pack"));
    }

    #[test]
    fn target_inside_the_registered_pack() {
        let (root, mut options) = fixture();
        let inner = root.path().join("registered").join("inner");
        fs::create_dir_all(&inner).unwrap();
        options.target = inner;
        assert!(refusal(&options).contains("is inside the registered pack"));
    }

    #[test]
    fn target_contains_the_registered_pack() {
        let (_root, options) = fixture();
        let nested = options.target.join("nested-pack");
        fs::create_dir_all(&nested).unwrap();
        record_hashes(&options.registry, &nested, &options.target);
        assert!(refusal(&options).contains("contains the registered pack"));
    }

    #[cfg(unix)]
    #[test]
    fn target_is_a_symlink() {
        let (_root, mut options) = fixture();
        let link = options.target.with_file_name("clone-link");
        std::os::unix::fs::symlink(&options.target, &link).unwrap();
        options.target = link;
        assert!(refusal(&options).contains("must be a real directory"));
    }

    #[test]
    fn target_missing() {
        let (root, mut options) = fixture();
        options.target = root.path().join("missing");
        assert!(refusal(&options).contains("does not exist"));
    }

    #[test]
    fn manifest_hash_mismatch() {
        let (_root, options) = fixture();
        let report = options.target.join("integration-report.json");
        let mut bytes = fs::read(&report).unwrap();
        bytes.push(b'!');
        fs::write(&report, bytes).unwrap();
        assert!(refusal(&options).contains("is not an exact clone"));
    }

    #[test]
    fn manifest_missing_in_target() {
        let (_root, options) = fixture();
        fs::remove_file(options.target.join("integration-report.json")).unwrap();
        let error = refusal(&options);
        assert!(error.contains("integration-report.json"), "{error}");
    }

    #[test]
    fn incomplete_manifest() {
        let (root, options) = fixture();
        let registered = root.path().join("registered");
        let manifest = ConversionManifest {
            schema_version: CONVERTER_SCHEMA_VERSION,
            complete: false,
            ..Default::default()
        };
        manifest
            .save(&options.target.join("conversion-manifest.json"))
            .unwrap();
        record_hashes(&options.registry, &registered, &options.target);
        assert!(refusal(&options).contains("is not complete"));
    }

    #[test]
    fn wrong_manifest_schema() {
        let (root, options) = fixture();
        let registered = root.path().join("registered");
        let manifest = ConversionManifest {
            schema_version: CONVERTER_SCHEMA_VERSION + 1,
            complete: true,
            ..Default::default()
        };
        manifest
            .save(&options.target.join("conversion-manifest.json"))
            .unwrap();
        record_hashes(&options.registry, &registered, &options.target);
        let error = refusal(&options);
        assert!(error.contains("has schema"), "{error}");
    }

    #[test]
    fn missing_database() {
        let (_root, options) = fixture();
        fs::remove_file(options.target.join("skyrim_world.db")).unwrap();
        assert!(refusal(&options).contains("has no skyrim_world.db"));
    }

    #[test]
    fn existing_cache_or_receipt_needs_force() {
        let (_root, mut options) = fixture();
        fs::write(options.target.join(GRASS_CACHE_FILE), b"").unwrap();
        assert!(refusal(&options).contains("pass --force"));
        options.force = true;
        assert!(check_target(&options).is_ok());

        options.force = false;
        fs::remove_file(options.target.join(GRASS_CACHE_FILE)).unwrap();
        fs::write(options.target.join(RECEIPT_FILE), b"{}").unwrap();
        assert!(refusal(&options).contains("pass --force"));
        options.force = true;
        assert!(check_target(&options).is_ok());
    }

    #[test]
    fn registry_without_manifest_hashes() {
        let (root, options) = fixture();
        let document = serde_json::json!({
            "base": {
                "path": root.path().join("registered").display().to_string(),
                "manifests": {},
            }
        });
        fs::write(
            &options.registry,
            serde_json::to_vec_pretty(&document).unwrap(),
        )
        .unwrap();
        assert!(refusal(&options).contains("records no manifest hashes"));
    }

    #[test]
    fn hard_linked_receipt_or_cache_is_refused_and_leaves_registered_pack_intact() {
        let (_root, registered, mut options) = runnable_fixture("clone", false);
        options.force = true;
        let registered_manifest = registered.join("conversion-manifest.json");
        let manifest_before = fs::read(&registered_manifest).unwrap();

        // A hard-linked receipt pointing at the registered manifest must be refused.
        fs::hard_link(&registered_manifest, options.target.join(RECEIPT_FILE)).unwrap();
        let error = run(&options).expect_err("hard-linked receipt was accepted");
        assert!(format!("{error:#}").contains("private copy"), "{error:#}");
        assert_eq!(fs::read(&registered_manifest).unwrap(), manifest_before);
        assert!(!options.target.join(GRASS_CACHE_FILE).exists());

        // Same guard for a hard-linked grass cache.
        fs::remove_file(options.target.join(RECEIPT_FILE)).unwrap();
        fs::hard_link(&registered_manifest, options.target.join(GRASS_CACHE_FILE)).unwrap();
        let error = run(&options).expect_err("hard-linked cache was accepted");
        assert!(format!("{error:#}").contains("private copy"), "{error:#}");
        assert_eq!(fs::read(&registered_manifest).unwrap(), manifest_before);
        assert!(!options.target.join(RECEIPT_FILE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_output_including_dangling_symlink_is_refused() {
        let (_root, mut options) = fixture();
        options.force = true;
        let outside = options.target.with_file_name("outside.json");
        std::os::unix::fs::symlink(&outside, options.target.join(RECEIPT_FILE)).unwrap();
        let error = refusal(&options);
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn locked_target_is_refused() {
        let (_root, _registered, options) = runnable_fixture("clone", false);
        let held = AssetLock::acquire_shared(&options.target).unwrap();
        let error = run(&options).expect_err("locked clone was accepted");
        assert!(
            format!("{error:#}").to_ascii_lowercase().contains("lock"),
            "{error:#}"
        );
        assert!(!options.target.join(GRASS_CACHE_FILE).exists());
        assert!(!options.target.join(RECEIPT_FILE).exists());
        drop(held);
    }

    #[test]
    fn unsettled_wal_or_journal_sidecar_is_refused() {
        let (_root, _registered, options) = runnable_fixture("clone", false);
        let wal = options.target.join("skyrim_world.db-wal");
        let journal = options.target.join("skyrim_world.db-journal");

        fs::write(&wal, b"uncheckpointed").unwrap();
        let error = run(&options).expect_err("non-empty WAL was accepted");
        assert!(format!("{error:#}").contains("unsettled WAL"), "{error:#}");
        assert!(!options.target.join(GRASS_CACHE_FILE).exists());

        // An empty regular WAL file is settled and allowed.
        fs::write(&wal, b"").unwrap();
        require_settled_database(&options.target.join("skyrim_world.db"))
            .expect("empty WAL was refused");
        fs::remove_file(&wal).unwrap();

        fs::write(&journal, b"hot-journal").unwrap();
        let error = run(&options).expect_err("non-empty rollback journal was accepted");
        assert!(
            format!("{error:#}").contains("unsettled rollback journal"),
            "{error:#}"
        );
        assert!(!options.target.join(GRASS_CACHE_FILE).exists());
    }

    #[test]
    fn read_only_database_opens_non_ascii_utf8_and_reserved_uri_paths() {
        let dir = tempfile::tempdir().unwrap();
        // Windows forbids `?` in directory names; `?` encoding is also verified below via the
        // pure URI formatter on all platforms.
        let folder = if cfg!(windows) {
            "café ü #1 50%"
        } else {
            "café ü #1? 50%"
        };
        let nested = dir.path().join(folder);
        fs::create_dir_all(&nested).unwrap();
        let db_path = nested.join("skyrim_world.db");
        let setup = Connection::open(&db_path).unwrap();
        setup
            .execute_batch(
                "CREATE TABLE schema_info(version INTEGER); INSERT INTO schema_info VALUES (9);",
            )
            .unwrap();
        drop(setup);

        let uri = read_only_database_uri(&db_path).unwrap();
        assert!(
            uri.contains("%C3%BC"),
            "expected UTF-8 percent encoding: {uri}"
        );
        assert!(uri.ends_with("?immutable=1"), "{uri}");
        let opened = open_database_read_only(&db_path).expect("non-ASCII path failed to open");
        let version: u32 = opened
            .query_row("SELECT version FROM schema_info LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, 9);

        // Unconditionally verify `?`, `#`, `%`, space, and UTF-8 encoding without creating `?`.
        assert_eq!(
            format_database_uri("/tmp/café ü #1? 50%/skyrim_world.db", false),
            "file:/tmp/caf%C3%A9%20%C3%BC%20%231%3F%2050%25/skyrim_world.db?immutable=1"
        );
    }

    #[test]
    fn database_uri_formats_windows_drive_and_unc_paths() {
        assert_eq!(
            format_database_uri(r"\\?\C:\packs\café ü\skyrim_world.db", true),
            "file:///C:/packs/caf%C3%A9%20%C3%BC/skyrim_world.db?immutable=1"
        );
        assert_eq!(
            format_database_uri(r"C:\packs\clone #1\skyrim_world.db", true),
            "file:///C:/packs/clone%20%231/skyrim_world.db?immutable=1"
        );
        assert_eq!(
            format_database_uri(r"\\?\UNC\server\share\clone\skyrim_world.db", true),
            "file://server/share/clone/skyrim_world.db?immutable=1"
        );
        assert_eq!(
            format_database_uri(r"\\server\share\café ü\skyrim_world.db", true),
            "file://server/share/caf%C3%A9%20%C3%BC/skyrim_world.db?immutable=1"
        );
    }

    #[test]
    fn world_database_without_tables() {
        let bare = Connection::open_in_memory().unwrap();
        bare.execute_batch(&format!(
            "CREATE TABLE schema_info(version INTEGER); INSERT INTO schema_info VALUES ({});",
            shared::WORLD_DATABASE_SCHEMA_VERSION
        ))
        .unwrap();
        let error = world_refusal(&bare, Path::new("unused"), None);
        assert!(error.contains("has no `grass_types` table"), "{error}");
        assert!(error.contains("metadata rebuild"), "{error}");

        let unversioned = Connection::open_in_memory().unwrap();
        let error = world_refusal(&unversioned, Path::new("unused"), None);
        assert!(error.contains("no schema_info version"), "{error}");

        let future = Connection::open_in_memory().unwrap();
        future
            .execute_batch(&format!(
                "CREATE TABLE schema_info(version INTEGER); INSERT INTO schema_info VALUES ({});",
                shared::WORLD_DATABASE_SCHEMA_VERSION + 1
            ))
            .unwrap();
        let error = world_refusal(&future, Path::new("unused"), None);
        assert!(error.contains("outside the runtime range"), "{error}");
    }

    #[test]
    fn world_database_missing_columns() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE schema_info(version INTEGER); INSERT INTO schema_info VALUES ({});",
                shared::WORLD_DATABASE_SCHEMA_VERSION
            ))
            .unwrap();
        for (table, columns) in REQUIRED_COLUMNS {
            let sql_columns = if *table == "grass_types" {
                "id".to_string()
            } else {
                columns.join(",")
            };
            connection
                .execute_batch(&format!("CREATE TABLE \"{table}\"({sql_columns})"))
                .unwrap();
        }
        let error = world_refusal(&connection, Path::new("unused"), None);
        assert!(error.contains("lacks columns"), "{error}");
        assert!(error.contains("metadata rebuild"), "{error}");
    }

    #[test]
    fn world_database_refuses_missing_strict_parity_tables_and_columns() {
        for missing_table in ["base_texture_swaps", "inhouse_terrain_source_order"] {
            let connection = world_database();
            connection
                .execute_batch(&format!("DROP TABLE \"{missing_table}\";"))
                .unwrap();
            let error = world_refusal(&connection, Path::new("unused"), None);
            assert!(
                error.contains(missing_table) && error.contains("metadata rebuild"),
                "{error}"
            );
        }

        for missing_column in ["header_flags", "enable_parent_id", "enable_parent_flags"] {
            let connection = Connection::open_in_memory().unwrap();
            connection
                .execute_batch(&format!(
                    "CREATE TABLE schema_info(version INTEGER); INSERT INTO schema_info VALUES ({});",
                    shared::WORLD_DATABASE_SCHEMA_VERSION
                ))
                .unwrap();
            for (table, columns) in REQUIRED_COLUMNS {
                let kept: Vec<&str> = columns
                    .iter()
                    .copied()
                    .filter(|col| !(*table == "references" && *col == missing_column))
                    .collect();
                connection
                    .execute_batch(&format!("CREATE TABLE \"{table}\"({})", kept.join(",")))
                    .unwrap();
            }
            let error = world_refusal(&connection, Path::new("unused"), None);
            assert!(
                error.contains(missing_column) && error.contains("metadata rebuild"),
                "{error}"
            );
        }
    }

    #[test]
    fn world_database_refuses_empty_required_tables() {
        let connection = world_database();
        let error = world_refusal(&connection, Path::new("unused"), None);
        assert!(error.contains("has no grass type with a model"), "{error}");

        let cases = [
            ("DELETE FROM landscape_textures;", "landscape_textures"),
            ("DELETE FROM texture_sets;", "texture_sets"),
            (
                "UPDATE statics SET bounds_valid = 0;",
                "statics with validated bounds",
            ),
        ];
        for (sql, expected) in cases {
            let connection = world_database();
            populate_minimal_rows(&connection);
            connection.execute_batch(sql).unwrap();
            let error = world_refusal(&connection, Path::new("unused"), None);
            assert!(error.contains(expected), "{sql}: {error}");
        }
    }

    #[test]
    fn land_cache_invalid() {
        let connection = world_database();
        populate_minimal_rows(&connection);
        let terrain = tempfile::tempdir().unwrap();
        let path = terrain.path().join(PRESERVED_LAND_CACHE_FILE);
        fs::write(&path, b"junk").unwrap();
        let error = world_refusal(&connection, &path, None);
        assert!(error.contains("is not a valid cell cache"), "{error}");
    }

    #[test]
    fn land_cache_manifest_proof_is_enforced_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let terrain = land_cache(dir.path(), 2);
        let connection = database_with_cell_rows(2);
        let actual_size = fs::metadata(&terrain).unwrap().len();
        let actual_hash = hash_file(&terrain).unwrap();

        let matching = RecordedFileProof {
            output_size: actual_size,
            output_hash: actual_hash.clone(),
        };
        let facts = check_world_inputs(&connection, &terrain, Some(&matching))
            .expect("matching manifest proof was refused");
        assert!(facts.land_cache_verified_against_manifest);
        assert_eq!(facts.land_cache_sha256, actual_hash);

        let wrong_size = RecordedFileProof {
            output_size: actual_size + 1,
            output_hash: actual_hash,
        };
        let error = world_refusal(&connection, &terrain, Some(&wrong_size));
        assert!(error.contains("size"), "{error}");

        let wrong_hash = RecordedFileProof {
            output_size: actual_size,
            output_hash: "f".repeat(64),
        };
        let error = world_refusal(&connection, &terrain, Some(&wrong_hash));
        assert!(error.contains("hash"), "{error}");
    }

    /// Write a land cache of `count` cells whose cell FormIDs are 1000 and up.
    fn land_cache(dir: &Path, count: u32) -> PathBuf {
        use crate::esm::records::RawRecord;
        let records: HashMap<u32, RawRecord> = (0..count)
            .map(|index| {
                let mut texture = 30u32.to_le_bytes().to_vec();
                texture.extend([0, 0, 0, 0]);
                (
                    100 + index,
                    RawRecord {
                        form_id: 100 + index,
                        record_type: *b"LAND",
                        flags: 0,
                        subrecords: vec![
                            (b"VHGT".to_vec(), crate::esm::cell_cache::flat_test_vhgt()),
                            (b"BTXT".to_vec(), texture),
                        ],
                        cell_form_id: Some(1000 + index),
                        worldspace_form_id: Some(1),
                        load_order: 0,
                    },
                )
            })
            .collect();
        let path = dir.join(PRESERVED_LAND_CACHE_FILE);
        crate::esm::cell_cache::write_cell_cache(&records, &path).unwrap();
        path
    }

    /// A database that passes every check except the land match, with `rows` exterior cell rows
    /// for the first land cells.
    fn database_with_cell_rows(rows: u32) -> Connection {
        let connection = world_database();
        populate_minimal_rows(&connection);
        for index in 0..rows {
            connection
                .execute(
                    "INSERT INTO cells(id, worldspace_id, grid_x, grid_y, flags) VALUES (?1, 1, ?2, 0, 0)",
                    [1000 + index, index],
                )
                .unwrap();
        }
        connection
    }

    #[test]
    fn land_cache_below_ninety_percent_match_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let terrain = land_cache(dir.path(), 10);
        let error = world_refusal(&database_with_cell_rows(8), &terrain, None);
        assert!(error.contains("only 8 of 10 land cache cells"), "{error}");
    }

    #[test]
    fn land_cache_without_any_match_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let terrain = land_cache(dir.path(), 3);
        let error = world_refusal(&database_with_cell_rows(0), &terrain, None);
        assert!(error.contains("none of the 3 land cache cells"), "{error}");
    }

    #[test]
    fn land_cache_at_ninety_percent_match_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let terrain = land_cache(dir.path(), 10);
        let facts = check_world_inputs(&database_with_cell_rows(9), &terrain, None)
            .expect("a 9 of 10 match was refused");
        assert_eq!(
            (facts.terrain_cells, facts.terrain_cells_in_database),
            (10, 9)
        );
        assert!(!facts.land_cache_verified_against_manifest);
        assert_eq!(facts.land_cache_sha256, hash_file(&terrain).unwrap());
    }

    struct BakeTarget {
        dir: tempfile::TempDir,
        staging_dir: PathBuf,
        staging_name: String,
        before: BTreeSet<String>,
        protected: Vec<(PathBuf, u64, std::time::SystemTime)>,
    }

    /// A clone directory with the protected files, a staging dir, and a recorded top-level listing.
    fn bake_target() -> BakeTarget {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "skyrim_world.db",
            PRESERVED_LAND_CACHE_FILE,
            "conversion-manifest.json",
        ] {
            fs::write(dir.path().join(name), b"data").unwrap();
        }
        let before = top_level_names(dir.path()).unwrap();
        let protected = protected_files(dir.path()).unwrap();
        let staging_name = ".grass-derive-test".to_string();
        let staging_dir = dir.path().join(&staging_name);
        fs::create_dir(&staging_dir).unwrap();
        BakeTarget {
            dir,
            staging_dir,
            staging_name,
            before,
            protected,
        }
    }

    fn one_cell_report() -> GrassBakeReport {
        let mut report = GrassBakeReport::default();
        report.baked_cells = 1;
        report
    }

    #[test]
    fn post_bake_check_refuses_a_stray_new_file() {
        let target = bake_target();
        let cache = target.staging_dir.join(GRASS_CACHE_FILE);
        fs::write(&cache, b"x").unwrap();
        fs::write(target.dir.path().join("skyrim_world.db-wal"), b"x").unwrap();
        let error = verify_after_bake(
            target.dir.path(),
            &cache,
            &target.staging_name,
            &target.before,
            &target.protected,
            &one_cell_report(),
        )
        .expect_err("a stray file was accepted");
        let text = format!("{error:#}");
        assert!(text.contains("beyond grass_cache.rkyv"), "{text}");
        assert!(text.contains("skyrim_world.db-wal"), "{text}");
    }

    #[test]
    fn post_bake_check_refuses_a_changed_protected_file() {
        let target = bake_target();
        let cache = target.staging_dir.join(GRASS_CACHE_FILE);
        fs::write(&cache, b"x").unwrap();
        fs::write(target.dir.path().join("skyrim_world.db"), b"changed data").unwrap();
        let text = format!(
            "{:#}",
            verify_after_bake(
                target.dir.path(),
                &cache,
                &target.staging_name,
                &target.before,
                &target.protected,
                &one_cell_report(),
            )
            .expect_err("a changed database was accepted")
        );
        assert!(
            text.contains("skyrim_world.db") && text.contains("changed during the bake"),
            "{text}"
        );
    }

    #[test]
    fn post_bake_check_refuses_an_invalid_cache() {
        let target = bake_target();
        let cache = target.staging_dir.join(GRASS_CACHE_FILE);
        fs::write(&cache, b"junk").unwrap();
        let text = format!(
            "{:#}",
            verify_after_bake(
                target.dir.path(),
                &cache,
                &target.staging_name,
                &target.before,
                &target.protected,
                &one_cell_report(),
            )
            .expect_err("an invalid cache was accepted")
        );
        assert!(text.contains("the new grass cache is invalid"), "{text}");
    }

    #[test]
    fn post_bake_check_refuses_a_zero_cell_cache() {
        let target = bake_target();
        let cache = target.staging_dir.join(GRASS_CACHE_FILE);
        let bytes = rkyv::to_bytes::<RkyvError>(&shared::grass::GrassCache {
            version: shared::grass::GRASS_CACHE_VERSION,
            types: Vec::new(),
            cells: Vec::new(),
        })
        .unwrap();
        fs::write(&cache, &bytes).unwrap();
        let mut report = GrassBakeReport::default();
        report.skipped_cells = 2;
        report.first_invalid_cell = Some(10);
        let text = format!(
            "{:#}",
            verify_after_bake(
                target.dir.path(),
                &cache,
                &target.staging_name,
                &target.before,
                &target.protected,
                &report,
            )
            .expect_err("a zero-cell bake was accepted")
        );
        assert!(text.contains("produced 0 cells"), "{text}");
    }

    #[test]
    fn post_bake_check_accepts_a_valid_non_empty_cache() {
        let target = bake_target();
        let cache = target.staging_dir.join(GRASS_CACHE_FILE);
        let bytes = rkyv::to_bytes::<RkyvError>(&shared::grass::GrassCache {
            version: shared::grass::GRASS_CACHE_VERSION,
            types: Vec::new(),
            cells: vec![shared::grass::GrassCell {
                cell_id: 10,
                worldspace_id: 1,
                grid_x: 0,
                grid_y: 0,
                input_hash: [0; 32],
                heights: vec![0.0; 33 * 33],
                normals: Vec::new(),
                vertex_colors: Vec::new(),
                water_height: None,
                quadrants: (0..4u8)
                    .map(|quadrant| shared::grass::GrassQuadrant {
                        quadrant,
                        layers: Vec::new(),
                        exclusion: vec![
                            0;
                            shared::grass::GRASS_EXCLUSION_SIDE
                                * shared::grass::GRASS_EXCLUSION_SIDE
                                / 8
                        ],
                    })
                    .collect(),
                obstruction_failures: Vec::new(),
                expanded_sampling: 0,
            }],
        })
        .unwrap();
        fs::write(&cache, &bytes).unwrap();
        let (length, facts) = verify_after_bake(
            target.dir.path(),
            &cache,
            &target.staging_name,
            &target.before,
            &target.protected,
            &one_cell_report(),
        )
        .expect("a valid cache was refused");
        assert_eq!(length, u64::try_from(bytes.len()).unwrap());
        assert_eq!(facts["version"], shared::grass::GRASS_CACHE_VERSION);
        assert_eq!(facts["cells"], 1);
    }

    #[test]
    fn run_end_to_end_derives_cache_and_receipt_on_fixture_pack() {
        let (_root, registered, mut options) = runnable_fixture("clone", false);
        let before = top_level_names(&options.target).unwrap();
        let registered_before = top_level_names(&registered).unwrap();
        let manifest_hash_before =
            hash_file(&options.target.join("conversion-manifest.json")).unwrap();
        let land_cache_hash = hash_file(&options.target.join(PRESERVED_LAND_CACHE_FILE)).unwrap();

        let report = run(&options).expect("end-to-end derive-grass run failed");
        assert_eq!(report.bake.baked_cells, 2);
        assert_eq!(report.bake.skipped_cells, 0);
        assert!(
            report.bake.warnings().is_empty(),
            "{:?}",
            report.bake.warnings()
        );
        assert!(report.cache.is_file());
        assert!(report.receipt.is_file());

        // Only grass_cache.rkyv and grass-overlay-receipt.json were added; staging is gone.
        let after = top_level_names(&options.target).unwrap();
        let added: BTreeSet<_> = after.difference(&before).cloned().collect();
        let expected_added: BTreeSet<_> =
            [GRASS_CACHE_FILE.to_string(), RECEIPT_FILE.to_string()].into();
        assert_eq!(added, expected_added);
        assert_eq!(top_level_names(&registered).unwrap(), registered_before);
        assert_eq!(
            hash_file(&options.target.join("conversion-manifest.json")).unwrap(),
            manifest_hash_before
        );

        // The published cache validates and matches the current producer version.
        let map = validate_grass_cache(&report.cache).unwrap();
        let archived = rkyv::access::<shared::grass::ArchivedGrassCache, RkyvError>(&map).unwrap();
        assert_eq!(
            archived.version.to_native(),
            shared::grass::GRASS_CACHE_VERSION
        );
        assert_eq!(archived.types.len(), 1);
        assert_eq!(archived.cells.len(), 2);
        drop(map);

        // Receipt fields reflect the inputs, outputs, land cache hash, and manifest state.
        let receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(&report.receipt).unwrap()).unwrap();
        assert_eq!(receipt["format"], RECEIPT_FORMAT);
        assert_eq!(receipt["command"], serde_json::json!(options.command));
        assert_eq!(receipt["converter_head"], "deadbeef");
        assert_eq!(
            receipt["grass_cache_format"],
            shared::grass::GRASS_CACHE_VERSION
        );
        assert_eq!(receipt["game_data_read"], false);
        assert_eq!(receipt["clone_of"]["name"], "base");
        assert_eq!(receipt["clone_of"]["manifest_lists_grass_cache"], false);
        assert_eq!(
            receipt["inputs"]["cell_cache_preserved_sha256"],
            land_cache_hash
        );
        assert_eq!(
            receipt["inputs"]["land_cache_verified_against_manifest"],
            false
        );
        assert_eq!(
            receipt["grass_cache"]["sha256"],
            hash_file(&report.cache).unwrap()
        );
        assert_eq!(receipt["grass_cache"]["contents"]["cells"], 2);
        assert_eq!(receipt["bake"]["baked_cells"], 2);
        let scope = receipt["scope"].as_array().unwrap();
        assert!(
            scope.iter().any(|line| {
                line.as_str()
                    .is_some_and(|text| text.contains("does not list grass_cache.rkyv"))
            }),
            "{scope:?}"
        );

        // Re-running without --force fails; re-running with --force succeeds cleanly.
        let error = run(&options).expect_err("second run without --force succeeded");
        assert!(format!("{error:#}").contains("pass --force"), "{error:#}");
        options.force = true;
        let second = run(&options).expect("second run with --force failed");
        assert_eq!(second.bake.baked_cells, 2);
        assert_eq!(top_level_names(&options.target).unwrap(), after);
    }

    #[test]
    fn run_refuses_zero_cell_bake_and_preserves_existing_cache_under_force() {
        let (_root, _registered, mut options) = runnable_fixture("clone", false);
        let first = run(&options).expect("initial bake failed");
        let previous_cache = fs::read(&first.cache).unwrap();
        let previous_receipt = fs::read(&first.receipt).unwrap();
        let entries_before = top_level_names(&options.target).unwrap();

        // Corrupt every LAND record payload so preflight passes row/ID checks while
        // `write_grass_cache` skips every cell and produces a 0-cell archive.
        let conn = Connection::open(options.target.join("skyrim_world.db")).unwrap();
        conn.execute(
            "UPDATE records SET data = x'00' WHERE record_type = 'LAND'",
            [],
        )
        .unwrap();
        drop(conn);

        options.force = true;
        let error = run(&options).expect_err("zero-cell bake overwrote existing cache");
        assert!(
            format!("{error:#}").contains("produced 0 cells"),
            "{error:#}"
        );
        assert_eq!(fs::read(&first.cache).unwrap(), previous_cache);
        assert_eq!(fs::read(&first.receipt).unwrap(), previous_receipt);
        assert_eq!(top_level_names(&options.target).unwrap(), entries_before);
    }

    #[test]
    fn run_records_manifest_mismatch_note_when_manifest_already_lists_grass_cache() {
        let (_root, _registered, options) = runnable_fixture("clone", true);
        let report = run(&options).expect("derive-grass failed");
        let receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(&report.receipt).unwrap()).unwrap();
        assert_eq!(receipt["clone_of"]["manifest_lists_grass_cache"], true);
        let scope = receipt["scope"].as_array().unwrap();
        assert!(
            scope.iter().any(|line| {
                line.as_str().is_some_and(|text| {
                    text.contains("derived/grass-cache") && text.contains("converter check")
                })
            }),
            "{scope:?}"
        );
        assert!(
            !scope.iter().any(|line| {
                line.as_str()
                    .is_some_and(|text| text.contains("does not list grass_cache.rkyv"))
            }),
            "{scope:?}"
        );
    }

    #[test]
    fn run_succeeds_in_non_ascii_clone_directory() {
        let (_root, _registered, options) = runnable_fixture("clone-café-ü", false);
        let report = run(&options).expect("derive-grass failed on non-ASCII clone path");
        assert_eq!(report.bake.baked_cells, 2);
        assert!(report.cache.is_file());
        assert!(report.receipt.is_file());
    }

    #[test]
    fn old_cache_remains_live_and_private_at_the_moment_of_install() {
        let (_root, _registered, mut options) = runnable_fixture("clone-live", false);
        let first = run(&options).unwrap();
        let previous_cache = fs::read(&first.cache).unwrap();
        options.force = true;

        let mut saw_live_cache_at_install = false;
        let report = run_with_hooks(
            &options,
            |conn, target, terrain, staged_cache| {
                write_grass_cache(conn, target, terrain, None, staged_cache)
            },
            hash_file,
            |src, dst| {
                if dst.file_name().and_then(|name| name.to_str()) == Some(GRASS_CACHE_FILE) {
                    // The previous public cache must still exist with its old bytes and nlink == 1
                    // right when the atomic replacement rename runs.
                    let metadata = fs::symlink_metadata(dst)?;
                    crate::integration::require_private_file(dst, &metadata)?;
                    assert_eq!(fs::read(dst)?, previous_cache);
                    saw_live_cache_at_install = true;
                }
                fs::rename(src, dst).wrap_err_with(|| format!("cannot install {}", dst.display()))
            },
        )
        .expect("forced replacement failed");
        assert!(saw_live_cache_at_install);
        assert!(report.cache.is_file());
        assert!(report.receipt.is_file());
    }

    #[test]
    fn failed_bake_leaves_no_partial_cache_and_preserves_existing_cache() {
        // Fresh clone: partial staged output is cleaned up, nothing published.
        let (_root, _registered, options) = runnable_fixture("clone-fresh", false);
        let before = top_level_names(&options.target).unwrap();
        let error = run_with_hooks(
            &options,
            |_conn, _target, _terrain, staged_cache| {
                fs::write(staged_cache, b"partial-corrupt-bytes")?;
                color_eyre::eyre::bail!("simulated write failure")
            },
            hash_file,
            |src, dst| Ok(fs::rename(src, dst)?),
        )
        .expect_err("simulated bake failure succeeded");
        assert!(
            format!("{error:#}").contains("simulated write failure"),
            "{error:#}"
        );
        assert_eq!(top_level_names(&options.target).unwrap(), before);
        assert!(!options.target.join(GRASS_CACHE_FILE).exists());
        assert!(!options.target.join(RECEIPT_FILE).exists());

        // --force over an existing cache and receipt: both previous files remain byte-for-byte intact.
        let (_root2, _registered2, mut options2) = runnable_fixture("clone-force", false);
        let first = run(&options2).unwrap();
        let previous_cache = fs::read(&first.cache).unwrap();
        let previous_receipt = fs::read(&first.receipt).unwrap();
        options2.force = true;
        let error = run_with_hooks(
            &options2,
            |_conn, _target, _terrain, staged_cache| {
                fs::write(staged_cache, b"partial-corrupt-bytes")?;
                color_eyre::eyre::bail!("simulated replacement bake failure")
            },
            hash_file,
            |src, dst| Ok(fs::rename(src, dst)?),
        )
        .expect_err("simulated replacement bake failure succeeded");
        assert!(
            format!("{error:#}").contains("simulated replacement bake failure"),
            "{error:#}"
        );
        assert_eq!(fs::read(&first.cache).unwrap(), previous_cache);
        assert_eq!(fs::read(&first.receipt).unwrap(), previous_receipt);
    }

    #[test]
    fn failed_receipt_leaves_no_orphan_cache_and_preserves_existing_cache() {
        // Fresh clone: receipt failure leaves no grass_cache.rkyv behind, so retry needs no --force.
        let (_root, _registered, options) = runnable_fixture("clone-fresh", false);
        let before = top_level_names(&options.target).unwrap();
        let error = run_with_hooks(
            &options,
            |conn, target, terrain, staged_cache| {
                write_grass_cache(conn, target, terrain, None, staged_cache)
            },
            |_path| color_eyre::eyre::bail!("simulated hash read failure"),
            |src, dst| Ok(fs::rename(src, dst)?),
        )
        .expect_err("simulated receipt failure succeeded");
        assert!(
            format!("{error:#}").contains("simulated hash read failure"),
            "{error:#}"
        );
        assert_eq!(top_level_names(&options.target).unwrap(), before);
        assert!(!options.target.join(GRASS_CACHE_FILE).exists());
        // A clean retry without --force now succeeds.
        assert!(run(&options).is_ok());

        // --force over an existing cache: prior cache and receipt remain intact.
        let (_root2, _registered2, mut options2) = runnable_fixture("clone-force", false);
        let first = run(&options2).unwrap();
        let previous_cache = fs::read(&first.cache).unwrap();
        let previous_receipt = fs::read(&first.receipt).unwrap();
        options2.force = true;
        let error = run_with_hooks(
            &options2,
            |conn, target, terrain, staged_cache| {
                write_grass_cache(conn, target, terrain, None, staged_cache)
            },
            |_path| color_eyre::eyre::bail!("simulated receipt read failure"),
            |src, dst| Ok(fs::rename(src, dst)?),
        )
        .expect_err("simulated receipt failure succeeded");
        assert!(
            format!("{error:#}").contains("simulated receipt read failure"),
            "{error:#}"
        );
        assert_eq!(fs::read(&first.cache).unwrap(), previous_cache);
        assert_eq!(fs::read(&first.receipt).unwrap(), previous_receipt);
    }

    #[test]
    fn failed_publish_rolls_back_cache_and_receipt() {
        // Fresh clone: cache installs, receipt install fails -> newly installed cache is removed.
        let (_root, _registered, options) = runnable_fixture("clone-fresh", false);
        let before = top_level_names(&options.target).unwrap();
        let error = run_with_hooks(
            &options,
            |conn, target, terrain, staged_cache| {
                write_grass_cache(conn, target, terrain, None, staged_cache)
            },
            hash_file,
            |src, dst| {
                if dst.file_name().and_then(|name| name.to_str()) == Some(RECEIPT_FILE) {
                    color_eyre::eyre::bail!("simulated receipt publish failure");
                }
                Ok(fs::rename(src, dst)?)
            },
        )
        .expect_err("simulated publish failure succeeded");
        assert!(
            format!("{error:#}").contains("the clone was restored"),
            "{error:#}"
        );
        assert_eq!(top_level_names(&options.target).unwrap(), before);
        assert!(!options.target.join(GRASS_CACHE_FILE).exists());
        assert!(!options.target.join(RECEIPT_FILE).exists());

        // --force over existing cache and receipt: both previous files are restored intact.
        let (_root2, _registered2, mut options2) = runnable_fixture("clone-force", false);
        let previous_cache = b"sentinel-previous-cache".to_vec();
        let previous_receipt = b"{\"sentinel\":\"previous-receipt\"}\n".to_vec();
        fs::write(options2.target.join(GRASS_CACHE_FILE), &previous_cache).unwrap();
        fs::write(options2.target.join(RECEIPT_FILE), &previous_receipt).unwrap();
        let before_force = top_level_names(&options2.target).unwrap();
        options2.force = true;
        let error = run_with_hooks(
            &options2,
            |conn, target, terrain, staged_cache| {
                write_grass_cache(conn, target, terrain, None, staged_cache)
            },
            hash_file,
            |src, dst| {
                if dst.file_name().and_then(|name| name.to_str()) == Some(RECEIPT_FILE) {
                    color_eyre::eyre::bail!("simulated receipt publish failure");
                }
                Ok(fs::rename(src, dst)?)
            },
        )
        .expect_err("simulated publish failure succeeded");
        assert!(
            format!("{error:#}").contains("the clone was restored"),
            "{error:#}"
        );
        assert_eq!(top_level_names(&options2.target).unwrap(), before_force);
        assert_eq!(
            fs::read(options2.target.join(GRASS_CACHE_FILE)).unwrap(),
            previous_cache
        );
        assert_eq!(
            fs::read(options2.target.join(RECEIPT_FILE)).unwrap(),
            previous_receipt
        );
    }
}
