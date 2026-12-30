//! Streaming DistantTree billboard LOD chunks (`#901`).
//!
//! Queries `lod_tree_chunks` + `lod_tree_atlases` from the world database, verifies SHA-256 payload
//! hashes fail-closed on background workers, builds crossed upright quad meshes per 4-cell chunk,
//! and writes each tree's billboard fade `F = 1 - t` into vertex alpha, where `t` is the fade-in of
//! its attached full 3D tree (RF-S9-B3-1 and B3-3 in `docs/research/lod-brightness-spec9.md`). The
//! shader turns `F` into a screen-door pattern.

use super::{
    ActiveSpace, RenderOrigin, StreamingCommitBudget,
    lod::{
        LodChunkFailure, LodChunkGridOrigin, chunk_min_grid, lod_data_worldspace, lod_worldspace,
    },
    lod_tree_material::{TreeMaterial, TreeMaterialCatalog, load_tree_atlas_handle},
};
use crate::{
    config::{EngineConfig, TerrainLodDistances},
    world::{
        components::{CELL_SIZE, FormId, StreamingCamera},
        database::{LodChunkMetadata, LodTreeAtlas, WorldDatabase, verify_lod_tree_atlas},
        environment::EnvironmentCatalog,
    },
};
use bevy::{
    asset::{LoadState, RenderAssetUsages},
    light::{NotShadowCaster, NotShadowReceiver},
    math::DVec2,
    mesh::{Indices, PrimitiveTopology, VertexAttributeValues},
    prelude::*,
    tasks::{IoTaskPool, Task, block_on},
};
use shared::lod::{ChunkKey, CompiledTreeInstance, LodTier, decode_tree_block};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

/// `fFadeInTime:LOD` in seconds, the compiled value (RF-S9-B3-2,
/// `docs/research/lod-brightness-spec9.md`).
const TREE_FADE_IN_SECS: f32 = 1.2;
/// The largest fade step of one update (RF-S9-B3-2, `docs/research/lod-brightness-spec9.md`).
const TREE_FADE_STEP_CAP: f32 = 0.1;
/// Maximum SHA-256 verification tasks active at once for tree LOD chunks.
const DEFAULT_VERIFY_WORKERS: usize = 4;

/// Root entity of one resident 4-cell tree LOD chunk.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LodTreeRoot {
    pub key: ChunkKey,
}

/// Initially-disabled reference FormIDs in a loaded cell root, used to hide matching distant
/// tree billboards immediately (`F = 0.0`).
#[derive(Component, Debug, Clone, Default)]
pub(crate) struct DisabledCellRefs(pub(crate) Vec<u32>);

/// Marks a reference whose converted 3D replacement validated a drawable asset. Failed or empty
/// model loads do not receive this marker, so their distant tree billboards remain visible.
#[derive(Component, Debug, Clone, Copy, Default)]
pub(crate) struct DrawableReplacementReady;

/// Snapshot the validated models of streamed references, even when temporarily hidden.
/// A world without streaming cannot answer this question.
pub fn loaded_reference_ids(world: &mut World) -> Option<HashSet<u32>> {
    world.contains_resource::<super::StreamingWorld>().then(|| {
        let mut ready = world.query_filtered::<&FormId, With<DrawableReplacementReady>>();
        ready.iter(world).map(|id| id.0).collect()
    })
}

#[derive(Default)]
struct PendingTreeChecks {
    queue: VecDeque<LodChunkMetadata>,
    verified: Vec<ChunkKey>,
    transient_failures: Vec<(LodChunkMetadata, LodChunkFailure)>,
    cancelled: bool,
}

pub(crate) struct BuiltTreeChunk {
    pub(crate) positions: Vec<[f32; 3]>,
    pub(crate) normals: Vec<[f32; 3]>,
    pub(crate) uvs: Vec<[f32; 2]>,
    pub(crate) colors: Vec<[f32; 4]>,
    pub(crate) indices: Vec<u32>,
    /// Start vertex index (`start..start + 8`) for every billboard of `form_id`.
    pub(crate) form_vertices: HashMap<u32, Vec<usize>>,
}

struct ResidentTreeChunk {
    entity: Entity,
    mesh: Handle<Mesh>,
    form_vertices: HashMap<u32, Vec<usize>>,
    applied_fade: HashMap<u32, f32>,
}

/// Streaming state for retail DistantTree LOD billboards.
#[derive(Resource, Default)]
pub struct LodTrees {
    pack: Option<PathBuf>,
    worldspace_id: Option<u32>,
    active: bool,
    generation: u64,
    requested: bool,
    query_retries: u8,
    query_retry_at: Option<Instant>,
    rows_received: bool,
    failure: Option<String>,
    atlas_meta: Option<LodTreeAtlas>,
    atlas_handle: Option<Handle<Image>>,
    atlas_checked: bool,
    atlas_loaded: bool,
    atlas_check: Option<Task<std::result::Result<(), String>>>,
    material: Option<Handle<TreeMaterial>>,
    chunks: Vec<LodChunkMetadata>,
    chunk_by_key: HashMap<ChunkKey, LodChunkMetadata>,
    verified: HashSet<ChunkKey>,
    pending_checks: Option<Arc<Mutex<PendingTreeChecks>>>,
    checking: Vec<Task<std::result::Result<(), String>>>,
    verify_retries: HashMap<ChunkKey, (u8, Instant)>,
    verify_retry_queue: Vec<(LodChunkMetadata, Instant)>,
    wanted: HashSet<ChunkKey>,
    last_camera: Option<DVec2>,
    last_distance: Option<f32>,
    decoding: HashMap<ChunkKey, Task<std::result::Result<BuiltTreeChunk, LodChunkFailure>>>,
    decode_retries: HashMap<ChunkKey, (u8, Instant)>,
    resident: HashMap<ChunkKey, ResidentTreeChunk>,
    cell_disabled: HashMap<Entity, Vec<u32>>,
    disabled_forms: HashSet<u32>,
    loaded_ready_forms: HashSet<u32>,
    /// The fade-in `t` of each attached full tree that has not reached 1 yet.
    full_tree_fade: HashMap<u32, f32>,
}

impl Drop for LodTrees {
    fn drop(&mut self) {
        self.cancel_checks();
    }
}

impl LodTrees {
    /// Failure reason when tree LOD failed closed for this pack.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// Number of currently spawned tree LOD chunks.
    pub fn resident_chunks(&self) -> usize {
        self.resident.len()
    }

    /// Pending tree LOD work count used by capture settling (`0` when ready or disabled).
    pub fn pending_count(&self, disabled: bool) -> usize {
        if disabled || !self.active || self.worldspace_id.is_none() || self.failure.is_some() {
            return 0;
        }
        if !self.rows_received {
            return 1;
        }
        if self.chunks.is_empty() {
            return 0;
        }
        let mut pending = 0usize;
        if !self.atlas_checked || !self.atlas_loaded {
            pending += 1;
        }
        if self.pending_checks.is_some()
            || !self.checking.is_empty()
            || !self.verify_retry_queue.is_empty()
        {
            pending += 1;
        }
        pending += self
            .wanted
            .iter()
            .filter(|key| !self.resident.contains_key(key))
            .count();
        pending += usize::from(self.has_active_fade());
        pending
    }

    fn has_active_fade(&self) -> bool {
        self.resident.values().any(|chunk| {
            chunk.form_vertices.keys().any(|form_id| {
                !self.disabled_forms.contains(form_id) && self.full_tree_fade.contains_key(form_id)
            })
        })
    }

    /// Failed tree LOD count used by capture settling (`0` when healthy).
    pub fn failure_count(&self, disabled: bool) -> usize {
        usize::from(!disabled && self.failure.is_some())
    }

    fn cancel_checks(&mut self) {
        if let Some(pending) = self.pending_checks.take() {
            let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.cancelled = true;
            guard.queue.clear();
        }
        self.checking.clear();
        self.decoding.clear();
        self.verify_retry_queue.clear();
        self.verify_retries.clear();
        self.decode_retries.clear();
    }

    fn suspend(&mut self, commands: &mut Commands) {
        self.active = false;
        for (_, chunk) in self.resident.drain() {
            commands.entity(chunk.entity).try_despawn();
        }
        self.decoding.clear();
        self.decode_retries.clear();
        self.wanted.clear();
        self.last_camera = None;
        self.last_distance = None;
    }

    fn reset(&mut self, commands: &mut Commands, worldspace_id: Option<u32>) {
        self.suspend(commands);
        self.cancel_checks();
        self.worldspace_id = worldspace_id;
        self.active = worldspace_id.is_some();
        self.generation = self.generation.wrapping_add(1);
        self.requested = false;
        self.query_retries = 0;
        self.query_retry_at = None;
        self.rows_received = false;
        self.atlas_meta = None;
        self.atlas_handle = None;
        self.atlas_checked = false;
        self.atlas_loaded = false;
        self.atlas_check = None;
        self.material = None;
        self.chunks.clear();
        self.chunk_by_key.clear();
        self.verified.clear();
        self.verify_retries.clear();
        self.verify_retry_queue.clear();
    }

    fn reset_pack(&mut self, commands: &mut Commands, pack: PathBuf) {
        self.reset(commands, None);
        self.failure = None;
        self.pack = Some(pack);
    }

    fn fail(&mut self, commands: &mut Commands, reason: String) {
        error!("{reason}");
        self.failure = Some(reason);
        self.suspend(commands);
        self.cancel_checks();
        self.atlas_check = None;
        self.atlas_handle = None;
    }

    fn retry_or_fail_query(
        &mut self,
        commands: &mut Commands,
        query_name: &str,
        reason: &str,
        always_warn: bool,
    ) {
        let now = Instant::now();
        if let Some(deadline) = super::lod::transient_retry_deadline(self.query_retries, now) {
            if always_warn || self.query_retries > 0 {
                warn!(error = %reason, "transient {query_name} error; retrying");
            } else {
                debug!(error = %reason, "{query_name} will be retried");
            }
            self.query_retries = self.query_retries.saturating_add(1);
            self.query_retry_at = Some(deadline);
            self.requested = false;
        } else {
            warn!(error = %reason, "tree LOD {query_name} retries exhausted; disabling tree LOD");
            self.fail(
                commands,
                format!(
                    "tree LOD is off for this pack: {query_name} failed after retries: {reason}"
                ),
            );
        }
    }

    fn submit_request(
        &mut self,
        commands: &mut Commands,
        database: &WorldDatabase,
        worldspace_id: u32,
    ) {
        if self.requested
            || self
                .query_retry_at
                .is_some_and(|deadline| Instant::now() < deadline)
        {
            return;
        }
        match database.request_lod_tree_chunks(self.generation, worldspace_id) {
            Ok(()) => {
                self.requested = true;
                self.query_retry_at = None;
            }
            Err(error) => {
                self.retry_or_fail_query(
                    commands,
                    "lod_tree_chunks request",
                    &format!("{error:#}"),
                    false,
                );
            }
        }
    }

    fn start_checks(
        &mut self,
        mut chunks: Vec<LodChunkMetadata>,
        atlas: Option<LodTreeAtlas>,
        assets: &Path,
        camera: Option<DVec2>,
        tree_load_distance: f32,
    ) {
        self.cancel_checks();
        self.verified.clear();
        self.chunk_by_key = chunks
            .iter()
            .map(|chunk| (chunk.key(), chunk.clone()))
            .collect();
        self.chunks = chunks.clone();
        self.atlas_checked = atlas.is_none();
        self.atlas_loaded = atlas.is_none();
        self.atlas_check = atlas.clone().map(|atlas| {
            let assets = assets.to_owned();
            IoTaskPool::get().spawn(async move {
                verify_lod_tree_atlas(&assets, &atlas).map_err(|error| format!("{error:#}"))
            })
        });
        self.atlas_meta = atlas;
        if chunks.is_empty() {
            return;
        }
        if let Some(camera) = camera {
            chunks.sort_by(|a, b| {
                chunk_distance_sq(a, camera)
                    .total_cmp(&chunk_distance_sq(b, camera))
                    .then_with(|| a.key().cmp(&b.key()))
            });
        } else {
            chunks.sort_by_key(LodChunkMetadata::key);
        }
        let _ = tree_load_distance;
        let workers = DEFAULT_VERIFY_WORKERS.clamp(1, chunks.len());
        let pending = Arc::new(Mutex::new(PendingTreeChecks {
            queue: VecDeque::from(chunks),
            verified: Vec::new(),
            transient_failures: Vec::new(),
            cancelled: false,
        }));
        self.checking = (0..workers)
            .map(|_| spawn_check_worker(assets.to_owned(), Arc::clone(&pending)))
            .collect();
        self.pending_checks = Some(pending);
    }

    fn poll_checks(&mut self, commands: &mut Commands, assets: &Path) {
        if self.failure.is_some() {
            return;
        }
        if let Some(task) = self.atlas_check.take() {
            if task.is_finished() {
                match block_on(task) {
                    Ok(()) => self.atlas_checked = true,
                    Err(reason) => {
                        self.fail(commands, format!("tree LOD is off for this pack: {reason}"));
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
                Ok(()) => {}
                Err(reason) => {
                    self.fail(commands, format!("tree LOD is off for this pack: {reason}"));
                    return;
                }
            }
        }
        if let Some(pending) = self.pending_checks.as_ref() {
            let now = Instant::now();
            let (verified_keys, transient_failures) = {
                let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
                let verified = std::mem::take(&mut guard.verified);
                let transient = std::mem::take(&mut guard.transient_failures);
                (verified, transient)
            };
            for key in verified_keys {
                self.verify_retries.remove(&key);
                self.verified.insert(key);
            }
            for (chunk, failure) in transient_failures {
                let key = chunk.key();
                let count = self.verify_retries.get(&key).map_or(0, |(c, _)| *c);
                if let Some(deadline) = failure.retry_deadline(count, now) {
                    warn!(
                        chunk = ?key,
                        error = %failure.reason(),
                        "transient tree LOD verification error; retrying"
                    );
                    self.verify_retries.insert(key, (count + 1, deadline));
                    self.verify_retry_queue.push((chunk, deadline));
                } else {
                    self.fail(
                        commands,
                        format!(
                            "tree LOD is off for this pack: tree LOD chunk {:?} exhausted transient read retries: {}",
                            key,
                            failure.reason()
                        ),
                    );
                    return;
                }
            }
            let mut still_waiting = Vec::new();
            let mut due_chunks = Vec::new();
            for (chunk, deadline) in self.verify_retry_queue.drain(..) {
                if deadline <= now {
                    due_chunks.push(chunk);
                } else {
                    still_waiting.push((chunk, deadline));
                }
            }
            self.verify_retry_queue = still_waiting;
            let remaining = {
                let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.queue.extend(due_chunks);
                guard.queue.len()
            };
            let to_spawn = DEFAULT_VERIFY_WORKERS
                .saturating_sub(self.checking.len())
                .min(remaining);
            for _ in 0..to_spawn {
                self.checking
                    .push(spawn_check_worker(assets.to_owned(), Arc::clone(pending)));
            }
            if remaining == 0 && self.checking.is_empty() && self.verify_retry_queue.is_empty() {
                self.pending_checks = None;
            }
        }
    }
}

fn spawn_check_worker(
    assets: PathBuf,
    pending: Arc<Mutex<PendingTreeChecks>>,
) -> Task<std::result::Result<(), String>> {
    IoTaskPool::get().spawn(async move {
        let mut verified_key = None;
        loop {
            let chunk = {
                let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(key) = verified_key.take() {
                    guard.verified.push(key);
                }
                if guard.cancelled {
                    return Ok(());
                }
                guard.queue.pop_front()
            };
            let Some(chunk) = chunk else {
                break;
            };
            let path = assets.join(chunk.payload_path());
            match super::lod::read_and_verify_payload(&path, chunk.content_hash()) {
                Ok(_) => verified_key = Some(chunk.key()),
                Err(failure) if failure.is_transient() => {
                    let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
                    guard.transient_failures.push((chunk, failure));
                }
                Err(failure) => {
                    let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
                    guard.cancelled = true;
                    return Err(format!(
                        "tree LOD chunk {:?} failed its integrity check: {}",
                        chunk.key(),
                        failure.reason()
                    ));
                }
            }
            bevy::tasks::futures_lite::future::yield_now().await;
        }
        Ok(())
    })
}

fn chunk_distance_sq(chunk: &LodChunkMetadata, camera: DVec2) -> f64 {
    let key = chunk.key();
    let origin = chunk.origin();
    let (x, y) = chunk_min_grid(key, origin);
    TerrainLodDistances::block_distance_squared(
        camera,
        DVec2::new(x as f64, y as f64),
        IVec2::new(origin.grid_x, origin.grid_y),
        LodTier::Tier4.side_cells(),
    )
}

/// Level-4 tree LOD chunk keys inside `fTreeLoadDistance` (`dist_sq < tree_load_distance^2`).
pub fn wanted_tree_chunks(
    chunks: &[LodChunkMetadata],
    camera: DVec2,
    distances: &TerrainLodDistances,
) -> Vec<ChunkKey> {
    chunks
        .iter()
        .filter(|chunk| {
            let key = chunk.key();
            let origin = chunk.origin();
            key.tier == LodTier::Tier4 && {
                let (x, y) = chunk_min_grid(key, origin);
                distances.tree_chunk_wanted(
                    camera,
                    DVec2::new(x as f64, y as f64),
                    IVec2::new(origin.grid_x, origin.grid_y),
                )
            }
        })
        .map(LodChunkMetadata::key)
        .collect()
}

/// Builds crossed upright quad geometry from decoded billboard instances, relative to the chunk's
/// SW corner in Bevy render coordinates.
pub(crate) fn build_tree_chunk_geometry(
    instances: &[CompiledTreeInstance],
    initial_fade: &dyn Fn(u32) -> f32,
) -> BuiltTreeChunk {
    let n = instances.len();
    let mut positions = Vec::with_capacity(n * 8);
    let mut normals = Vec::with_capacity(n * 8);
    let mut uvs = Vec::with_capacity(n * 8);
    let mut colors = Vec::with_capacity(n * 8);
    let mut indices = Vec::with_capacity(n * 12);
    let mut form_vertices: HashMap<u32, Vec<usize>> = HashMap::new();

    for inst in instances {
        let start = positions.len();
        let base_idx = start as u32;
        form_vertices.entry(inst.form_id).or_default().push(start);

        let fade = initial_fade(inst.form_id).clamp(0.0, 1.0);
        let base = Vec3::new(inst.position[0], inst.position[2], -inst.position[1]);
        let half_w = inst.width * inst.scale * 0.5;
        let height = inst.height * inst.scale;
        let up = Vec3::new(0.0, height, 0.0);
        let (sin_r, cos_r) = inst.rotation_z.sin_cos();
        let axes = [
            Vec3::new(cos_r, 0.0, -sin_r) * half_w,
            Vec3::new(-sin_r, 0.0, -cos_r) * half_w,
        ];
        let [u0, v0, u1, v1] = inst.atlas_rect;

        for (quad_idx, right) in axes.into_iter().enumerate() {
            let bl = base - right;
            let br = base + right;
            positions.extend([
                bl.to_array(),
                br.to_array(),
                (br + up).to_array(),
                (bl + up).to_array(),
            ]);
            normals.extend([[0.0, 1.0, 0.0]; 4]);
            uvs.extend([[u0, v1], [u1, v1], [u1, v0], [u0, v0]]);
            colors.extend([[1.0, 1.0, 1.0, fade]; 4]);

            let q = base_idx + (quad_idx as u32) * 4;
            indices.extend([q, q + 1, q + 2, q, q + 2, q + 3]);
        }
    }

    BuiltTreeChunk {
        positions,
        normals,
        uvs,
        colors,
        indices,
        form_vertices,
    }
}

fn built_to_mesh(built: BuiltTreeChunk) -> (Mesh, HashMap<u32, Vec<usize>>) {
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD | RenderAssetUsages::RENDER_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, built.positions);
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, built.normals);
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, built.uvs);
    mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, built.colors);
    mesh.insert_indices(Indices::U32(built.indices));
    (mesh, built.form_vertices)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn update_lod_trees(
    mut commands: Commands,
    config: Res<EngineConfig>,
    space: Option<Res<ActiveSpace>>,
    environment: Option<Res<EnvironmentCatalog>>,
    database: Res<WorldDatabase>,
    origin: Res<RenderOrigin>,
    camera: Query<&Transform, With<StreamingCamera>>,
    asset_server: Res<AssetServer>,
    runtime: Option<Res<super::runtime::StreamingRuntime>>,
    mut budget: ResMut<StreamingCommitBudget>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut tree_materials: ResMut<Assets<TreeMaterial>>,
    mut material_catalog: ResMut<TreeMaterialCatalog>,
    mut trees: ResMut<LodTrees>,
) {
    let Ok(camera) = camera.single() else {
        return;
    };
    if trees.pack.as_deref() != Some(config.assets_dir()) {
        trees.reset_pack(&mut commands, config.assets_dir().to_path_buf());
    }
    if config.tree_lod_disabled() {
        trees.suspend(&mut commands);
        return;
    }
    let Some(worldspace_id) = lod_worldspace(
        config.stream_radius(),
        space.as_deref(),
        config.worldspace_id(),
    )
    .and_then(|active| lod_data_worldspace(active, environment.as_deref())) else {
        trees.suspend(&mut commands);
        return;
    };
    if trees.worldspace_id != Some(worldspace_id) {
        trees.reset(&mut commands, Some(worldspace_id));
    }
    trees.active = true;
    if trees.failure.is_some() {
        return;
    }
    trees.submit_request(&mut commands, &database, worldspace_id);
    if trees.failure.is_some() {
        return;
    }

    let camera_world = origin.0.as_dvec2() * f64::from(CELL_SIZE)
        + DVec2::new(
            f64::from(camera.translation.x),
            -f64::from(camera.translation.z),
        );

    while let Some(response) = database.try_lod_tree_response() {
        if response.generation != trees.generation || response.worldspace_id != worldspace_id {
            continue;
        }
        let chunks = match response.result {
            Ok(chunks) => chunks,
            Err(failure) if failure.transient => {
                trees.retry_or_fail_query(
                    &mut commands,
                    "lod_tree_chunks query",
                    &failure.reason,
                    true,
                );
                if trees.failure.is_some() {
                    return;
                }
                continue;
            }
            Err(failure) => {
                trees.fail(
                    &mut commands,
                    format!("tree LOD is off for this pack: {}", failure.reason),
                );
                return;
            }
        };
        let atlas = match response.atlas {
            Ok(atlas) => atlas,
            Err(failure) if failure.transient => {
                trees.retry_or_fail_query(
                    &mut commands,
                    "lod_tree_atlases query",
                    &failure.reason,
                    true,
                );
                if trees.failure.is_some() {
                    return;
                }
                continue;
            }
            Err(failure) => {
                trees.fail(
                    &mut commands,
                    format!("tree LOD is off for this pack: {}", failure.reason),
                );
                return;
            }
        };
        trees.query_retries = 0;
        trees.query_retry_at = None;
        trees.rows_received = true;
        if chunks.is_empty() {
            trees.atlas_checked = true;
            trees.atlas_loaded = true;
            return;
        }
        let Some(atlas) = atlas else {
            trees.fail(
                &mut commands,
                format!("tree LOD is off for this pack: worldspace {worldspace_id} has tree chunks without a shared atlas"),
            );
            return;
        };
        trees.start_checks(
            chunks,
            Some(atlas),
            config.assets_dir(),
            Some(camera_world),
            config.terrain_lod().tree_load_distance(),
        );
    }

    trees.poll_checks(&mut commands, config.assets_dir());
    if trees.failure.is_some() {
        return;
    }

    // Load the shared atlas through AssetServer once SHA-256 verification passed.
    if trees.atlas_checked
        && let Some(atlas) = trees.atlas_meta.as_ref()
    {
        if trees.atlas_handle.is_none() {
            let handle = load_tree_atlas_handle(&asset_server, atlas.payload_path().to_owned());
            trees.atlas_handle = Some(handle);
        }
        if let Some(handle) = trees.atlas_handle.as_ref() {
            match asset_server.load_state(handle.id()) {
                LoadState::Loaded => trees.atlas_loaded = true,
                LoadState::Failed(error) => {
                    trees.fail(
                        &mut commands,
                        format!("tree LOD is off for this pack: atlas load failed: {error}"),
                    );
                    return;
                }
                _ => {}
            }
        }
    }

    if trees.chunks.is_empty() {
        return;
    }

    let tree_load_distance = config.terrain_lod().tree_load_distance();
    if trees.last_camera != Some(camera_world) || trees.last_distance != Some(tree_load_distance) {
        trees.last_camera = Some(camera_world);
        trees.last_distance = Some(tree_load_distance);
        let new_wanted: HashSet<ChunkKey> =
            wanted_tree_chunks(&trees.chunks, camera_world, config.terrain_lod())
                .into_iter()
                .collect();
        trees.decoding.retain(|key, _| new_wanted.contains(key));
        trees.resident.retain(|key, chunk| {
            if new_wanted.contains(key) {
                true
            } else {
                commands.entity(chunk.entity).try_despawn();
                false
            }
        });
        trees.wanted = new_wanted;
    }

    // Collect completed async decode tasks and commit resident entities within frame budget.
    let mut ready_keys: Vec<ChunkKey> = trees
        .decoding
        .iter()
        .filter_map(|(key, task)| task.is_finished().then_some(*key))
        .collect();
    ready_keys.sort();
    if trees.atlas_loaded
        && let Some(atlas_handle) = trees.atlas_handle.clone()
    {
        let material_handle = trees.material.clone().unwrap_or_else(|| {
            let handle = material_catalog.get_or_insert(
                worldspace_id,
                atlas_handle,
                config.visual_profile(),
                &mut tree_materials,
            );
            trees.material = Some(handle.clone());
            handle
        });
        for key in ready_keys {
            if budget.remaining == 0 || budget.elapsed_limit_reached(runtime.as_deref(), &config) {
                break;
            }
            let Some(task) = trees.decoding.remove(&key) else {
                continue;
            };
            match block_on(task) {
                Ok(built) => {
                    let Some(meta) = trees.chunk_by_key.get(&key).cloned() else {
                        continue;
                    };
                    let meta_key = meta.key();
                    let meta_origin = meta.origin();
                    let (mut mesh, form_vertices) = built_to_mesh(built);
                    let applied_fade =
                        apply_initial_fade_to_mesh(&mut mesh, &form_vertices, &trees);
                    let mesh_handle = meshes.add(mesh);
                    let (grid_x, grid_y) = chunk_min_grid(meta_key, meta_origin);
                    let entity = commands
                        .spawn((
                            Name::new(format!(
                                "Tree LOD {:?} chunk {},{}",
                                meta_key.tier, meta_key.anchor.x, meta_key.anchor.y
                            )),
                            LodTreeRoot { key: meta_key },
                            LodChunkGridOrigin { grid_x, grid_y },
                            Transform::from_xyz(
                                (grid_x - i64::from(origin.0.x)) as f32 * CELL_SIZE,
                                0.0,
                                -((grid_y - i64::from(origin.0.y)) as f32) * CELL_SIZE,
                            ),
                            Visibility::Inherited,
                            Mesh3d(mesh_handle.clone()),
                            MeshMaterial3d(material_handle.clone()),
                            NotShadowCaster,
                            NotShadowReceiver,
                        ))
                        .id();
                    trees.decode_retries.remove(&key);
                    trees.resident.insert(
                        key,
                        ResidentTreeChunk {
                            entity,
                            mesh: mesh_handle,
                            form_vertices,
                            applied_fade,
                        },
                    );
                    budget.commits += 1;
                    budget.remaining -= 1;
                }
                Err(failure) => {
                    let now = Instant::now();
                    let count = trees.decode_retries.get(&key).map_or(0, |(c, _)| *c);
                    if let Some(deadline) = failure.retry_deadline(count, now) {
                        warn!(
                            chunk = ?key,
                            error = %failure.reason(),
                            "transient tree LOD decode error; retrying"
                        );
                        trees.decode_retries.insert(key, (count + 1, deadline));
                    } else {
                        let detail = if failure.is_transient() {
                            format!(
                                "tree LOD chunk {key:?} exhausted transient read retries: {}",
                                failure.reason()
                            )
                        } else {
                            format!("tree LOD chunk {key:?} failed: {}", failure.reason())
                        };
                        trees.fail(&mut commands, detail);
                        return;
                    }
                }
            }
        }
    }

    // Queue async decode for verified wanted chunks not yet resident, decoding, or backing off.
    let now = Instant::now();
    let mut to_decode: Vec<LodChunkMetadata> = trees
        .wanted
        .iter()
        .filter(|key| {
            trees.verified.contains(key)
                && !trees.resident.contains_key(key)
                && !trees.decoding.contains_key(key)
                && !trees
                    .decode_retries
                    .get(key)
                    .is_some_and(|(_, deadline)| now < *deadline)
        })
        .filter_map(|key| trees.chunk_by_key.get(key).cloned())
        .collect();
    to_decode.sort_by(|a, b| {
        chunk_distance_sq(a, camera_world).total_cmp(&chunk_distance_sq(b, camera_world))
    });
    for meta in to_decode {
        let key = meta.key();
        let path = config.assets_dir().join(meta.payload_path());
        let expected_hash = meta.content_hash().to_owned();
        let task = IoTaskPool::get().spawn(async move {
            let bytes = super::lod::read_and_verify_payload(&path, &expected_hash)?;
            let instances = decode_tree_block(&bytes).map_err(|error| {
                LodChunkFailure::terminal(format!("failed to decode {}: {error}", path.display()))
            })?;
            Ok(build_tree_chunk_geometry(&instances, &|_| 1.0))
        });
        trees.decoding.insert(key, task);
    }
}

/// One update of the fade-in of an attached full tree: `t = min(t + min(dt / 1.2, 0.1), 1)`
/// (RF-S9-B3-3, `docs/research/lod-brightness-spec9.md`).
// STAND-IN(#1215): one step per rendered frame, because the visible calls per tree node are unknown.
fn tree_fade_in_step(t: f32, dt: f32) -> f32 {
    (t + (dt / TREE_FADE_IN_SECS).clamp(0.0, TREE_FADE_STEP_CAP)).min(1.0)
}

/// The billboard fade `F` of one reference (RF-S9-B3-1, `docs/research/lod-brightness-spec9.md`):
/// `1 - t` while its full tree is attached, and 1 without one. The billboard is hidden at `F <= 0`.
fn billboard_fade(
    disabled: &HashSet<u32>,
    attached: &HashSet<u32>,
    fading_in: &HashMap<u32, f32>,
    form_id: u32,
) -> f32 {
    // STAND-IN(#1215): an initially disabled reference hides its billboard at once.
    if disabled.contains(&form_id) {
        0.0
    } else if attached.contains(&form_id) {
        // A tree that left the fading map has completed its fade.
        fading_in.get(&form_id).map_or(0.0, |t| 1.0 - t)
    } else {
        1.0
    }
}

fn apply_initial_fade_to_mesh(
    mesh: &mut Mesh,
    form_vertices: &HashMap<u32, Vec<usize>>,
    trees: &LodTrees,
) -> HashMap<u32, f32> {
    let mut applied = HashMap::new();
    let Some(VertexAttributeValues::Float32x4(colors)) = mesh.attribute_mut(Mesh::ATTRIBUTE_COLOR)
    else {
        return applied;
    };
    for (&form_id, starts) in form_vertices {
        let fade = billboard_fade(
            &trees.disabled_forms,
            &trees.loaded_ready_forms,
            &trees.full_tree_fade,
            form_id,
        );
        if fade.to_bits() != 1.0f32.to_bits() {
            for &start in starts {
                for color in &mut colors[start..start + 8] {
                    color[3] = fade;
                }
            }
            applied.insert(form_id, fade);
        }
    }
    applied
}

pub(super) type ChangedTreeFormFilter = (With<DrawableReplacementReady>, Added<FormId>);

/// Advances the fade-in of attached full trees and writes each billboard's fade into vertex alpha.
#[allow(clippy::too_many_arguments)]
pub(super) fn update_tree_lod_fade(
    time: Res<Time>,
    mut trees: ResMut<LodTrees>,
    mut meshes: ResMut<Assets<Mesh>>,
    added_disabled: Query<(Entity, &DisabledCellRefs), Added<DisabledCellRefs>>,
    mut removed_cells: RemovedComponents<DisabledCellRefs>,
    ready_forms: Query<&FormId, With<DrawableReplacementReady>>,
    added_ready: Query<Entity, Added<DrawableReplacementReady>>,
    added_forms: Query<Entity, ChangedTreeFormFilter>,
    mut removed_ready: RemovedComponents<DrawableReplacementReady>,
    mut removed_forms: RemovedComponents<FormId>,
) {
    for (entity, disabled) in &added_disabled {
        trees.disabled_forms.extend(disabled.0.iter().copied());
        trees.cell_disabled.insert(entity, disabled.0.clone());
    }
    for entity in removed_cells.read() {
        if let Some(forms) = trees.cell_disabled.remove(&entity) {
            for form_id in forms {
                let still_disabled = trees
                    .cell_disabled
                    .values()
                    .any(|list| list.contains(&form_id));
                if !still_disabled {
                    trees.disabled_forms.remove(&form_id);
                }
            }
        }
    }

    let need_refresh = !added_ready.is_empty()
        || !added_forms.is_empty()
        || !removed_ready.is_empty()
        || !removed_forms.is_empty();
    for _ in removed_ready.read() {}
    for _ in removed_forms.read() {}
    let LodTrees {
        disabled_forms,
        loaded_ready_forms,
        full_tree_fade,
        resident,
        ..
    } = &mut *trees;
    if need_refresh {
        let attached: HashSet<u32> = ready_forms.iter().map(|form_id| form_id.0).collect();
        // A newly attached full tree starts its own fade-in. Retail ramps no billboard on the
        // way back: `F = 1` at once (RF-S9-B3-10, `docs/research/lod-brightness-spec9.md`).
        full_tree_fade.retain(|form_id, _| attached.contains(form_id));
        for &form_id in attached.difference(loaded_ready_forms) {
            full_tree_fade.insert(form_id, 0.0);
        }
        *loaded_ready_forms = attached;
    }

    // The fade belongs to the full tree, so it advances whether or not its chunk is resident.
    let dt = time.delta_secs();
    full_tree_fade.retain(|_, t| {
        *t = tree_fade_in_step(*t, dt);
        *t < 1.0
    });

    for chunk in resident.values_mut() {
        let mut dirty: Vec<(u32, f32)> = Vec::new();
        for &form_id in chunk.form_vertices.keys() {
            let wanted =
                billboard_fade(disabled_forms, loaded_ready_forms, full_tree_fade, form_id);
            let prev = chunk.applied_fade.get(&form_id).copied().unwrap_or(1.0);
            if prev.to_bits() != wanted.to_bits() {
                dirty.push((form_id, wanted));
            }
        }
        if dirty.is_empty() {
            continue;
        }
        let Some(mut mesh) = meshes.get_mut(&chunk.mesh) else {
            continue;
        };
        let Some(VertexAttributeValues::Float32x4(colors)) =
            mesh.attribute_mut(Mesh::ATTRIBUTE_COLOR)
        else {
            continue;
        };
        for (form_id, wanted) in dirty {
            if let Some(starts) = chunk.form_vertices.get(&form_id) {
                for &start in starts {
                    for color in &mut colors[start..start + 8] {
                        color[3] = wanted;
                    }
                }
            }
            chunk.applied_fade.insert(form_id, wanted);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::database::LodChunkBounds;
    use bevy::time::TimeUpdateStrategy;
    use shared::lod::{ChunkAnchor, LodOrigin};
    use std::time::Duration;

    #[test]
    fn loaded_reference_ids_follow_model_lifetime_and_ignore_visibility() {
        let mut world = World::new();
        assert_eq!(loaded_reference_ids(&mut world), None);
        world.init_resource::<crate::streaming::StreamingWorld>();
        world.spawn(FormId(11));
        let model = world
            .spawn((FormId(22), DrawableReplacementReady, Visibility::Hidden))
            .id();
        let captured = loaded_reference_ids(&mut world);
        world.despawn(model);
        assert_eq!(captured, Some(HashSet::from([22])));
        assert_eq!(loaded_reference_ids(&mut world), Some(HashSet::new()));
    }

    fn tree_chunk_meta(anchor_x: i32, anchor_y: i32) -> LodChunkMetadata {
        let key = ChunkKey::new(60, LodTier::Tier4, ChunkAnchor::new(anchor_x, anchor_y));
        LodChunkMetadata {
            key,
            payload_path: shared::lod::tree_chunk_payload_path(key),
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
    fn wanted_tree_chunks_uses_strict_tree_load_distance_and_tier4_only() {
        let mut distances = TerrainLodDistances::high_preset();
        distances.tree_load_distance = 75_000.0;
        let camera = DVec2::new(5.5, -11.5) * f64::from(CELL_SIZE);
        // Tamriel origin (-96, -96): cell (4, -12) is anchor (25, 21) (contains camera -> dist 0).
        // Anchor (27, 21) is 2*4*4096 = 32768 units east -> inside 75k.
        // Anchor (31, 21) has min grid x = -96 + 31*4 = 28 -> min = 28*4096 = 114688, dist = 114688 - 22528 = 92160 > 75k.
        let mut t8 = tree_chunk_meta(12, 10);
        t8.key.tier = LodTier::Tier8;
        let chunks = vec![
            tree_chunk_meta(25, 21),
            tree_chunk_meta(27, 21),
            tree_chunk_meta(31, 21),
            t8,
        ];
        let wanted = wanted_tree_chunks(&chunks, camera, &distances);
        assert!(wanted.contains(&chunks[0].key));
        assert!(wanted.contains(&chunks[1].key));
        assert!(!wanted.contains(&chunks[2].key));
        assert!(!wanted.contains(&chunks[3].key));
    }

    #[test]
    fn built_tree_chunk_emits_two_crossed_upright_quads_and_tracks_form_fade() {
        let instances = vec![CompiledTreeInstance {
            position: [100.0, 200.0, 30.0],
            rotation_z: 0.0,
            scale: 2.0,
            width: 300.0,
            height: 800.0,
            atlas_rect: [0.1, 0.2, 0.4, 0.6],
            form_id: 77,
        }];
        let built = build_tree_chunk_geometry(&instances, &|_| 1.0);
        assert_eq!(built.positions.len(), 8);
        assert_eq!(built.indices.len(), 12);
        assert_eq!(built.form_vertices[&77], vec![0]);
        // At rot = 0, first quad right is (+300, 0, 0), second quad right is (0, 0, -300).
        // Base in Bevy space is (100, 30, -200), top y = 30 + 1600 = 1630.
        assert_eq!(built.positions[0], [-200.0, 30.0, -200.0]);
        assert_eq!(built.positions[1], [400.0, 30.0, -200.0]);
        assert_eq!(built.positions[2], [400.0, 1630.0, -200.0]);
        assert_eq!(built.uvs[0], [0.1, 0.6]);
        assert_eq!(built.uvs[2], [0.4, 0.2]);
        assert_eq!(built.positions[4], [100.0, 30.0, 100.0]);
        assert_eq!(built.positions[5], [100.0, 30.0, -500.0]);
    }

    /// An app that runs only the fade system, with `frame` of game time per update.
    fn fade_app(frame: Duration) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(TimeUpdateStrategy::ManualDuration(frame))
            .init_resource::<Assets<Mesh>>()
            .init_resource::<LodTrees>()
            .add_systems(Update, update_tree_lod_fade);
        // The first update of the clock has no delta.
        app.update();
        app
    }

    /// Makes one resident chunk with a tree per form id.
    fn resident_trees(app: &mut App, forms: &[u32]) -> Handle<Mesh> {
        let instances: Vec<_> = forms
            .iter()
            .map(|&form_id| CompiledTreeInstance {
                position: [10.0, 20.0, 0.0],
                rotation_z: 0.0,
                scale: 1.0,
                width: 100.0,
                height: 200.0,
                atlas_rect: [0.0, 0.0, 1.0, 1.0],
                form_id,
            })
            .collect();
        let (mesh, form_vertices) = built_to_mesh(build_tree_chunk_geometry(&instances, &|_| 1.0));
        let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
        let key = ChunkKey::new(60, LodTier::Tier4, ChunkAnchor::new(0, 0));
        let entity = app.world_mut().spawn(LodTreeRoot { key }).id();
        app.world_mut().resource_mut::<LodTrees>().resident.insert(
            key,
            ResidentTreeChunk {
                entity,
                mesh: mesh.clone(),
                form_vertices,
                applied_fade: HashMap::new(),
            },
        );
        mesh
    }

    /// The billboard fade in the vertex alpha of tree number `tree`.
    fn mesh_fade(app: &App, mesh: &Handle<Mesh>, tree: usize) -> f32 {
        let Some(VertexAttributeValues::Float32x4(colors)) = app
            .world()
            .resource::<Assets<Mesh>>()
            .get(mesh)
            .unwrap()
            .attribute(Mesh::ATTRIBUTE_COLOR)
        else {
            panic!("missing vertex colors");
        };
        colors[tree * 8][3]
    }

    #[test]
    fn fade_in_step_is_the_frame_time_over_1_2_seconds_capped_at_a_tenth() {
        assert!((tree_fade_in_step(0.0, 0.06) - 0.05).abs() < 1.0e-6);
        assert!((tree_fade_in_step(0.5, 1.0 / 60.0) - (0.5 + 1.0 / 72.0)).abs() < 1.0e-6);
        assert!((tree_fade_in_step(0.0, 5.0) - 0.1).abs() < 1.0e-6);
        assert_eq!(tree_fade_in_step(0.95, 5.0), 1.0);
        // A paused clock does not move the fade.
        assert_eq!(tree_fade_in_step(0.4, 0.0), 0.4);
    }

    #[test]
    fn billboard_fades_out_over_the_full_tree_fade_in_and_returns_at_once() {
        let mut app = fade_app(Duration::from_millis(60));
        let mesh = resident_trees(&mut app, &[22, 33]);
        // Ref 22 gets a validated drawable replacement; ref 33 lacks it (e.g. a failed load).
        let full = app
            .world_mut()
            .spawn((FormId(22), DrawableReplacementReady))
            .id();
        app.world_mut().spawn(FormId(33));
        // 60 ms of game time is a step of 0.05, so the fade takes 20 updates.
        for update in 1..20u8 {
            app.update();
            let expected = 1.0 - 0.05 * f32::from(update);
            let actual = mesh_fade(&app, &mesh, 0);
            assert!(
                (actual - expected).abs() < 1.0e-5,
                "update {update}: {actual}"
            );
            assert_eq!(app.world().resource::<LodTrees>().full_tree_fade.len(), 1);
        }
        // Float steps may need one more update to reach 1.
        app.update();
        app.update();
        assert_eq!(mesh_fade(&app, &mesh, 0), 0.0);
        assert!(app.world().resource::<LodTrees>().full_tree_fade.is_empty());
        assert_eq!(mesh_fade(&app, &mesh, 1), 1.0);

        // The full tree unloads: the billboard is whole in the same update.
        app.world_mut().despawn(full);
        app.update();
        assert_eq!(mesh_fade(&app, &mesh, 0), 1.0);

        // A new full tree starts a new fade.
        app.world_mut()
            .spawn((FormId(22), DrawableReplacementReady));
        app.update();
        assert!((mesh_fade(&app, &mesh, 0) - 0.95).abs() < 1.0e-5);
    }

    #[test]
    fn full_tree_fade_runs_before_its_chunk_is_resident() {
        let mut app = fade_app(Duration::from_millis(240));
        app.world_mut()
            .spawn((FormId(22), DrawableReplacementReady));
        for _ in 0..11 {
            app.update();
        }
        let mesh = resident_trees(&mut app, &[22]);
        app.update();
        assert_eq!(mesh_fade(&app, &mesh, 0), 0.0);
    }

    #[test]
    fn disabled_refs_hide_their_billboard_at_once() {
        let mut app = fade_app(Duration::from_millis(60));
        let mesh = resident_trees(&mut app, &[11, 33]);
        let cell = app.world_mut().spawn(DisabledCellRefs(vec![11])).id();
        app.update();
        assert_eq!(mesh_fade(&app, &mesh, 0), 0.0);
        assert_eq!(mesh_fade(&app, &mesh, 1), 1.0);
        app.world_mut().despawn(cell);
        app.update();
        assert_eq!(mesh_fade(&app, &mesh, 0), 1.0);
    }

    #[test]
    fn initial_fade_records_applied_fade_when_mesh_starts_hidden() {
        let mut trees = LodTrees::default();
        trees.disabled_forms.insert(11);
        let built = build_tree_chunk_geometry(
            &[CompiledTreeInstance {
                position: [10.0, 20.0, 0.0],
                rotation_z: 0.0,
                scale: 1.0,
                width: 100.0,
                height: 200.0,
                atlas_rect: [0.0, 0.0, 1.0, 1.0],
                form_id: 11,
            }],
            &|_| 1.0,
        );
        let (mut mesh, form_vertices) = built_to_mesh(built);
        let applied = apply_initial_fade_to_mesh(&mut mesh, &form_vertices, &trees);
        assert!(applied.get(&11).is_some_and(|v| v.abs() < 1.0e-5));

        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .init_resource::<Assets<Mesh>>()
            .insert_resource(LodTrees::default())
            .add_systems(Update, update_tree_lod_fade);
        let key = ChunkKey::new(60, LodTier::Tier4, ChunkAnchor::new(0, 0));
        let mesh_handle = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
        let entity = app.world_mut().spawn(LodTreeRoot { key }).id();
        app.world_mut().resource_mut::<LodTrees>().resident.insert(
            key,
            ResidentTreeChunk {
                entity,
                mesh: mesh_handle.clone(),
                form_vertices,
                applied_fade: applied,
            },
        );
        app.update();
        let meshes = app.world().resource::<Assets<Mesh>>();
        let Some(VertexAttributeValues::Float32x4(colors)) = meshes
            .get(&mesh_handle)
            .unwrap()
            .attribute(Mesh::ATTRIBUTE_COLOR)
        else {
            panic!("missing vertex colors");
        };
        assert!((colors[0][3] - 1.0).abs() < 1.0e-5);
    }

    #[test]
    fn missing_tree_atlas_or_no_tree_lod_settles_with_correct_failure_count() {
        use crate::world::database::{DatabaseRequest, LodTreeResponse};
        use bevy::asset::AssetPlugin;

        let dir = tempfile::tempdir().unwrap();
        let (database, requests, tree_tx) = WorldDatabase::channel_fixture_with_lod_trees(2);
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Mesh>()
            .init_asset::<Image>()
            .init_asset::<TreeMaterial>()
            .init_resource::<TreeMaterialCatalog>()
            .init_resource::<LodTrees>()
            .init_resource::<StreamingCommitBudget>()
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(database)
            .insert_resource(EngineConfig {
                assets_dir: dir.path().to_owned(),
                worldspace_id: 60,
                ..default()
            })
            .add_systems(Update, update_lod_trees);
        app.world_mut()
            .spawn((StreamingCamera, Transform::default()));
        app.update();
        let Ok(DatabaseRequest::LoadLodTreeChunks {
            generation,
            worldspace_id: 60,
            ..
        }) = requests.try_recv()
        else {
            panic!("expected tree LOD chunk request for worldspace 60");
        };
        // Before response arrives, pending_count is 1 (unless disabled).
        assert_eq!(app.world().resource::<LodTrees>().pending_count(false), 1);
        assert_eq!(app.world().resource::<LodTrees>().pending_count(true), 0);

        // A stale response generation is ignored cleanly.
        tree_tx
            .send(LodTreeResponse {
                generation: generation.wrapping_sub(1),
                worldspace_id: 60,
                result: Ok(vec![tree_chunk_meta(25, 21)]),
                atlas: Ok(None),
            })
            .unwrap();
        app.update();
        assert!(app.world().resource::<LodTrees>().failure().is_none());

        // Chunks without shared atlas for the active generation must fail closed.
        tree_tx
            .send(LodTreeResponse {
                generation,
                worldspace_id: 60,
                result: Ok(vec![tree_chunk_meta(25, 21)]),
                atlas: Ok(None),
            })
            .unwrap();
        app.update();
        let trees = app.world().resource::<LodTrees>();
        assert!(trees.failure().is_some());
        assert_eq!(trees.failure_count(false), 1);
        assert_eq!(trees.failure_count(true), 0);
    }

    #[test]
    fn interior_suspension_clears_pending_count_and_exterior_return_resumes() {
        use crate::world::database::LodTreeResponse;
        use bevy::asset::AssetPlugin;

        let dir = tempfile::tempdir().unwrap();
        let (database, _requests, tree_tx) = WorldDatabase::channel_fixture_with_lod_trees(2);
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Mesh>()
            .init_asset::<Image>()
            .init_asset::<TreeMaterial>()
            .init_resource::<TreeMaterialCatalog>()
            .init_resource::<LodTrees>()
            .init_resource::<StreamingCommitBudget>()
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(database)
            .insert_resource(EngineConfig {
                assets_dir: dir.path().to_owned(),
                worldspace_id: 60,
                ..default()
            })
            .add_systems(Update, update_lod_trees);
        app.world_mut()
            .spawn((StreamingCamera, Transform::default()));
        app.update();
        assert_eq!(app.world().resource::<LodTrees>().pending_count(false), 1);

        // Entering an interior must suspend active tree checks so captures can settle.
        app.insert_resource(ActiveSpace {
            worldspace_id: None,
            interior: Some(1),
        });
        app.update();
        assert_eq!(app.world().resource::<LodTrees>().pending_count(false), 0);

        // Leaving the interior reactivates the worldspace and resumes checking responses.
        app.insert_resource(ActiveSpace {
            worldspace_id: None,
            interior: None,
        });
        app.update();
        assert_eq!(app.world().resource::<LodTrees>().pending_count(false), 1);

        let generation = app.world().resource::<LodTrees>().generation;
        tree_tx
            .send(LodTreeResponse {
                generation,
                worldspace_id: 60,
                result: Ok(Vec::new()),
                atlas: Ok(None),
            })
            .unwrap();
        app.update();
        assert_eq!(app.world().resource::<LodTrees>().pending_count(false), 0);
    }

    #[test]
    fn poll_checks_publishes_verified_keys_before_all_workers_drain() {
        let _app = App::new().add_plugins(MinimalPlugins);
        let dir = tempfile::tempdir().unwrap();
        let verified_key = tree_chunk_meta(25, 21).key();
        let queued_chunk = tree_chunk_meta(25, 25);
        let mut trees = LodTrees::default();
        trees.pending_checks = Some(Arc::new(Mutex::new(PendingTreeChecks {
            queue: VecDeque::from([queued_chunk]),
            verified: vec![verified_key],
            transient_failures: Vec::new(),
            cancelled: false,
        })));

        let mut world = World::new();
        let mut commands = world.commands();
        trees.poll_checks(&mut commands, dir.path());

        assert!(trees.verified.contains(&verified_key));
        assert!(trees.pending_checks.is_some());
        trees.cancel_checks();
    }

    #[test]
    fn decode_path_rejects_bytes_whose_hash_changed_after_verification() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let payload = dir.path().join("chunk.bin");
        let original = b"original tree payload";
        std::fs::write(&payload, original).unwrap();
        let expected_hash: String = Sha256::digest(original)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();

        assert_eq!(
            super::super::lod::read_and_verify_payload(&payload, &expected_hash).unwrap(),
            original
        );

        std::fs::write(&payload, b"tampered tree payload").unwrap();
        let mismatch =
            super::super::lod::read_and_verify_payload(&payload, &expected_hash).unwrap_err();
        assert!(!mismatch.is_transient());
    }

    #[test]
    fn transient_payload_failures_retry_with_bounded_backoff_before_failing() {
        let _app = App::new().add_plugins(MinimalPlugins);
        let dir = tempfile::tempdir().unwrap();
        let chunk = tree_chunk_meta(25, 21);
        let payload_dir = dir.path().join(chunk.payload_path());
        std::fs::create_dir_all(&payload_dir).unwrap();

        // Reading a directory yields a non-NotFound I/O error classified as transient.
        let transient =
            super::super::lod::read_and_verify_payload(&payload_dir, chunk.content_hash())
                .unwrap_err();
        assert!(transient.is_transient());
        let missing = super::super::lod::read_and_verify_payload(
            &dir.path().join("missing.bin"),
            chunk.content_hash(),
        )
        .unwrap_err();
        assert!(!missing.is_transient());

        let mut trees = LodTrees::default();
        trees.worldspace_id = Some(60);
        trees.active = true;
        trees.rows_received = true;
        trees.atlas_checked = true;
        trees.atlas_loaded = true;
        trees.chunks = vec![chunk.clone()];
        trees.pending_checks = Some(Arc::new(Mutex::new(PendingTreeChecks {
            queue: VecDeque::new(),
            verified: Vec::new(),
            transient_failures: vec![(chunk.clone(), transient)],
            cancelled: false,
        })));

        let mut world = World::new();
        {
            let mut commands = world.commands();
            trees.poll_checks(&mut commands, dir.path());
        }
        assert!(trees.failure().is_none());
        assert_eq!(trees.verify_retry_queue.len(), 1);
        assert!(trees.pending_count(false) > 0);

        // Exhaust bounded retries and confirm the pack fails closed once the limit is reached.
        let key = chunk.key();
        let exhausted_count = trees.verify_retries.get(&key).map_or(0, |(c, _)| *c) + 10;
        trees
            .verify_retries
            .insert(key, (exhausted_count, Instant::now()));
        trees
            .pending_checks
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .transient_failures
            .push((
                chunk,
                LodChunkFailure::transient("persistent temp I/O error"),
            ));
        {
            let mut commands = world.commands();
            trees.poll_checks(&mut commands, dir.path());
        }
        assert!(
            trees
                .failure()
                .is_some_and(|msg| msg.contains("exhausted transient read retries"))
        );
    }

    #[test]
    fn transient_chunk_and_atlas_query_errors_retry_with_backoff_then_disable() {
        use crate::world::database::{DatabaseRequest, LodQueryFailure, LodTreeResponse};
        use bevy::asset::AssetPlugin;

        for fail_atlas in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (database, requests, tree_tx) = WorldDatabase::channel_fixture_with_lod_trees(2);
            let mut app = App::new();
            app.add_plugins((MinimalPlugins, AssetPlugin::default()))
                .init_asset::<Mesh>()
                .init_asset::<Image>()
                .init_asset::<TreeMaterial>()
                .init_resource::<TreeMaterialCatalog>()
                .init_resource::<LodTrees>()
                .init_resource::<StreamingCommitBudget>()
                .insert_resource(RenderOrigin(IVec2::ZERO))
                .insert_resource(database)
                .insert_resource(EngineConfig {
                    assets_dir: dir.path().to_owned(),
                    worldspace_id: 60,
                    ..default()
                })
                .add_systems(Update, update_lod_trees);
            app.world_mut()
                .spawn((StreamingCamera, Transform::default()));

            // 3 transient retries remain active with backoff; 4th failure disables tree LOD.
            for attempt in 0..4 {
                app.update();
                let Ok(DatabaseRequest::LoadLodTreeChunks { generation, .. }) = requests.try_recv()
                else {
                    panic!("expected query request on attempt {attempt}");
                };
                let (result, atlas) = if fail_atlas {
                    (
                        Ok(Vec::new()),
                        Err(LodQueryFailure {
                            transient: true,
                            reason: "busy atlas".to_owned(),
                        }),
                    )
                } else {
                    (
                        Err(LodQueryFailure {
                            transient: true,
                            reason: "busy chunks".to_owned(),
                        }),
                        Ok(None),
                    )
                };
                tree_tx
                    .send(LodTreeResponse {
                        generation,
                        worldspace_id: 60,
                        result,
                        atlas,
                    })
                    .unwrap();
                app.update();
                let mut trees = app.world_mut().resource_mut::<LodTrees>();
                if attempt < 3 {
                    assert!(trees.failure().is_none());
                    assert_eq!(trees.query_retries, attempt + 1);
                    assert!(trees.query_retry_at.is_some());
                    // Still waiting on backoff deadline: no new request is sent yet.
                    assert_eq!(trees.pending_count(false), 1);
                    trees.query_retry_at = Some(Instant::now() - Duration::from_secs(1));
                } else {
                    assert!(trees.failure().is_some());
                    assert_eq!(trees.pending_count(false), 0);
                }
            }
        }
    }

    #[test]
    fn request_enqueue_error_retries_with_backoff_then_disables() {
        use bevy::asset::AssetPlugin;

        let dir = tempfile::tempdir().unwrap();
        let (database, _requests, _tree_tx) = WorldDatabase::channel_fixture_with_lod_trees(1);
        // Saturate the single-slot request queue so submit_request receives an error every attempt.
        database.request_lod_tree_chunks(0, 99).unwrap();

        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Mesh>()
            .init_asset::<Image>()
            .init_asset::<TreeMaterial>()
            .init_resource::<TreeMaterialCatalog>()
            .init_resource::<LodTrees>()
            .init_resource::<StreamingCommitBudget>()
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(database)
            .insert_resource(EngineConfig {
                assets_dir: dir.path().to_owned(),
                worldspace_id: 60,
                ..default()
            })
            .add_systems(Update, update_lod_trees);
        app.world_mut()
            .spawn((StreamingCamera, Transform::default()));

        for attempt in 0..4 {
            app.update();
            if attempt < 3 {
                {
                    let trees = app.world().resource::<LodTrees>();
                    assert!(trees.failure().is_none());
                    assert_eq!(trees.query_retries, attempt + 1);
                    assert_eq!(trees.pending_count(false), 1);
                }
                // While backoff deadline is active, updating again does not advance query_retries.
                app.update();
                let mut trees = app.world_mut().resource_mut::<LodTrees>();
                assert_eq!(trees.query_retries, attempt + 1);
                trees.query_retry_at = Some(Instant::now() - Duration::from_secs(1));
            } else {
                let trees = app.world().resource::<LodTrees>();
                assert!(trees.failure().is_some());
                assert_eq!(trees.pending_count(false), 0);
            }
        }
    }
}
