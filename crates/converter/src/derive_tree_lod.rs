//! Derive retail tree LOD into an APFS clone of a registered pack, without reconverting any NIF.
//!
//! Adds level-4 tree LOD chunks compiled from retail `.btt` + `.lst` files, the additive
//! `lod_tree_chunks`, `lod_tree_chunks_spatial`, and `lod_tree_atlases` SQLite tables, the shared
//! tree atlas (`lod/<world>/trees_atlas.opensky-srgb.ktx2`), additive fields of
//! `lod-manifest.json`, and a receipt. Fails closed on damaged packs, mismatched archives, or
//! non-clone targets.

pub use crate::lod::object_stage::{SkippedBlock, WorldFacts};
use crate::{
    cache::{CONVERTER_SCHEMA_VERSION, ConversionManifest, hash_bytes, hash_file},
    derive_object_lod::{DeriveObjectLodOptions, world_facts},
    integration::open_private_world_database,
    lod::{
        generation::StagedGeneration,
        reuse::LodManifest,
        tree_stage::{
            RetailTreeRead, TreeBlockCandidate, compile_tree_candidates, read_retail_trees,
        },
        trees::{
            TREE_COMPILER_VERSION, TreeChunk, publish_tree_atlas, publish_tree_chunk,
            validate_tree_generation,
        },
    },
    pack_clone::{check_clone, lock_for_derive, require_private_output},
    texture::{TextureConverter, TextureEncoding, inspect_ktx2},
};
use color_eyre::{
    Result,
    eyre::{WrapErr, bail, ensure},
};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use shared::lod::{ChunkAnchor, ChunkKey, LodTier, tree_chunk_payload_path};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

pub const RECEIPT_FILE: &str = "tree-lod-overlay-receipt.json";
pub const RECEIPT_FORMAT: &str = "tree-lod-overlay-receipt/1";

pub type DeriveTreeLodOptions = DeriveObjectLodOptions;

#[derive(Debug)]
pub struct DeriveTreeLodReport {
    pub receipt: PathBuf,
    pub blocks_found: usize,
    pub chunks: usize,
    pub billboards: usize,
    pub skipped: Vec<SkippedBlock>,
    pub skipped_by_class: BTreeMap<&'static str, usize>,
    pub bytes_added: u64,
    pub atlas_ktx2_bytes: usize,
    pub elapsed_ms: u128,
}

#[derive(Debug)]
struct StagedTreeCore {
    chunks: Vec<(TreeChunk, String)>,
    skipped: Vec<SkippedBlock>,
    atlas_ktx2_bytes: usize,
    atlas_path: String,
    atlas_file_sha256: String,
    atlas_width: u32,
    atlas_height: u32,
    atlas_levels: u32,
}

/// Derive retail tree LOD into `options.target`.
pub fn run(options: &DeriveTreeLodOptions) -> Result<DeriveTreeLodReport> {
    let started = Instant::now();
    let clone = check_clone(&options.registry, &options.clone_of, &options.target)?;
    let target = clone.target;
    let _lock = lock_for_derive(&target)?;
    for file in ["lod-manifest.json", RECEIPT_FILE] {
        require_private_output(&target, Path::new(file))?;
    }
    let mut connection = open_private_world_database(&target)?;
    let conversion = ConversionManifest::load(&target.join("conversion-manifest.json"))
        .wrap_err("refused: the target conversion manifest cannot be read")?;
    ensure!(
        conversion.schema_version == CONVERTER_SCHEMA_VERSION,
        "refused: the target manifest has schema {}, this converter writes schema {CONVERTER_SCHEMA_VERSION}",
        conversion.schema_version
    );
    ensure!(
        conversion.complete,
        "refused: the target conversion manifest is not complete"
    );
    shared::world_assets::validate_lod_build_contract(&target, CONVERTER_SCHEMA_VERSION)
        .wrap_err("refused: the target has no valid terrain LOD for tree LOD to attach to")?;
    ensure!(
        target.join("lod-manifest.json").is_file(),
        "refused: the target has no lod-manifest.json"
    );
    let world = world_facts(&connection, &options.worldspace)?;
    let world_file = options.worldspace.to_ascii_lowercase();
    ensure!(
        !world_file.is_empty() && !world_file.contains(['/', '\\', '.']),
        "refused: `{}` is not a usable worldspace editor id",
        options.worldspace
    );
    let existing_receipt = load_existing_receipt(&target.join(RECEIPT_FILE))?;
    if !options.force {
        if let Some(receipt) = existing_receipt.as_ref() {
            ensure!(
                !receipt_has_world(receipt, world.id),
                "refused: {RECEIPT_FILE} already records worldspace `{}` ({:08x}); pass --force to derive again",
                options.worldspace,
                world.id
            );
        }
        refuse_existing_tree_lod(&target, &connection, world.id)?;
    }

    let scratch = tempfile::tempdir().wrap_err("failed to create a scratch folder")?;
    let mut verify = |name: &str, path: &Path| -> Result<serde_json::Value> {
        let recorded = conversion.archives.get(name).ok_or_else(|| {
            color_eyre::eyre::eyre!(
                "refused: archive {name} provides retail tree LOD files but the pack's manifest does not list it"
            )
        })?;
        let actual = hash_file(path)?;
        ensure!(
            actual == recorded.source_hash,
            "refused: archive {name} differs from the one the pack was converted from (hash {actual}, manifest {})",
            recorded.source_hash
        );
        Ok(serde_json::json!({ "archive": name, "sha256": actual, "matches_pack_manifest": true }))
    };
    let retail = match read_retail_trees(&options.data, &world_file, scratch.path(), &mut verify)? {
        RetailTreeRead::Found(retail) => retail,
        RetailTreeRead::NoBlocks(detail) => bail!(
            "refused: the game data has no level-4 tree LOD blocks for `{world_file}`: {detail}"
        ),
    };
    let blocks_found = retail.blocks.len() + retail.skipped.len();
    let atlas_sha256 = hash_bytes(&retail.atlas_dds);
    let manifest_before = fs::read(target.join("lod-manifest.json"))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (mut staged, core) = stage_generation(
        &target,
        &transaction,
        world,
        &retail.skipped,
        retail.blocks,
        &retail.list,
        &retail.list_sha256,
        &retail.atlas_dds,
        &atlas_sha256,
        options.force,
    )?;
    drop(scratch);

    let billboards = core.chunks.iter().map(|(chunk, _)| chunk.billboards).sum();
    let mut skipped_by_class: BTreeMap<&'static str, usize> = BTreeMap::new();
    for block in retail.skipped.iter().chain(&core.skipped) {
        *skipped_by_class.entry(block.class).or_default() += 1;
    }
    let skipped: Vec<SkippedBlock> = retail.skipped.into_iter().chain(core.skipped).collect();
    let chunk_bytes: u64 = core
        .chunks
        .iter()
        .map(|(chunk, _)| chunk.payload.len() as u64)
        .sum();
    let elapsed_ms = started.elapsed().as_millis();
    let world_entry = serde_json::json!({
        "command": options.command,
        "converter_head": options
            .converter_head
            .clone()
            .or_else(|| crate::cache::converter_identity().revision.clone()),
        "converter_program_sha256": crate::cache::converter_identity().program_sha256.clone(),
        "tree_compiler_version": TREE_COMPILER_VERSION,
        "clone_of": {
            "name": clone.name,
            "manifests": clone.manifests,
        },
        "worldspace": {
            "editor_id": options.worldspace,
            "id": world.id,
            "lod_origin": [world.origin.grid_x, world.origin.grid_y],
        },
        "game_data_read": true,
        "sources": retail.sources,
        "atlas": {
            "retail_dds_sha256": atlas_sha256,
            "ktx2_bytes": core.atlas_ktx2_bytes,
            "shared_file": core.atlas_path,
            "shared_file_sha256": core.atlas_file_sha256,
            "width": core.atlas_width,
            "height": core.atlas_height,
            "mip_levels": core.atlas_levels,
        },
        "blocks_found": blocks_found,
        "totals": {
            "chunks": core.chunks.len(),
            "billboards": billboards,
            "chunk_bytes": chunk_bytes,
            "skipped": skipped.len(),
        },
        "skipped_by_class": skipped_by_class,
        "skipped": skipped.iter().map(|block| serde_json::json!({
            "level": block.level,
            "cell": [block.cell.0, block.cell.1],
            "class": block.class,
            "detail": block.detail,
        })).collect::<Vec<_>>(),
        "lod_manifest_sha256": {
            "before": hash_bytes(&manifest_before),
            "after": hash_file(&staged.staging_root().join("lod-manifest.json"))?,
        },
        "elapsed_ms": elapsed_ms,
    });
    let receipt = merge_receipt_world(existing_receipt.as_ref(), world.id, world_entry)?;
    let text = serde_json::to_string_pretty(&receipt)? + "\n";
    fs::write(staged.staging_root().join(RECEIPT_FILE), &text)
        .wrap_err("failed to stage the tree LOD receipt")?;
    staged.paths.insert(RECEIPT_FILE.into());
    for (file, expected) in &clone.manifests {
        ensure!(
            &hash_file(&target.join(file))? == expected,
            "the derive changed {file}, which it must not touch"
        );
    }
    staged.publish(&target, transaction, || Ok(()))?;
    Ok(DeriveTreeLodReport {
        receipt: target.join(RECEIPT_FILE),
        blocks_found,
        chunks: core.chunks.len(),
        billboards,
        skipped,
        skipped_by_class,
        bytes_added: chunk_bytes + core.atlas_ktx2_bytes as u64 + text.len() as u64,
        atlas_ktx2_bytes: core.atlas_ktx2_bytes,
        elapsed_ms,
    })
}

fn load_existing_receipt(path: &Path) -> Result<Option<serde_json::Value>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path).wrap_err_with(|| format!("refused: cannot read {RECEIPT_FILE}"))?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .wrap_err_with(|| format!("refused: {RECEIPT_FILE} is not valid JSON"))?;
    Ok(Some(value))
}

fn receipt_world_key(world_id: u32) -> String {
    format!("{world_id:08x}")
}

fn receipt_has_world(receipt: &serde_json::Value, world_id: u32) -> bool {
    let key = receipt_world_key(world_id);
    if let Some(worlds) = receipt.get("worlds").and_then(serde_json::Value::as_object)
        && worlds.contains_key(&key)
    {
        return true;
    }
    receipt
        .get("worldspace")
        .and_then(|world| world.get("id"))
        .and_then(serde_json::Value::as_u64)
        == Some(u64::from(world_id))
}

fn merge_receipt_world(
    existing: Option<&serde_json::Value>,
    world_id: u32,
    world_entry: serde_json::Value,
) -> Result<serde_json::Value> {
    let mut worlds = serde_json::Map::new();
    if let Some(existing) = existing {
        if let Some(existing_worlds) = existing
            .get("worlds")
            .and_then(serde_json::Value::as_object)
        {
            for (key, value) in existing_worlds {
                worlds.insert(key.clone(), value.clone());
            }
        } else if let Some(prev_id) = existing
            .get("worldspace")
            .and_then(|world| world.get("id"))
            .and_then(serde_json::Value::as_u64)
        {
            let prev_id = u32::try_from(prev_id)
                .wrap_err("existing tree LOD receipt has an out-of-range worldspace id")?;
            worlds.insert(receipt_world_key(prev_id), existing.clone());
        }
    }
    worlds.insert(receipt_world_key(world_id), world_entry.clone());
    let mut receipt = world_entry
        .as_object()
        .cloned()
        .ok_or_else(|| color_eyre::eyre::eyre!("tree LOD world receipt entry must be an object"))?;
    receipt.insert("format".to_owned(), serde_json::Value::from(RECEIPT_FORMAT));
    receipt.insert("worlds".to_owned(), serde_json::Value::Object(worlds));
    Ok(serde_json::Value::Object(receipt))
}

fn refuse_existing_tree_lod(target: &Path, connection: &Connection, world_id: u32) -> Result<()> {
    let manifest: LodManifest =
        serde_json::from_slice(&fs::read(target.join("lod-manifest.json"))?)
            .wrap_err("refused: lod-manifest.json is not valid")?;
    let world_prefix = format!("lod/{world_id:08x}/");
    let listed_chunks = manifest
        .tree_chunk_inputs
        .keys()
        .filter(|path| path.starts_with(&world_prefix))
        .count();
    let listed_atlases = manifest
        .tree_atlases
        .keys()
        .filter(|path| path.starts_with(&world_prefix))
        .count();
    ensure!(
        listed_chunks == 0 && listed_atlases == 0,
        "refused: lod-manifest.json already lists {listed_chunks} tree chunks and {listed_atlases} tree atlas(es) for worldspace {world_id:08x}; pass --force to replace them"
    );
    let rows = tree_world_row_count(connection, world_id)?;
    ensure!(
        rows == 0,
        "refused: the database already has {rows} tree chunks for worldspace {world_id:08x}; pass --force to replace them"
    );
    Ok(())
}

fn tree_has_table(connection: &Connection) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='lod_tree_chunks')",
        [],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
fn tree_row_count(connection: &Connection) -> Result<i64> {
    if !tree_has_table(connection)? {
        return Ok(0);
    }
    Ok(connection.query_row("SELECT count(*) FROM lod_tree_chunks", [], |row| row.get(0))?)
}

fn tree_world_row_count(connection: &Connection, world_id: u32) -> Result<i64> {
    if !tree_has_table(connection)? {
        return Ok(0);
    }
    Ok(connection.query_row(
        "SELECT count(*) FROM lod_tree_chunks WHERE worldspace_id = ?1",
        [world_id],
        |row| row.get(0),
    )?)
}

#[allow(clippy::too_many_arguments)]
fn stage_generation(
    target: &Path,
    transaction: &Transaction<'_>,
    world: WorldFacts,
    retail_skipped: &[SkippedBlock],
    candidates: Vec<TreeBlockCandidate>,
    list: &[crate::lod::retail::lst::TreeTypeEntry],
    list_sha256: &str,
    atlas_dds: &[u8],
    atlas_sha256: &str,
    force: bool,
) -> Result<(StagedGeneration, StagedTreeCore)> {
    let atlas = TextureConverter::convert(atlas_dds, TextureEncoding::ColorSrgb)
        .wrap_err("the tree atlas could not be converted to KTX2")?;
    let metadata = inspect_ktx2(&atlas, TextureEncoding::ColorSrgb)?;
    let (chunks, skipped) =
        compile_tree_candidates(world, candidates, list, list_sha256, atlas_sha256)?;
    let total_skipped = retail_skipped.len() + skipped.len();
    let first_reason = skipped
        .first()
        .or_else(|| retail_skipped.first())
        .map_or("none", |block| block.detail.as_str());
    ensure!(
        !chunks.is_empty(),
        "refused: no block compiled ({total_skipped} skipped); nothing was written. First reason: {first_reason}",
    );

    let manifest_path = Path::new("lod-manifest.json");
    require_private_output(target, manifest_path)?;
    let mut manifest: LodManifest = serde_json::from_slice(&fs::read(target.join(manifest_path))?)
        .wrap_err("refused: lod-manifest.json is not valid")?;
    let mut stale = BTreeSet::new();
    if tree_has_table(transaction)? {
        let mut statement = transaction.prepare(
            "SELECT tier, anchor_x, anchor_y, payload_path FROM lod_tree_chunks WHERE worldspace_id = ?1",
        )?;
        let previous = statement.query_map([world.id], |row| {
            Ok((
                row.get::<_, i32>(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in previous {
            let (tier, x, y, path) = row?;
            let tier = LodTier::from_side_cells(tier)
                .ok_or_else(|| color_eyre::eyre::eyre!("invalid existing tree LOD tier {tier}"))?;
            let key = ChunkKey::new(world.id, tier, ChunkAnchor::new(x, y));
            ensure!(
                path == tree_chunk_payload_path(key),
                "invalid existing tree LOD path {path}"
            );
            stale.insert(path.into());
        }
    }
    ensure!(
        force || stale.is_empty(),
        "refused: the database already has tree chunks for this worldspace"
    );
    if force && !stale.is_empty() {
        transaction.execute(
            "DELETE FROM lod_tree_chunks_spatial WHERE worldspace_id = ?1",
            [world.id],
        )?;
        transaction.execute(
            "DELETE FROM lod_tree_chunks WHERE worldspace_id = ?1",
            [world.id],
        )?;
    }

    let mut staged = StagedGeneration::new(target)?;
    let new = staged.staging_root();
    let (atlas_path, atlas_file_sha256) = publish_tree_atlas(transaction, &new, world.id, &atlas)?;
    let mut paths = BTreeSet::from([PathBuf::from(&atlas_path)]);
    let world_prefix = format!("lod/{:08x}/", world.id);
    manifest
        .tree_chunk_inputs
        .retain(|path, _| !path.starts_with(&world_prefix));
    for (chunk, input) in &chunks {
        let path = tree_chunk_payload_path(chunk.key);
        ensure!(
            paths.insert(PathBuf::from(&path)),
            "duplicate tree LOD chunk {path}"
        );
        publish_tree_chunk(transaction, &new, chunk)?;
        manifest.tree_chunk_inputs.insert(path, input.clone());
    }
    manifest
        .tree_atlases
        .retain(|path, _| !path.starts_with(&world_prefix));
    manifest
        .tree_atlases
        .insert(atlas_path.clone(), atlas_file_sha256.clone());
    manifest.tree_chunks =
        transaction.query_row("SELECT count(*) FROM lod_tree_chunks", [], |row| row.get(0))?;
    manifest.trees_compiler_version = TREE_COMPILER_VERSION;
    let manifest_json = serde_json::to_value(&manifest)?;
    validate_tree_generation(transaction, Some(&manifest_json), &|path| {
        if paths.contains(Path::new(path)) {
            new.join(path)
        } else {
            target.join(path)
        }
    })
    .wrap_err("the pack with tree LOD does not validate")?;
    fs::write(
        new.join(manifest_path),
        serde_json::to_vec_pretty(&manifest_json)?,
    )?;
    paths.insert(manifest_path.into());
    staged.paths = paths;
    staged.stale = stale;

    Ok((
        staged,
        StagedTreeCore {
            chunks,
            skipped,
            atlas_ktx2_bytes: atlas.len(),
            atlas_path,
            atlas_file_sha256,
            atlas_width: metadata.width,
            atlas_height: metadata.height,
            atlas_levels: metadata.levels,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lod::retail::{
        btt::{TreeBillboard, TreeBlock, TreeGroup},
        lst::TreeTypeEntry,
    };
    use shared::lod::LodOrigin;

    const WORLD: WorldFacts = WorldFacts {
        id: 60,
        origin: LodOrigin::new(-96, -96),
    };

    fn atlas_dds() -> Vec<u8> {
        dummy_content::dds::generate(
            &dummy_content::dds::Spec::new(dummy_content::dds::Format::X8R8G8B8, 8, 8),
            &mut dummy_content::rng::Rng::new(0),
        )
        .unwrap()
    }

    fn list() -> Vec<TreeTypeEntry> {
        vec![TreeTypeEntry {
            type_index: 9,
            width: 400.0,
            height: 1200.0,
            atlas_rect: [0.1, 0.2, 0.3, 0.4],
            unknown: 0,
        }]
    }

    fn block() -> TreeBlock {
        TreeBlock {
            groups: vec![TreeGroup {
                type_index: 9,
                billboards: vec![TreeBillboard {
                    position: [18_392.0, -47_685.0, 29.0],
                    rotation_z: 1.25,
                    scale: 1.5,
                    form_id: 0x0001_37C9,
                    tail: [0; 8],
                }],
            }],
        }
    }

    fn candidate(
        cell: (i32, i32),
        parsed: std::result::Result<TreeBlock, String>,
    ) -> TreeBlockCandidate {
        TreeBlockCandidate {
            cell,
            sha256: hash_bytes(format!("{cell:?}").as_bytes()),
            parsed,
        }
    }

    fn pack(root: &Path) {
        let connection = Connection::open(root.join("skyrim_world.db")).unwrap();
        crate::esm::exporter::create_tables(&connection).unwrap();
        fs::write(
            root.join("lod-manifest.json"),
            serde_json::to_vec_pretty(&LodManifest {
                build_identity: "0".repeat(64),
                converter_schema: CONVERTER_SCHEMA_VERSION,
                world_database_schema: 9,
                chunks: 1,
                land_texture_repeats_per_cell: 24.0,
                terrain_sources: BTreeMap::new(),
                compiler_version: 4,
                chunk_inputs: BTreeMap::new(),
                terrain_lod_source: Some(crate::lod::reuse::TERRAIN_SOURCE_RETAIL.to_owned()),
                retail_terrain_import_version: crate::lod::retail_terrain::IMPORT_VERSION,
                retail_terrain_inputs: BTreeMap::from([(
                    "terrain-path".to_owned(),
                    "input-hash".to_owned(),
                )]),
                object_chunks: 0,
                objects_compiler_version: 0,
                object_chunk_inputs: BTreeMap::new(),
                object_atlases: BTreeMap::new(),
                object_normal_atlases: BTreeMap::new(),
                tree_chunks: 0,
                trees_compiler_version: 0,
                tree_chunk_inputs: BTreeMap::new(),
                tree_atlases: BTreeMap::new(),
                reconciliation: None,
            })
            .unwrap(),
        )
        .unwrap();
    }

    fn derive_world(
        root: &Path,
        world: WorldFacts,
        retail_skipped: &[SkippedBlock],
        candidates: Vec<TreeBlockCandidate>,
        force: bool,
    ) -> Result<StagedTreeCore> {
        let mut connection = open_private_world_database(root)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (staged, report) = stage_generation(
            root,
            &transaction,
            world,
            retail_skipped,
            candidates,
            &list(),
            "list-sha",
            &atlas_dds(),
            "atlas-sha",
            force,
        )?;
        staged.publish(root, transaction, || Ok(()))?;
        Ok(report)
    }

    fn derive(
        root: &Path,
        candidates: Vec<TreeBlockCandidate>,
        force: bool,
    ) -> Result<StagedTreeCore> {
        derive_world(root, WORLD, &[], candidates, force)
    }

    #[test]
    fn a_tree_block_compiles_into_a_listed_validated_chunk() {
        let root = tempfile::tempdir().unwrap();
        pack(root.path());
        let before = fs::read(root.path().join("lod-manifest.json")).unwrap();
        let report = derive(root.path(), vec![candidate((4, -12), Ok(block()))], false).unwrap();
        assert_eq!(report.chunks.len(), 1);
        assert!(report.skipped.is_empty());

        let manifest: LodManifest =
            serde_json::from_slice(&fs::read(root.path().join("lod-manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest.tree_chunks, 1);
        assert_eq!(manifest.trees_compiler_version, TREE_COMPILER_VERSION);
        assert_eq!(manifest.tree_chunk_inputs.len(), 1);
        assert_eq!(manifest.tree_atlases.len(), 1);
        assert_ne!(
            before,
            fs::read(root.path().join("lod-manifest.json")).unwrap()
        );
        let connection = Connection::open(root.path().join("skyrim_world.db")).unwrap();
        assert_eq!(tree_row_count(&connection).unwrap(), 1);
        let object_tables: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='lod_object_chunks'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(object_tables, 0);
        crate::lod::trees::validate_tree_lod_package(root.path()).unwrap();

        assert!(derive(root.path(), vec![candidate((4, -12), Ok(block()))], false).is_err());
        derive(root.path(), vec![candidate((4, -12), Ok(block()))], true).unwrap();
        assert_eq!(tree_row_count(&connection).unwrap(), 1);
    }

    #[test]
    fn unaligned_empty_and_corrupt_tree_blocks_are_skipped_and_reported() {
        let root = tempfile::tempdir().unwrap();
        pack(root.path());
        let report = derive(
            root.path(),
            vec![
                candidate((4, -12), Ok(block())),
                candidate((8, -12), Err("truncated".to_owned())),
                candidate((3, -12), Ok(block())),
                candidate((12, -12), Ok(TreeBlock::default())),
            ],
            false,
        )
        .unwrap();
        assert_eq!(report.chunks.len(), 1);
        assert_eq!(report.skipped.len(), 3);
    }

    #[test]
    fn no_chunks_error_includes_retail_read_skips_and_world_checks_are_scoped() {
        let root = tempfile::tempdir().unwrap();
        pack(root.path());
        let read_skip = SkippedBlock {
            level: 4,
            cell: (0, 0),
            class: "block cannot be read",
            detail: "read failed".to_owned(),
        };
        let error = derive_world(
            root.path(),
            WORLD,
            std::slice::from_ref(&read_skip),
            vec![candidate((8, -12), Err("truncated".to_owned()))],
            false,
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("2 skipped"), "{message}");
        assert!(message.contains("truncated"), "{message}");

        let only_read_error =
            derive_world(root.path(), WORLD, &[read_skip], Vec::new(), false).unwrap_err();
        let message = format!("{only_read_error:#}");
        assert!(message.contains("1 skipped"), "{message}");
        assert!(message.contains("read failed"), "{message}");

        // Deriving Tamriel (60) then Solstheim (0x0400_0000) works without --force, while
        // re-deriving Tamriel without --force is refused.
        derive_world(
            root.path(),
            WORLD,
            &[],
            vec![candidate((4, -12), Ok(block()))],
            false,
        )
        .unwrap();
        let other_world = WorldFacts {
            id: 0x0400_0000,
            origin: LodOrigin::new(-96, -96),
        };
        let connection = Connection::open(root.path().join("skyrim_world.db")).unwrap();
        assert!(refuse_existing_tree_lod(root.path(), &connection, WORLD.id).is_err());
        refuse_existing_tree_lod(root.path(), &connection, other_world.id).unwrap();
        derive_world(
            root.path(),
            other_world,
            &[],
            vec![candidate((4, -12), Ok(block()))],
            false,
        )
        .unwrap();
        assert!(refuse_existing_tree_lod(root.path(), &connection, other_world.id).is_err());

        let receipt = merge_receipt_world(
            None,
            WORLD.id,
            serde_json::json!({ "worldspace": { "id": WORLD.id } }),
        )
        .unwrap();
        assert!(receipt_has_world(&receipt, WORLD.id));
        assert!(!receipt_has_world(&receipt, other_world.id));
        let receipt = merge_receipt_world(
            Some(&receipt),
            other_world.id,
            serde_json::json!({ "worldspace": { "id": other_world.id } }),
        )
        .unwrap();
        assert!(receipt_has_world(&receipt, WORLD.id));
        assert!(receipt_has_world(&receipt, other_world.id));
    }
}
