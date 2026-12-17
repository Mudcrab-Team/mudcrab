//! Streaming of object LOD chunks: the retail `.bto` blocks the converter imports into the
//! additive `lod_object_chunks` table.
//!
//! A pack without that table has no object chunks, so nothing here runs for it. For a pack with
//! it the load fails closed: the rows are validated by [`crate::world::database::load_lod_object_chunks`]
//! and each chunk file is hash-checked, one IO-pool task
//! per file, before any chunk is drawn. A damaged row, a missing file or a wrong hash logs one
//! error, draws no object LOD for that pack and is recorded in [`LodObjects::failure`], never
//! skipped chunk by chunk. The failure belongs to the pack: it stays through worldspace changes
//! and is cleared only when the pack changes.
//!
//! Which chunks draw follows the retail object rule (RF-LOD-004): a chunk of tier `t` draws when
//! [`TerrainLodDistances::object_tier`] picks `t` for its cells. With the Ultra defaults (#949)
//! tier 4 draws out to `fBlockLevel0Distance` (60,000), tier 8 from there to
//! `fBlockLevel1Distance` (90,000) and tier 16 from there to `fBlockMaximumDistance` (250,000),
//! by the distance from the
//! continuous camera position to the block rectangle (strict comparisons).
//!
//! **Hand-over.** Incoming scenes stay hidden until all replacements in an outgoing block have
//! attached. The visibility swap is atomic within the block. At the hand-over deadline, the
//! runtime releases the old block and shows available chunks.
//!
//! **Loaded cells.** A tier-4 chunk splits its geometry into cell-local pieces. Each piece stays
//! visible while its cell's full-detail models are loading and across the 1,200 ms hide delay
//! (bypassed during [`super::LoadingPhase`]), then stays hidden until the cell unloads or gains
//! pending models. Marked pieces also yield to ready large references beyond the ordinary grid.
//!
//! The system runs before `update_render_origin`, so a root spawned in the frame the origin shifts
//! is rebased in that frame. Spawns follow the streaming controls and the commit budget that
//! terrain chunks use. The verified rows are kept while the worldspace is unchanged, so leaving
//! and re-entering the exterior (a door) does not read or hash them again.

use super::{
    ActiveSpace, CellStatus, PendingAssetProfile, PendingModel, RenderOrigin,
    StreamingCommitBudget, StreamingMetrics, StreamingWorld,
    large_references::LargeReferences,
    lod::{LodChunkGridOrigin, chunk_min_grid, lod_data_worldspace, lod_worldspace},
    runtime::StreamingRuntime,
};
use crate::{
    config::{EngineConfig, TerrainLodDistances},
    world::{
        components::{CELL_SIZE, StreamingCamera},
        database::{
            CellKey, LodChunkMetadata, LodObjectAtlas, WorldDatabase, verify_lod_object_atlas,
            verify_lod_object_payloads,
        },
        environment::EnvironmentCatalog,
    },
};
use bevy::{
    asset::{LoadState, RecursiveDependencyLoadState},
    gltf::GltfAssetLabel,
    light::{NotShadowCaster, NotShadowReceiver},
    math::DVec2,
    prelude::*,
    tasks::{IoTaskPool, Task, block_on},
    world_serialization::{WorldAsset, WorldAssetRoot, WorldInstanceReady},
};
use shared::lod::{ChunkKey, LodTier};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Default worldspace multiplier for object LOD (`RF-LOD-005`): the `TESWorldSpace` constructor
/// default (`1.0`) used when `EnvironmentCatalog` or the worldspace's `WRLD NAMA` column is absent.
pub const DEFAULT_OBJECT_LOD_NAMA: f32 = 1.0;

/// Marks the root of one object LOD chunk.
#[derive(Component)]
pub struct LodObjectRoot {
    pub key: ChunkKey,
}

#[derive(Component)]
pub(super) struct ObjectSceneReady;

pub(super) fn mark_object_scene_ready(
    event: On<WorldInstanceReady>,
    mut commands: Commands,
    roots: Query<(), With<LodObjectRoot>>,
) {
    if roots.contains(event.entity) {
        commands.entity(event.entity).insert(ObjectSceneReady);
    }
}

/// Suppress shadows on spawned object LOD chunk meshes.
///
/// Base-game object LOD lighting properties clear both shadow bits (`RF-SHADER-013`,
/// `RF-SHADER-014`). However, 36 checked Creation Club object LOD properties set both cast and
/// receive shadow bits (2026-11-23 NEEDS 14 static finding; object LOD pixel shaders still never
/// sample the shadow mask, while CC casting is unverified). Because `.bto` lighting property
/// shadow flags are not exported to converted object LOD GLBs yet, every object chunk mesh gets
/// both exclusion markers for now.
// STAND-IN(#1177): blanket object LOD shadow suppression until per-object BTO flags export
pub(super) fn unshadow_object_chunk(
    ready: On<WorldInstanceReady>,
    roots: Query<(), With<LodObjectRoot>>,
    children: Query<&Children>,
    meshes: Query<(), With<Mesh3d>>,
    mut commands: Commands,
) {
    if roots.contains(ready.entity) {
        unshadow_chunk_meshes(ready.entity, &children, &meshes, &mut commands);
    }
}

fn unshadow_chunk_meshes(
    root: Entity,
    children: &Query<&Children>,
    meshes: &Query<(), With<Mesh3d>>,
    commands: &mut Commands,
) {
    for descendant in children.iter_descendants(root) {
        if meshes.contains(descendant) {
            commands
                .entity(descendant)
                .insert((NotShadowCaster, NotShadowReceiver));
        }
    }
}

#[derive(Clone, Copy)]
struct ObjectRoot {
    entity: Entity,
    spawned: Instant,
    visible: bool,
}

struct RetiringRoot {
    root: ObjectRoot,
    since: Instant,
}

/// An engineering limit for a scene that never attaches or a stalled commit budget.
const HANDOVER_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum concurrent object LOD verification tasks while foreground cells or models load.
const MAX_FOREGROUND_CHECK_WORKERS: usize = 1;
/// Maximum concurrent object LOD verification tasks when foreground loading is idle.
const MAX_IDLE_CHECK_WORKERS: usize = 4;

/// All tiers share a worldspace origin and tile each coarser chunk exactly.
fn overlaps(first: ChunkKey, second: ChunkKey) -> bool {
    let (fine, coarse) = if first.tier <= second.tier {
        (first, second)
    } else {
        (second, first)
    };
    let ratio = coarse.tier.side_cells() / fine.tier.side_cells();
    fine.worldspace_id == coarse.worldspace_id
        && fine.anchor.x.div_euclid(ratio) == coarse.anchor.x
        && fine.anchor.y.div_euclid(ratio) == coarse.anchor.y
}

struct PendingObjectChecks {
    queue: VecDeque<LodChunkMetadata>,
    cancelled: bool,
}

fn lock_pending(
    pending: &Mutex<PendingObjectChecks>,
) -> std::sync::MutexGuard<'_, PendingObjectChecks> {
    match pending.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            error!("object LOD check queue mutex poisoned; recovering queue state");
            poisoned.into_inner()
        }
    }
}

/// Orders object LOD chunks so wanted chunks come first, then nearest chunks to `camera`.
fn prioritize_object_chunks(
    chunks: &mut [LodChunkMetadata],
    camera: Option<DVec2>,
    distances: &TerrainLodDistances,
    nama: f32,
    large_ref_grid_size: Option<i32>,
) {
    let Some(camera) = camera.filter(|pos| pos.is_finite()) else {
        chunks.sort_by_key(|chunk| chunk.key);
        return;
    };
    let cell_size = f64::from(CELL_SIZE);
    chunks.sort_by(|a, b| {
        let rank = |chunk: &LodChunkMetadata| {
            let (x, y) = chunk_min_grid(chunk.key, chunk.origin);
            let cell = DVec2::new(x as f64, y as f64);
            let origin = IVec2::new(chunk.origin.grid_x, chunk.origin.grid_y);
            let not_wanted = distances.object_tier(camera, cell, origin, nama, large_ref_grid_size)
                != Some(chunk.key.tier);
            let min = cell * cell_size;
            let max = min + DVec2::splat(f64::from(chunk.key.tier.side_cells()) * cell_size);
            let dist_sq = (min - camera)
                .max(camera - max)
                .max(DVec2::ZERO)
                .length_squared();
            (not_wanted, dist_sq, chunk.key)
        };
        let ra = rank(a);
        let rb = rank(b);
        ra.0.cmp(&rb.0)
            .then_with(|| ra.1.total_cmp(&rb.1))
            .then_with(|| ra.2.cmp(&rb.2))
    });
}

fn spawn_check_worker(
    assets: PathBuf,
    pending: Arc<Mutex<PendingObjectChecks>>,
) -> Task<Result<Vec<LodChunkMetadata>, String>> {
    IoTaskPool::get().spawn(async move {
        let mut verified = Vec::new();
        loop {
            let next = {
                let mut guard = lock_pending(&pending);
                if guard.cancelled {
                    return Ok(verified);
                }
                guard.queue.pop_front()
            };
            let Some(chunk) = next else {
                return Ok(verified);
            };
            if let Err(error) = verify_lod_object_payloads(&assets, std::slice::from_ref(&chunk)) {
                let mut guard = lock_pending(&pending);
                guard.cancelled = true;
                return Err(format!("{error:#}"));
            }
            verified.push(chunk);
            bevy::tasks::futures_lite::future::yield_now().await;
        }
    })
}

/// Where the object chunks of the streamed worldspace stand.
#[derive(Resource, Default)]
pub struct LodObjects {
    worldspace_id: Option<u32>,
    active_worldspace_id: Option<u32>,
    generation: u64,
    requested: bool,
    rows_received: bool,
    /// Shared queue of chunks waiting to be verified by bounded workers.
    pending_checks: Option<Arc<Mutex<PendingObjectChecks>>>,
    /// Bounded payload check workers on the IO pool. Dropping the tasks cancels them.
    checking: Vec<Task<Result<Vec<LodChunkMetadata>, String>>>,
    /// Chunks whose check has passed while the others are still running.
    checked: Vec<LodChunkMetadata>,
    /// Every listed chunk, after all checks passed. Object LOD draws only from this.
    chunks: Vec<LodChunkMetadata>,
    wanted: HashSet<ChunkKey>,
    roots: HashMap<ChunkKey, ObjectRoot>,
    retiring: HashMap<ChunkKey, RetiringRoot>,
    failed_scenes: HashSet<ChunkKey>,
    /// The worldspace's shared atlas file, when its chunks reference one, with its integrity check
    /// in flight until `atlas_ready`. Chunks draw only after the atlas check has passed too.
    atlas: Option<LodObjectAtlas>,
    atlas_check: Option<Task<Result<(), String>>>,
    atlas_ready: bool,
    /// Keeps the shared atlas loaded once for every chunk that references it.
    atlas_handle: Option<Handle<Image>>,
    /// The pack (assets folder) the state above belongs to.
    pack: Option<PathBuf>,
    /// The camera position, distances, NAMA multiplier and effective large-reference grid width
    /// used for the current selection.
    last_camera: Option<DVec2>,
    last_distances: Option<TerrainLodDistances>,
    last_nama: Option<f32>,
    last_large_ref_grid_size: Option<Option<i32>>,
    failure: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LargeReferenceLod {
    Absent,
    Pending,
    Segmented,
    Coarse,
}

impl Drop for LodObjects {
    fn drop(&mut self) {
        self.cancel_checks();
    }
}

impl LodObjects {
    fn cancel_checks(&mut self) {
        if let Some(pending) = self.pending_checks.take() {
            let mut guard = lock_pending(&pending);
            guard.cancelled = true;
            guard.queue.clear();
        }
        self.checking.clear();
    }

    /// The visible or requested substitute for a large-reference bucket.
    pub(super) fn large_reference_lod(
        &self,
        cell: CellKey,
        marked_piece_ready: bool,
    ) -> LargeReferenceLod {
        let CellKey::Exterior {
            worldspace_id,
            grid_x,
            grid_y,
        } = cell
        else {
            return LargeReferenceLod::Absent;
        };
        let matches_world = self.active_worldspace_id == Some(worldspace_id)
            || self.worldspace_id == Some(worldspace_id);
        let Some(origin) = self.chunks.first().map(|chunk| chunk.origin) else {
            return if matches_world
                && self.failure.is_none()
                && (!self.rows_received || !self.checking.is_empty() || self.atlas_check.is_some())
            {
                LargeReferenceLod::Pending
            } else {
                LargeReferenceLod::Absent
            };
        };
        let covers = |key: ChunkKey| {
            let (x, y) = chunk_min_grid(key, origin);
            let side = i64::from(key.tier.side_cells());
            (key.worldspace_id == worldspace_id
                || (self.active_worldspace_id == Some(worldspace_id)
                    && self.worldspace_id == Some(key.worldspace_id)))
                && (x..x + side).contains(&i64::from(grid_x))
                && (y..y + side).contains(&i64::from(grid_y))
        };
        let active = self
            .roots
            .iter()
            .filter(|(_, root)| root.visible)
            .map(|(&key, _)| key)
            .chain(self.retiring.keys().copied());
        if active.filter(|key| key.tier != LodTier::Tier4).any(covers) {
            LargeReferenceLod::Coarse
        } else if marked_piece_ready {
            LargeReferenceLod::Segmented
        } else if self.wanted.iter().any(|&key| {
            covers(key)
                && !self.failed_scenes.contains(&key)
                && !self.roots.get(&key).is_some_and(|root| root.visible)
        }) {
            LargeReferenceLod::Pending
        } else {
            LargeReferenceLod::Absent
        }
    }

    pub(super) fn marked_piece_ready(&self, piece: &LargeReferencePiece) -> bool {
        self.roots
            .get(&piece.key)
            .is_some_and(|root| root.visible && root.entity == piece.root)
            || self
                .retiring
                .get(&piece.key)
                .is_some_and(|root| root.root.entity == piece.root)
    }

    #[cfg(test)]
    pub(super) fn fixture_large_reference_lod(
        &mut self,
        cell: CellKey,
        state: LargeReferenceLod,
    ) -> LargeReferencePiece {
        let CellKey::Exterior {
            worldspace_id,
            grid_x,
            grid_y,
        } = cell
        else {
            panic!("expected exterior fixture");
        };
        let tier = if state == LargeReferenceLod::Coarse {
            LodTier::Tier8
        } else {
            LodTier::Tier4
        };
        let key = ChunkKey::new(worldspace_id, tier, shared::lod::ChunkAnchor::new(0, 0));
        self.chunks = vec![LodChunkMetadata {
            key,
            origin: shared::lod::LodOrigin::new(grid_x, grid_y),
            payload_path: String::new(),
            content_hash: String::new(),
            bounds: crate::world::database::LodChunkBounds {
                min: [0.; 3],
                max: [0.; 3],
            },
            source_cells: Vec::new(),
            build_identity: String::new(),
        }];
        self.wanted.clear();
        self.roots.clear();
        if state != LargeReferenceLod::Absent {
            self.wanted.insert(key);
            self.roots.insert(
                key,
                ObjectRoot {
                    entity: Entity::PLACEHOLDER,
                    spawned: Instant::now(),
                    visible: state != LargeReferenceLod::Pending,
                },
            );
        }
        LargeReferencePiece {
            key,
            root: Entity::PLACEHOLDER,
        }
    }

    /// Why this pack's object LOD is off, when a row or payload failed its checks.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// The verified chunks of the streamed worldspace.
    pub fn chunks(&self) -> &[LodChunkMetadata] {
        &self.chunks
    }

    /// Chunks currently spawned and wanted.
    pub fn resident(&self) -> usize {
        self.roots.len()
    }

    /// Chunks that are no longer wanted and wait for the wanted ones to attach.
    pub fn retiring(&self) -> usize {
        self.retiring.len()
    }

    fn select(&mut self, commands: &mut Commands, wanted: HashSet<ChunkKey>, now: Instant) {
        self.roots.retain(|key, root| {
            if wanted.contains(key) {
                return true;
            }
            if root.visible {
                self.retiring.insert(
                    *key,
                    RetiringRoot {
                        root: *root,
                        since: now,
                    },
                );
            } else {
                commands.entity(root.entity).try_despawn();
            }
            false
        });
        self.retiring.retain(|key, retiring| {
            if wanted.contains(key) {
                self.roots.insert(*key, retiring.root);
                return false;
            }
            true
        });
        self.wanted = wanted;
    }

    /// Remove outgoing roots and show their replacements in the same visibility pass. A wanted
    /// chunk that has no root yet (for example, it is waiting for budget) still blocks retirement.
    fn switch_ready_blocks(
        &mut self,
        commands: &mut Commands,
        ready: &HashSet<ChunkKey>,
        now: Instant,
    ) {
        self.retiring.retain(|&outgoing, retiring| {
            let waiting = self.wanted.iter().any(|&incoming| {
                overlaps(outgoing, incoming)
                    && !ready.contains(&incoming)
                    && !self.roots.get(&incoming).is_some_and(|root| root.visible)
            });
            if waiting && now.duration_since(retiring.since) < HANDOVER_TIMEOUT {
                return true;
            }
            if waiting {
                warn!(?outgoing, "object LOD hand-over timed out");
            }
            commands.entity(retiring.root.entity).try_despawn();
            false
        });
        for (&incoming, root) in &mut self.roots {
            if !root.visible
                && ready.contains(&incoming)
                && !self
                    .retiring
                    .keys()
                    .any(|&outgoing| overlaps(outgoing, incoming))
            {
                commands.entity(root.entity).insert(Visibility::Inherited);
                root.visible = true;
            }
        }
    }

    /// A new worldspace: forget everything, including the verified rows.
    fn reset(&mut self, commands: &mut Commands, worldspace_id: Option<u32>) {
        self.suspend(commands);
        self.worldspace_id = worldspace_id;
        self.active_worldspace_id = None;
        self.generation = self.generation.wrapping_add(1);
        self.requested = false;
        self.rows_received = false;
        self.cancel_checks();
        self.checked.clear();
        self.chunks.clear();
        self.atlas = None;
        self.atlas_check = None;
        self.atlas_ready = false;
        self.atlas_handle = None;
        // `failure` stays: it belongs to the pack, not to the worldspace.
    }

    /// A different pack: forget everything, including a failure.
    fn reset_pack(&mut self, commands: &mut Commands, pack: PathBuf) {
        self.reset(commands, None);
        self.failure = None;
        self.pack = Some(pack);
    }

    /// No exterior to draw in (an interior, or LOD off): drop the roots and the selection but keep
    /// the rows and their verified state, so coming back does not read or hash them again.
    fn suspend(&mut self, commands: &mut Commands) {
        for (_, root) in self.roots.drain() {
            commands.entity(root.entity).try_despawn();
        }
        for (_, retiring) in self.retiring.drain() {
            commands.entity(retiring.root.entity).try_despawn();
        }
        self.wanted.clear();
        self.failed_scenes.clear();
        self.last_camera = None;
        self.last_distances = None;
        self.last_nama = None;
        self.last_large_ref_grid_size = None;
    }

    /// Submits the one-time row request. `requested` is set only after the worker accepted it, so
    /// a full queue (cell loads share it) is retried on a later frame instead of becoming a
    /// permanent failure, as terrain LOD retries a refused query.
    fn submit_request(&mut self, database: &WorldDatabase, worldspace_id: u32) {
        if self.requested {
            return;
        }
        match database.request_lod_object_chunks(self.generation, worldspace_id) {
            Ok(()) => self.requested = true,
            Err(error) => debug!(%error, "object LOD chunk request will be retried"),
        }
    }

    /// Recompute when the camera position, distance settings, `WRLD NAMA` multiplier or
    /// large-ref grid width change.
    fn selection_changed(
        &mut self,
        camera: DVec2,
        distances: &TerrainLodDistances,
        nama: f32,
        large_ref_grid_size: Option<i32>,
    ) -> bool {
        if self.last_camera == Some(camera)
            && self.last_distances.as_ref() == Some(distances)
            && self.last_nama == Some(nama)
            && self.last_large_ref_grid_size == Some(large_ref_grid_size)
        {
            return false;
        }
        self.last_camera = Some(camera);
        self.last_distances = Some(*distances);
        self.last_nama = Some(nama);
        self.last_large_ref_grid_size = Some(large_ref_grid_size);
        true
    }

    /// Prioritizes wanted/near chunks and verifies every chunk through a bounded worker pool, plus
    /// one check for the shared atlas file.
    #[allow(clippy::too_many_arguments)]
    fn start_checks(
        &mut self,
        mut chunks: Vec<LodChunkMetadata>,
        atlas: Option<LodObjectAtlas>,
        assets: &Path,
        camera: Option<DVec2>,
        distances: &TerrainLodDistances,
        nama: f32,
        large_ref_grid_size: Option<i32>,
        max_workers: usize,
    ) {
        self.cancel_checks();
        self.checked.clear();
        self.atlas_ready = atlas.is_none();
        self.atlas_check = atlas.clone().map(|atlas| {
            let assets = assets.to_owned();
            IoTaskPool::get().spawn(async move {
                verify_lod_object_atlas(&assets, &atlas).map_err(|error| format!("{error:#}"))
            })
        });
        self.atlas = atlas;
        if chunks.is_empty() {
            return;
        }
        prioritize_object_chunks(&mut chunks, camera, distances, nama, large_ref_grid_size);
        let worker_count = max_workers.clamp(1, chunks.len());
        let pending = Arc::new(Mutex::new(PendingObjectChecks {
            queue: VecDeque::from(chunks),
            cancelled: false,
        }));
        self.checking = (0..worker_count)
            .map(|_| spawn_check_worker(assets.to_owned(), Arc::clone(&pending)))
            .collect();
        self.pending_checks = Some(pending);
    }

    /// Collects finished checks and scales active workers up to `max_workers`. The first failure
    /// turns object LOD off for the pack and cancels the rest; when every check passed, the chunks
    /// become drawable.
    fn poll_checks(&mut self, assets: &Path, max_workers: usize) {
        if self.failure.is_some() {
            return;
        }
        if let Some(task) = self.atlas_check.take() {
            if task.is_finished() {
                match block_on(task) {
                    Ok(()) => self.atlas_ready = true,
                    Err(reason) => {
                        self.fail(format!("object LOD is off for this pack: {reason}"));
                        return;
                    }
                }
            } else {
                self.atlas_check = Some(task);
            }
        }
        for task in std::mem::take(&mut self.checking) {
            if !task.is_finished() {
                self.checking.push(task);
                continue;
            }
            match block_on(task) {
                Ok(verified) => self.checked.extend(verified),
                Err(reason) => {
                    self.fail(format!("object LOD is off for this pack: {reason}"));
                    return;
                }
            }
        }
        if let Some(pending) = self.pending_checks.as_ref() {
            let remaining = lock_pending(pending).queue.len();
            let to_spawn = max_workers
                .max(1)
                .saturating_sub(self.checking.len())
                .min(remaining);
            for _ in 0..to_spawn {
                self.checking
                    .push(spawn_check_worker(assets.to_owned(), Arc::clone(pending)));
            }
            if remaining == 0 && self.checking.is_empty() {
                self.pending_checks = None;
            }
        }
        if self.pending_checks.is_none()
            && self.checking.is_empty()
            && self.atlas_ready
            && !self.checked.is_empty()
        {
            let mut chunks = std::mem::take(&mut self.checked);
            chunks.sort_by_key(|chunk| chunk.key);
            self.chunks = chunks;
        }
    }

    /// Turns object LOD off for the pack, once, with the reason logged as an error.
    fn fail(&mut self, reason: String) {
        error!("{reason}");
        self.failure = Some(reason);
        self.cancel_checks();
        self.checked.clear();
        self.atlas_check = None;
    }
}

/// The components of an object chunk root, placed relative to the render origin. It carries
/// [`LodChunkGridOrigin`], which `update_render_origin` reads to move the root when the render
/// origin shifts, exactly like a terrain chunk root. The caller adds the scene handle.
fn object_root_bundle(
    chunk: &LodChunkMetadata,
    render_origin: IVec2,
) -> (
    Name,
    LodObjectRoot,
    LodChunkGridOrigin,
    Transform,
    Visibility,
) {
    let (grid_x, grid_y) = chunk_min_grid(chunk.key, chunk.origin);
    (
        Name::new(format!(
            "Object LOD {:?} chunk {},{}",
            chunk.key.tier, chunk.key.anchor.x, chunk.key.anchor.y
        )),
        LodObjectRoot { key: chunk.key },
        LodChunkGridOrigin { grid_x, grid_y },
        Transform::from_xyz(
            (grid_x - i64::from(render_origin.x)) as f32 * CELL_SIZE,
            0.0,
            -((grid_y - i64::from(render_origin.y)) as f32) * CELL_SIZE,
        ),
        Visibility::Hidden,
    )
}

/// The chunks that draw from `camera`: chunks whose cells fall in the tier the
/// object rule picks for them. All cells of a chunk share its box, so the first cell decides.
pub fn wanted_object_chunks(
    chunks: &[LodChunkMetadata],
    camera: DVec2,
    distances: &TerrainLodDistances,
    nama: f32,
    large_ref_grid_size: Option<i32>,
) -> Vec<ChunkKey> {
    chunks
        .iter()
        .filter(|chunk| {
            let (x, y) = chunk_min_grid(chunk.key, chunk.origin);
            let cell = DVec2::new(x as f64, y as f64);
            let origin = IVec2::new(chunk.origin.grid_x, chunk.origin.grid_y);
            distances.object_tier(camera, cell, origin, nama, large_ref_grid_size)
                == Some(chunk.key.tier)
        })
        .map(|chunk| chunk.key)
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn update_lod_objects(
    mut commands: Commands,
    config: Res<EngineConfig>,
    space: Option<Res<ActiveSpace>>,
    environment: Option<Res<EnvironmentCatalog>>,
    database: Res<WorldDatabase>,
    origin: Res<RenderOrigin>,
    camera: Query<&Transform, With<StreamingCamera>>,
    asset_server: Res<AssetServer>,
    runtime: Option<Res<StreamingRuntime>>,
    streaming: Option<Res<StreamingWorld>>,
    metrics: Option<Res<StreamingMetrics>>,
    mut budget: ResMut<StreamingCommitBudget>,
    mut objects: ResMut<LodObjects>,
) {
    let Ok(camera) = camera.single() else {
        return;
    };
    if objects.pack.as_deref() != Some(config.assets_dir.as_path()) {
        objects.reset_pack(&mut commands, config.assets_dir.clone());
    }
    // `--no-object-lod`: nothing is requested, hashed, loaded or drawn for object LOD.
    if config.no_object_lod {
        objects.suspend(&mut commands);
        objects.active_worldspace_id = None;
        return;
    }
    let Some(active_world) =
        lod_worldspace(config.stream_radius, space.as_deref(), config.worldspace_id)
    else {
        // An interior, or LOD off: keep the verified rows, drop what is drawn.
        objects.suspend(&mut commands);
        objects.active_worldspace_id = None;
        return;
    };
    let Some(worldspace_id) = lod_data_worldspace(active_world, environment.as_deref()) else {
        objects.suspend(&mut commands);
        objects.active_worldspace_id = None;
        return;
    };
    let nama = environment
        .as_deref()
        .and_then(|env| env.worldspace_lod_multiplier(active_world))
        .filter(|value| value.is_finite() && *value >= 0.0)
        // retail-default: RF-LOD-005 (TESWorldSpace constructor sets NAMA distantLodMultiplier to 1.0 when absent)
        .unwrap_or(DEFAULT_OBJECT_LOD_NAMA);
    if objects.worldspace_id != Some(worldspace_id) {
        objects.reset(&mut commands, Some(worldspace_id));
    }
    objects.active_worldspace_id = Some(active_world);
    // A failure keeps object LOD off for the whole pack, whatever the worldspace.
    if objects.failure.is_some() {
        return;
    }
    objects.submit_request(&database, worldspace_id);

    let camera = origin.0.as_dvec2() * f64::from(CELL_SIZE)
        + DVec2::new(
            f64::from(camera.translation.x),
            -f64::from(camera.translation.z),
        );
    let foreground_loading = streaming
        .as_deref()
        .is_some_and(StreamingWorld::has_loading_cells)
        || metrics.as_deref().is_some_and(|metrics| {
            metrics.loading_cells > 0
                || metrics.active_requests > 0
                || metrics.arming_queue_depth > 0
                || metrics.pending_asset_instances > 0
        });
    let max_check_workers = if foreground_loading {
        MAX_FOREGROUND_CHECK_WORKERS
    } else {
        MAX_IDLE_CHECK_WORKERS
    };

    let large_ref_grid_size = config.effective_large_ref_grid_size();
    // Rows arrive from the database worker; a failure turns object LOD off for this pack. A
    // response of an older generation belongs to a worldspace that is no longer streamed.
    while let Some(response) = database.try_lod_object_response() {
        if response.generation != objects.generation || response.worldspace_id != worldspace_id {
            continue;
        }
        objects.rows_received = true;
        match (response.result, response.atlas) {
            (Ok(chunks), _) if chunks.is_empty() => {}
            (Ok(_), Err(failure)) => {
                let reason = format!(
                    "object LOD is off for this pack: the shared atlas row is invalid: {}",
                    failure.reason
                );
                error!("{reason}");
                objects.failure = Some(reason);
            }
            (Ok(chunks), Ok(atlas)) => objects.start_checks(
                chunks,
                atlas,
                &config.assets_dir,
                Some(camera),
                &config.terrain_lod,
                nama,
                large_ref_grid_size,
                max_check_workers,
            ),
            (Err(failure), _) => {
                let reason = format!("object LOD chunk rows are invalid: {}", failure.reason);
                error!("{reason}");
                objects.failure = Some(reason);
            }
        }
    }
    objects.poll_checks(&config.assets_dir, max_check_workers);
    if objects.failure.is_some() || objects.chunks.is_empty() {
        return;
    }

    // The shared atlas is loaded once and kept, so every chunk that references it shares the image.
    if objects.atlas_handle.is_none()
        && let Some(atlas) = &objects.atlas
    {
        objects.atlas_handle = Some(asset_server.load(atlas.payload_path.clone()));
    }
    let now = Instant::now();
    if objects.selection_changed(camera, &config.terrain_lod, nama, large_ref_grid_size) {
        let wanted = wanted_object_chunks(
            &objects.chunks,
            camera,
            &config.terrain_lod,
            nama,
            large_ref_grid_size,
        )
        .into_iter()
        .collect();
        objects.select(&mut commands, wanted, now);
    }
    if budget.remaining == 0
        || runtime
            .as_deref()
            .is_some_and(|runtime| !runtime.cell_requests_allowed())
    {
        return;
    }
    let to_spawn: Vec<_> = objects
        .chunks
        .iter()
        .filter(|chunk| {
            objects.wanted.contains(&chunk.key)
                && !objects.roots.contains_key(&chunk.key)
                && !objects.failed_scenes.contains(&chunk.key)
        })
        .take(budget.remaining)
        .cloned()
        .collect();
    for chunk in to_spawn {
        budget.remaining -= 1;
        budget.commits = budget.commits.saturating_add(1);
        let handle: Handle<WorldAsset> =
            asset_server.load(GltfAssetLabel::Scene(0).from_asset(chunk.payload_path.clone()));
        let root = commands
            .spawn((object_root_bundle(&chunk, origin.0), WorldAssetRoot(handle)))
            .id();
        objects.roots.insert(
            chunk.key,
            ObjectRoot {
                entity: root,
                spawned: now,
                visible: false,
            },
        );
    }
}

/// Reconcile after Bevy spawns the scenes and before inherited visibility is propagated.
pub(super) fn update_object_visibility(
    mut commands: Commands,
    assets: Res<AssetServer>,
    scenes: Query<(&WorldAssetRoot, Has<ObjectSceneReady>)>,
    mut objects: ResMut<LodObjects>,
) {
    let now = Instant::now();
    let mut ready = HashSet::new();
    let mut failed = Vec::new();
    for (&key, root) in &objects.roots {
        if root.visible {
            continue;
        }
        let reason = match scenes.get(root.entity) {
            Ok((asset, spawned)) => match assets.get_load_states(asset.0.id()) {
                Some((LoadState::Failed(error), _, _))
                | Some((_, _, RecursiveDependencyLoadState::Failed(error))) => {
                    Some(error.to_string())
                }
                Some((LoadState::Loaded, _, RecursiveDependencyLoadState::Loaded)) if spawned => {
                    ready.insert(key);
                    continue;
                }
                _ => None,
            },
            Err(_) => Some("scene root is missing".into()),
        };
        let reason = reason.or_else(|| {
            (now.duration_since(root.spawned) >= HANDOVER_TIMEOUT)
                .then(|| "scene did not become ready before the timeout".into())
        });
        if let Some(reason) = reason {
            warn!(?key, %reason, "object LOD scene failed");
            commands.entity(root.entity).try_despawn();
            failed.push(key);
        }
    }
    for key in failed {
        objects.roots.remove(&key);
        objects.failed_scenes.insert(key);
    }
    objects.switch_ready_blocks(&mut commands, &ready, now);
}

/// A number in a node name, or `None` for a name that is not an object cell piece.
fn parse_number<T: std::str::FromStr>(text: &str) -> Option<T> {
    // silent-ok: a part that is not a number means the name is not an object cell piece.
    text.parse().ok()
}

/// The cell of an `object_cell_<x>_<y>_<n>` node name of a level-4 chunk.
pub fn object_cell_of_name(name: &str) -> Option<IVec2> {
    let rest = name.strip_prefix("object_cell_")?;
    let mut parts = rest.split('_');
    let x = parse_number::<i32>(parts.next()?)?;
    let y = parse_number::<i32>(parts.next()?)?;
    parse_number::<u32>(parts.next()?)?;
    match (parts.next(), parts.next()) {
        (None | Some("large"), None) => Some(IVec2::new(x, y)),
        _ => None,
    }
}

/// The cell a level-4 piece covers, on the node of a spawned object LOD scene.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LodObjectCell(pub(super) CellKey);

#[cfg(test)]
impl LodObjectCell {
    pub fn test_cell() -> Self {
        Self(CellKey::Exterior {
            worldspace_id: 60,
            grid_x: 0,
            grid_y: 0,
        })
    }
}

#[derive(Component)]
pub(super) struct LargeReferencePiece {
    key: ChunkKey,
    root: Entity,
}

/// Tags only pieces inside their owning tier-4 chunk. Ordinary model scenes may use any name.
pub(super) fn tag_object_cells(
    mut commands: Commands,
    named: Query<(Entity, &Name), Added<Name>>,
    parents: Query<&ChildOf>,
    roots: Query<(&LodObjectRoot, &LodChunkGridOrigin)>,
) {
    for (entity, name) in &named {
        let Some(cell) = object_cell_of_name(name.as_str()) else {
            continue;
        };
        let Some((root_entity, root, grid)) = parents.iter_ancestors(entity).find_map(|parent| {
            roots
                .get(parent)
                // silent-ok: ordinary scene ancestors do not carry these components.
                .ok()
                .map(|(root, grid)| (parent, root, grid))
        }) else {
            continue;
        };
        let side = i64::from(root.key.tier.side_cells());
        let x = i64::from(cell.x) - grid.grid_x;
        let y = i64::from(cell.y) - grid.grid_y;
        if root.key.tier == LodTier::Tier4 && (0..side).contains(&x) && (0..side).contains(&y) {
            let mut piece = commands.entity(entity);
            piece.insert(LodObjectCell(CellKey::Exterior {
                worldspace_id: root.key.worldspace_id,
                grid_x: cell.x,
                grid_y: cell.y,
            }));
            if name.ends_with("_large") {
                piece.insert(LargeReferencePiece {
                    key: root.key,
                    root: root_entity,
                });
            }
        }
    }
}

/// Tracks loaded-cell readiness and `LargeReferences` ownership so `hide_loaded_object_cells`
/// only updates object-LOD pieces in cells whose state changed.
#[derive(Default)]
pub(super) struct ObjectCellReadinessState {
    active_world: Option<u32>,
    cell_roots: HashMap<CellKey, Entity>,
    root_to_cell: HashMap<Entity, CellKey>,
    pending_by_cell: HashMap<CellKey, HashSet<Entity>>,
    pending_owner: HashMap<Entity, CellKey>,
    hide_deadlines: HashMap<CellKey, Duration>,
    ordinary_hidden: HashSet<CellKey>,
    managed_visibility: HashMap<CellKey, Visibility>,
    dirty_cells: HashSet<CellKey>,
    pieces_by_cell: HashMap<CellKey, Vec<Entity>>,
    piece_cell: HashMap<Entity, CellKey>,
    #[cfg(test)]
    pub(super) subtree_scans: usize,
}

fn piece_lookup_key(key: CellKey, active_world: Option<u32>) -> CellKey {
    match (key, active_world) {
        (CellKey::Exterior { grid_x, grid_y, .. }, Some(worldspace_id)) => CellKey::Exterior {
            worldspace_id,
            grid_x,
            grid_y,
        },
        _ => key,
    }
}

impl ObjectCellReadinessState {
    fn clear_cell_pending(&mut self, key: CellKey) {
        if let Some(entities) = self.pending_by_cell.remove(&key) {
            for entity in entities {
                self.pending_owner.remove(&entity);
            }
        }
    }

    fn mark_cell_loaded(&mut self, key: CellKey, now: Option<Duration>, bypass_delay: bool) {
        if !bypass_delay && let Some(now) = now {
            if !self.ordinary_hidden.contains(&key) {
                self.hide_deadlines
                    .entry(key)
                    .or_insert(now + super::large_references::LOD_DELAY);
            }
        } else {
            self.hide_deadlines.remove(&key);
            if self.ordinary_hidden.insert(key) {
                self.dirty_cells.insert(key);
            }
        }
    }

    fn mark_cell_unloaded(&mut self, key: CellKey) {
        self.hide_deadlines.remove(&key);
        if self.ordinary_hidden.remove(&key) {
            self.dirty_cells.insert(key);
        }
    }

    fn detach_pending_entity(&mut self, entity: Entity, now: Option<Duration>, bypass_delay: bool) {
        let Some(key) = self.pending_owner.remove(&entity) else {
            return;
        };
        if let Some(set) = self.pending_by_cell.get_mut(&key) {
            set.remove(&entity);
            if set.is_empty() {
                self.pending_by_cell.remove(&key);
                if self.cell_roots.contains_key(&key) {
                    self.mark_cell_loaded(key, now, bypass_delay);
                }
            }
        }
    }

    fn attach_pending_entity(&mut self, entity: Entity, key: CellKey) {
        self.pending_owner.insert(entity, key);
        self.pending_by_cell.entry(key).or_default().insert(entity);
        self.mark_cell_unloaded(key);
    }

    fn desired_visibility(&self, key: CellKey, marked: bool) -> Visibility {
        if marked && let Some(visibility) = self.managed_visibility.get(&key) {
            return *visibility;
        }
        if self.ordinary_hidden.contains(&key) {
            Visibility::Hidden
        } else {
            Visibility::Inherited
        }
    }
}

/// Use actual cell roots and their model readiness. Retiring roots still draw until despawn.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub(super) fn hide_loaded_object_cells(
    streaming: Res<StreamingWorld>,
    space: Option<Res<ActiveSpace>>,
    config: Option<Res<EngineConfig>>,
    (time, loading_phase, large, mut metrics): (
        Option<Res<Time>>,
        Option<Res<super::LoadingPhase>>,
        Option<Res<LargeReferences>>,
        Option<ResMut<StreamingMetrics>>,
    ),
    children: Query<&Children>,
    parents: Query<&ChildOf>,
    pending: Query<(), Or<(With<PendingModel>, With<PendingAssetProfile>)>>,
    added_or_reparented_pending: Query<
        Entity,
        (
            Or<(With<PendingModel>, With<PendingAssetProfile>)>,
            Or<(
                Added<PendingModel>,
                Added<PendingAssetProfile>,
                Changed<ChildOf>,
            )>,
        ),
    >,
    removed_pending_model: RemovedComponents<PendingModel>,
    removed_pending_profile: RemovedComponents<PendingAssetProfile>,
    removed_parent: RemovedComponents<ChildOf>,
    (removed_pieces, removed_large_pieces): (
        RemovedComponents<LodObjectCell>,
        RemovedComponents<LargeReferencePiece>,
    ),
    changed_pieces: Query<
        (Entity, &LodObjectCell),
        Or<(
            Added<LodObjectCell>,
            Changed<LodObjectCell>,
            Added<LargeReferencePiece>,
        )>,
    >,
    pieces: Query<(&LodObjectCell, Has<LargeReferencePiece>, &mut Visibility)>,
    mut state: Local<ObjectCellReadinessState>,
) {
    let active_world = config.as_deref().map(|config| {
        space.as_deref().map_or(config.worldspace_id, |s| {
            s.exterior_worldspace(config.worldspace_id)
        })
    });
    let now = time.as_deref().map(Time::elapsed);
    let bypass_delay = loading_phase
        .as_deref()
        .is_some_and(super::LoadingPhase::is_active)
        || now.is_none();
    reconcile_loaded_object_cells(
        &streaming,
        active_world,
        now,
        bypass_delay,
        &children,
        &parents,
        &pending,
        &added_or_reparented_pending,
        removed_pending_model,
        removed_pending_profile,
        removed_parent,
        large.as_deref(),
        removed_pieces,
        removed_large_pieces,
        &changed_pieces,
        pieces,
        &mut state,
    );
    if let Some(metrics) = metrics.as_deref_mut() {
        metrics.pending_object_lod_hides = state
            .hide_deadlines
            .keys()
            .filter(|key| state.pieces_by_cell.contains_key(key))
            .count();
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn reconcile_loaded_object_cells(
    streaming: &StreamingWorld,
    active_world: Option<u32>,
    now: Option<Duration>,
    bypass_delay: bool,
    children: &Query<&Children>,
    parents: &Query<&ChildOf>,
    pending: &Query<(), Or<(With<PendingModel>, With<PendingAssetProfile>)>>,
    added_or_reparented_pending: &Query<
        Entity,
        (
            Or<(With<PendingModel>, With<PendingAssetProfile>)>,
            Or<(
                Added<PendingModel>,
                Added<PendingAssetProfile>,
                Changed<ChildOf>,
            )>,
        ),
    >,
    mut removed_pending_model: RemovedComponents<PendingModel>,
    mut removed_pending_profile: RemovedComponents<PendingAssetProfile>,
    mut removed_parent: RemovedComponents<ChildOf>,
    large: Option<&LargeReferences>,
    mut removed_pieces: RemovedComponents<LodObjectCell>,
    mut removed_large_pieces: RemovedComponents<LargeReferencePiece>,
    changed_pieces: &Query<
        (Entity, &LodObjectCell),
        Or<(
            Added<LodObjectCell>,
            Changed<LodObjectCell>,
            Added<LargeReferencePiece>,
        )>,
    >,
    mut pieces: Query<(&LodObjectCell, Has<LargeReferencePiece>, &mut Visibility)>,
    state: &mut ObjectCellReadinessState,
) {
    // 1. Reconcile resident/retiring cell roots with `streaming.cells` (one subtree scan only when
    //    a cell enters Resident/Retiring or replaces its root).
    let stale_cells: Vec<CellKey> = state
        .cell_roots
        .keys()
        .copied()
        .filter(|key| {
            !matches!(
                streaming.cells.get(key),
                Some(CellStatus::Resident { .. } | CellStatus::Retiring { .. })
            )
        })
        .collect();
    for key in stale_cells {
        if let Some(old_root) = state.cell_roots.remove(&key) {
            state.root_to_cell.remove(&old_root);
        }
        state.clear_cell_pending(key);
        state.mark_cell_unloaded(key);
    }

    for (&key, status) in &streaming.cells {
        let (CellStatus::Resident { root } | CellStatus::Retiring { root }) = *status else {
            continue;
        };
        if state.cell_roots.get(&key) == Some(&root) {
            continue;
        }
        if let Some(old_root) = state.cell_roots.insert(key, root) {
            state.root_to_cell.remove(&old_root);
        }
        state.root_to_cell.insert(root, key);
        state.clear_cell_pending(key);
        #[cfg(test)]
        {
            state.subtree_scans += 1;
        }
        let mut pending_entities = HashSet::new();
        for entity in std::iter::once(root).chain(children.iter_descendants(root)) {
            if pending.contains(entity) {
                pending_entities.insert(entity);
                state.pending_owner.insert(entity, key);
            }
        }
        let loaded = pending_entities.is_empty();
        if !pending_entities.is_empty() {
            state.pending_by_cell.insert(key, pending_entities);
        }
        if loaded {
            state.mark_cell_loaded(key, now, bypass_delay);
        } else {
            state.mark_cell_unloaded(key);
        }
    }

    // 2. Process pending-entity removals and despawns in O(1) per event.
    for entity in removed_pending_model
        .read()
        .chain(removed_pending_profile.read())
    {
        if !pending.contains(entity) {
            state.detach_pending_entity(entity, now, bypass_delay);
        }
    }
    for entity in removed_parent.read() {
        if state.pending_owner.contains_key(&entity) && parents.get(entity).is_err() {
            state.detach_pending_entity(entity, now, bypass_delay);
        }
    }

    // 3. Process newly added or reparented pending entities by walking ancestors up to the root.
    for entity in added_or_reparented_pending {
        let new_key = std::iter::once(entity)
            .chain(parents.iter_ancestors(entity))
            .find_map(|ancestor| state.root_to_cell.get(&ancestor).copied());
        let old_key = state.pending_owner.get(&entity).copied();
        if old_key != new_key {
            if old_key.is_some() {
                state.detach_pending_entity(entity, now, bypass_delay);
            }
            if let Some(key) = new_key {
                state.attach_pending_entity(entity, key);
            }
        }
    }

    // 4. Promote ready cells once their hide deadline passes (strict `<` matching
    //    `large_references.rs`), or flush immediately when `bypass_delay` is active.
    if !state.hide_deadlines.is_empty() {
        let expired: Vec<CellKey> = state
            .hide_deadlines
            .iter()
            .filter_map(|(&key, &deadline)| {
                (bypass_delay || now.is_some_and(|now| deadline < now)).then_some(key)
            })
            .collect();
        for key in expired {
            state.hide_deadlines.remove(&key);
            if state.ordinary_hidden.insert(key) {
                state.dirty_cells.insert(key);
            }
        }
    }

    // 5. Diff `LargeReferences::marked_visibility` (only active cells in the large-ref window).
    match large {
        Some(large) => {
            let stale_managed: Vec<CellKey> = state
                .managed_visibility
                .keys()
                .copied()
                .filter(|&key| {
                    let current = large.marked_visibility(key);
                    current != state.managed_visibility.get(&key).copied()
                })
                .collect();
            for key in stale_managed {
                match large.marked_visibility(key) {
                    Some(visibility) => {
                        state.managed_visibility.insert(key, visibility);
                    }
                    None => {
                        state.managed_visibility.remove(&key);
                    }
                }
                state.dirty_cells.insert(key);
            }
            for &key in large.owner_keys() {
                if let Some(visibility) = large.marked_visibility(key)
                    && state.managed_visibility.get(&key).copied() != Some(visibility)
                {
                    state.managed_visibility.insert(key, visibility);
                    state.dirty_cells.insert(key);
                }
            }
        }
        None => {
            if !state.managed_visibility.is_empty() {
                let keys: Vec<_> = state.managed_visibility.keys().copied().collect();
                state.managed_visibility.clear();
                state.dirty_cells.extend(keys);
            }
        }
    }

    // 6. Maintain the cell -> piece index and update newly added/changed pieces.
    if state.active_world != active_world {
        state.active_world = active_world;
        let previous = std::mem::take(&mut state.pieces_by_cell);
        for (old_key, list) in previous {
            let new_key = piece_lookup_key(old_key, active_world);
            for &entity in &list {
                state.piece_cell.insert(entity, new_key);
            }
            state
                .pieces_by_cell
                .entry(new_key)
                .or_default()
                .extend(list);
            state.dirty_cells.insert(new_key);
        }
    }
    for entity in removed_pieces.read() {
        if let Some(key) = state.piece_cell.remove(&entity)
            && let Some(list) = state.pieces_by_cell.get_mut(&key)
        {
            list.retain(|&candidate| candidate != entity);
            if list.is_empty() {
                state.pieces_by_cell.remove(&key);
            }
        }
    }
    for entity in removed_large_pieces.read() {
        if let Some(&key) = state.piece_cell.get(&entity) {
            state.dirty_cells.insert(key);
        }
    }
    for (entity, cell) in changed_pieces {
        let key = piece_lookup_key(cell.0, active_world);
        if let Some(old_key) = state.piece_cell.insert(entity, key)
            && old_key != key
            && let Some(list) = state.pieces_by_cell.get_mut(&old_key)
        {
            list.retain(|&candidate| candidate != entity);
            if list.is_empty() {
                state.pieces_by_cell.remove(&old_key);
            }
        }
        let list = state.pieces_by_cell.entry(key).or_default();
        if !list.contains(&entity) {
            list.push(entity);
        }
        if let Ok((_, marked, mut visibility)) = pieces.get_mut(entity) {
            let wanted = state.desired_visibility(key, marked);
            if *visibility != wanted {
                *visibility = wanted;
            }
        }
    }

    // 7. Update only pieces belonging to dirty cells.
    if state.dirty_cells.is_empty() {
        return;
    }
    let dirty_cells: Vec<CellKey> = state.dirty_cells.drain().collect();
    for key in dirty_cells {
        let Some(mut list) = state.pieces_by_cell.remove(&key) else {
            continue;
        };
        list.retain(|&entity| {
            let Ok((_, marked, mut visibility)) = pieces.get_mut(entity) else {
                state.piece_cell.remove(&entity);
                return false;
            };
            let wanted = state.desired_visibility(key, marked);
            if *visibility != wanted {
                *visibility = wanted;
            }
            true
        });
        if !list.is_empty() {
            state.pieces_by_cell.insert(key, list);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::database::LodChunkBounds;
    use shared::lod::{ChunkAnchor, LodOrigin};

    /// A level-16 object chunk of Tamriel (LOD origin -96) at `anchor`.
    fn chunk(anchor_x: i32, anchor_y: i32) -> LodChunkMetadata {
        let key = ChunkKey::new(60, LodTier::Tier16, ChunkAnchor::new(anchor_x, anchor_y));
        LodChunkMetadata {
            key,
            payload_path: shared::lod::object_chunk_payload_path(key),
            content_hash: "a".repeat(64),
            bounds: LodChunkBounds {
                min: [0.0; 3],
                max: [1.0; 3],
            },
            source_cells: Vec::new(),
            build_identity: "b".repeat(64),
            origin: LodOrigin::new(-96, -96),
        }
    }

    #[test]
    fn a_level_16_chunk_draws_between_the_level_1_distance_and_the_maximum() {
        let distances = TerrainLodDistances::high_preset();
        // Camera cell (5, -12), Riverwood. Anchors are 16-cell blocks from origin -96.
        let camera = DVec2::new(5.5, -11.5) * f64::from(CELL_SIZE);
        let chunks: Vec<_> = [(6, 5), (7, 5), (6, 6), (12, 12), (-2, 5), (4, 4)]
            .into_iter()
            .map(|(x, y)| chunk(x, y))
            .collect();
        let wanted =
            wanted_object_chunks(&chunks, camera, &distances, DEFAULT_OBJECT_LOD_NAMA, None);
        let at = |x: i32, y: i32| {
            wanted
                .iter()
                .any(|key| key.anchor == ChunkAnchor::new(x, y))
        };
        // Anchor (6, 5) is the block [0, 16) x [-16, 0) that holds the camera: too near for tier 16.
        assert!(!at(6, 5));
        // Anchor (7, 5) is [16, 32) x [-16, 0): 43,008 units east of the camera cell's centre, under
        // 70,000.
        assert!(!at(7, 5));
        // Anchor (6, 6) is [0, 16) x [0, 16): 47,104 units away, under 70,000.
        assert!(!at(6, 6));
        // Anchor (12, 12) is [96, 112) x [96, 112): about 575,600 units away, past the maximum.
        assert!(!at(12, 12));
        // Anchor (4, 4) is [-32, -16) x [-32, -16): 88,064 units west and 18,432 south, about 89,975
        // away: between 70,000 and 250,000, so tier 16 draws.
        assert!(at(4, 4));
        // Anchor (-2, 5) is [-128, -112) x [-16, 0): 481,280 units west, past the maximum.
        assert!(!at(-2, 5));
    }

    #[test]
    fn a_full_request_queue_is_retried_and_never_a_permanent_failure() {
        use crate::world::database::DatabaseRequest;
        // A queue of one, already holding another request, as when cell loads fill the shared
        // queue.
        let (database, requests, _responses) = WorldDatabase::channel_fixture(1);
        database.request_lod_object_chunks(99, 60).unwrap();
        let mut objects = LodObjects::default();

        objects.submit_request(&database, 60);
        assert!(
            !objects.requested,
            "a refused request is not marked as sent"
        );
        assert!(objects.failure().is_none(), "a full queue is not a failure");
        // Still full on the next frame: still retried, still not a failure.
        objects.submit_request(&database, 60);
        assert!(!objects.requested && objects.failure().is_none());

        // The queue drains and the next frame submits the request once.
        assert!(matches!(
            requests.try_recv(),
            Ok(DatabaseRequest::LoadLodObjectChunks { generation: 99, .. })
        ));
        objects.submit_request(&database, 60);
        assert!(objects.requested);
        assert!(matches!(
            requests.try_recv(),
            Ok(DatabaseRequest::LoadLodObjectChunks {
                generation: 0,
                worldspace_id: 60,
                ..
            })
        ));
        // A sent request is not sent again.
        objects.submit_request(&database, 60);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn the_selection_follows_distance_changes_and_movement_within_a_cell() {
        let mut objects = LodObjects::default();
        let distances = TerrainLodDistances::high_preset();
        let camera = DVec2::new(5.5, -11.5) * f64::from(CELL_SIZE);
        assert!(
            objects.selection_changed(camera, &distances, 1.0, Some(5)),
            "first selection"
        );
        assert!(
            !objects.selection_changed(camera, &distances, 1.0, Some(5)),
            "same position, distances and large-ref grid width keep the selection"
        );
        // A NAMA change re-selects although the camera and distances stay the same.
        assert!(objects.selection_changed(camera, &distances, 0.25, Some(5)));
        assert!(!objects.selection_changed(camera, &distances, 0.25, Some(5)));
        // A distance change re-selects although the camera stands still.
        let nearer = TerrainLodDistances {
            block_level1_distance: 30_000.0,
            ..distances
        };
        assert!(objects.selection_changed(camera, &nearer, 0.25, Some(5)));
        assert!(!objects.selection_changed(camera, &nearer, 0.25, Some(5)));
        assert!(objects.selection_changed(camera, &nearer, 0.25, None));
        assert!(!objects.selection_changed(camera, &nearer, 0.25, None));
        assert!(objects.selection_changed(camera + DVec2::X, &nearer, 0.25, None));
    }

    #[test]
    fn object_chunk_roots_move_with_the_terrain_when_the_render_origin_shifts() {
        use crate::{
            profiling::ProfilingState,
            streaming::{ActiveSpace, StreamingMetrics},
        };
        let mut app = App::new();
        app.insert_resource(EngineConfig::default())
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .init_resource::<ActiveSpace>()
            .init_resource::<StreamingMetrics>()
            .init_resource::<ProfilingState>()
            .add_systems(Update, super::super::update_render_origin);
        let camera = app
            .world_mut()
            .spawn((Transform::default(), StreamingCamera))
            .id();
        // Anchor (6, 5) from LOD origin -96: its south-west cell is (0, -16).
        let root = app
            .world_mut()
            .spawn(object_root_bundle(&chunk(6, 5), IVec2::ZERO))
            .id();
        let before = app
            .world()
            .entity(root)
            .get::<Transform>()
            .unwrap()
            .translation;
        assert_eq!(before, Vec3::new(0.0, 0.0, 16.0 * CELL_SIZE));

        // The camera crosses 3 cells east and 2 north: the origin shifts by (3, 2).
        {
            let mut entity = app.world_mut().entity_mut(camera);
            let mut transform = entity.get_mut::<Transform>().unwrap();
            transform.translation.x = 3.0 * CELL_SIZE + 12.0;
            transform.translation.z = -(2.0 * CELL_SIZE) - 20.0;
        }
        app.update();
        assert_eq!(app.world().resource::<RenderOrigin>().0, IVec2::new(3, 2));
        let after = app
            .world()
            .entity(root)
            .get::<Transform>()
            .unwrap()
            .translation;
        assert_ne!(after, before, "the root moved");
        assert_eq!(
            after,
            Vec3::new(-3.0 * CELL_SIZE, 0.0, 18.0 * CELL_SIZE),
            "the root is where a terrain chunk of the same cell would be"
        );
    }

    #[test]
    fn nothing_is_wanted_without_chunks() {
        assert!(
            wanted_object_chunks(
                &[],
                DVec2::ZERO,
                &TerrainLodDistances::high_preset(),
                1.0,
                None,
            )
            .is_empty()
        );
    }

    /// A chunk of `tier` at `anchor` in Tamriel (LOD origin -96).
    fn chunk_of(tier: LodTier, anchor_x: i32, anchor_y: i32) -> LodChunkMetadata {
        let mut chunk = chunk(anchor_x, anchor_y);
        chunk.key = ChunkKey::new(60, tier, ChunkAnchor::new(anchor_x, anchor_y));
        chunk.payload_path = shared::lod::object_chunk_payload_path(chunk.key);
        chunk
    }

    #[test]
    fn every_tier_is_selected_by_the_object_rule() {
        let distances = TerrainLodDistances::high_preset();
        let camera = DVec2::new(5.5, -11.5) * f64::from(CELL_SIZE);
        // The object rule picks tier 8 for cell (24, -16) and tier 4 for cell (8, -12) from this
        // camera, and tier 16 for the block of chunk (4, 4).
        let tier8 = chunk_of(LodTier::Tier8, 15, 10);
        let tier4 = chunk_of(LodTier::Tier4, 26, 21);
        for (row, tier, cell) in [
            (&tier8, LodTier::Tier8, IVec2::new(24, -16)),
            (&tier4, LodTier::Tier4, IVec2::new(8, -12)),
        ] {
            assert_eq!(
                distances.object_tier(camera, cell.as_dvec2(), IVec2::new(-96, -96), 1.0, None),
                Some(tier)
            );
            assert_eq!(
                chunk_min_grid(row.key, row.origin),
                (i64::from(cell.x), i64::from(cell.y))
            );
        }
        let rows = [tier8, tier4, chunk(4, 4)];
        let wanted = wanted_object_chunks(&rows, camera, &distances, DEFAULT_OBJECT_LOD_NAMA, None);
        assert_eq!(wanted, rows.iter().map(|row| row.key).collect::<Vec<_>>());
        // A tier-8 chunk beside the camera is not wanted: the rule picks tier 4 there.
        let near8 = chunk_of(LodTier::Tier8, 13, 10);
        assert!(
            wanted_object_chunks(&[near8], camera, &distances, DEFAULT_OBJECT_LOD_NAMA, None)
                .is_empty()
        );
    }

    #[test]
    fn object_cell_tags_require_a_tier_four_owner_and_valid_widened_coordinates() {
        let mut app = App::new();
        app.add_systems(Update, tag_object_cells);
        let root = app
            .world_mut()
            .spawn(object_root_bundle(
                &chunk_of(LodTier::Tier4, 25, 21),
                IVec2::ZERO,
            ))
            .id();
        let layer = app.world_mut().spawn(ChildOf(root)).id();
        let tagged = app
            .world_mut()
            .spawn((Name::new("object_cell_5_-12_0"), ChildOf(layer)))
            .id();
        let unrelated = app.world_mut().spawn(Name::new("object_cell_5_-12_0")).id();
        let extreme = app
            .world_mut()
            .spawn((Name::new("object_cell_-2147483648_0_0"), ChildOf(root)))
            .id();
        let outside = app
            .world_mut()
            .spawn((Name::new("object_cell_8_-12_0"), ChildOf(root)))
            .id();
        let malformed = app
            .world_mut()
            .spawn((Name::new("object_cell_5_x_3"), ChildOf(root)))
            .id();
        app.update();
        assert_eq!(
            app.world().get(tagged),
            Some(&LodObjectCell(CellKey::Exterior {
                worldspace_id: 60,
                grid_x: 5,
                grid_y: -12,
            }))
        );
        for invalid in [unrelated, extreme, outside, malformed] {
            assert!(app.world().get::<LodObjectCell>(invalid).is_none());
        }
    }

    #[test]
    fn object_cells_follow_model_readiness_and_actual_unload() {
        let mut app = App::new();
        app.init_resource::<StreamingWorld>()
            .add_systems(Update, hide_loaded_object_cells);
        let piece = app
            .world_mut()
            .spawn((
                LodObjectCell(CellKey::Exterior {
                    worldspace_id: 60,
                    grid_x: 5,
                    grid_y: -12,
                }),
                Visibility::Inherited,
            ))
            .id();
        let root = app.world_mut().spawn_empty().id();
        let model = app
            .world_mut()
            .spawn((
                ChildOf(root),
                PendingModel {
                    handle: Handle::default(),
                    sequence: 0,
                },
            ))
            .id();
        let key = app.world().get::<LodObjectCell>(piece).unwrap().0;
        let set_status = |app: &mut App, status| {
            app.world_mut()
                .resource_mut::<StreamingWorld>()
                .cells
                .insert(key, status);
        };
        let check = |app: &mut App, visibility| {
            app.update();
            assert_eq!(app.world().get(piece), Some(&visibility));
        };
        set_status(&mut app, CellStatus::Loading { generation: 0 });
        check(&mut app, Visibility::Inherited);
        set_status(&mut app, CellStatus::Resident { root });
        check(&mut app, Visibility::Inherited);
        app.world_mut()
            .entity_mut(model)
            .remove::<PendingModel>()
            .insert(PendingAssetProfile::test_actor());
        check(&mut app, Visibility::Inherited);
        app.world_mut()
            .entity_mut(model)
            .remove::<PendingAssetProfile>();
        check(&mut app, Visibility::Hidden);
        set_status(&mut app, CellStatus::Retiring { root });
        check(&mut app, Visibility::Hidden);
        app.world_mut().despawn(root);
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .remove(&key);
        check(&mut app, Visibility::Inherited);
    }

    #[test]
    fn hide_loaded_object_cells_skips_steady_state_scans_and_reacts_to_late_additions() {
        #[derive(Resource, Default)]
        struct TestReadinessState(ObjectCellReadinessState);

        #[allow(clippy::too_many_arguments, clippy::type_complexity)]
        fn run_with_state(
            streaming: Res<StreamingWorld>,
            children: Query<&Children>,
            parents: Query<&ChildOf>,
            pending: Query<(), Or<(With<PendingModel>, With<PendingAssetProfile>)>>,
            added_or_reparented_pending: Query<
                Entity,
                (
                    Or<(With<PendingModel>, With<PendingAssetProfile>)>,
                    Or<(
                        Added<PendingModel>,
                        Added<PendingAssetProfile>,
                        Changed<ChildOf>,
                    )>,
                ),
            >,
            removed_pending_model: RemovedComponents<PendingModel>,
            removed_pending_profile: RemovedComponents<PendingAssetProfile>,
            removed_parent: RemovedComponents<ChildOf>,
            large: Option<Res<LargeReferences>>,
            removed_pieces: RemovedComponents<LodObjectCell>,
            removed_large_pieces: RemovedComponents<LargeReferencePiece>,
            changed_pieces: Query<
                (Entity, &LodObjectCell),
                Or<(
                    Added<LodObjectCell>,
                    Changed<LodObjectCell>,
                    Added<LargeReferencePiece>,
                )>,
            >,
            pieces: Query<(&LodObjectCell, Has<LargeReferencePiece>, &mut Visibility)>,
            mut state: ResMut<TestReadinessState>,
        ) {
            reconcile_loaded_object_cells(
                &streaming,
                None,
                None,
                true,
                &children,
                &parents,
                &pending,
                &added_or_reparented_pending,
                removed_pending_model,
                removed_pending_profile,
                removed_parent,
                large.as_deref(),
                removed_pieces,
                removed_large_pieces,
                &changed_pieces,
                pieces,
                &mut state.0,
            );
        }

        let mut app = App::new();
        app.init_resource::<StreamingWorld>()
            .init_resource::<TestReadinessState>()
            .add_systems(Update, run_with_state);

        let key = CellKey::Exterior {
            worldspace_id: 60,
            grid_x: 5,
            grid_y: -12,
        };
        let root = app.world_mut().spawn_empty().id();
        let model = app
            .world_mut()
            .spawn((
                ChildOf(root),
                PendingModel {
                    handle: Handle::default(),
                    sequence: 0,
                },
            ))
            .id();
        let piece = app
            .world_mut()
            .spawn((LodObjectCell(key), Visibility::Inherited))
            .id();
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(key, CellStatus::Resident { root });

        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));
        assert_eq!(
            app.world().resource::<TestReadinessState>().0.subtree_scans,
            1
        );

        // Transitioning Resident -> Retiring with the same root must not rescan or flip visibility.
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(key, CellStatus::Retiring { root });
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));
        assert_eq!(
            app.world().resource::<TestReadinessState>().0.subtree_scans,
            1
        );

        // Removing PendingModel marks the cell loaded -> Hidden.
        app.world_mut().entity_mut(model).remove::<PendingModel>();
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Hidden));
        assert_eq!(
            app.world().resource::<TestReadinessState>().0.subtree_scans,
            1
        );

        // A new piece added after the cell is already loaded is hidden immediately.
        let late_piece = app
            .world_mut()
            .spawn((LodObjectCell(key), Visibility::Inherited))
            .id();
        app.update();
        assert_eq!(app.world().get(late_piece), Some(&Visibility::Hidden));
        assert_eq!(
            app.world().resource::<TestReadinessState>().0.subtree_scans,
            1
        );

        // Adding a new pending child to an already-loaded cell flips pieces back to Inherited.
        let late_model = app
            .world_mut()
            .spawn((ChildOf(root), PendingAssetProfile::test_actor()))
            .id();
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));
        assert_eq!(app.world().get(late_piece), Some(&Visibility::Inherited));
        assert_eq!(
            app.world().resource::<TestReadinessState>().0.subtree_scans,
            1
        );

        app.world_mut()
            .entity_mut(late_model)
            .remove::<PendingAssetProfile>();
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Hidden));
        assert_eq!(app.world().get(late_piece), Some(&Visibility::Hidden));
        assert_eq!(
            app.world().resource::<TestReadinessState>().0.subtree_scans,
            1
        );
    }

    fn ordinary_delay_test_app(
        loading_phase: super::super::LoadingPhase,
    ) -> (App, CellKey, Entity) {
        let mut app = App::new();
        app.init_resource::<StreamingWorld>()
            .init_resource::<StreamingMetrics>()
            .init_resource::<Time>()
            .insert_resource(loading_phase)
            .add_systems(Update, hide_loaded_object_cells);
        let key = CellKey::Exterior {
            worldspace_id: 60,
            grid_x: 5,
            grid_y: -12,
        };
        let piece = app
            .world_mut()
            .spawn((LodObjectCell(key), Visibility::Inherited))
            .id();
        (app, key, piece)
    }

    fn advance_time_ms(app: &mut App, ms: u64) {
        app.world_mut()
            .resource_mut::<Time>()
            .advance_by(Duration::from_millis(ms));
    }

    #[test]
    fn ordinary_object_cell_hide_waits_strictly_past_lod_delay() {
        let (mut app, key, piece) = ordinary_delay_test_app(super::super::LoadingPhase::default());
        let root = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(key, CellStatus::Resident { root });

        // t = 0 ms: cell becomes ready and arms a deadline at 1,200 ms.
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        // t = 1,200 ms: strict `<` comparison keeps LOD visible at the exact boundary.
        advance_time_ms(&mut app, 1_200);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        // t = 1,201 ms: deadline has passed, so the cell hides.
        advance_time_ms(&mut app, 1);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Hidden));
    }

    #[test]
    fn late_object_cell_piece_respects_pending_delay_and_hides_after_expiry() {
        let (mut app, key, piece) = ordinary_delay_test_app(super::super::LoadingPhase::default());
        let root = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(key, CellStatus::Resident { root });
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        // Piece added mid-delay stays Inherited until the cell's 1,200 ms deadline expires.
        advance_time_ms(&mut app, 600);
        let during_delay = app
            .world_mut()
            .spawn((LodObjectCell(key), Visibility::Inherited))
            .id();
        app.update();
        assert_eq!(app.world().get(during_delay), Some(&Visibility::Inherited));

        advance_time_ms(&mut app, 600);
        app.update();
        assert_eq!(app.world().get(during_delay), Some(&Visibility::Inherited));

        advance_time_ms(&mut app, 1);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Hidden));
        assert_eq!(app.world().get(during_delay), Some(&Visibility::Hidden));

        // Piece added after the delay already expired hides immediately.
        let after_delay = app
            .world_mut()
            .spawn((LodObjectCell(key), Visibility::Inherited))
            .id();
        app.update();
        assert_eq!(app.world().get(after_delay), Some(&Visibility::Hidden));
    }

    #[test]
    fn ordinary_object_cell_delay_cancels_on_unload_and_rearms_on_pending_child() {
        let (mut app, key, piece) = ordinary_delay_test_app(super::super::LoadingPhase::default());
        let root = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(key, CellStatus::Resident { root });
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        // Unload mid-delay at t = 600 ms, then reload at t = 800 ms: the old 1,200 ms deadline
        // must be cancelled and replaced by a fresh 800 + 1,200 = 2,000 ms deadline.
        advance_time_ms(&mut app, 600);
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .remove(&key);
        app.world_mut().despawn(root);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        advance_time_ms(&mut app, 200);
        let root2 = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(key, CellStatus::Resident { root: root2 });
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        // Past original 1,200 ms (t = 1,201 ms), still Inherited because the timer restarted at 800 ms.
        advance_time_ms(&mut app, 401);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        // Reach t = 2,000 ms (still Inherited) then t = 2,001 ms (Hidden).
        advance_time_ms(&mut app, 799);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));
        advance_time_ms(&mut app, 1);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Hidden));

        // Adding a pending child resets visibility to Inherited and restarts a fresh 1,200 ms delay
        // once that pending child finishes.
        let late_model = app
            .world_mut()
            .spawn((ChildOf(root2), PendingAssetProfile::test_actor()))
            .id();
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        app.world_mut()
            .entity_mut(late_model)
            .remove::<PendingAssetProfile>();
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        advance_time_ms(&mut app, 1_200);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        advance_time_ms(&mut app, 1);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Hidden));
    }

    #[test]
    fn loading_phase_bypasses_and_flushes_ordinary_object_cell_hide_delay() {
        // Initial startup loading phase hides loaded cells immediately even with Time present.
        let (mut startup_app, startup_key, startup_piece) =
            ordinary_delay_test_app(super::super::LoadingPhase::initial_startup());
        let startup_root = startup_app.world_mut().spawn_empty().id();
        startup_app
            .world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(startup_key, CellStatus::Resident { root: startup_root });
        startup_app.update();
        assert_eq!(
            startup_app.world().get(startup_piece),
            Some(&Visibility::Hidden)
        );

        // Door-crossing landing activating LoadingPhase flushes any pending hide deadline immediately.
        let (mut app, key, piece) = ordinary_delay_test_app(super::super::LoadingPhase::default());
        let root = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(key, CellStatus::Resident { root });
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        advance_time_ms(&mut app, 500);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));

        app.world_mut()
            .resource_mut::<super::super::LoadingPhase>()
            .active = true;
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Hidden));
    }

    #[test]
    fn pending_object_lod_hides_tracks_waiting_cells_across_expiry_unload_and_loading_phase() {
        let pending_hides = |app: &App| {
            app.world()
                .resource::<StreamingMetrics>()
                .object_lod_hides_pending()
        };

        // Waiting cell with a LodObjectCell piece reports 1, then drops to 0 on expiry.
        let (mut app, key, piece) = ordinary_delay_test_app(super::super::LoadingPhase::default());
        let no_piece_key = CellKey::Exterior {
            worldspace_id: 60,
            grid_x: 6,
            grid_y: -12,
        };
        let root = app.world_mut().spawn_empty().id();
        let no_piece_root = app.world_mut().spawn_empty().id();
        {
            let mut streaming = app.world_mut().resource_mut::<StreamingWorld>();
            streaming.cells.insert(key, CellStatus::Resident { root });
            streaming.cells.insert(
                no_piece_key,
                CellStatus::Resident {
                    root: no_piece_root,
                },
            );
        }

        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Inherited));
        assert_eq!(pending_hides(&app), 1);

        advance_time_ms(&mut app, 1_201);
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Hidden));
        assert_eq!(pending_hides(&app), 0);

        // Unloading a cell mid-delay cancels its deadline and drops pending hides to 0.
        let (mut unload_app, unload_key, unload_piece) =
            ordinary_delay_test_app(super::super::LoadingPhase::default());
        let unload_root = unload_app.world_mut().spawn_empty().id();
        unload_app
            .world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(unload_key, CellStatus::Resident { root: unload_root });
        unload_app.update();
        assert_eq!(pending_hides(&unload_app), 1);

        unload_app
            .world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .remove(&unload_key);
        unload_app.world_mut().despawn(unload_root);
        unload_app.update();
        assert_eq!(
            unload_app.world().get(unload_piece),
            Some(&Visibility::Inherited)
        );
        assert_eq!(pending_hides(&unload_app), 0);

        // Activating LoadingPhase flushes the hide delay and drops pending hides to 0.
        let (mut phase_app, phase_key, phase_piece) =
            ordinary_delay_test_app(super::super::LoadingPhase::default());
        let phase_root = phase_app.world_mut().spawn_empty().id();
        phase_app
            .world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(phase_key, CellStatus::Resident { root: phase_root });
        phase_app.update();
        assert_eq!(pending_hides(&phase_app), 1);

        phase_app
            .world_mut()
            .resource_mut::<super::super::LoadingPhase>()
            .active = true;
        phase_app.update();
        assert_eq!(
            phase_app.world().get(phase_piece),
            Some(&Visibility::Hidden)
        );
        assert_eq!(pending_hides(&phase_app), 0);
    }

    // ---- The real `update_lod_objects` system -------------------------------------------------

    use crate::{
        profiling::ProfilingState,
        streaming::{StreamingMetrics, runtime::StreamingRuntime},
        world::database::{DatabaseRequest, LodObjectResponse},
    };
    use bevy::asset::{AssetApp, AssetPlugin};
    use crossbeam_channel::{Receiver, Sender};
    use sha2::{Digest, Sha256};

    /// The real system on a real `AssetServer` and a temporary assets folder, with a database
    /// whose object channel the test answers itself.
    struct Rig {
        app: App,
        requests: Receiver<DatabaseRequest>,
        responses: Sender<LodObjectResponse>,
        assets: tempfile::TempDir,
        camera: Entity,
    }

    /// Camera at the centre of cell (5, -12), Riverwood: chunk (4, 4) is in the tier-16 ring.
    const RIVERWOOD: Vec3 = Vec3::new(5.5 * CELL_SIZE, 0.0, 11.5 * CELL_SIZE);
    /// Camera inside the block of chunk (4, 4), where tier 16 does not draw.
    const INSIDE_CHUNK_4_4: Vec3 = Vec3::new(-20.5 * CELL_SIZE, 0.0, 20.5 * CELL_SIZE);

    fn rig(with_rebase: bool) -> Rig {
        let assets = tempfile::tempdir().unwrap();
        let (database, requests, responses) = WorldDatabase::channel_fixture_with_lod_objects(4);
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            AssetPlugin {
                file_path: assets.path().to_string_lossy().into_owned(),
                ..default()
            },
        ))
        .init_asset::<WorldAsset>()
        .init_asset::<Image>()
        .insert_resource(EngineConfig {
            assets_dir: assets.path().into(),
            worldspace_id: 60,
            headless: true,
            // These fixtures place chunks for the High object distances (35,000 / 70,000).
            terrain_lod: TerrainLodDistances::high_preset(),
            ..default()
        })
        .insert_resource(database)
        .insert_resource(RenderOrigin(IVec2::ZERO))
        .insert_resource(StreamingCommitBudget {
            remaining: 100,
            ..default()
        })
        .init_resource::<LodObjects>();
        if with_rebase {
            app.init_resource::<ActiveSpace>()
                .init_resource::<StreamingMetrics>()
                .init_resource::<ProfilingState>()
                .add_systems(
                    Update,
                    (
                        update_lod_objects.before(super::super::update_render_origin),
                        super::super::update_render_origin,
                    ),
                );
        } else {
            app.add_systems(Update, update_lod_objects);
        }
        let camera = app
            .world_mut()
            .spawn((StreamingCamera, Transform::from_translation(RIVERWOOD)))
            .id();
        Rig {
            app,
            requests,
            responses,
            assets,
            camera,
        }
    }

    impl Rig {
        fn objects(&self) -> &LodObjects {
            self.app.world().resource::<LodObjects>()
        }

        fn move_camera(&mut self, to: Vec3) {
            self.app
                .world_mut()
                .entity_mut(self.camera)
                .get_mut::<Transform>()
                .unwrap()
                .translation = to;
        }

        /// Writes `bytes` as the chunk's payload and records their hash in the row.
        fn write_payload(&self, chunk: &mut LodChunkMetadata, bytes: &[u8]) {
            chunk.content_hash = Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let path = self.assets.path().join(&chunk.payload_path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }

        /// Runs one frame, takes the system's row request and answers it with `chunks`. The
        /// answer carries the request's generation plus `generation_offset`.
        fn answer(&mut self, chunks: Vec<LodChunkMetadata>, generation_offset: u64) {
            self.answer_with_atlas(chunks, Ok(None), generation_offset);
        }

        fn answer_with_atlas(
            &mut self,
            chunks: Vec<LodChunkMetadata>,
            atlas: std::result::Result<
                Option<LodObjectAtlas>,
                crate::world::database::LodQueryFailure,
            >,
            generation_offset: u64,
        ) {
            self.app.update();
            let Ok(DatabaseRequest::LoadLodObjectChunks {
                generation,
                worldspace_id,
                ..
            }) = self.requests.try_recv()
            else {
                panic!("the system did not request the object chunks");
            };
            self.responses
                .send(LodObjectResponse {
                    generation: generation + generation_offset,
                    worldspace_id,
                    result: Ok(chunks),
                    atlas,
                })
                .unwrap();
        }

        /// Writes `bytes` as the worldspace's shared atlas and returns its row.
        fn write_atlas(&self, bytes: &[u8]) -> LodObjectAtlas {
            let payload_path = shared::lod::object_atlas_path(60);
            let path = self.assets.path().join(&payload_path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
            LodObjectAtlas {
                worldspace_id: 60,
                payload_path,
                content_hash: Sha256::digest(bytes)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
            }
        }

        /// Runs frames until `done` holds, or fails after a deadline.
        fn run_until(&mut self, what: &str, done: impl Fn(&Rig) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done(self) {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
                self.app.update();
            }
        }

        fn root_count(&mut self) -> usize {
            self.app
                .world_mut()
                .query::<&LodObjectRoot>()
                .iter(self.app.world())
                .count()
        }
    }

    #[test]
    fn a_missing_payload_turns_object_lod_off_once_and_spawns_nothing() {
        let mut rig = rig(false);
        let mut good = chunk(4, 4);
        rig.write_payload(&mut good, b"good");
        let missing = chunk(8, 8); // listed, never written
        rig.answer(vec![good, missing], 0);
        rig.run_until("the failure", |rig| rig.objects().failure().is_some());
        let reason = rig.objects().failure().unwrap().to_owned();
        assert!(
            reason.contains("x: 8"),
            "the error names the chunk: {reason}"
        );
        // The good chunk is in range but must not draw: the pack fails closed as a whole.
        for _ in 0..5 {
            rig.app.update();
        }
        assert_eq!(rig.objects().resident(), 0);
        assert_eq!(rig.root_count(), 0);
        assert_eq!(
            rig.objects().failure(),
            Some(reason.as_str()),
            "one error, kept"
        );
        assert!(rig.objects().chunks().is_empty());
    }

    #[test]
    fn a_failure_belongs_to_the_pack_and_survives_a_worldspace_change() {
        let mut rig = rig(false);
        let mut good = chunk(4, 4);
        rig.write_payload(&mut good, b"good");
        rig.answer(vec![good, chunk(8, 8)], 0); // (8, 8) is listed but never written
        rig.run_until("the failure", |rig| rig.objects().failure().is_some());

        // Entering another worldspace does not clear it: no request, no roots.
        rig.app
            .world_mut()
            .resource_mut::<EngineConfig>()
            .worldspace_id = 61;
        for _ in 0..3 {
            rig.app.update();
        }
        assert!(rig.objects().failure().is_some(), "still off for the pack");
        assert!(rig.requests.try_recv().is_err(), "no new row request");
        assert_eq!(rig.root_count(), 0);

        // A different pack starts clean and asks for its own rows.
        let other = tempfile::tempdir().unwrap();
        rig.app
            .world_mut()
            .resource_mut::<EngineConfig>()
            .assets_dir = other.path().into();
        rig.app.update();
        assert!(
            rig.objects().failure().is_none(),
            "a new pack clears the failure"
        );
        assert!(matches!(
            rig.requests.try_recv(),
            Ok(DatabaseRequest::LoadLodObjectChunks {
                worldspace_id: 61,
                ..
            })
        ));
    }

    #[test]
    fn rows_of_every_tier_are_checked_and_a_damaged_one_fails_the_pack() {
        let mut rig = rig(false);
        let mut drawable = chunk(4, 4);
        rig.write_payload(&mut drawable, b"glb");
        // A tier-8 row whose file is missing: every tier is checked, so object LOD goes off.
        let missing = chunk_of(LodTier::Tier8, 15, 10);
        rig.answer(vec![drawable, missing], 0);
        rig.run_until("the failure", |rig| rig.objects().failure().is_some());
        assert_eq!(rig.root_count(), 0);
    }

    #[test]
    fn a_verified_shared_atlas_is_loaded_once_and_chunks_draw() {
        let mut rig = rig(false);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"glb");
        let atlas = rig.write_atlas(b"ktx2 bytes");
        rig.answer_with_atlas(vec![chunk], Ok(Some(atlas)), 0);
        rig.run_until("the root", |rig| rig.objects().resident() == 1);
        assert!(rig.objects().failure().is_none());
        assert!(
            rig.objects().atlas_handle.is_some(),
            "the atlas is held, loaded once for every chunk"
        );
    }

    #[test]
    fn a_missing_shared_atlas_turns_object_lod_off_once_with_a_clear_message() {
        let mut rig = rig(false);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"glb");
        let atlas = rig.write_atlas(b"ktx2 bytes");
        std::fs::remove_file(rig.assets.path().join(&atlas.payload_path)).unwrap();
        rig.answer_with_atlas(vec![chunk], Ok(Some(atlas)), 0);
        rig.run_until("the failure", |rig| rig.objects().failure().is_some());
        let reason = rig.objects().failure().unwrap().to_owned();
        assert!(
            reason.contains("shared object LOD atlas") && reason.contains("integrity"),
            "{reason}"
        );
        assert_eq!(
            rig.root_count(),
            0,
            "the chunks do not draw without their atlas"
        );
        assert!(rig.objects().atlas_handle.is_none());
    }

    #[test]
    fn a_damaged_shared_atlas_fails_closed_with_its_hash() {
        let mut rig = rig(false);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"glb");
        let atlas = rig.write_atlas(b"ktx2 bytes");
        std::fs::write(rig.assets.path().join(&atlas.payload_path), b"damaged").unwrap();
        rig.answer_with_atlas(vec![chunk], Ok(Some(atlas)), 0);
        rig.run_until("the failure", |rig| rig.objects().failure().is_some());
        assert!(rig.objects().failure().unwrap().contains("SHA-256"));
        assert_eq!(rig.root_count(), 0);
    }

    #[test]
    fn an_invalid_atlas_row_turns_object_lod_off_too() {
        let mut rig = rig(false);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"glb");
        rig.answer_with_atlas(
            vec![chunk],
            Err(crate::world::database::LodQueryFailure {
                transient: false,
                reason: "non-canonical path".into(),
            }),
            0,
        );
        rig.run_until("the failure", |rig| rig.objects().failure().is_some());
        assert!(
            rig.objects()
                .failure()
                .unwrap()
                .contains("atlas row is invalid")
        );
    }

    #[test]
    fn the_no_object_lod_flag_reads_hashes_and_draws_nothing() {
        let mut rig = rig(false);
        rig.app
            .world_mut()
            .resource_mut::<EngineConfig>()
            .no_object_lod = true;
        for _ in 0..5 {
            rig.app.update();
        }
        assert!(
            rig.requests.try_recv().is_err(),
            "the rows are not even requested"
        );
        assert_eq!(rig.root_count(), 0);
        assert!(rig.objects().failure().is_none());
        // Turning it off again starts the normal request.
        rig.app
            .world_mut()
            .resource_mut::<EngineConfig>()
            .no_object_lod = false;
        rig.app.update();
        assert!(matches!(
            rig.requests.try_recv(),
            Ok(DatabaseRequest::LoadLodObjectChunks { .. })
        ));
    }

    #[test]
    fn a_hash_mismatch_fails_closed_too() {
        let mut rig = rig(false);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"as converted");
        std::fs::write(rig.assets.path().join(&chunk.payload_path), b"damaged").unwrap();
        rig.answer(vec![chunk], 0);
        rig.run_until("the failure", |rig| rig.objects().failure().is_some());
        assert!(rig.objects().failure().unwrap().contains("SHA-256"));
        assert_eq!(rig.objects().resident(), 0);
    }

    #[test]
    fn verified_chunks_in_range_spawn_through_the_system() {
        let mut rig = rig(false);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"glb");
        let expected = object_root_bundle(&chunk, IVec2::ZERO).3.translation;
        rig.answer(vec![chunk], 0);
        rig.run_until("the root", |rig| rig.objects().resident() == 1);
        assert!(rig.objects().failure().is_none());
        let mut roots = rig.app.world_mut().query::<(&LodObjectRoot, &Transform)>();
        let found: Vec<_> = roots.iter(rig.app.world()).collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0.key.anchor, ChunkAnchor::new(4, 4));
        assert_eq!(found[0].1.translation, expected);
    }

    #[test]
    fn a_response_of_an_older_generation_is_dropped() {
        let mut rig = rig(false);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"glb");
        // The generation of a worldspace that is no longer streamed (offset 5 is never current).
        rig.answer(vec![chunk], 5);
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(5));
            rig.app.update();
        }
        assert!(rig.objects().chunks().is_empty());
        assert!(rig.objects().checking.is_empty());
        assert!(rig.objects().failure().is_none());
        assert_eq!(rig.root_count(), 0);
    }

    #[test]
    fn leaving_the_ring_despawns_the_root_and_coming_back_spawns_it() {
        let mut rig = rig(false);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"glb");
        rig.answer(vec![chunk], 0);
        rig.run_until("the root", |rig| rig.objects().resident() == 1);
        rig.move_camera(INSIDE_CHUNK_4_4);
        rig.app.update();
        assert_eq!(rig.objects().resident(), 0);
        // The uninstantiated root was never visible and is dropped with its request.
        assert_eq!(rig.root_count(), 0, "the entity is despawned");
        rig.move_camera(RIVERWOOD);
        rig.app.update();
        assert_eq!(rig.root_count(), 1);
    }

    fn transition_root(world: &mut World, now: Instant, visible: bool) -> ObjectRoot {
        let visibility = if visible {
            Visibility::Inherited
        } else {
            Visibility::Hidden
        };
        ObjectRoot {
            entity: world.spawn(visibility).id(),
            spawned: now,
            visible,
        }
    }

    #[test]
    fn split_waits_for_every_sibling_including_chunks_deferred_by_budget() {
        let mut world = World::new();
        let mut objects = LodObjects::default();
        let now = Instant::now();
        let parent = chunk_of(LodTier::Tier8, -1, 2).key;
        let children = [
            chunk_of(LodTier::Tier4, -2, 4).key,
            chunk_of(LodTier::Tier4, -1, 4).key,
        ];
        let old = transition_root(&mut world, now, true);
        objects.roots.insert(parent, old);
        objects.select(&mut world.commands(), children.into_iter().collect(), now);
        let first = transition_root(&mut world, now, false);
        objects.roots.insert(children[0], first);
        let mut ready = HashSet::from([children[0]]);
        objects.switch_ready_blocks(&mut world.commands(), &ready, now);
        world.flush();
        assert_eq!(world.get(first.entity), Some(&Visibility::Hidden));
        assert_eq!(world.get(old.entity), Some(&Visibility::Inherited));

        let second = transition_root(&mut world, now, false);
        objects.roots.insert(children[1], second);
        ready.insert(children[1]);
        objects.switch_ready_blocks(&mut world.commands(), &ready, now);
        world.flush();
        assert!(world.get_entity(old.entity).is_err());
        assert_eq!(world.get(first.entity), Some(&Visibility::Inherited));
        assert_eq!(world.get(second.entity), Some(&Visibility::Inherited));
    }

    #[test]
    fn merge_reveals_the_parent_in_the_same_pass_that_removes_the_children() {
        let mut world = World::new();
        let mut objects = LodObjects::default();
        let now = Instant::now();
        let parent = chunk_of(LodTier::Tier8, 1, 2).key;
        let children = [
            chunk_of(LodTier::Tier4, 2, 4).key,
            chunk_of(LodTier::Tier4, 3, 4).key,
        ];
        let outgoing = children.map(|key| {
            let root = transition_root(&mut world, now, true);
            objects.roots.insert(key, root);
            root.entity
        });
        objects.select(&mut world.commands(), HashSet::from([parent]), now);
        let replacement = transition_root(&mut world, now, false);
        objects.roots.insert(parent, replacement);
        objects.switch_ready_blocks(&mut world.commands(), &HashSet::new(), now);
        world.flush();
        assert_eq!(world.get(replacement.entity), Some(&Visibility::Hidden));
        for old in outgoing {
            assert_eq!(world.get(old), Some(&Visibility::Inherited));
        }
        objects.switch_ready_blocks(&mut world.commands(), &HashSet::from([parent]), now);
        world.flush();
        assert_eq!(world.get(replacement.entity), Some(&Visibility::Inherited));
        assert!(outgoing.iter().all(|&old| world.get_entity(old).is_err()));
    }

    #[test]
    fn failed_and_stalled_replacements_cannot_hold_the_outgoing_block() {
        for failed in [true, false] {
            let mut world = World::new();
            let mut objects = LodObjects::default();
            let now = Instant::now();
            let parent = chunk_of(LodTier::Tier8, 0, 0).key;
            let replacement = chunk_of(LodTier::Tier4, 0, 0).key;
            let old = transition_root(&mut world, now, true);
            objects.roots.insert(parent, old);
            objects.select(&mut world.commands(), HashSet::from([replacement]), now);
            objects.switch_ready_blocks(&mut world.commands(), &HashSet::new(), now);
            world.flush();
            assert!(world.get_entity(old.entity).is_ok());

            if failed {
                objects.failed_scenes.insert(replacement);
            }
            objects.switch_ready_blocks(&mut world.commands(), &HashSet::new(), now);
            world.flush();
            assert!(world.get_entity(old.entity).is_ok());

            objects.switch_ready_blocks(
                &mut world.commands(),
                &HashSet::new(),
                now + HANDOVER_TIMEOUT,
            );
            world.flush();
            assert!(world.get_entity(old.entity).is_err());
        }
    }

    #[test]
    fn an_interior_visit_keeps_the_verified_rows() {
        let mut rig = rig(false);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"glb");
        rig.answer(vec![chunk], 0);
        rig.run_until("the root", |rig| rig.objects().resident() == 1);
        // A negative stream radius stands for "no exterior" (as an interior does).
        rig.app
            .world_mut()
            .resource_mut::<EngineConfig>()
            .stream_radius = -1;
        rig.app.update();
        assert_eq!(rig.root_count(), 0, "nothing draws indoors");
        assert_eq!(
            rig.objects().chunks().len(),
            1,
            "the verified rows are kept"
        );
        rig.app
            .world_mut()
            .resource_mut::<EngineConfig>()
            .stream_radius = 2;
        rig.app.update();
        assert_eq!(rig.root_count(), 1, "the root returns");
        assert!(
            rig.requests.try_recv().is_err(),
            "no second row request and no second hash pass"
        );
    }

    #[test]
    fn spawns_wait_for_the_commit_budget() {
        let mut rig = rig(false);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"glb");
        rig.app
            .world_mut()
            .resource_mut::<StreamingCommitBudget>()
            .remaining = 0;
        rig.answer(vec![chunk], 0);
        rig.run_until("the verified rows", |rig| {
            !rig.objects().chunks().is_empty()
        });
        rig.app.update();
        assert_eq!(rig.root_count(), 0, "no commit budget, no spawn");
        rig.app
            .world_mut()
            .resource_mut::<StreamingCommitBudget>()
            .remaining = 1;
        rig.app.update();
        assert_eq!(
            rig.root_count(),
            1,
            "the deferred spawn follows when budget returns"
        );
        assert_eq!(
            rig.app.world().resource::<StreamingCommitBudget>().commits,
            1,
            "the spawn counts against the budget"
        );
    }

    #[test]
    fn a_root_spawned_in_the_frame_the_render_origin_shifts_is_rebased_that_frame() {
        let mut rig = rig(true);
        let mut chunk = chunk(4, 4);
        rig.write_payload(&mut chunk, b"glb");
        // Start where tier 16 does not draw, so the rows are verified and nothing is spawned.
        rig.move_camera(INSIDE_CHUNK_4_4);
        rig.answer(vec![chunk], 0);
        rig.run_until("the verified rows", |rig| {
            !rig.objects().chunks().is_empty()
        });
        rig.app.update();
        assert_eq!(rig.root_count(), 0);
        let origin_before = rig.app.world().resource::<RenderOrigin>().0;

        // One frame: the camera enters the ring (the system spawns with the old origin) and is
        // far enough from the origin for `update_render_origin` to shift it.
        // The first frames already rebased the origin, so the target is given relative to it: the
        // camera stands in global cell (5, -12), which is `translation = global - origin`.
        rig.move_camera(Vec3::new(
            (5.5 - origin_before.x as f32) * CELL_SIZE,
            0.0,
            (11.5 + origin_before.y as f32) * CELL_SIZE,
        ));
        rig.app.update();
        let origin = rig.app.world().resource::<RenderOrigin>().0;
        assert_ne!(origin, origin_before, "the origin shifted in this frame");
        let mut roots = rig.app.world_mut().query::<(&LodObjectRoot, &Transform)>();
        let found: Vec<_> = roots.iter(rig.app.world()).collect();
        assert_eq!(found.len(), 1, "the root spawned in the same frame");
        // Chunk (4, 4) starts at cell (-32, -32): it must sit where a terrain chunk of that cell
        // sits for the new origin, not for the old one.
        assert_eq!(
            found[0].1.translation,
            Vec3::new(
                (-32 - origin.x) as f32 * CELL_SIZE,
                0.0,
                -((-32 - origin.y) as f32) * CELL_SIZE,
            )
        );
        // The runtime controls are optional: the rig has none, as many headless tests do.
        assert!(rig.app.world().get_resource::<StreamingRuntime>().is_none());
    }

    #[test]
    fn start_checks_prioritizes_wanted_and_near_chunks_and_bounds_concurrency() {
        let mut rig = rig(false);
        let distances = TerrainLodDistances::high_preset();
        let camera = DVec2::new(f64::from(RIVERWOOD.x), -f64::from(RIVERWOOD.z));
        // `chunk(4, 4)` at tier 16 is wanted from RIVERWOOD; create a mix of wanted and non-wanted
        // chunks at different distances.
        let wanted = chunk_of(LodTier::Tier16, 4, 4);
        let near_unwanted = chunk_of(LodTier::Tier4, 1, -3);
        let far_unwanted = chunk_of(LodTier::Tier16, 50, 50);
        assert_eq!(
            distances.object_tier(
                camera,
                DVec2::new(
                    chunk_min_grid(wanted.key, wanted.origin).0 as f64,
                    chunk_min_grid(wanted.key, wanted.origin).1 as f64
                ),
                IVec2::new(wanted.origin.grid_x, wanted.origin.grid_y),
                DEFAULT_OBJECT_LOD_NAMA,
                None,
            ),
            Some(LodTier::Tier16)
        );
        let mut ordered = vec![far_unwanted.clone(), near_unwanted.clone(), wanted.clone()];
        prioritize_object_chunks(
            &mut ordered,
            Some(camera),
            &distances,
            DEFAULT_OBJECT_LOD_NAMA,
            None,
        );
        assert_eq!(ordered[0].key, wanted.key);
        assert_eq!(ordered[1].key, near_unwanted.key);
        assert_eq!(ordered[2].key, far_unwanted.key);

        // Many chunks must still produce only bounded worker tasks in `checking` while verifying every row.
        let mut batch = Vec::new();
        for i in 0..16 {
            let mut c = chunk_of(LodTier::Tier16, 4 + i, 4);
            rig.write_payload(&mut c, format!("payload-{i}").as_bytes());
            batch.push(c);
        }
        rig.app.insert_resource(StreamingMetrics {
            active_requests: 1,
            ..default()
        });
        rig.answer(batch, 0);
        rig.app.update();
        assert!(
            rig.objects().checking.len() <= MAX_FOREGROUND_CHECK_WORKERS,
            "workers bounded while foreground loads run: {}",
            rig.objects().checking.len()
        );
        rig.run_until("all chunks verified", |rig| {
            rig.objects().chunks().len() == 16
        });
        assert!(rig.objects().failure().is_none());
    }

    #[test]
    fn hide_loaded_object_cells_hides_parent_lod_when_child_world_cell_loads() {
        let mut app = App::new();
        app.insert_resource(EngineConfig {
            worldspace_id: 107119,
            ..default()
        })
        .init_resource::<StreamingWorld>()
        .add_systems(Update, hide_loaded_object_cells);
        let piece = app
            .world_mut()
            .spawn((
                LodObjectCell(CellKey::Exterior {
                    worldspace_id: 60,
                    grid_x: 5,
                    grid_y: -12,
                }),
                Visibility::Inherited,
            ))
            .id();
        let root = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(
                CellKey::Exterior {
                    worldspace_id: 107119,
                    grid_x: 5,
                    grid_y: -12,
                },
                CellStatus::Resident { root },
            );
        app.update();
        assert_eq!(app.world().get(piece), Some(&Visibility::Hidden));
    }

    #[test]
    fn child_worldspace_inherits_parent_lod_via_pnam_and_applies_own_nama() {
        let mut rig = rig(false);
        // Child worldspace 107119 inherits LOD (0x02) from parent 60 while keeping NAMA = 0.25.
        rig.app
            .world_mut()
            .resource_mut::<EngineConfig>()
            .worldspace_id = 107119;
        rig.app
            .insert_resource(EnvironmentCatalog::with_worldspace_lod_for_tests([
                (60, None, Some(0), Some(1.0)),
                (107119, Some(60), Some(0x7f), Some(0.25)),
            ]));
        // Chunk (7, 5) starts at cell (16, -16), 48,187 units from RIVERWOOD (5.5, -11.5).
        // Under NAMA = 1.0 (split at 35,000), tier 8 draws; under NAMA = 0.25 (split at 17,500..35,000),
        // tier 16 draws instead, so tier 8 is not wanted.
        let mut tier8 = chunk_of(LodTier::Tier8, 14, 10);
        rig.write_payload(&mut tier8, b"tier8");
        let mut tier16 = chunk_of(LodTier::Tier16, 7, 5);
        rig.write_payload(&mut tier16, b"tier16");
        rig.app.update();
        let DatabaseRequest::LoadLodObjectChunks {
            generation,
            worldspace_id,
            ..
        } = rig.requests.try_recv().unwrap()
        else {
            panic!("expected LoadLodObjectChunks request");
        };
        assert_eq!(worldspace_id, 60);
        rig.responses
            .send(LodObjectResponse {
                generation,
                worldspace_id,
                result: Ok(vec![tier8.clone(), tier16.clone()]),
                atlas: Ok(None),
            })
            .unwrap();
        rig.run_until("verified inherited chunks", |rig| {
            rig.objects().chunks().len() == 2 && !rig.objects().wanted.is_empty()
        });
        assert!(rig.objects().wanted.contains(&tier16.key));
        assert!(!rig.objects().wanted.contains(&tier8.key));
    }

    /// An object chunk's meshes, however deep, neither receive nor cast; a mesh elsewhere does both.
    #[test]
    fn object_lod_meshes_neither_receive_nor_cast() {
        use bevy::ecs::system::RunSystemOnce;

        let mut world = World::new();
        let root = world.spawn_empty().id();
        let node = world.spawn(ChildOf(root)).id();
        let deep = world.spawn((Mesh3d(Handle::default()), ChildOf(node))).id();
        let shallow = world.spawn((Mesh3d(Handle::default()), ChildOf(root))).id();
        let other_root = world.spawn_empty().id();
        let elsewhere = world
            .spawn((Mesh3d(Handle::default()), ChildOf(other_root)))
            .id();
        world
            .run_system_once(
                move |children: Query<&Children>,
                      meshes: Query<(), With<Mesh3d>>,
                      mut commands: Commands| {
                    unshadow_chunk_meshes(root, &children, &meshes, &mut commands);
                },
            )
            .unwrap();
        for mesh in [deep, shallow] {
            let mesh = world.entity(mesh);
            assert!(mesh.contains::<NotShadowCaster>() && mesh.contains::<NotShadowReceiver>());
        }
        let elsewhere = world.entity(elsewhere);
        assert!(!elsewhere.contains::<NotShadowCaster>());
        assert!(!elsewhere.contains::<NotShadowReceiver>());
    }

    /// A converted scene as the loader builds one: a root, a node and a mesh primitive below it.
    fn scene_with_mesh() -> World {
        let mut world = World::new();
        let root = world
            .spawn((Name::new("scene_root"), Transform::default()))
            .id();
        let node = world
            .spawn((Name::new("node"), Transform::default(), ChildOf(root)))
            .id();
        world.spawn((
            Mesh3d(Handle::default()),
            Transform::default(),
            ChildOf(node),
        ));
        world
    }

    /// The root of the hierarchy that `entity` belongs to.
    fn top_of(world: &World, mut entity: Entity) -> Entity {
        while let Some(parent) = world.get::<ChildOf>(entity) {
            entity = parent.parent();
        }
        entity
    }

    /// The registration the plugin makes, driven through the real world-instance spawner: a ready
    /// object chunk scene (a `LodObjectRoot`) has every mesh unshadowed, and a scene that is not
    /// an object chunk keeps casting and receiving.
    #[test]
    fn the_registered_observer_unshadows_object_chunks_and_nothing_else() {
        use bevy::world_serialization::WorldSerializationPlugin;

        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            AssetPlugin::default(),
            WorldSerializationPlugin,
        ))
        .init_asset::<Mesh>()
        .init_asset::<Image>()
        .init_asset::<StandardMaterial>()
        .register_type::<ChildOf>()
        .register_type::<Children>()
        .register_type::<GlobalTransform>()
        .register_type::<Mesh3d>()
        .register_type::<Name>()
        .register_type::<Transform>();
        crate::streaming::register_lod_shadow_policy(&mut app);
        let assets = app.world().resource::<AssetServer>().clone();
        let chunk_scene = assets.add(WorldAsset::new(scene_with_mesh()));
        let other_scene = assets.add(WorldAsset::new(scene_with_mesh()));
        // The `Loaded` events are applied in the asset schedule, before the spawner reads them.
        app.update();
        let key = ChunkKey::new(60, LodTier::Tier16, ChunkAnchor::new(6, 5));
        let chunk = app
            .world_mut()
            .spawn((LodObjectRoot { key }, WorldAssetRoot(chunk_scene)))
            .id();
        let other = app.world_mut().spawn(WorldAssetRoot(other_scene)).id();
        for _ in 0..4 {
            app.update();
        }
        let world = app.world_mut();
        let meshes: Vec<Entity> = world
            .query_filtered::<Entity, With<Mesh3d>>()
            .iter(world)
            .collect();
        let (mut in_chunk, mut elsewhere) = (0, 0);
        for mesh in meshes {
            let entity = world.entity(mesh);
            let casts = !entity.contains::<NotShadowCaster>();
            let receives = !entity.contains::<NotShadowReceiver>();
            let top = top_of(world, mesh);
            if top == chunk {
                in_chunk += 1;
                // Both markers, not either one: the mesh neither casts nor receives.
                assert!(!casts, "an object chunk mesh still casts");
                assert!(!receives, "an object chunk mesh still receives");
            } else if top == other {
                elsewhere += 1;
                assert!(casts, "a mesh outside an object chunk lost its caster");
                assert!(receives, "a mesh outside an object chunk lost its receiver");
            }
        }
        assert_eq!((in_chunk, elsewhere), (1, 1), "both scenes spawned a mesh");
    }

    #[test]
    fn wanted_object_chunks_forces_overlapping_tier_four_at_boundary_and_low_preset() {
        let low_split = TerrainLodDistances {
            block_level0_distance: 100.0,
            block_level1_distance: 200.0,
            ..TerrainLodDistances::high_preset()
        };
        // Camera in cell (2, -12) with `uLargeRefLODGridSize = 11`: closed square is
        // [-3, 8] x [-17, -6] in Tamriel (origin (-96, -96)).
        // Level-8 block [8, 16) x [-16, -8) (anchor (13, 10)) touches at min_x = 8 == hi_x, so
        // its tier-4 child [8, 12) x [-12, -8) (anchor (26, 21)) is selected.
        // Outside level-16 block [16, 32) x [-16, 0) (anchor (7, 5)) stays at Tier16.
        let camera_c2 = DVec2::new(2.5, -11.5) * f64::from(CELL_SIZE);
        let overlap_tier4 = chunk_of(LodTier::Tier4, 26, 21);
        let overlap_tier8 = chunk_of(LodTier::Tier8, 13, 10);
        let outside_tier8 = chunk_of(LodTier::Tier8, 14, 10);
        let outside_tier4 = chunk_of(LodTier::Tier4, 28, 21);
        let outside_tier16 = chunk_of(LodTier::Tier16, 7, 5);
        let rows = [
            overlap_tier4.clone(),
            overlap_tier8.clone(),
            outside_tier8.clone(),
            outside_tier4.clone(),
            outside_tier16.clone(),
        ];

        let active_config = EngineConfig {
            stream_radius: 2,
            large_ref_grid_size: 11,
            terrain_lod: low_split,
            ..Default::default()
        };
        let active = wanted_object_chunks(
            &rows,
            camera_c2,
            &low_split,
            DEFAULT_OBJECT_LOD_NAMA,
            active_config.effective_large_ref_grid_size(),
        );
        assert!(active.contains(&overlap_tier4.key));
        assert!(!active.contains(&overlap_tier8.key));
        assert!(!active.contains(&outside_tier4.key));
        assert!(active.contains(&outside_tier16.key));
        assert!(!active.contains(&outside_tier8.key));

        // Low preset (`15,000 / 25,000 / 100,000`, `uLargeRefLODGridSize = 5`, `uGridsToLoad = 5`):
        // promotion is off, yet 0x8000 stays active. From camera (5, 5), square is [3, 8] x [3, 8];
        // level-8 block [8, 16) x [8, 16) (anchor (13, 13)) is ~17,378 units away (> 15,000) and
        // touches (8, 8), so retail forces its tier-4 child [8, 12) x [8, 12) (anchor (26, 26)).
        let low_preset = TerrainLodDistances {
            block_level0_distance: 15_000.0,
            block_level1_distance: 25_000.0,
            block_maximum_distance: 100_000.0,
            ..TerrainLodDistances::high_preset()
        };
        let low_preset_config = EngineConfig {
            stream_radius: 2,
            large_ref_grid_size: 5,
            terrain_lod: low_preset,
            ..Default::default()
        };
        let low_tier4 = chunk_of(LodTier::Tier4, 26, 26);
        let low_tier8 = chunk_of(LodTier::Tier8, 13, 13);
        let low_rows = [low_tier4.clone(), low_tier8.clone()];
        let camera_c5_5 = DVec2::new(5.0, 5.0) * f64::from(CELL_SIZE);
        let low = wanted_object_chunks(
            &low_rows,
            camera_c5_5,
            &low_preset,
            DEFAULT_OBJECT_LOD_NAMA,
            low_preset_config.effective_large_ref_grid_size(),
        );
        assert!(low.contains(&low_tier4.key));
        assert!(!low.contains(&low_tier8.key));

        // With `uLargeRefLODGridSize = 0` (`None`), [8, 16) x [8, 16) falls back to Tier8.
        let disabled_config = EngineConfig {
            stream_radius: 2,
            large_ref_grid_size: 0,
            terrain_lod: low_preset,
            ..Default::default()
        };
        let disabled = wanted_object_chunks(
            &low_rows,
            camera_c5_5,
            &low_preset,
            DEFAULT_OBJECT_LOD_NAMA,
            disabled_config.effective_large_ref_grid_size(),
        );
        assert!(!disabled.contains(&low_tier4.key));
        assert!(disabled.contains(&low_tier8.key));
    }
}
