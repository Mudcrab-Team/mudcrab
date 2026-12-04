//! Tree LOD chunk compiler: retail `.btt` + `.lst` blocks into one validated binary chunk per
//! 4-cell block, plus the shared tree atlas (`lod/<world>/trees_atlas.opensky-srgb.ktx2`).
//!
//! Each `.btt` block stores world-space Creation coordinates for its billboards. The compiler
//! subtracts the chunk's south-west cell origin (`[cell_x * 4096, cell_y * 4096, 0]`) so chunk
//! payloads share the same chunk-local convention as terrain and object chunks, while database bounds
//! stay in world-space Creation units.

use super::{
    objects::{
        TREE_TABLES, chunk_origin_cell, create_lod_tables, publish_lod_atlas_file,
        publish_lod_chunk_payload, validate_atlas_ktx2,
    },
    retail::{btt::TreeBlock, lst::TreeTypeEntry},
};
use color_eyre::{
    Result,
    eyre::{WrapErr, ensure},
};
use rusqlite::Connection;
use shared::lod::{
    ChunkAnchor, ChunkKey, CompiledTreeInstance, LodOrigin, LodTier, decode_tree_block,
    encode_tree_block, tree_atlas_path, tree_chunk_payload_path,
};
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};

pub(crate) const TREE_COMPILER_VERSION: u32 = 1;
const CELL_SIZE: f64 = 4096.0;

/// One compiled retail tree LOD chunk (always [`LodTier::Tier4`]).
#[derive(Debug)]
pub struct TreeChunk {
    pub key: ChunkKey,
    pub cells: Vec<(i32, i32)>,
    pub bounds_min: [f32; 3],
    pub bounds_max: [f32; 3],
    pub payload: Vec<u8>,
    pub billboards: usize,
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "block origins are exact multiples of 4,096 well inside f32's exact integer range"
)]
fn cell_to_units(cell: i32) -> f32 {
    (f64::from(cell) * CELL_SIZE) as f32
}

/// Compiles one retail `.btt` block using its worldspace `.lst` type definitions.
pub fn compile_tree_chunk(
    key: ChunkKey,
    origin: LodOrigin,
    block: &TreeBlock,
    tree_list: &[TreeTypeEntry],
) -> Result<TreeChunk> {
    ensure!(
        key.tier == LodTier::Tier4,
        "tree chunk {key:?}: retail tree blocks only exist at tier 4"
    );
    let types: HashMap<i32, &TreeTypeEntry> = tree_list
        .iter()
        .map(|entry| (entry.type_index, entry))
        .collect();
    let (cell_x, cell_y) = chunk_origin_cell(key, origin);
    let block_origin = [cell_to_units(cell_x), cell_to_units(cell_y), 0.0];

    let mut instances = Vec::new();
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for group in &block.groups {
        let entry = types.get(&group.type_index).ok_or_else(|| {
            color_eyre::eyre::eyre!(
                "tree chunk {key:?}: group references unknown tree type index {}",
                group.type_index
            )
        })?;
        ensure!(
            entry.width.is_finite()
                && entry.width > 0.0
                && entry.height.is_finite()
                && entry.height > 0.0
                && entry.atlas_rect.into_iter().all(f32::is_finite),
            "tree chunk {key:?}: tree type {} has non-finite or non-positive entry",
            group.type_index
        );
        for billboard in &group.billboards {
            ensure!(
                billboard.position.into_iter().all(f32::is_finite)
                    && billboard.rotation_z.is_finite()
                    && billboard.scale.is_finite()
                    && billboard.scale > 0.0,
                "tree chunk {key:?}: billboard {:08X} has invalid transform values",
                billboard.form_id
            );
            let half_w = 0.5 * entry.width * billboard.scale;
            let height = entry.height * billboard.scale;
            let wx = billboard.position[0];
            let wy = billboard.position[1];
            let wz = billboard.position[2];
            min[0] = min[0].min(wx - half_w);
            max[0] = max[0].max(wx + half_w);
            min[1] = min[1].min(wy - half_w);
            max[1] = max[1].max(wy + half_w);
            min[2] = min[2].min(wz);
            max[2] = max[2].max(wz + height);
            instances.push(CompiledTreeInstance {
                position: [
                    wx - block_origin[0],
                    wy - block_origin[1],
                    wz - block_origin[2],
                ],
                rotation_z: billboard.rotation_z,
                scale: billboard.scale,
                width: entry.width,
                height: entry.height,
                atlas_rect: entry.atlas_rect,
                form_id: billboard.form_id,
            });
        }
    }
    ensure!(
        !instances.is_empty(),
        "tree chunk {key:?}: the retail tree block has no billboards"
    );
    let payload = encode_tree_block(&instances)
        .wrap_err_with(|| format!("tree chunk {key:?}: failed to encode payload"))?;
    let side = key.tier.side_cells();
    let cells = (0..side)
        .flat_map(|dy| (0..side).map(move |dx| (cell_x + dx, cell_y + dy)))
        .collect();
    Ok(TreeChunk {
        key,
        cells,
        bounds_min: min,
        bounds_max: max,
        payload,
        billboards: instances.len(),
    })
}

/// Creates the additive tree LOD tables when tree LOD chunks are published.
pub fn create_tree_chunk_tables(connection: &Connection) -> Result<()> {
    create_lod_tables(connection, TREE_TABLES)
}

/// Writes the worldspace's shared tree atlas, validates it, and records its row in `lod_tree_atlases`.
pub fn publish_tree_atlas(
    connection: &Connection,
    staging_root: &Path,
    worldspace_id: u32,
    ktx2: &[u8],
) -> Result<(String, String)> {
    publish_lod_atlas_file(
        connection,
        staging_root,
        worldspace_id,
        tree_atlas_path(worldspace_id),
        ktx2,
        TREE_TABLES,
    )
}

/// Publishes one compiled tree chunk into staging and records its row + R-tree entry.
pub fn publish_tree_chunk(
    connection: &Connection,
    staging_root: &Path,
    chunk: &TreeChunk,
) -> Result<()> {
    publish_lod_chunk_payload(
        connection,
        staging_root,
        chunk.key,
        &chunk.cells,
        chunk.bounds_min,
        chunk.bounds_max,
        tree_chunk_payload_path(chunk.key),
        &chunk.payload,
        |bytes| decode_tree_block(bytes).map(|_| ()).map_err(Into::into),
        TREE_TABLES,
    )
}

/// Identity of the inputs of one tree chunk, recorded in `lod-manifest.json` under `tree_chunk_inputs`.
pub fn tree_chunk_input_hash(
    key: ChunkKey,
    origin: LodOrigin,
    block_sha256: &str,
    list_sha256: &str,
    atlas_sha256: &str,
) -> Result<String> {
    Ok(crate::cache::hash_bytes(&serde_json::to_vec(
        &serde_json::json!({
            "compiler": TREE_COMPILER_VERSION,
            "worldspace": key.worldspace_id,
            "tier": key.tier.side_cells(),
            "anchor": [key.anchor.x, key.anchor.y],
            "origin": [origin.grid_x, origin.grid_y],
            "block": block_sha256,
            "list": list_sha256,
            "atlas": atlas_sha256,
        }),
    )?))
}

/// Checks the tree LOD of a pack against `lod-manifest.json`, failing closed on any mismatch.
pub(crate) fn validate_tree_lod_package(root: &Path) -> Result<()> {
    let database_path = root.join("skyrim_world.db");
    let manifest_path = root.join("lod-manifest.json");
    let manifest: Option<serde_json::Value> = if manifest_path.is_file() {
        Some(
            serde_json::from_slice(&std::fs::read(&manifest_path)?)
                .wrap_err("lod-manifest.json is not valid JSON")?,
        )
    } else {
        None
    };
    if !database_path.is_file() {
        return validate_no_tree_table(manifest.as_ref(), "skyrim_world.db");
    }
    let connection =
        Connection::open_with_flags(&database_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .wrap_err("failed to open the world database to check tree LOD")?;
    validate_tree_generation(&connection, manifest.as_ref(), &|path| root.join(path))
}

fn validate_no_tree_table(manifest: Option<&serde_json::Value>, missing: &str) -> Result<()> {
    ensure!(
        manifest.is_none_or(|manifest| {
            manifest["tree_chunks"]
                .as_u64()
                .is_none_or(|count| count == 0)
                && manifest["tree_chunk_inputs"]
                    .as_object()
                    .is_none_or(serde_json::Map::is_empty)
                && manifest["tree_atlases"]
                    .as_object()
                    .is_none_or(serde_json::Map::is_empty)
        }),
        "lod-manifest.json lists tree LOD but the pack has no {missing}"
    );
    Ok(())
}

fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn ensure_no_orphan_spatial_rows(connection: &Connection) -> Result<()> {
    let has_spatial: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='lod_tree_chunks_spatial')",
        [],
        |row| row.get(0),
    )?;
    if has_spatial {
        let spatial_rows: u64 =
            connection.query_row("SELECT count(*) FROM lod_tree_chunks_spatial", [], |row| {
                row.get(0)
            })?;
        ensure!(
            spatial_rows == 0,
            "the tree chunk spatial index has {spatial_rows} entries for 0 chunks"
        );
    }
    Ok(())
}

/// Validates unpublished tree LOD rows and payloads before a derive replaces active files.
pub(crate) fn validate_tree_generation(
    connection: &Connection,
    manifest: Option<&serde_json::Value>,
    payload: &impl Fn(&str) -> std::path::PathBuf,
) -> Result<()> {
    let listed = manifest.and_then(|manifest| manifest["tree_chunks"].as_u64());
    let inputs = manifest
        .and_then(|manifest| manifest["tree_chunk_inputs"].as_object())
        .map_or_else(serde_json::Map::new, Clone::clone);
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='lod_tree_chunks')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        ensure_no_orphan_spatial_rows(connection)?;
        validate_tree_atlases(payload, connection, manifest, &BTreeSet::new())?;
        return validate_no_tree_table(manifest, "lod_tree_chunks table");
    }
    let rows: u64 =
        connection.query_row("SELECT count(*) FROM lod_tree_chunks", [], |row| row.get(0))?;
    if rows == 0 && listed.is_none_or(|count| count == 0) && inputs.is_empty() {
        ensure_no_orphan_spatial_rows(connection)?;
        validate_tree_atlases(payload, connection, manifest, &BTreeSet::new())?;
        return validate_no_tree_table(manifest, "tree chunks");
    }
    ensure!(
        manifest.is_some(),
        "the database lists {rows} tree chunks but lod-manifest.json is missing"
    );
    ensure!(
        listed == Some(rows) && inputs.len() as u64 == rows,
        "tree LOD disagrees: lod-manifest.json lists {listed:?} chunks and {} input proofs, the database has {rows} rows",
        inputs.len()
    );
    ensure!(
        manifest
            .and_then(|manifest| manifest["trees_compiler_version"].as_u64())
            .is_some_and(|version| version > 0),
        "lod-manifest.json has no trees_compiler_version for its tree chunks"
    );
    let mut spatial_stmt = connection
        .prepare(
            "SELECT worldspace_id, tier, anchor_x, anchor_y, minX, maxX, minY, maxY \
             FROM lod_tree_chunks_spatial",
        )
        .wrap_err("the database has tree chunks but no spatial index for them")?;
    let spatial_rows = spatial_stmt
        .query_map([], |row| {
            Ok((
                (
                    row.get::<_, u32>(0)?,
                    row.get::<_, i32>(1)?,
                    row.get::<_, i32>(2)?,
                    row.get::<_, i32>(3)?,
                ),
                (
                    row.get::<_, f64>(4)?,
                    row.get::<_, f64>(5)?,
                    row.get::<_, f64>(6)?,
                    row.get::<_, f64>(7)?,
                ),
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let spatial = spatial_rows.len() as u64;
    ensure!(
        spatial == rows,
        "the tree chunk spatial index has {spatial} entries for {rows} chunks"
    );
    type SpatialKey = (u32, i32, i32, i32);
    type SpatialBounds = (f64, f64, f64, f64);
    let mut spatial_by_key: HashMap<SpatialKey, Vec<SpatialBounds>> = HashMap::new();
    for (key, bounds) in spatial_rows {
        spatial_by_key.entry(key).or_default().push(bounds);
    }
    let mut statement = connection.prepare(
        "SELECT worldspace_id, tier, anchor_x, anchor_y, payload_path, content_hash, \
         bounds_min_x, bounds_min_y, bounds_min_z, bounds_max_x, bounds_max_y, bounds_max_z \
         FROM lod_tree_chunks ORDER BY worldspace_id, tier, anchor_x, anchor_y",
    )?;
    let listed_rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, i32>(1)?,
                row.get::<_, i32>(2)?,
                row.get::<_, i32>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, f64>(6)?,
                row.get::<_, f64>(7)?,
                row.get::<_, f64>(8)?,
                row.get::<_, f64>(9)?,
                row.get::<_, f64>(10)?,
                row.get::<_, f64>(11)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut atlas_worlds = BTreeSet::new();
    for (
        worldspace,
        tier_side,
        anchor_x,
        anchor_y,
        path,
        hash,
        bounds_min_x,
        bounds_min_y,
        bounds_min_z,
        bounds_max_x,
        bounds_max_y,
        bounds_max_z,
    ) in listed_rows
    {
        let tier = LodTier::from_side_cells(tier_side)
            .ok_or_else(|| color_eyre::eyre::eyre!("tree chunk row {path} has tier {tier_side}"))?;
        ensure!(
            tier == LodTier::Tier4,
            "tree chunk row {path} has unexpected tier {:?}",
            tier
        );
        for (axis, min, max) in [
            ("X", bounds_min_x, bounds_max_x),
            ("Y", bounds_min_y, bounds_max_y),
            ("Z", bounds_min_z, bounds_max_z),
        ] {
            ensure!(
                min.is_finite() && max.is_finite() && min <= max,
                "tree chunk {path} has non-finite or unordered {axis} bounds: {min}..={max}"
            );
        }
        let spatial_entries = spatial_by_key
            .get(&(worldspace, tier_side, anchor_x, anchor_y))
            .ok_or_else(|| {
                color_eyre::eyre::eyre!(
                    "tree chunk {path} has no matching entry in lod_tree_chunks_spatial"
                )
            })?;
        ensure!(
            spatial_entries.len() == 1,
            "tree chunk {path} has {} entries in lod_tree_chunks_spatial, expected 1",
            spatial_entries.len()
        );
        let (sp_min_x, sp_max_x, sp_min_y, sp_max_y) = spatial_entries[0];
        for (axis, min, max) in [("X", sp_min_x, sp_max_x), ("Y", sp_min_y, sp_max_y)] {
            ensure!(
                min.is_finite() && max.is_finite() && min <= max,
                "tree chunk {path} has non-finite or unordered spatial {axis} bounds: {min}..={max}"
            );
        }
        ensure!(
            sp_min_x <= bounds_min_x
                && sp_max_x >= bounds_max_x
                && sp_min_y <= bounds_min_y
                && sp_max_y >= bounds_max_y,
            "tree chunk {path} spatial bounds ({sp_min_x}..={sp_max_x}, {sp_min_y}..={sp_max_y}) do not enclose chunk bounds ({bounds_min_x}..={bounds_max_x}, {bounds_min_y}..={bounds_max_y})"
        );
        let key = ChunkKey::new(worldspace, tier, ChunkAnchor::new(anchor_x, anchor_y));
        ensure!(
            path == tree_chunk_payload_path(key),
            "tree chunk row {path} is not the canonical path of its key"
        );
        ensure!(
            inputs
                .get(&path)
                .and_then(serde_json::Value::as_str)
                .is_some_and(is_lowercase_sha256),
            "tree chunk {path} has missing or invalid input proof in lod-manifest.json"
        );
        let bytes = std::fs::read(payload(&path))
            .wrap_err_with(|| format!("listed tree chunk {path} is missing or unreadable"))?;
        ensure!(
            crate::cache::hash_bytes(&bytes) == hash,
            "listed tree chunk {path} does not match its recorded SHA-256"
        );
        decode_tree_block(&bytes)
            .wrap_err_with(|| format!("listed tree chunk {path} is damaged"))?;
        atlas_worlds.insert(worldspace);
    }
    validate_tree_atlases(payload, connection, manifest, &atlas_worlds)?;
    Ok(())
}

fn validate_tree_atlases(
    payload: &impl Fn(&str) -> std::path::PathBuf,
    connection: &Connection,
    manifest: Option<&serde_json::Value>,
    needed: &BTreeSet<u32>,
) -> Result<()> {
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='lod_tree_atlases')",
        [],
        |row| row.get(0),
    )?;
    let rows: Vec<(u32, String, String)> = if has_table {
        connection
            .prepare("SELECT worldspace_id, payload_path, content_hash FROM lod_tree_atlases ORDER BY worldspace_id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?
    } else {
        Vec::new()
    };
    let listed = manifest
        .and_then(|manifest| manifest["tree_atlases"].as_object())
        .map_or_else(serde_json::Map::new, Clone::clone);
    for world in needed {
        ensure!(
            rows.iter().any(|(id, _, _)| id == world),
            "tree chunks of worldspace {world:08x} exist but the database has no tree atlas row for it"
        );
    }
    ensure!(
        rows.len() == listed.len(),
        "tree LOD disagrees: lod-manifest.json lists {} atlases, the database has {}",
        listed.len(),
        rows.len()
    );
    for (world, path, hash) in rows {
        ensure!(
            needed.contains(&world),
            "the tree atlas of worldspace {world:08x} has no tree chunks that use it"
        );
        ensure!(
            path == tree_atlas_path(world),
            "tree atlas row {path} is not the canonical path of worldspace {world:08x}"
        );
        ensure!(
            listed.get(&path).and_then(serde_json::Value::as_str) == Some(hash.as_str()),
            "tree atlas {path} is not listed in lod-manifest.json with its SHA-256"
        );
        let bytes = std::fs::read(payload(&path))
            .wrap_err_with(|| format!("listed tree atlas {path} is missing or unreadable"))?;
        ensure!(
            crate::cache::hash_bytes(&bytes) == hash,
            "listed tree atlas {path} does not match its recorded SHA-256"
        );
        validate_atlas_ktx2(&bytes)
            .wrap_err_with(|| format!("listed tree atlas {path} is damaged"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lod::{
        objects::chunk_key_for_block,
        retail::btt::{TreeBillboard, TreeGroup},
    };
    use tempfile::TempDir;

    fn sample_block() -> TreeBlock {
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

    fn sample_list() -> Vec<TreeTypeEntry> {
        vec![TreeTypeEntry {
            type_index: 9,
            width: 400.0,
            height: 1200.0,
            atlas_rect: [0.1, 0.2, 0.3, 0.4],
            unknown: 0,
        }]
    }

    fn sample_atlas_ktx2() -> Vec<u8> {
        let dds = dummy_content::dds::generate(
            &dummy_content::dds::Spec::new(dummy_content::dds::Format::X8R8G8B8, 8, 8),
            &mut dummy_content::rng::Rng::new(0),
        )
        .unwrap();
        crate::texture::TextureConverter::convert(&dds, crate::texture::TextureEncoding::ColorSrgb)
            .unwrap()
    }

    #[test]
    fn compiles_tree_block_relative_to_chunk_origin_with_world_bounds() {
        let origin = LodOrigin::new(-96, -96);
        let key = chunk_key_for_block(0x3c, origin, 4, 4, -12).unwrap();
        let chunk = compile_tree_chunk(key, origin, &sample_block(), &sample_list()).unwrap();
        assert_eq!(chunk.billboards, 1);
        assert_eq!(chunk.cells.len(), 16);
        // SW corner of block (4, -12) is (16384, -49152).
        let decoded = decode_tree_block(&chunk.payload).unwrap();
        assert_eq!(decoded.len(), 1);
        let assert_vec3_close = |actual: [f32; 3], expected: [f32; 3]| {
            for i in 0..3 {
                assert!(
                    (actual[i] - expected[i]).abs() < 1e-4,
                    "axis {i}: {actual:?} vs {expected:?}"
                );
            }
        };
        assert_vec3_close(
            decoded[0].position,
            [18_392.0 - 16_384.0, -47_685.0 + 49_152.0, 29.0],
        );
        assert_eq!(decoded[0].form_id, 0x0001_37C9);
        assert_vec3_close(
            chunk.bounds_min,
            [18_392.0 - 300.0, -47_685.0 - 300.0, 29.0],
        );
        assert_vec3_close(
            chunk.bounds_max,
            [18_392.0 + 300.0, -47_685.0 + 300.0, 1829.0],
        );
    }

    #[test]
    fn refuses_unknown_tree_type_and_empty_blocks() {
        let origin = LodOrigin::new(0, 0);
        let key = chunk_key_for_block(0x3c, origin, 4, 0, 0).unwrap();
        assert!(compile_tree_chunk(key, origin, &sample_block(), &[]).is_err());
        assert!(compile_tree_chunk(key, origin, &TreeBlock::default(), &sample_list()).is_err());
    }

    #[test]
    fn published_tree_package_validates_and_detects_damage() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let connection = Connection::open(root.join("skyrim_world.db")).unwrap();
        let origin = LodOrigin::new(0, 0);
        let key = chunk_key_for_block(0x3c, origin, 4, 0, 0).unwrap();
        let block = TreeBlock {
            groups: vec![TreeGroup {
                type_index: 9,
                billboards: vec![TreeBillboard {
                    position: [100.0, 200.0, 10.0],
                    rotation_z: 0.5,
                    scale: 1.0,
                    form_id: 42,
                    tail: [0; 8],
                }],
            }],
        };
        let chunk = compile_tree_chunk(key, origin, &block, &sample_list()).unwrap();
        let (atlas_path, atlas_hash) =
            publish_tree_atlas(&connection, root, 0x3c, &sample_atlas_ktx2()).unwrap();
        publish_tree_chunk(&connection, root, &chunk).unwrap();
        let path = tree_chunk_payload_path(key);
        let input_hash = tree_chunk_input_hash(key, origin, "aa", "bb", "cc").unwrap();
        let manifest = serde_json::json!({
            "tree_chunks": 1,
            "trees_compiler_version": TREE_COMPILER_VERSION,
            "tree_chunk_inputs": { &path: input_hash },
            "tree_atlases": { &atlas_path: atlas_hash },
        });
        std::fs::write(
            root.join("lod-manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        validate_tree_lod_package(root).unwrap();

        let chunk_file = root.join(&path);
        let mut damaged = std::fs::read(&chunk_file).unwrap();
        damaged[0] = b'Z';
        std::fs::write(&chunk_file, damaged).unwrap();
        assert!(validate_tree_lod_package(root).is_err());
    }

    #[test]
    fn rejects_orphan_tree_atlas_without_chunks() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let connection = Connection::open(root.join("skyrim_world.db")).unwrap();
        let (atlas_path, atlas_hash) =
            publish_tree_atlas(&connection, root, 0x3c, &sample_atlas_ktx2()).unwrap();
        let manifest = serde_json::json!({
            "tree_chunks": 0,
            "tree_chunk_inputs": {},
            "tree_atlases": { &atlas_path: atlas_hash },
        });
        std::fs::write(
            root.join("lod-manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        assert!(validate_tree_lod_package(root).is_err());
    }

    #[test]
    fn rejects_spatial_key_mismatch_and_non_enclosing_bounds() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let connection = Connection::open(root.join("skyrim_world.db")).unwrap();
        let origin = LodOrigin::new(0, 0);
        let key = chunk_key_for_block(0x3c, origin, 4, 0, 0).unwrap();
        let block = sample_block();
        let chunk = compile_tree_chunk(key, origin, &block, &sample_list()).unwrap();
        let (atlas_path, atlas_hash) =
            publish_tree_atlas(&connection, root, 0x3c, &sample_atlas_ktx2()).unwrap();
        publish_tree_chunk(&connection, root, &chunk).unwrap();
        let path = tree_chunk_payload_path(key);
        let input_hash = tree_chunk_input_hash(key, origin, "aa", "bb", "cc").unwrap();
        let manifest = serde_json::json!({
            "tree_chunks": 1,
            "trees_compiler_version": TREE_COMPILER_VERSION,
            "tree_chunk_inputs": { &path: input_hash },
            "tree_atlases": { &atlas_path: atlas_hash },
        });
        std::fs::write(
            root.join("lod-manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        validate_tree_lod_package(root).unwrap();

        // Corrupt spatial key anchor_x without changing the spatial row count.
        connection
            .execute(
                "UPDATE lod_tree_chunks_spatial SET anchor_x = anchor_x + 1",
                [],
            )
            .unwrap();
        assert!(validate_tree_lod_package(root).is_err());

        // Restore key, then shrink spatial bounds by a small delta so slight contraction is rejected.
        connection
            .execute(
                "UPDATE lod_tree_chunks_spatial SET anchor_x = anchor_x - 1, maxX = ?1",
                [f64::from(chunk.bounds_max[0]) - 0.05],
            )
            .unwrap();
        assert!(validate_tree_lod_package(root).is_err());

        // Restore spatial maxX, then invert chunk Z bounds.
        connection
            .execute(
                "UPDATE lod_tree_chunks_spatial SET maxX = ?1",
                [f64::from(chunk.bounds_max[0]) + 1.0],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE lod_tree_chunks SET bounds_min_z = 20.0, bounds_max_z = 10.0",
                [],
            )
            .unwrap();
        assert!(validate_tree_lod_package(root).is_err());

        // Restore Z bounds, then null out the manifest input proof.
        connection
            .execute(
                "UPDATE lod_tree_chunks SET bounds_min_z = ?1, bounds_max_z = ?2",
                [chunk.bounds_min[2], chunk.bounds_max[2]],
            )
            .unwrap();
        let null_manifest = serde_json::json!({
            "tree_chunks": 1,
            "trees_compiler_version": TREE_COMPILER_VERSION,
            "tree_chunk_inputs": { &path: serde_json::Value::Null },
            "tree_atlases": { &atlas_path: atlas_hash },
        });
        std::fs::write(
            root.join("lod-manifest.json"),
            serde_json::to_vec_pretty(&null_manifest).unwrap(),
        )
        .unwrap();
        assert!(validate_tree_lod_package(root).is_err());
    }

    #[test]
    fn rejects_orphan_spatial_row_when_tree_chunks_empty() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let connection = Connection::open(root.join("skyrim_world.db")).unwrap();
        create_lod_tables(&connection, TREE_TABLES).unwrap();
        connection
            .execute(
                "INSERT INTO lod_tree_chunks_spatial (id, minX, maxX, minY, maxY, worldspace_id, tier, anchor_x, anchor_y) VALUES (1, 0.0, 100.0, 0.0, 100.0, 60, 4, 0, 0)",
                [],
            )
            .unwrap();
        let manifest = serde_json::json!({
            "tree_chunks": 0,
            "tree_chunk_inputs": {},
            "tree_atlases": {},
        });
        std::fs::write(
            root.join("lod-manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        assert!(validate_tree_lod_package(root).is_err());
    }
}
