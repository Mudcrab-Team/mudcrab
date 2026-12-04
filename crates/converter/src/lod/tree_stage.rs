//! Reading retail tree LOD from the game data and compiling it for a pack. Shared by
//! `converter derive-tree-lod` and the conversion pipeline (normal run and metadata rebuild).
//!
//! Reads level-4 `.btt` blocks, the `<world>.lst` tree type list, and `<world>treelod.dds` from the
//! Skyrim `Data` folder, loose files first and then `.bsa` archives, through the converter's archive
//! reader.

use super::{
    object_stage::{
        Provider, SkippedBlock, WorldFacts, describe, extract_archive_providers, providers,
        providers_in_archives, read_provider_bytes, read_valid_dds_from_providers,
    },
    objects::chunk_key_for_block,
    trees::{
        TREE_COMPILER_VERSION, TreeChunk, compile_tree_chunk, publish_tree_atlas,
        publish_tree_chunk, tree_chunk_input_hash,
    },
};
use crate::{
    cache::hash_bytes,
    config::PipelineConfig,
    lod::retail::{
        btt::{TreeBlock, parse_tree_block},
        lst::{TreeTypeEntry, parse_tree_list},
        name::{RetailLodKind, parse_lod_file_name},
    },
};
use color_eyre::{
    Result,
    eyre::{WrapErr, bail, ensure},
};
use log::warn;
use rusqlite::Connection;
use shared::lod::{LodOrigin, tree_chunk_payload_path};
use std::path::{Path, PathBuf};

/// Path of a world's retail tree type list inside the game data folder.
pub(crate) fn tree_list_path(world_file: &str) -> String {
    format!("meshes/terrain/{world_file}/trees/{world_file}.lst")
}

/// Path of a world's retail tree LOD atlas DDS inside the game data folder.
pub(crate) fn tree_dds_atlas_path(world_file: &str) -> String {
    format!("textures/terrain/{world_file}/trees/{world_file}treelod.dds")
}

/// One `.btt` block read from game data, before compilation.
pub struct TreeBlockCandidate {
    pub cell: (i32, i32),
    pub sha256: String,
    pub parsed: std::result::Result<TreeBlock, String>,
}

/// The `.btt` blocks, `.lst`, and tree atlas read for one worldspace.
pub(crate) struct RetailTrees {
    pub blocks: Vec<TreeBlockCandidate>,
    pub list: Vec<TreeTypeEntry>,
    pub list_sha256: String,
    pub atlas_dds: Vec<u8>,
    pub sources: Vec<serde_json::Value>,
    pub skipped: Vec<SkippedBlock>,
}

pub(crate) enum RetailTreeRead {
    Found(RetailTrees),
    NoBlocks(String),
}

/// Whether `path` is a retail level-4 tree LOD file (`.btt`, `.lst`, or `treelod.dds`).
fn is_tree_stage_path(path: &str) -> bool {
    let is_tree_block = parse_lod_file_name(path)
        .is_some_and(|name| name.kind == RetailLodKind::Tree && name.level == Some(4))
        && path.starts_with("meshes/");
    let is_list = path.starts_with("meshes/terrain/") && path.ends_with(".lst");
    let is_atlas = path.starts_with("textures/terrain/") && path.ends_with("treelod.dds");
    is_tree_block || is_list || is_atlas
}

fn is_world_tree_block(path: &str, world_file: &str) -> bool {
    parse_lod_file_name(path).is_some_and(|name| {
        name.kind == RetailLodKind::Tree && name.world == world_file && name.level == Some(4)
    }) && path.starts_with("meshes/")
}

/// Reads the level-4 `.btt` blocks, `<world>.lst`, and `<world>treelod.dds` of `world_file`.
pub(crate) fn read_retail_trees(
    data: &Path,
    world_file: &str,
    scratch: &Path,
    verify_archive: &mut dyn FnMut(&str, &Path) -> Result<serde_json::Value>,
) -> Result<RetailTreeRead> {
    let list_name = tree_list_path(world_file);
    let atlas_name = tree_dds_atlas_path(world_file);
    let wanted = |path: &str| {
        path == list_name || path == atlas_name || is_world_tree_block(path, world_file)
    };
    let (found, index) = providers(data, &wanted)?;
    read_retail_trees_from_catalog(world_file, &found, &index, scratch, verify_archive)
}

fn read_retail_trees_from_catalog(
    world_file: &str,
    found: &std::collections::BTreeMap<String, Vec<Provider>>,
    index: &crate::lod::near_match::FileIndex,
    scratch: &Path,
    verify_archive: &mut dyn FnMut(&str, &Path) -> Result<serde_json::Value>,
) -> Result<RetailTreeRead> {
    let list_name = tree_list_path(world_file);
    let atlas_name = tree_dds_atlas_path(world_file);
    if !found
        .keys()
        .any(|path| is_world_tree_block(path, world_file))
    {
        let block = format!("meshes/terrain/{world_file}/trees/{world_file}.4.<x>.<y>.btt");
        return Ok(RetailTreeRead::NoBlocks(
            index.describe_missing(&[&block], Some(world_file)),
        ));
    }
    ensure!(
        found.contains_key(&list_name),
        "refused: tree LOD blocks exist for `{world_file}` but {} is missing ({})",
        list_name,
        index.describe_missing(&[&list_name], Some(world_file))
    );
    ensure!(
        found.contains_key(&atlas_name),
        "refused: tree LOD blocks exist for `{world_file}` but {} is missing ({})",
        atlas_name,
        index.describe_missing(&[&atlas_name], Some(world_file))
    );

    let (mut sources, extracted) = extract_archive_providers(found, scratch, verify_archive)?;
    let list_options = found
        .get(&list_name)
        .ok_or_else(|| color_eyre::eyre::eyre!("{list_name} was listed and then lost"))?;
    let (list_bytes, list_providers) =
        match read_provider_bytes(&list_name, list_options, &extracted)? {
            Ok(read) => read,
            Err(conflict) => bail!("refused: the tree list is ambiguous: {conflict}"),
        };
    let list = parse_tree_list(&list_bytes)
        .map_err(|error| color_eyre::eyre::eyre!("refused: {list_name} is invalid: {error}"))?;
    let list_sha256 = hash_bytes(&list_bytes);
    sources.push(serde_json::json!({
        "file": list_name,
        "providers": list_providers.iter().map(describe).collect::<Vec<_>>(),
        "sha256": list_sha256,
        "entries": list.len(),
    }));

    let atlas_dds =
        read_valid_dds_from_providers(found, &extracted, &atlas_name, "tree atlas", &mut sources)?;

    let mut blocks = Vec::new();
    let mut skipped = Vec::new();
    let mut loose = 0usize;
    for (relative, options) in found
        .iter()
        .filter(|(path, _)| is_world_tree_block(path, world_file))
    {
        let Some(name) = parse_lod_file_name(relative) else {
            skipped.push(SkippedBlock {
                level: 4,
                cell: (0, 0),
                class: "block file name cannot be parsed",
                detail: format!("{relative}: unrecognised tree LOD file name"),
            });
            continue;
        };
        let Some(cell) = name.cell else {
            skipped.push(SkippedBlock {
                level: 4,
                cell: (0, 0),
                class: "block file name lacks cell coordinates",
                detail: format!("{relative}: parsed tree LOD file name has no cell coordinates"),
            });
            continue;
        };
        let read = match read_provider_bytes(relative, options, &extracted) {
            Ok(read) => read,
            Err(error) => {
                skipped.push(SkippedBlock {
                    level: 4,
                    cell,
                    class: "block cannot be read",
                    detail: format!("{relative}: {error:#}"),
                });
                continue;
            }
        };
        match read {
            Err(conflict) => skipped.push(SkippedBlock {
                level: 4,
                cell,
                class: "several providers with different bytes",
                detail: conflict,
            }),
            Ok((bytes, used_providers)) => {
                loose += used_providers
                    .iter()
                    .filter(|provider| matches!(provider, Provider::Loose(_)))
                    .count();
                let parsed = parse_tree_block(&bytes).map_err(|error| format!("{error:#}"));
                blocks.push(TreeBlockCandidate {
                    cell,
                    sha256: hash_bytes(&bytes),
                    parsed,
                });
            }
        }
    }
    sources.push(serde_json::json!({
        "blocks": blocks.len() + skipped.len(),
        "loose_files_used": loose,
    }));
    Ok(RetailTreeRead::Found(RetailTrees {
        blocks,
        list,
        list_sha256,
        atlas_dds,
        sources,
        skipped,
    }))
}

pub(crate) type CompiledTrees = (Vec<(TreeChunk, String)>, Vec<SkippedBlock>);

pub(crate) fn compile_tree_candidates(
    world: WorldFacts,
    candidates: Vec<TreeBlockCandidate>,
    list: &[TreeTypeEntry],
    list_sha256: &str,
    atlas_sha256: &str,
) -> Result<CompiledTrees> {
    let mut skipped = Vec::new();
    let mut chunks = Vec::new();
    for candidate in candidates {
        let block = match &candidate.parsed {
            Ok(block) => block,
            Err(reason) => {
                skipped.push(SkippedBlock {
                    level: 4,
                    cell: candidate.cell,
                    class: "block cannot be read",
                    detail: reason.clone(),
                });
                continue;
            }
        };
        if block.billboard_count() == 0 {
            skipped.push(SkippedBlock {
                level: 4,
                cell: candidate.cell,
                class: "empty tree block",
                detail: format!(
                    "level-4 block ({}, {}) has 0 billboards",
                    candidate.cell.0, candidate.cell.1
                ),
            });
            continue;
        }
        let key = match chunk_key_for_block(
            world.id,
            world.origin,
            4,
            candidate.cell.0,
            candidate.cell.1,
        ) {
            Ok(key) => key,
            Err(error) => {
                skipped.push(SkippedBlock {
                    level: 4,
                    cell: candidate.cell,
                    class: "block is not on the LOD grid",
                    detail: format!("{error:#}"),
                });
                continue;
            }
        };
        match compile_tree_chunk(key, world.origin, block, list) {
            Ok(chunk) => {
                let input = tree_chunk_input_hash(
                    key,
                    world.origin,
                    &candidate.sha256,
                    list_sha256,
                    atlas_sha256,
                )?;
                chunks.push((chunk, input));
            }
            Err(error) => skipped.push(SkippedBlock {
                level: 4,
                cell: candidate.cell,
                class: "block refused by the compiler",
                detail: format!("{error:#}"),
            }),
        }
    }
    Ok((chunks, skipped))
}

#[derive(Debug, Default)]
pub(crate) struct TreeLodStage {
    pub chunks: Vec<(String, String)>,
    pub atlases: Vec<(String, String)>,
    pub billboards: usize,
    pub compiler_version: u32,
    pub notices: Vec<String>,
    pub warnings: Vec<String>,
}

/// Compiles retail tree LOD for every worldspace with terrain LOD into `staging` and `connection`,
/// reading only archives activated by `selected_plugins` (plus unowned/loose overrides).
pub(crate) fn build_tree_lod(
    config: &PipelineConfig,
    staging: &Path,
    connection: &Connection,
    selected_plugins: &[PathBuf],
) -> Result<TreeLodStage> {
    let mut stage = TreeLodStage::default();
    if config.mo2.is_some() {
        stage.warnings.push(
            "tree LOD was not built: the .btt/.lst files and tree atlas are read from the Data folder, which an MO2 selection does not provide"
                .to_owned(),
        );
        return Ok(stage);
    }
    let worlds: Vec<(u32, Option<String>, i32, i32)> = connection
        .prepare(
            "SELECT w.id, w.editor_id, w.lod_origin_x, w.lod_origin_y FROM worldspaces w \
             WHERE w.lod_origin_x IS NOT NULL AND w.lod_origin_y IS NOT NULL \
             AND EXISTS(SELECT 1 FROM lod_chunks c WHERE c.worldspace_id = w.id) ORDER BY w.id",
        )?
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    if worlds.is_empty() {
        return Ok(stage);
    }
    let active_archives =
        crate::pipeline::active_data_bsa_paths(&config.data_dir, selected_plugins)?;
    let (catalog_found, catalog_index) =
        providers_in_archives(&config.data_dir, &active_archives, &is_tree_stage_path)?;
    let scratch = tempfile::tempdir().wrap_err("failed to create a scratch folder for tree LOD")?;
    let mut without = 0usize;
    let mut verify = |name: &str, path: &Path| -> Result<serde_json::Value> {
        Ok(serde_json::json!({ "archive": name, "path": path }))
    };
    for (id, editor_id, origin_x, origin_y) in worlds {
        let Some(editor_id) = editor_id else {
            stage.warnings.push(format!(
                "tree LOD skipped for worldspace {id:08X}: it has no editor id"
            ));
            continue;
        };
        let file_name = editor_id.to_ascii_lowercase();
        if file_name.is_empty() || file_name.contains(['/', '\\', '.']) {
            stage.warnings.push(format!(
                "tree LOD skipped for worldspace {id:08X}: `{editor_id}` is not a usable file name"
            ));
            continue;
        }
        let list_name = tree_list_path(&file_name);
        let atlas_name = tree_dds_atlas_path(&file_name);
        let world_found: std::collections::BTreeMap<String, Vec<Provider>> = catalog_found
            .iter()
            .filter(|(path, _)| {
                path.as_str() == list_name
                    || path.as_str() == atlas_name
                    || is_world_tree_block(path, &file_name)
            })
            .map(|(path, list)| (path.clone(), list.clone()))
            .collect();
        let world_scratch = scratch.path().join(format!("tree-world-{id:08x}"));
        let retail = match read_retail_trees_from_catalog(
            &file_name,
            &world_found,
            &catalog_index,
            &world_scratch,
            &mut verify,
        ) {
            Ok(RetailTreeRead::Found(retail)) => retail,
            Ok(RetailTreeRead::NoBlocks(_)) => {
                without += 1;
                continue;
            }
            Err(error) => {
                let message = format!("tree LOD {editor_id}: world skipped: {error:#}");
                warn!("{message}");
                stage.warnings.push(message);
                continue;
            }
        };
        let world = WorldFacts {
            id,
            origin: LodOrigin::new(origin_x, origin_y),
        };
        let atlas_sha256 = hash_bytes(&retail.atlas_dds);
        let atlas = crate::texture::TextureConverter::convert_with_options(
            &retail.atlas_dds,
            crate::texture::TextureEncoding::ColorSrgb,
            config.texture_fallback_quality,
            config.texture_uastc_level,
            config.texture_zstd_level,
        )
        .wrap_err_with(|| format!("the tree atlas of {editor_id} could not be converted"))?;
        crate::texture::inspect_ktx2(&atlas, crate::texture::TextureEncoding::ColorSrgb)
            .wrap_err_with(|| format!("the tree atlas of {editor_id} is not a valid KTX2"))?;
        let (chunks, skipped) = compile_tree_candidates(
            world,
            retail.blocks,
            &retail.list,
            &retail.list_sha256,
            &atlas_sha256,
        )?;
        for block in retail.skipped.iter().chain(&skipped) {
            stage.warnings.push(format!(
                "tree LOD {editor_id}: skipped block ({}, {}): {}: {}",
                block.cell.0, block.cell.1, block.class, block.detail
            ));
        }
        if chunks.is_empty() {
            stage.warnings.push(format!(
                "tree LOD {editor_id}: no block compiled, so the world has no tree chunks"
            ));
            continue;
        }
        stage.atlases.push(
            publish_tree_atlas(connection, staging, id, &atlas)
                .wrap_err_with(|| format!("failed to publish the tree atlas of {editor_id}"))?,
        );
        for (chunk, input) in &chunks {
            publish_tree_chunk(connection, staging, chunk)
                .wrap_err_with(|| format!("failed to publish a tree chunk of {editor_id}"))?;
            stage.billboards += chunk.billboards;
            stage
                .chunks
                .push((tree_chunk_payload_path(chunk.key), input.clone()));
        }
    }
    if without > 0 {
        stage.notices.push(format!(
            "Tree LOD: {without} worldspace(s) with terrain LOD have no level-4 tree blocks in the game data"
        ));
    }
    if !stage.chunks.is_empty() {
        stage.compiler_version = TREE_COMPILER_VERSION;
        stage.notices.push(format!(
            "Tree LOD: {} chunks, {} billboards across {} atlas(es)",
            stage.chunks.len(),
            stage.billboards,
            stage.atlases.len()
        ));
    }
    Ok(stage)
}
