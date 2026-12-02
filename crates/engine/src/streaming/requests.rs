//! Opt-in admission for full-detail and LOD scenes in one immutable asset pack.

use super::{
    ActiveSpace, CellStatus, PendingModel, RenderOrigin, StreamingWorld,
    admission::{SceneAdmission, SceneDemand, SceneJobStatus, SceneKey},
    priority::{self, DemandPriority, PriorityView},
    runtime::StreamingRuntime,
};
use crate::{
    config::EngineConfig,
    profiling::ProfilingState,
    world::components::{CELL_SIZE, InstanceBounds, StreamingCamera, WorldPosition},
};
use bevy::{
    asset::{LoadState, RecursiveDependencyLoadState},
    ecs::system::SystemState,
    gltf::GltfAssetLabel,
    math::DVec3,
    prelude::*,
    world_serialization::WorldAsset,
};
use sha2::{Digest, Sha256};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    time::{Duration, Instant},
};

pub(super) fn enabled(config: &EngineConfig) -> bool {
    config.prioritize_streaming
        || config.max_scene_loads != 0
        || config.streaming_controls_enabled()
}

/// Remains on the placement until its owner despawns, so resource ownership includes
/// already-activated models. Queued requests have no asset handle.
#[derive(Component)]
pub(super) struct SceneRequest {
    pub path: String,
    pub cell: Option<crate::world::database::CellKey>,
    pub coarse_terrain: bool,
    pub retry_cleanup: Option<bevy::asset::AssetId<WorldAsset>>,
    pub content_identity: Option<String>,
    pub sequence: u64,
    pub center: DVec3,
    pub radius: Option<f64>,
    pub collision_candidate: bool,
    pub handle: Option<Handle<WorldAsset>>,
    pub started: Instant,
    pub allow_retry: bool,
}

#[derive(Component)]
pub(super) struct SceneRequestKey(pub SceneKey);

/// A loader that has not reached a terminal state for this long is reported, so a finite
/// `--max-scene-loads` stall is visible. Reporting never releases the job's slot or handle.
const STALLED_LOAD_AFTER: Duration = Duration::from_secs(10);
/// Minimum spacing between reports for one job, so a stuck load logs a trickle, not a line per frame.
const STALLED_LOAD_REPORT_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
struct StalledLoads {
    since: BTreeMap<SceneKey, Instant>,
    reported: BTreeMap<SceneKey, Instant>,
}

impl StalledLoads {
    /// Track this pass's non-terminal jobs and return those due for a report, with their wait.
    /// Jobs absent from `loading` leave the tracker, so a later reload starts a fresh clock.
    fn observe(&mut self, now: Instant, loading: &[SceneKey]) -> Vec<(SceneKey, Duration)> {
        if loading.is_empty() && self.since.is_empty() && self.reported.is_empty() {
            return Vec::new();
        }
        let live: BTreeSet<&SceneKey> = loading.iter().collect();
        self.since.retain(|key, _| live.contains(key));
        self.reported.retain(|key, _| live.contains(key));
        let mut due = Vec::new();
        for key in loading {
            let since = *self.since.entry(key.clone()).or_insert(now);
            let waited = now.duration_since(since);
            if waited < STALLED_LOAD_AFTER {
                continue;
            }
            let report = self
                .reported
                .get(key)
                .is_none_or(|last| now.duration_since(*last) >= STALLED_LOAD_REPORT_INTERVAL);
            if report {
                self.reported.insert(key.clone(), now);
                due.push((key.clone(), waited));
            }
        }
        due
    }
}

/// Camera heading threshold before cached scene-admission priority order is rebuilt.
const HEADING_REPRIORITIZE_RADIANS: f64 = 5.0_f64 * std::f64::consts::PI / 180.0;
/// Relative frustum projection threshold (`tan_half_v` / `tan_half_h`) before reprioritization.
const FRUSTUM_REPRIORITIZE_REL: f64 = 0.01;
/// Velocity lookahead delta threshold (1/4 exterior cell) before reprioritization.
const LOOKAHEAD_REPRIORITIZE_UNITS: f64 = (CELL_SIZE as f64) * 0.25;

fn view_cell(pos: DVec3) -> IVec2 {
    IVec2::new(
        (pos.x / f64::from(CELL_SIZE)).floor() as i32,
        (-pos.z / f64::from(CELL_SIZE)).floor() as i32,
    )
}

fn view_exceeds_threshold(cached: PriorityView, current: PriorityView) -> bool {
    if cached.is_valid() != current.is_valid() {
        return true;
    }
    if !current.is_valid() {
        return false;
    }
    if view_cell(current.position) != view_cell(cached.position)
        || view_cell(current.anchor) != view_cell(cached.anchor)
    {
        return true;
    }
    let cos_threshold = HEADING_REPRIORITIZE_RADIANS.cos();
    if current.forward.dot(cached.forward) < cos_threshold
        || current.up.dot(cached.up) < cos_threshold
    {
        return true;
    }
    if (current.tan_half_v - cached.tan_half_v).abs() > cached.tan_half_v * FRUSTUM_REPRIORITIZE_REL
        || (current.tan_half_h - cached.tan_half_h).abs()
            > cached.tan_half_h * FRUSTUM_REPRIORITIZE_REL
        || (current.near - cached.near).abs() > cached.near.max(1.0) * 0.05
        || (current.far - cached.far).abs() > cached.far.max(1.0) * 0.05
    {
        return true;
    }
    let cached_lookahead = cached.anchor - cached.position;
    let current_lookahead = current.anchor - current.position;
    (current_lookahead - cached_lookahead).length() > LOOKAHEAD_REPRIORITIZE_UNITS
}

type SceneRequestSyncParams = (
    RemovedComponents<'static, 'static, SceneRequest>,
    Query<
        'static,
        'static,
        (
            Entity,
            &'static SceneRequest,
            Option<&'static SceneRequestKey>,
        ),
        Or<(Added<SceneRequest>, Changed<SceneRequest>)>,
    >,
);

#[derive(Clone)]
struct UnassignedSubscriber {
    key: SceneKey,
    cell: Option<crate::world::database::CellKey>,
    center: DVec3,
    radius: Option<f64>,
    collision_candidate: bool,
    coarse_terrain: bool,
    sequence: u64,
    retry_cleanup: Option<bevy::asset::AssetId<WorldAsset>>,
}

enum TrackedRequest {
    Assigned {
        key: SceneKey,
        handle_id: AssetId<WorldAsset>,
    },
    DeferredNonResident {
        cell: crate::world::database::CellKey,
        entry: UnassignedSubscriber,
    },
    Unassigned {
        entry: UnassignedSubscriber,
    },
}

#[derive(Clone)]
struct NormalOrderKey {
    prioritize: bool,
    priority: DemandPriority,
    record_min_sequence: u64,
    record_sequence: u64,
    key: SceneKey,
}

impl Ord for NormalOrderKey {
    fn cmp(&self, other: &Self) -> Ordering {
        let prio = if self.prioritize {
            self.priority.compare(&other.priority)
        } else {
            Ordering::Equal
        };
        prio.then_with(|| self.record_min_sequence.cmp(&other.record_min_sequence))
            .then_with(|| self.record_sequence.cmp(&other.record_sequence))
            .then_with(|| self.key.cmp(&other.key))
    }
}

impl PartialOrd for NormalOrderKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for NormalOrderKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for NormalOrderKey {}

#[derive(Clone)]
struct AgedOrderKey {
    priority: DemandPriority,
    record_min_sequence: u64,
    record_sequence: u64,
    key: SceneKey,
}

impl Ord for AgedOrderKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .compare_age(&other.priority)
            .then_with(|| self.record_min_sequence.cmp(&other.record_min_sequence))
            .then_with(|| self.record_sequence.cmp(&other.record_sequence))
            .then_with(|| self.key.cmp(&other.key))
    }
}

impl PartialOrd for AgedOrderKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for AgedOrderKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for AgedOrderKey {}

struct QueuedPriorityEntry {
    prioritize: bool,
    priority: DemandPriority,
    record_min_sequence: u64,
    record_sequence: u64,
    retry_sequence: u64,
}

impl QueuedPriorityEntry {
    fn normal_key(&self, key: SceneKey) -> NormalOrderKey {
        NormalOrderKey {
            prioritize: self.prioritize,
            priority: self.priority,
            record_min_sequence: self.record_min_sequence,
            record_sequence: self.record_sequence,
            key,
        }
    }

    fn aged_key(&self, key: SceneKey) -> AgedOrderKey {
        AgedOrderKey {
            priority: self.priority,
            record_min_sequence: self.record_min_sequence,
            record_sequence: self.record_sequence,
            key,
        }
    }
}

#[derive(Resource)]
pub(super) struct SceneSchedulingState {
    pack_identity: String,
    stalled: StalledLoads,
    pub dispatch_choices: u64,
    pub activation_choices: u64,
    reservation_retries: BTreeMap<SceneKey, u64>,
    reservation_attempts: u64,
    sync_state: Option<SystemState<SceneRequestSyncParams>>,
    tracked_requests: HashMap<Entity, TrackedRequest>,
    unassigned_by_key: BTreeMap<SceneKey, HashSet<Entity>>,
    active_unassigned_by_cell: HashMap<crate::world::database::CellKey, HashSet<Entity>>,
    deferred_non_resident: HashMap<crate::world::database::CellKey, HashSet<Entity>>,
    retry_cleanup_entities: HashMap<Entity, (SceneKey, AssetId<WorldAsset>)>,
    cleanup_waiting_keys: HashSet<SceneKey>,
    fanout_candidate_keys: HashSet<SceneKey>,
    queued_priorities: HashMap<SceneKey, QueuedPriorityEntry>,
    normal_queue: BTreeSet<NormalOrderKey>,
    aged_queue: BTreeSet<AgedOrderKey>,
    protected_aged_queue: BTreeSet<AgedOrderKey>,
    retried_queue: BTreeSet<(u64, SceneKey)>,
    cached_view: Option<PriorityView>,
    cached_prioritize: bool,
    cached_physics: bool,
    adopted_runtime_keys: HashSet<SceneKey>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) reprioritization_count: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) last_synced_deltas: usize,
}

impl SceneSchedulingState {
    fn remove_queued_priority(&mut self, key: &SceneKey) {
        let Some(entry) = self.queued_priorities.remove(key) else {
            return;
        };
        if entry.retry_sequence == 0 {
            self.normal_queue.remove(&entry.normal_key(key.clone()));
            let aged_key = entry.aged_key(key.clone());
            self.aged_queue.remove(&aged_key);
            if entry.priority.is_protected_collision() {
                self.protected_aged_queue.remove(&aged_key);
            }
        } else {
            self.retried_queue
                .remove(&(entry.retry_sequence, key.clone()));
        }
    }

    fn insert_queued_priority(&mut self, key: SceneKey, entry: QueuedPriorityEntry) {
        self.remove_queued_priority(&key);
        if entry.retry_sequence == 0 {
            self.normal_queue.insert(entry.normal_key(key.clone()));
            let aged_key = entry.aged_key(key.clone());
            self.aged_queue.insert(aged_key.clone());
            if entry.priority.is_protected_collision() {
                self.protected_aged_queue.insert(aged_key);
            }
        } else {
            self.retried_queue
                .insert((entry.retry_sequence, key.clone()));
        }
        self.queued_priorities.insert(key, entry);
    }

    fn clear_priority_queues(&mut self) {
        self.queued_priorities.clear();
        self.normal_queue.clear();
        self.aged_queue.clear();
        self.protected_aged_queue.clear();
        self.retried_queue.clear();
    }
}

impl FromWorld for SceneSchedulingState {
    fn from_world(world: &mut World) -> Self {
        let config = world.resource::<EngineConfig>();
        let root = pack_root(config);
        // Hash metadata, never decode the pack to discover costs. Synthetic fixtures can
        // have no manifest; their identity is then scoped to this immutable asset root.
        // `run` already rejected any other read error, so this read cannot fail here.
        let fingerprint = if enabled(config) {
            read_manifest_fingerprint(&root)
                .expect("the conversion manifest was checked before the world was built")
        } else {
            None
        };
        Self {
            stalled: default(),
            pack_identity: format!(
                "{}#{}",
                root.display(),
                fingerprint.as_deref().unwrap_or("unmanifested")
            ),
            dispatch_choices: 0,
            activation_choices: 0,
            reservation_retries: default(),
            reservation_attempts: 0,
            sync_state: None,
            tracked_requests: HashMap::new(),
            unassigned_by_key: BTreeMap::new(),
            active_unassigned_by_cell: HashMap::new(),
            deferred_non_resident: HashMap::new(),
            retry_cleanup_entities: HashMap::new(),
            cleanup_waiting_keys: HashSet::new(),
            fanout_candidate_keys: HashSet::new(),
            queued_priorities: HashMap::new(),
            normal_queue: BTreeSet::new(),
            aged_queue: BTreeSet::new(),
            protected_aged_queue: BTreeSet::new(),
            retried_queue: BTreeSet::new(),
            cached_view: None,
            cached_prioritize: false,
            cached_physics: false,
            adopted_runtime_keys: HashSet::new(),
            reprioritization_count: 0,
            last_synced_deltas: 0,
        }
    }
}

fn pack_root(config: &EngineConfig) -> std::path::PathBuf {
    std::path::absolute(&config.assets_dir).unwrap_or_else(|_| config.assets_dir.clone())
}

/// Hash the converted pack's manifest. Only an absent file selects the unmanifested identity;
/// any other error (permissions, I/O) is returned so records are never matched under a guessed pack.
fn read_manifest_fingerprint(root: &std::path::Path) -> std::io::Result<Option<String>> {
    match std::fs::read(root.join("conversion-manifest.json")) {
        Ok(bytes) => Ok(Some(format!("{:x}", Sha256::digest(bytes)))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Startup check for the scene pack identity, run before the world is built so a bad manifest
/// stops the run with a diagnostic instead of selecting a fallback identity.
pub(crate) fn validate_pack_identity(config: &EngineConfig) -> std::io::Result<()> {
    if enabled(config) {
        read_manifest_fingerprint(&pack_root(config))?;
    }
    Ok(())
}

pub(super) fn reference_geometry(
    position: WorldPosition,
    transform: &Transform,
    bounds: Option<InstanceBounds>,
) -> (DVec3, Option<f64>) {
    let origin = DVec3::new(
        f64::from(position.grid.x) * f64::from(CELL_SIZE) + f64::from(position.local.x),
        f64::from(position.local.z),
        -(f64::from(position.grid.y) * f64::from(CELL_SIZE) + f64::from(position.local.y)),
    );
    match bounds {
        Some(bounds) => (
            origin + ((bounds.min + bounds.max) * 0.5 - transform.translation).as_dvec3(),
            Some(((bounds.max - bounds.min) * 0.5).as_dvec3().length()),
        ),
        None => (origin, None),
    }
}

#[derive(Resource, Default, Debug, Clone, Copy)]
pub(super) struct CameraMotionState {
    previous_position: Option<(DVec3, u32)>,
    pub velocity: DVec3,
}

pub(super) fn update_camera_motion(
    time: Res<Time<Real>>,
    config: Res<EngineConfig>,
    origin: Option<Res<RenderOrigin>>,
    space: Option<Res<ActiveSpace>>,
    cameras: Query<&Transform, With<StreamingCamera>>,
    mut motion: ResMut<CameraMotionState>,
) {
    let Ok(camera) = cameras.single() else {
        motion.previous_position = None;
        motion.velocity = DVec3::ZERO;
        return;
    };
    let origin = origin.map_or(IVec2::ZERO, |origin| origin.0);
    let worldspace = space.as_deref().map_or(config.worldspace_id, |s| {
        s.exterior_worldspace(config.worldspace_id)
    });
    let world_pos = camera.translation.as_dvec3()
        + DVec3::new(
            f64::from(origin.x) * f64::from(CELL_SIZE),
            0.0,
            -f64::from(origin.y) * f64::from(CELL_SIZE),
        );
    let dt = time.delta_secs_f64();
    motion.velocity = match motion.previous_position {
        Some((prev_pos, prev_space))
            if prev_space == worldspace
                && dt.is_finite()
                && dt > 0.0
                && world_pos.distance(prev_pos) <= f64::from(CELL_SIZE) * 2.0 =>
        {
            (world_pos - prev_pos) / dt
        }
        _ => DVec3::ZERO,
    };
    motion.previous_position = Some((world_pos, worldspace));
}

pub(super) fn priority_view_from_parts(
    camera: &Transform,
    projection: Option<&Projection>,
    origin: IVec2,
    velocity: DVec3,
    fallback_fov_degrees: f32,
) -> PriorityView {
    let position = camera.translation.as_dvec3()
        + DVec3::new(
            f64::from(origin.x) * f64::from(CELL_SIZE),
            0.0,
            -f64::from(origin.y) * f64::from(CELL_SIZE),
        );
    let (fov_rad, aspect, near, far) = match projection {
        Some(Projection::Perspective(p)) => (
            f64::from(p.fov),
            f64::from(p.aspect_ratio),
            f64::from(p.near),
            f64::from(p.far),
        ),
        _ => (
            f64::from(crate::settings::retail_vertical_fov_radians(
                fallback_fov_degrees,
            )),
            16.0 / 9.0,
            1.0,
            1_000_000.0,
        ),
    };
    PriorityView::from_camera(
        position,
        camera.rotation,
        velocity,
        fov_rad,
        aspect,
        near,
        far,
    )
}

pub(super) fn priority_view(world: &mut World) -> Option<PriorityView> {
    let origin = world
        .get_resource::<RenderOrigin>()
        .map_or(IVec2::ZERO, |origin| origin.0);
    let velocity = world
        .get_resource::<CameraMotionState>()
        .map_or(DVec3::ZERO, |motion| motion.velocity);
    let fov_degrees = world
        .get_resource::<EngineConfig>()
        .map_or(75.0, EngineConfig::camera_fov_degrees);
    let mut query =
        world.query_filtered::<(&Transform, Option<&Projection>), With<StreamingCamera>>();
    let Ok((camera, projection)) = query.single(world) else {
        return None;
    };
    Some(priority_view_from_parts(
        camera,
        projection,
        origin,
        velocity,
        fov_degrees,
    ))
}

pub(super) fn relevant(request: &SceneRequest, streaming: &StreamingWorld) -> bool {
    request
        .cell
        .is_none_or(|key| matches!(streaming.cells.get(&key), Some(CellStatus::Resident { .. })))
}

fn job_status(server: &AssetServer, handle: &Handle<WorldAsset>) -> SceneJobStatus {
    match server.get_load_states(handle.id()) {
        Some((LoadState::Failed(_), _, _))
        | Some((_, _, RecursiveDependencyLoadState::Failed(_))) => SceneJobStatus::Failed,
        Some((LoadState::Loaded, _, RecursiveDependencyLoadState::Loaded)) => SceneJobStatus::Ready,
        // Missing loader state does not confirm cancellation. Keep the slot and handle.
        _ => SceneJobStatus::Loading,
    }
}

fn tracked_unassigned(tracked: &TrackedRequest) -> Option<&UnassignedSubscriber> {
    match tracked {
        TrackedRequest::Unassigned { entry } => Some(entry),
        TrackedRequest::Assigned { .. } | TrackedRequest::DeferredNonResident { .. } => None,
    }
}

fn key_shared_priority(
    scheduling: &SceneSchedulingState,
    key: &SceneKey,
    view: PriorityView,
) -> Option<DemandPriority> {
    let subs = scheduling.unassigned_by_key.get(key)?;
    if subs.is_empty() {
        return None;
    }
    priority::shared_scene_priority(subs.iter().filter_map(|entity| {
        let entry = scheduling
            .tracked_requests
            .get(entity)
            .and_then(tracked_unassigned)?;
        Some(
            DemandPriority::new(
                view,
                entry.center,
                entry.radius,
                entry.collision_candidate,
                entry.sequence,
            )
            .with_coarse_terrain(entry.coarse_terrain),
        )
    }))
}

fn pop_next_dispatch_candidate(
    scheduling: &mut SceneSchedulingState,
    ordinary_intake: bool,
    mandatory_jobs: usize,
    prioritize: bool,
    choices: u64,
) -> Option<SceneKey> {
    let aged_turn = prioritize
        && choices % priority::AGED_SERVICE_INTERVAL == priority::AGED_SERVICE_INTERVAL - 1;
    if ordinary_intake {
        if aged_turn {
            if let Some(aged_key) = scheduling.aged_queue.pop_first() {
                let key = aged_key.key.clone();
                if let Some(entry) = scheduling.queued_priorities.get(&key) {
                    scheduling
                        .normal_queue
                        .remove(&entry.normal_key(key.clone()));
                    if entry.priority.is_protected_collision() {
                        scheduling.protected_aged_queue.remove(&aged_key);
                    }
                }
                return Some(key);
            }
        } else if let Some(normal_key) = scheduling.normal_queue.pop_first() {
            let key = normal_key.key;
            if let Some(entry) = scheduling.queued_priorities.get(&key) {
                let aged_key = entry.aged_key(key.clone());
                scheduling.aged_queue.remove(&aged_key);
                if entry.priority.is_protected_collision() {
                    scheduling.protected_aged_queue.remove(&aged_key);
                }
            }
            return Some(key);
        }
        return scheduling.retried_queue.pop_first().map(|(_, key)| key);
    }
    if mandatory_jobs == 0 {
        return None;
    }
    if aged_turn {
        if let Some(aged_key) = scheduling.protected_aged_queue.pop_first() {
            let key = aged_key.key.clone();
            if let Some(entry) = scheduling.queued_priorities.get(&key) {
                scheduling
                    .normal_queue
                    .remove(&entry.normal_key(key.clone()));
                scheduling.aged_queue.remove(&aged_key);
            }
            return Some(key);
        }
    } else if let Some(first) = scheduling.normal_queue.first()
        && first.priority.is_protected_collision()
        && let Some(normal_key) = scheduling.normal_queue.pop_first()
    {
        let key = normal_key.key;
        if let Some(entry) = scheduling.queued_priorities.get(&key) {
            let aged_key = entry.aged_key(key.clone());
            scheduling.aged_queue.remove(&aged_key);
            scheduling.protected_aged_queue.remove(&aged_key);
        }
        return Some(key);
    }
    let retried_match = scheduling
        .retried_queue
        .iter()
        .find(|(_, key)| {
            scheduling
                .queued_priorities
                .get(key)
                .is_some_and(|entry| entry.priority.is_protected_collision())
        })
        .cloned();
    if let Some(pair) = retried_match {
        scheduling.retried_queue.remove(&pair);
        return Some(pair.1);
    }
    None
}

pub(super) fn dispatch_scene_requests(world: &mut World) {
    let config = world.resource::<EngineConfig>();
    if !enabled(config) {
        return;
    }
    let started = Instant::now();
    let configured_cap = config.max_scene_loads;
    let prioritize = config.prioritize_streaming;
    let physics = config.interactive_world_physics();
    let control = world
        .get_resource::<StreamingRuntime>()
        .and_then(|runtime| runtime.decision);
    let cap = control.map_or(configured_cap, |decision| decision.budgets.max_scene_jobs);
    let ordinary_intake = control.is_none_or(|decision| decision.allow_scene_intake && cap != 0);
    let mandatory_jobs = control.map_or(0, |decision| decision.mandatory_scene_jobs);
    let select_new_jobs = ordinary_intake || mandatory_jobs != 0;
    let admission_micros = control.map(|decision| decision.budgets.max_admission_micros);
    let server = world.resource::<AssetServer>().clone();

    let (pack_identity, mut sync_state) = {
        let mut scheduling = world.resource_mut::<SceneSchedulingState>();
        let pack_identity = scheduling.pack_identity.clone();
        let sync_state = scheduling
            .sync_state
            .take()
            .unwrap_or_else(|| SystemState::new(world));
        (pack_identity, sync_state)
    };

    enum SyncDelta {
        Removed(Entity),
        MissingKey {
            entity: Entity,
            allow_retry: bool,
            key: SceneKey,
        },
        Upsert {
            entity: Entity,
            key: SceneKey,
            cell: Option<crate::world::database::CellKey>,
            center: DVec3,
            radius: Option<f64>,
            collision_candidate: bool,
            coarse_terrain: bool,
            sequence: u64,
            retry_cleanup: Option<AssetId<WorldAsset>>,
            handle: Option<Handle<WorldAsset>>,
        },
    }

    let mut deltas = Vec::new();
    if let Ok((mut removed, changed)) = sync_state.get_mut(world) {
        for entity in removed.read() {
            deltas.push(SyncDelta::Removed(entity));
        }
        for (entity, request, key_comp) in changed.iter() {
            let key = match key_comp {
                Some(existing) => existing.0.clone(),
                None => SceneKey {
                    canonical_path: request.path.clone(),
                    build_identity: Some(pack_identity.clone()),
                    content_identity: request.content_identity.clone(),
                },
            };
            if key_comp.is_none() {
                deltas.push(SyncDelta::MissingKey {
                    entity,
                    allow_retry: request.allow_retry,
                    key: key.clone(),
                });
            }
            deltas.push(SyncDelta::Upsert {
                entity,
                key,
                cell: request.cell,
                center: request.center,
                radius: request.radius,
                collision_candidate: request.collision_candidate,
                coarse_terrain: request.coarse_terrain,
                sequence: request.sequence,
                retry_cleanup: request.retry_cleanup,
                handle: request.handle.clone(),
            });
        }
    }
    let delta_count = deltas.len();
    let mut dirty_keys: HashSet<SceneKey> = HashSet::new();
    let mut removed_admission_keys: HashSet<SceneKey> = HashSet::new();
    let mut retry_entities: Vec<(Entity, SceneKey, AssetId<WorldAsset>)> = Vec::new();
    let mut insert_key_entities: Vec<(Entity, SceneKey)> = Vec::new();
    let mut pending_upserts = Vec::new();

    {
        let mut scheduling = world.resource_mut::<SceneSchedulingState>();
        scheduling.sync_state = Some(sync_state);
        scheduling.last_synced_deltas = delta_count;
    }

    // Step 1: Process removals before `allow_retry` so unowned failed records still expose their
    // prior failed handle to `retry_failed_if_unowned`, then prune unowned records afterwards.
    for delta in deltas {
        match delta {
            SyncDelta::Removed(entity) => {
                let removed = world
                    .resource_mut::<SceneSchedulingState>()
                    .tracked_requests
                    .remove(&entity);
                let Some(tracked) = removed else {
                    continue;
                };
                match tracked {
                    TrackedRequest::Assigned { key, .. } => {
                        world
                            .resource_mut::<SceneAdmission>()
                            .remove_subscriber(&key, entity, false);
                        removed_admission_keys.insert(key);
                    }
                    TrackedRequest::DeferredNonResident { cell, entry } => {
                        let mut scheduling = world.resource_mut::<SceneSchedulingState>();
                        scheduling.retry_cleanup_entities.remove(&entity);
                        if let Some(set) = scheduling.deferred_non_resident.get_mut(&cell) {
                            set.remove(&entity);
                            if set.is_empty() {
                                scheduling.deferred_non_resident.remove(&cell);
                            }
                        }
                        let _ = entry;
                    }
                    TrackedRequest::Unassigned { entry } => {
                        {
                            let mut scheduling = world.resource_mut::<SceneSchedulingState>();
                            scheduling.retry_cleanup_entities.remove(&entity);
                            if let Some(cell) = entry.cell
                                && let Some(set) =
                                    scheduling.active_unassigned_by_cell.get_mut(&cell)
                            {
                                set.remove(&entity);
                                if set.is_empty() {
                                    scheduling.active_unassigned_by_cell.remove(&cell);
                                }
                            }
                            if let Some(set) = scheduling.unassigned_by_key.get_mut(&entry.key) {
                                set.remove(&entity);
                                if set.is_empty() {
                                    scheduling.unassigned_by_key.remove(&entry.key);
                                    scheduling.fanout_candidate_keys.remove(&entry.key);
                                }
                            }
                        }
                        world
                            .resource_mut::<SceneAdmission>()
                            .remove_subscriber(&entry.key, entity, false);
                        removed_admission_keys.insert(entry.key.clone());
                        dirty_keys.insert(entry.key);
                    }
                }
            }
            SyncDelta::MissingKey {
                entity,
                allow_retry,
                key,
            } => {
                if allow_retry {
                    let previous = world.resource::<SceneAdmission>().handle(&key);
                    let empty_live = HashSet::new();
                    let reset = world
                        .resource_mut::<SceneAdmission>()
                        .retry_failed_if_unowned(&key, &empty_live);
                    if reset
                        && let Some(previous) = previous
                        && matches!(
                            server.get_load_states(previous.id()),
                            Some((
                                LoadState::Loaded,
                                _,
                                RecursiveDependencyLoadState::Failed(_)
                            ))
                        )
                    {
                        retry_entities.push((entity, key.clone(), previous.id()));
                    }
                }
                insert_key_entities.push((entity, key));
            }
            SyncDelta::Upsert {
                entity,
                key,
                cell,
                center,
                radius,
                collision_candidate,
                coarse_terrain,
                sequence,
                retry_cleanup,
                handle,
            } => {
                pending_upserts.push((
                    entity,
                    key,
                    cell,
                    center,
                    radius,
                    collision_candidate,
                    coarse_terrain,
                    sequence,
                    retry_cleanup,
                    handle,
                ));
            }
        }
    }

    if !removed_admission_keys.is_empty() {
        world
            .resource_mut::<SceneAdmission>()
            .prune_unowned_keys(removed_admission_keys);
    }

    for (entity, _, old_id) in &retry_entities {
        if let Some(mut req) = world.get_mut::<SceneRequest>(*entity) {
            req.retry_cleanup = Some(*old_id);
        }
    }
    for (entity, key) in insert_key_entities {
        world.entity_mut(entity).insert(SceneRequestKey(key));
    }

    let retry_map: HashMap<Entity, AssetId<WorldAsset>> = retry_entities
        .into_iter()
        .map(|(e, _, id)| (e, id))
        .collect();

    let mut newly_adopted: Vec<(SceneKey, AssetId<WorldAsset>)> = Vec::new();
    for (
        entity,
        key,
        cell,
        center,
        radius,
        collision_candidate,
        coarse_terrain,
        sequence,
        mut retry_cleanup,
        handle,
    ) in pending_upserts
    {
        if let Some(&id) = retry_map.get(&entity) {
            retry_cleanup = Some(id);
        }
        // Fast path: entity is already assigned with the same key and handle.
        {
            let scheduling = world.resource::<SceneSchedulingState>();
            if let Some(TrackedRequest::Assigned {
                key: old_key,
                handle_id: old_handle_id,
            }) = scheduling.tracked_requests.get(&entity)
                && *old_key == key
                && handle.as_ref().is_some_and(|h| h.id() == *old_handle_id)
            {
                continue;
            }
        }

        // Remove any previous tracking state for this changed entity before inserting new state.
        let prev = world
            .resource_mut::<SceneSchedulingState>()
            .tracked_requests
            .remove(&entity);
        let mut prev_active_same_key = false;
        if let Some(prev_tracked) = prev {
            match prev_tracked {
                TrackedRequest::Assigned { key: old_key, .. } => {
                    if old_key == key {
                        prev_active_same_key = true;
                    } else {
                        world
                            .resource_mut::<SceneAdmission>()
                            .remove_subscriber(&old_key, entity, true);
                    }
                }
                TrackedRequest::DeferredNonResident { cell: old_cell, .. } => {
                    let mut scheduling = world.resource_mut::<SceneSchedulingState>();
                    scheduling.retry_cleanup_entities.remove(&entity);
                    if let Some(set) = scheduling.deferred_non_resident.get_mut(&old_cell) {
                        set.remove(&entity);
                        if set.is_empty() {
                            scheduling.deferred_non_resident.remove(&old_cell);
                        }
                    }
                }
                TrackedRequest::Unassigned { entry: old_entry } => {
                    {
                        let mut scheduling = world.resource_mut::<SceneSchedulingState>();
                        scheduling.retry_cleanup_entities.remove(&entity);
                        if let Some(old_cell) = old_entry.cell
                            && let Some(set) =
                                scheduling.active_unassigned_by_cell.get_mut(&old_cell)
                        {
                            set.remove(&entity);
                            if set.is_empty() {
                                scheduling.active_unassigned_by_cell.remove(&old_cell);
                            }
                        }
                        if let Some(set) = scheduling.unassigned_by_key.get_mut(&old_entry.key) {
                            set.remove(&entity);
                            if set.is_empty() {
                                scheduling.unassigned_by_key.remove(&old_entry.key);
                                scheduling.fanout_candidate_keys.remove(&old_entry.key);
                            }
                        }
                    }
                    if old_entry.key == key
                        && (handle.is_some()
                            || cell.is_none_or(|c| {
                                matches!(
                                    world.resource::<StreamingWorld>().cells.get(&c),
                                    Some(CellStatus::Resident { .. })
                                )
                            }))
                    {
                        prev_active_same_key = true;
                    } else {
                        world.resource_mut::<SceneAdmission>().remove_subscriber(
                            &old_entry.key,
                            entity,
                            true,
                        );
                    }
                    dirty_keys.insert(old_entry.key);
                }
            }
        }

        if let Some(handle) = handle {
            let handle_id = handle.id();
            if (!prev_active_same_key || world.resource::<SceneAdmission>().handle(&key).is_none())
                && let Some(id) = world
                    .resource_mut::<SceneAdmission>()
                    .add_demand(SceneDemand {
                        key: key.clone(),
                        subscriber: entity,
                        existing_handle: Some(handle),
                        priority: sequence,
                    })
            {
                newly_adopted.push((key.clone(), id));
            }
            world
                .resource_mut::<SceneSchedulingState>()
                .tracked_requests
                .insert(
                    entity,
                    TrackedRequest::Assigned {
                        key: key.clone(),
                        handle_id,
                    },
                );
            dirty_keys.insert(key);
            continue;
        }

        let is_resident = cell.is_none_or(|c| {
            matches!(
                world.resource::<StreamingWorld>().cells.get(&c),
                Some(CellStatus::Resident { .. })
            )
        });
        let entry = UnassignedSubscriber {
            key: key.clone(),
            cell,
            center,
            radius,
            collision_candidate,
            coarse_terrain,
            sequence,
            retry_cleanup,
        };
        if !is_resident && let Some(c) = cell {
            let mut scheduling = world.resource_mut::<SceneSchedulingState>();
            scheduling
                .deferred_non_resident
                .entry(c)
                .or_default()
                .insert(entity);
            scheduling.tracked_requests.insert(
                entity,
                TrackedRequest::DeferredNonResident { cell: c, entry },
            );
            continue;
        }

        if let Some(id) = world
            .resource_mut::<SceneAdmission>()
            .add_demand(SceneDemand {
                key: key.clone(),
                subscriber: entity,
                existing_handle: None,
                priority: sequence,
            })
        {
            newly_adopted.push((key.clone(), id));
        }
        let has_handle = world.resource::<SceneAdmission>().handle(&key).is_some();
        let mut scheduling = world.resource_mut::<SceneSchedulingState>();
        if let Some(c) = cell {
            scheduling
                .active_unassigned_by_cell
                .entry(c)
                .or_default()
                .insert(entity);
        }
        if let Some(id) = retry_cleanup {
            scheduling
                .retry_cleanup_entities
                .insert(entity, (key.clone(), id));
        }
        scheduling
            .unassigned_by_key
            .entry(key.clone())
            .or_default()
            .insert(entity);
        if has_handle {
            scheduling.fanout_candidate_keys.insert(key.clone());
        }
        scheduling
            .tracked_requests
            .insert(entity, TrackedRequest::Unassigned { entry });
        dirty_keys.insert(key);
    }

    // Step 3: Check cell residency transitions ONLY for cells with unassigned/deferred requests.
    let (cells_became_resident, cells_left_resident) = {
        let scheduling = world.resource::<SceneSchedulingState>();
        let streaming = world.resource::<StreamingWorld>();
        let became_resident: Vec<_> = scheduling
            .deferred_non_resident
            .keys()
            .filter(|c| matches!(streaming.cells.get(c), Some(CellStatus::Resident { .. })))
            .copied()
            .collect();
        let left_resident: Vec<_> = scheduling
            .active_unassigned_by_cell
            .keys()
            .filter(|c| !matches!(streaming.cells.get(c), Some(CellStatus::Resident { .. })))
            .copied()
            .collect();
        (became_resident, left_resident)
    };
    for cell in cells_became_resident {
        let entities: Vec<Entity> = world
            .resource_mut::<SceneSchedulingState>()
            .deferred_non_resident
            .remove(&cell)
            .into_iter()
            .flatten()
            .collect();
        for entity in entities {
            let Some(TrackedRequest::DeferredNonResident { entry, .. }) = world
                .resource_mut::<SceneSchedulingState>()
                .tracked_requests
                .remove(&entity)
            else {
                continue;
            };
            let key = entry.key.clone();
            if let Some(id) = world
                .resource_mut::<SceneAdmission>()
                .add_demand(SceneDemand {
                    key: key.clone(),
                    subscriber: entity,
                    existing_handle: None,
                    priority: entry.sequence,
                })
            {
                newly_adopted.push((key.clone(), id));
            }
            let has_handle = world.resource::<SceneAdmission>().handle(&key).is_some();
            let mut scheduling = world.resource_mut::<SceneSchedulingState>();
            scheduling
                .active_unassigned_by_cell
                .entry(cell)
                .or_default()
                .insert(entity);
            if let Some(id) = entry.retry_cleanup {
                scheduling
                    .retry_cleanup_entities
                    .insert(entity, (key.clone(), id));
            }
            scheduling
                .unassigned_by_key
                .entry(key.clone())
                .or_default()
                .insert(entity);
            if has_handle {
                scheduling.fanout_candidate_keys.insert(key.clone());
            }
            scheduling
                .tracked_requests
                .insert(entity, TrackedRequest::Unassigned { entry });
            dirty_keys.insert(key);
        }
    }
    for cell in cells_left_resident {
        let entities: Vec<Entity> = world
            .resource_mut::<SceneSchedulingState>()
            .active_unassigned_by_cell
            .remove(&cell)
            .into_iter()
            .flatten()
            .collect();
        for entity in entities {
            let Some(TrackedRequest::Unassigned { entry }) = world
                .resource_mut::<SceneSchedulingState>()
                .tracked_requests
                .remove(&entity)
            else {
                continue;
            };
            let key = entry.key.clone();
            {
                let mut scheduling = world.resource_mut::<SceneSchedulingState>();
                scheduling.retry_cleanup_entities.remove(&entity);
                if let Some(set) = scheduling.unassigned_by_key.get_mut(&key) {
                    set.remove(&entity);
                    if set.is_empty() {
                        scheduling.unassigned_by_key.remove(&key);
                        scheduling.fanout_candidate_keys.remove(&key);
                    }
                }
                scheduling
                    .deferred_non_resident
                    .entry(cell)
                    .or_default()
                    .insert(entity);
                scheduling
                    .tracked_requests
                    .insert(entity, TrackedRequest::DeferredNonResident { cell, entry });
            }
            world
                .resource_mut::<SceneAdmission>()
                .remove_subscriber(&key, entity, true);
            dirty_keys.insert(key);
        }
    }

    // Step 4: Adopt handles into StreamingRuntime only for newly-adopted jobs (or if StreamingRuntime was just added).
    let runtime_just_added = world
        .get_resource_ref::<StreamingRuntime>()
        .is_some_and(|r| r.is_added());
    if runtime_just_added
        && !world
            .resource::<SceneSchedulingState>()
            .adopted_runtime_keys
            .is_empty()
    {
        let tracked = world.resource::<SceneAdmission>().tracked_jobs();
        if let Some(mut runtime) = world.get_resource_mut::<StreamingRuntime>() {
            for (key, id) in tracked {
                runtime.adopt_scene(&key, id);
            }
        }
    }
    if !newly_adopted.is_empty() {
        if let Some(mut runtime) = world.get_resource_mut::<StreamingRuntime>() {
            for (key, id) in &newly_adopted {
                runtime.adopt_scene(key, *id);
            }
        }
        let mut scheduling = world.resource_mut::<SceneSchedulingState>();
        for (key, _) in newly_adopted {
            scheduling.adopted_runtime_keys.insert(key);
        }
    }

    // Step 5 & 6: Poll only active loading jobs (0 when idle) and observe stalled loads.
    let jobs = world.resource::<SceneAdmission>().jobs();
    let mut loading = Vec::new();
    for (key, handle) in jobs {
        let status = job_status(&server, &handle);
        if status == SceneJobStatus::Loading {
            loading.push(key);
        } else {
            world
                .resource_mut::<SceneAdmission>()
                .set_status(&key, status);
        }
    }
    let due = world
        .resource_mut::<SceneSchedulingState>()
        .stalled
        .observe(started, &loading);
    for (key, waited) in due {
        warn!(
            path = %key.canonical_path,
            waited_secs = waited.as_secs(),
            scene_load_limit = cap,
            "scene load has no terminal loader state; its admission slot stays held until it completes or is cancelled"
        );
    }

    // Step 7: Check retry_cleanup entities (empty on normal runs).
    let new_cleanup_waiting: HashSet<SceneKey> = {
        let scheduling = world.resource::<SceneSchedulingState>();
        scheduling
            .retry_cleanup_entities
            .values()
            .filter(|(_, id)| {
                matches!(
                    server.get_load_states(*id),
                    Some((
                        LoadState::Loaded,
                        _,
                        RecursiveDependencyLoadState::Failed(_)
                    ))
                )
            })
            .map(|(key, _)| key.clone())
            .collect()
    };
    {
        let mut scheduling = world.resource_mut::<SceneSchedulingState>();
        for key in scheduling
            .cleanup_waiting_keys
            .symmetric_difference(&new_cleanup_waiting)
        {
            dirty_keys.insert(key.clone());
        }
        scheduling.cleanup_waiting_keys = new_cleanup_waiting;
    }

    // Step 8: Synchronize SceneAdmission min priority for dirty keys.
    for key in &dirty_keys {
        let min_seq = {
            let scheduling = world.resource::<SceneSchedulingState>();
            scheduling.unassigned_by_key.get(key).and_then(|subs| {
                subs.iter()
                    .filter_map(|e| {
                        scheduling
                            .tracked_requests
                            .get(e)
                            .and_then(tracked_unassigned)
                            .map(|entry| entry.sequence)
                    })
                    .min()
            })
        };
        if let Some(seq) = min_seq {
            world
                .resource_mut::<SceneAdmission>()
                .set_queued_priority(key, seq);
        }
    }

    // Step 9: Check view / reprioritize threshold, and update cached priority queues.
    let view = if prioritize || mandatory_jobs != 0 {
        priority_view(world)
    } else {
        None
    }
    .unwrap_or_else(PriorityView::invalid);

    let view_changed = {
        let scheduling = world.resource::<SceneSchedulingState>();
        scheduling.cached_view.is_none()
            || scheduling.cached_prioritize != prioritize
            || scheduling.cached_physics != physics
            || scheduling
                .cached_view
                .is_some_and(|cached| view_exceeds_threshold(cached, view))
    };

    if view_changed {
        let all_keys: Vec<SceneKey> = {
            let mut scheduling = world.resource_mut::<SceneSchedulingState>();
            scheduling.cached_view = Some(view);
            scheduling.cached_prioritize = prioritize;
            scheduling.cached_physics = physics;
            scheduling.clear_priority_queues();
            scheduling.reprioritization_count = scheduling.reprioritization_count.saturating_add(1);
            scheduling.unassigned_by_key.keys().cloned().collect()
        };
        if select_new_jobs {
            let mut retries = std::mem::take(
                &mut world
                    .resource_mut::<SceneSchedulingState>()
                    .reservation_retries,
            );
            retries.retain(|key, _| {
                world
                    .resource::<SceneSchedulingState>()
                    .unassigned_by_key
                    .contains_key(key)
            });
            world
                .resource_mut::<SceneSchedulingState>()
                .reservation_retries = retries;
        }
        for key in all_keys {
            let order = world.resource::<SceneAdmission>().queued_record_order(&key);
            let Some((record_min_sequence, record_sequence)) = order else {
                continue;
            };
            let mut scheduling = world.resource_mut::<SceneSchedulingState>();
            if scheduling.cleanup_waiting_keys.contains(&key) {
                continue;
            }
            let Some(priority) = key_shared_priority(&scheduling, &key, view) else {
                continue;
            };
            let retry_sequence = scheduling
                .reservation_retries
                .get(&key)
                .copied()
                .unwrap_or(0);
            scheduling.insert_queued_priority(
                key,
                QueuedPriorityEntry {
                    prioritize,
                    priority,
                    record_min_sequence,
                    record_sequence,
                    retry_sequence,
                },
            );
        }
    } else if !dirty_keys.is_empty() {
        let active_view = world
            .resource::<SceneSchedulingState>()
            .cached_view
            .unwrap_or(view);
        for key in dirty_keys {
            let has_unassigned = world
                .resource::<SceneSchedulingState>()
                .unassigned_by_key
                .contains_key(&key);
            if select_new_jobs && !has_unassigned {
                world
                    .resource_mut::<SceneSchedulingState>()
                    .reservation_retries
                    .remove(&key);
            }
            let order = world.resource::<SceneAdmission>().queued_record_order(&key);
            let mut scheduling = world.resource_mut::<SceneSchedulingState>();
            let Some((record_min_sequence, record_sequence)) = order else {
                scheduling.remove_queued_priority(&key);
                continue;
            };
            if scheduling.cleanup_waiting_keys.contains(&key) {
                scheduling.remove_queued_priority(&key);
                continue;
            }
            let Some(priority) = key_shared_priority(&scheduling, &key, active_view) else {
                scheduling.remove_queued_priority(&key);
                continue;
            };
            let retry_sequence = scheduling
                .reservation_retries
                .get(&key)
                .copied()
                .unwrap_or(0);
            scheduling.insert_queued_priority(
                key,
                QueuedPriorityEntry {
                    prioritize,
                    priority,
                    record_min_sequence,
                    record_sequence,
                    retry_sequence,
                },
            );
        }
    }

    // Step 10: Dispatch from cached priority queues up to available slots.
    let mut choices = world.resource::<SceneSchedulingState>().dispatch_choices;
    let slots = if !select_new_jobs {
        0
    } else if ordinary_intake {
        // Controlled zero means paused; legacy zero remains unlimited only when
        // no controller decision exists.
        world.resource::<SceneAdmission>().available_slots(cap)
    } else {
        let hard_cap = if configured_cap == 0 {
            128
        } else {
            configured_cap
        };
        mandatory_jobs
            .min(hard_cap.saturating_sub(world.resource::<SceneAdmission>().active_jobs()))
    };
    let mut attempts = 0;
    let mut dispatched = 0;
    let mut retry_sequence = world
        .resource::<SceneSchedulingState>()
        .reservation_attempts;
    let mut newly_denied: Vec<(u64, SceneKey)> = Vec::new();
    let dispatch_started = Instant::now();
    while dispatched < slots {
        let next_key = {
            let mut scheduling = world.resource_mut::<SceneSchedulingState>();
            pop_next_dispatch_candidate(
                &mut scheduling,
                ordinary_intake,
                mandatory_jobs,
                prioritize,
                choices,
            )
        };
        let Some(key) = next_key else {
            break;
        };
        let placements: Vec<(Entity, bool)> = {
            let scheduling = world.resource::<SceneSchedulingState>();
            let Some(subs) = scheduling.unassigned_by_key.get(&key) else {
                continue;
            };
            subs.iter()
                .filter_map(|&sub| {
                    scheduling
                        .tracked_requests
                        .get(&sub)
                        .and_then(tracked_unassigned)
                        .map(|entry| (sub, physics && entry.collision_candidate))
                })
                .collect()
        };
        attempts += 1;
        let reserved = world
            .get_resource_mut::<StreamingRuntime>()
            .is_none_or(|mut runtime| runtime.reserve_scene_with_placements(&key, &placements));
        if !reserved {
            retry_sequence = retry_sequence.saturating_add(1);
            world
                .resource_mut::<SceneSchedulingState>()
                .reservation_retries
                .insert(key.clone(), retry_sequence);
            newly_denied.push((retry_sequence, key));
        } else {
            let handle =
                server.load(GltfAssetLabel::Scene(0).from_asset(key.canonical_path.clone()));
            if let Some(mut runtime) = world.get_resource_mut::<StreamingRuntime>() {
                runtime.bind_scene(&key, handle.id());
            }
            if world
                .resource_mut::<SceneAdmission>()
                .dispatch(&key, handle.clone())
            {
                dispatched += 1;
                {
                    let mut scheduling = world.resource_mut::<SceneSchedulingState>();
                    scheduling.queued_priorities.remove(&key);
                    scheduling.reservation_retries.remove(&key);
                    scheduling.fanout_candidate_keys.insert(key.clone());
                }
                choices = choices.saturating_add(1);
                let mut profiler = world.resource_mut::<ProfilingState>();
                profiler.observe_scene(handle.id(), &server);
                profiler.event(&key.canonical_path, "scene_dispatched", None);
            } else {
                world
                    .resource_mut::<SceneSchedulingState>()
                    .queued_priorities
                    .remove(&key);
            }
        }
        if control.is_some()
            && (attempts >= 128
                || admission_micros.is_some_and(|micros| {
                    dispatch_started.elapsed().as_micros() >= u128::from(micros)
                }))
        {
            // At least one candidate gets a chance after reconciliation. A
            // refused reservation is never converted into a loader request.
            break;
        }
    }
    {
        let mut scheduling = world.resource_mut::<SceneSchedulingState>();
        scheduling.dispatch_choices = choices;
        scheduling.reservation_attempts = retry_sequence;
        for (retry_seq, key) in newly_denied {
            if let Some(entry) = scheduling.queued_priorities.get_mut(&key) {
                entry.retry_sequence = retry_seq;
                scheduling.retried_queue.insert((retry_seq, key));
            }
        }
    }

    // Step 11: Fan out handles ONLY for unassigned subscribers whose SceneKey already has a handle.
    let fanout_keys: Vec<SceneKey> = world
        .resource::<SceneSchedulingState>()
        .fanout_candidate_keys
        .iter()
        .cloned()
        .collect();
    if !fanout_keys.is_empty() {
        let active_view = world
            .resource::<SceneSchedulingState>()
            .cached_view
            .unwrap_or(view);
        let mut fanout_items = Vec::new();
        let mut stale_fanout_keys = Vec::new();
        {
            let admission = world.resource::<SceneAdmission>();
            let scheduling = world.resource::<SceneSchedulingState>();
            for key in &fanout_keys {
                let Some(handle) = admission.handle(key) else {
                    stale_fanout_keys.push(key.clone());
                    continue;
                };
                let Some(subs) = scheduling.unassigned_by_key.get(key) else {
                    stale_fanout_keys.push(key.clone());
                    continue;
                };
                for &subscriber in subs {
                    let Some(entry) = scheduling
                        .tracked_requests
                        .get(&subscriber)
                        .and_then(tracked_unassigned)
                    else {
                        continue;
                    };
                    let rank = if prioritize {
                        DemandPriority::new(
                            active_view,
                            entry.center,
                            entry.radius,
                            entry.collision_candidate,
                            entry.sequence,
                        )
                        .with_coarse_terrain(entry.coarse_terrain)
                    } else {
                        DemandPriority::new(
                            PriorityView::invalid(),
                            DVec3::ZERO,
                            None,
                            false,
                            entry.sequence,
                        )
                    };
                    fanout_items.push((
                        subscriber,
                        key.clone(),
                        handle.clone(),
                        physics && entry.collision_candidate,
                        rank,
                    ));
                }
            }
        }
        if !stale_fanout_keys.is_empty() {
            let mut scheduling = world.resource_mut::<SceneSchedulingState>();
            for key in stale_fanout_keys {
                scheduling.fanout_candidate_keys.remove(&key);
            }
        }
        fanout_items.sort_unstable_by(
            |(left_sub, _, _, _, left_rank), (right_sub, _, _, _, right_rank)| {
                left_rank
                    .compare(right_rank)
                    .then_with(|| left_sub.cmp(right_sub))
            },
        );
        for (subscriber, key, handle, collision, _) in fanout_items {
            if !world
                .get_resource_mut::<StreamingRuntime>()
                .is_none_or(|mut runtime| {
                    runtime.reserve_scene_placement(&key, subscriber, collision)
                })
            {
                continue;
            }
            let Some(mut request) = world.get_mut::<SceneRequest>(subscriber) else {
                continue;
            };
            request.handle = Some(handle.clone());
            let sequence = request.sequence;
            let cell = request.cell;
            let queued_at = request.started;
            world.entity_mut(subscriber).insert(PendingModel {
                handle: handle.clone(),
                sequence,
                cell,
            });
            super::lod::start_admitted_chunk(world, subscriber, handle.clone());
            world
                .resource_mut::<ProfilingState>()
                .record_completed_latency_elapsed("streaming/scene_admission_wait", queued_at);

            let mut scheduling = world.resource_mut::<SceneSchedulingState>();
            scheduling.tracked_requests.insert(
                subscriber,
                TrackedRequest::Assigned {
                    key: key.clone(),
                    handle_id: handle.id(),
                },
            );
            scheduling.retry_cleanup_entities.remove(&subscriber);
            if let Some(c) = cell
                && let Some(set) = scheduling.active_unassigned_by_cell.get_mut(&c)
            {
                set.remove(&subscriber);
                if set.is_empty() {
                    scheduling.active_unassigned_by_cell.remove(&c);
                }
            }
            if let Some(set) = scheduling.unassigned_by_key.get_mut(&key) {
                set.remove(&subscriber);
                if set.is_empty() {
                    scheduling.unassigned_by_key.remove(&key);
                    scheduling.fanout_candidate_keys.remove(&key);
                }
            }
        }
    }

    let stats = world.resource::<SceneAdmission>().stats();
    let cleanup_waiting_len = world
        .resource::<SceneSchedulingState>()
        .cleanup_waiting_keys
        .len();
    let mut profiler = world.resource_mut::<ProfilingState>();
    for (name, count) in [
        ("active_jobs", stats.active_jobs),
        ("queued_jobs", stats.queued_jobs),
        ("records", stats.records),
        ("subscribers", stats.subscribers),
        ("orphan_active_jobs", stats.orphan_active_jobs),
        ("peak_active", stats.peak_active),
    ] {
        profiler.set_gauge(format!("admission/{name}"), count as f64);
    }
    for (name, count) in [
        ("dispatched_total", stats.dispatched_total),
        ("completed_total", stats.completed_total),
        ("failed_total", stats.failed_total),
        ("canceled_total", stats.canceled_total),
    ] {
        profiler.set_gauge(format!("admission/{name}"), count as f64);
    }
    profiler.set_gauge("admission/cleanup_waiting_jobs", cleanup_waiting_len as f64);
    profiler.set_gauge("admission/configured_job_limit", configured_cap as f64);
    if control.is_some() {
        profiler.set_gauge("admission/effective_job_limit", cap as f64);
        profiler.set_gauge("admission/reservation_attempts_this_frame", attempts as f64);
    }
    profiler.record_elapsed("streaming/admit_scenes", started);
    // Advance change tick so back-to-back manual calls in tests still observe subsequent edits.
    world.increment_change_tick();
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{
        asset::{AssetApp, AssetLoader, AssetPlugin, LoadContext, io::Reader},
        world_serialization::WorldSerializationPlugin,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn every_admission_or_pressure_switch_selects_the_request_path() {
        // Generated terrain batches allocate outside the scene ledger, so each switch that
        // selects this path must also keep those batches disabled.
        let disabled = EngineConfig {
            prioritize_streaming: false,
            max_scene_loads: 0,
            ..default()
        };
        assert!(!enabled(&disabled));
        assert!(enabled(&EngineConfig::default()));
        for config in [
            EngineConfig {
                prioritize_streaming: true,
                ..disabled.clone()
            },
            EngineConfig {
                max_scene_loads: 1,
                ..disabled.clone()
            },
            EngineConfig {
                adaptive_streaming: true,
                ..disabled.clone()
            },
            EngineConfig {
                max_streaming_backlog: 1,
                ..disabled.clone()
            },
            EngineConfig {
                streaming_memory_mib: 1,
                ..disabled
            },
        ] {
            assert!(enabled(&config));
        }
    }

    #[derive(TypePath)]
    struct TestSceneLoader {
        gate: Arc<AtomicBool>,
        dependency: bool,
    }

    struct TestLoaderGate(Arc<AtomicBool>);

    impl std::ops::Deref for TestLoaderGate {
        type Target = AtomicBool;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Drop for TestLoaderGate {
        fn drop(&mut self) {
            // A fixture must not leave a closed gate consuming the shared IO
            // pool after its App is dropped or an assertion unwinds.
            self.0.store(true, Ordering::Release);
        }
    }
    impl AssetLoader for TestSceneLoader {
        type Asset = WorldAsset;
        type Settings = ();
        type Error = std::io::Error;
        async fn load(
            &self,
            _: &mut dyn Reader,
            _: &(),
            context: &mut LoadContext<'_>,
        ) -> Result<WorldAsset, std::io::Error> {
            let deadline = Instant::now() + std::time::Duration::from_secs(2);
            while !self.gate.load(Ordering::Acquire) {
                if Instant::now() > deadline {
                    return Err(std::io::Error::other("test gate timed out"));
                }
                bevy::tasks::futures_lite::future::yield_now().await;
            }
            let mut labeled = context.begin_labeled_asset();
            let mut scene = World::new();
            if self.dependency {
                scene.spawn(Mesh3d(labeled.load("dependency.mesh")));
            }
            context.add_loaded_labeled_asset("Scene0", labeled.finish(WorldAsset::new(scene)));
            Ok(WorldAsset::new(World::new()))
        }
        fn extensions(&self) -> &[&str] {
            &["glb"]
        }
    }

    #[derive(TypePath)]
    struct TestMeshLoader {
        broken: Arc<AtomicBool>,
    }
    impl AssetLoader for TestMeshLoader {
        type Asset = Mesh;
        type Settings = ();
        type Error = std::io::Error;
        async fn load(
            &self,
            _: &mut dyn Reader,
            _: &(),
            _: &mut LoadContext<'_>,
        ) -> Result<Mesh, std::io::Error> {
            if self.broken.load(Ordering::Acquire) {
                return Err(std::io::Error::other("dependency deliberately broken"));
            }
            Ok(Cuboid::default().mesh().build())
        }
        fn extensions(&self) -> &[&str] {
            &["mesh"]
        }
    }

    fn fixture(
        gated: bool,
        dependency: bool,
    ) -> (App, tempfile::TempDir, TestLoaderGate, Arc<AtomicBool>) {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.glb", "b.glb", "dependency.mesh"] {
            std::fs::write(dir.path().join(name), []).unwrap();
        }
        let gate = Arc::new(AtomicBool::new(!gated));
        let broken = Arc::new(AtomicBool::new(dependency));
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            AssetPlugin {
                file_path: dir.path().to_string_lossy().into_owned(),
                ..default()
            },
            WorldSerializationPlugin,
        ))
        .init_asset::<Mesh>()
        .register_asset_loader(TestSceneLoader {
            gate: gate.clone(),
            dependency,
        })
        .register_asset_loader(TestMeshLoader {
            broken: broken.clone(),
        })
        .register_type::<Mesh3d>()
        .insert_resource(EngineConfig {
            assets_dir: dir.path().into(),
            max_scene_loads: 1,
            ..default()
        })
        .init_resource::<StreamingWorld>()
        .init_resource::<SceneAdmission>()
        .init_resource::<SceneSchedulingState>()
        .init_resource::<ProfilingState>()
        .add_systems(Update, dispatch_scene_requests);
        (app, dir, TestLoaderGate(gate), broken)
    }

    fn spawn_request(app: &mut App, path: &str, sequence: u64) -> Entity {
        app.world_mut()
            .spawn(SceneRequest {
                path: path.into(),
                cell: None,
                coarse_terrain: false,
                retry_cleanup: None,
                content_identity: None,
                sequence,
                center: DVec3::ZERO,
                radius: None,
                collision_candidate: false,
                handle: None,
                started: Instant::now(),
                allow_retry: false,
            })
            .id()
    }

    fn pump_until(app: &mut App, mut done: impl FnMut(&World) -> bool) {
        for _ in 0..1000 {
            app.update();
            assert!(app.world().resource::<SceneAdmission>().active_jobs() <= 1);
            if done(app.world()) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("asset fixture did not settle within bounded updates");
    }

    fn attach_control(app: &mut App, paused: bool, collision: bool, memory_mib: usize) {
        use super::super::control::{
            ControllerInput, ControllerSettings, ControllerState, DownstreamBacklog, StageBudgets,
        };
        {
            let mut config = app.world_mut().resource_mut::<EngineConfig>();
            config.max_streaming_backlog = 256;
            config.streaming_memory_mib = memory_mib;
        }
        app.init_resource::<StreamingRuntime>();
        let decision = ControllerState::default().tick(
            &ControllerSettings::default(),
            ControllerInput {
                delta_seconds: 0.05,
                frame_ms: Some(8.0),
                gpu_frame_ms: None,
                streaming_work_ms: 0.5,
                camera_moving: false,
                camera_turning: false,
                camera_discontinuity: false,
                useful_nearby_ready: false,
                demand_settled: false,
                backlog: DownstreamBacklog {
                    ready_placements: if paused { 256 } else { 0 },
                    ..default()
                },
                active_scene_jobs: app.world().resource::<SceneAdmission>().active_jobs(),
                hard_limits: StageBudgets {
                    max_scene_jobs: 1,
                    ..default()
                },
                memory_blocked: false,
                mandatory_collision_pending: collision,
                loading_phase: false,
            },
        );
        app.world_mut().resource_mut::<StreamingRuntime>().decision = Some(decision);
    }

    fn write_cost_catalog(app: &mut App, dir: &tempfile::TempDir, scenes: &[(&str, u64, u64)]) {
        use shared::streaming_costs::{
            ByteEstimate, ResourceCost, ResourceKind, SceneCost, StreamingCostCatalog,
        };
        let manifest = b"{}";
        std::fs::write(dir.path().join("conversion-manifest.json"), manifest).unwrap();
        let mut catalog = StreamingCostCatalog::empty(format!("{:x}", Sha256::digest(manifest)));
        for &(path, geometry_bytes, placement_bytes) in scenes {
            catalog.resources.insert(
                path.into(),
                ResourceCost::new(
                    ResourceKind::SceneGeometry,
                    ByteEstimate::conservative(geometry_bytes, 0, "fixture geometry"),
                ),
            );
            catalog.scenes.insert(
                path.into(),
                SceneCost {
                    resource_keys: vec![path.into()],
                    per_placement_collision: ByteEstimate::conservative(
                        0,
                        0,
                        "fixture collision absent",
                    ),
                    per_placement_ecs: ByteEstimate::conservative(
                        placement_bytes,
                        0,
                        "fixture placement",
                    ),
                },
            );
        }
        std::fs::write(
            dir.path().join("streaming-costs.json"),
            serde_json::to_vec(&catalog).unwrap(),
        )
        .unwrap();
        let scheduling = SceneSchedulingState::from_world(app.world_mut());
        app.insert_resource(scheduling);
    }

    #[test]
    fn scene_that_fits_without_placement_space_never_starts_loading() {
        let (mut app, dir, _, _) = fixture(true, false);
        write_cost_catalog(&mut app, &dir, &[("a.glb", 1024 * 1024, 1024)]);
        let request = spawn_request(&mut app, "a.glb", 1);
        attach_control(&mut app, false, false, 1);
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(request)
                .unwrap()
                .handle
                .is_none()
        );
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .dispatched_total,
            0
        );
        assert!(
            app.world()
                .resource::<AssetServer>()
                .get_path_ids("a.glb")
                .is_empty()
        );
    }

    #[test]
    fn shared_scene_reserves_the_cost_of_every_placement_before_loading() {
        let (mut app, dir, _, _) = fixture(true, false);
        write_cost_catalog(&mut app, &dir, &[("a.glb", 512 * 1024, 256 * 1024)]);
        let first = spawn_request(&mut app, "a.glb", 1);
        let second = spawn_request(&mut app, "a.glb", 2);
        let third = spawn_request(&mut app, "a.glb", 3);
        attach_control(&mut app, false, false, 1);
        app.update();
        for entity in [first, second, third] {
            assert!(
                app.world()
                    .get::<SceneRequest>(entity)
                    .unwrap()
                    .handle
                    .is_none()
            );
        }
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .dispatched_total,
            0
        );
        app.world_mut().despawn(third);
        app.update();
        let first_id = app
            .world()
            .get::<SceneRequest>(first)
            .unwrap()
            .handle
            .as_ref()
            .unwrap()
            .id();
        assert_eq!(
            app.world()
                .get::<SceneRequest>(second)
                .unwrap()
                .handle
                .as_ref()
                .unwrap()
                .id(),
            first_id
        );
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .dispatched_total,
            1
        );
    }

    #[test]
    fn late_subscriber_without_placement_space_does_not_receive_a_shared_handle() {
        let (mut app, dir, _, _) = fixture(true, false);
        write_cost_catalog(&mut app, &dir, &[("a.glb", 768 * 1024, 256 * 1024)]);
        let first = spawn_request(&mut app, "a.glb", 1);
        attach_control(&mut app, false, false, 1);
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(first)
                .unwrap()
                .handle
                .is_some()
        );
        let late = spawn_request(&mut app, "a.glb", 2);
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(late)
                .unwrap()
                .handle
                .is_none()
        );
        assert!(app.world().get::<PendingModel>(late).is_none());
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .dispatched_total,
            1
        );
    }

    #[test]
    fn paused_zero_never_becomes_unlimited_loader_intake() {
        let (mut app, _dir, _, _) = fixture(true, false);
        app.world_mut()
            .resource_mut::<EngineConfig>()
            .max_scene_loads = 0;
        let first = spawn_request(&mut app, "a.glb", 1);
        let second = spawn_request(&mut app, "b.glb", 2);
        attach_control(&mut app, true, false, 0);
        app.update();
        let stats = app.world().resource::<SceneAdmission>().stats();
        assert_eq!(stats.queued_jobs, 2);
        assert_eq!(stats.active_jobs, 0);
        assert_eq!(stats.dispatched_total, 0);
        for entity in [first, second] {
            assert!(
                app.world()
                    .get::<SceneRequest>(entity)
                    .unwrap()
                    .handle
                    .is_none()
            );
        }
        assert!(
            app.world()
                .resource::<AssetServer>()
                .get_path_ids("a.glb")
                .is_empty()
        );
        assert!(
            app.world()
                .resource::<AssetServer>()
                .get_path_ids("b.glb")
                .is_empty()
        );
    }

    #[test]
    fn controlled_finite_cap_overrides_a_legacy_unlimited_configuration() {
        let (mut app, _dir, _, _) = fixture(true, false);
        app.world_mut()
            .resource_mut::<EngineConfig>()
            .max_scene_loads = 0;
        let first = spawn_request(&mut app, "a.glb", 1);
        let second = spawn_request(&mut app, "b.glb", 2);
        attach_control(&mut app, false, false, 0);
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(first)
                .unwrap()
                .handle
                .is_some()
        );
        assert!(
            app.world()
                .get::<SceneRequest>(second)
                .unwrap()
                .handle
                .is_none()
        );
        assert_eq!(app.world().resource::<SceneAdmission>().active_jobs(), 1);
    }

    #[test]
    fn paused_intake_still_polls_adopted_orphan_jobs_until_completion() {
        let (mut app, _dir, gate, _) = fixture(true, false);
        let first = spawn_request(&mut app, "a.glb", 1);
        let second = spawn_request(&mut app, "b.glb", 2);
        app.update();
        assert_eq!(app.world().resource::<SceneAdmission>().active_jobs(), 1);
        attach_control(&mut app, true, false, 0);
        app.world_mut().despawn(first);
        app.update();
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .orphan_active_jobs,
            1
        );
        gate.store(true, Ordering::Release);
        pump_until(&mut app, |world| {
            world.resource::<SceneAdmission>().active_jobs() == 0
        });
        assert!(
            app.world()
                .get::<SceneRequest>(second)
                .unwrap()
                .handle
                .is_none()
        );
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .dispatched_total,
            1
        );
    }

    #[test]
    fn refused_memory_reservations_never_trigger_asset_loads_or_fairness_choices() {
        let (mut app, _dir, _, _) = fixture(true, false);
        let first = spawn_request(&mut app, "a.glb", 1);
        attach_control(&mut app, false, false, 1);
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(first)
                .unwrap()
                .handle
                .is_none()
        );
        assert!(
            app.world()
                .resource::<AssetServer>()
                .get_path_ids("a.glb")
                .is_empty()
        );
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .dispatched_total,
            0
        );
        assert_eq!(
            app.world()
                .resource::<SceneSchedulingState>()
                .dispatch_choices,
            0
        );
    }

    #[test]
    fn paused_collision_service_loads_only_actual_nearby_collision_demand() {
        let (mut app, _dir, _, _) = fixture(true, false);
        app.world_mut()
            .spawn((StreamingCamera, Transform::default()));
        let ordinary = spawn_request(&mut app, "a.glb", 1);
        let protected = spawn_request(&mut app, "b.glb", 2);
        {
            let mut request = app.world_mut().get_mut::<SceneRequest>(protected).unwrap();
            request.collision_candidate = true;
            // Behind the camera, but inside the collision protection distance.
            request.center = DVec3::new(0.0, 0.0, 100.0);
        }
        attach_control(&mut app, true, true, 0);
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(ordinary)
                .unwrap()
                .handle
                .is_none()
        );
        assert!(
            app.world()
                .get::<SceneRequest>(protected)
                .unwrap()
                .handle
                .is_some()
        );
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .dispatched_total,
            1
        );
    }

    #[test]
    fn bounded_reservation_scan_rotates_past_unaffordable_jobs() {
        use shared::streaming_costs::{
            ByteEstimate, ResourceCost, ResourceKind, SceneCost, StreamingCostCatalog,
        };
        let (mut app, dir, _, _) = fixture(true, false);
        let manifest = b"{}";
        std::fs::write(dir.path().join("conversion-manifest.json"), manifest).unwrap();
        let mut catalog = StreamingCostCatalog::empty(format!("{:x}", Sha256::digest(manifest)));
        for (path, bytes) in [("a.glb", 2 * 1024 * 1024), ("b.glb", 1024)] {
            catalog.resources.insert(
                path.into(),
                ResourceCost::new(
                    ResourceKind::SceneGeometry,
                    ByteEstimate::conservative(bytes, 0, "fixture allocation"),
                ),
            );
            catalog.scenes.insert(
                path.into(),
                SceneCost {
                    resource_keys: vec![path.into()],
                    per_placement_collision: ByteEstimate::conservative(
                        0,
                        0,
                        "fixture collision absent",
                    ),
                    per_placement_ecs: ByteEstimate::conservative(1024, 0, "fixture placement"),
                },
            );
        }
        std::fs::write(
            dir.path().join("streaming-costs.json"),
            serde_json::to_vec(&catalog).unwrap(),
        )
        .unwrap();
        let expensive = spawn_request(&mut app, "a.glb", 1);
        let affordable = spawn_request(&mut app, "b.glb", 2);
        attach_control(&mut app, false, false, 1);
        // A zero time allowance still lets one candidate attempt make progress.
        app.world_mut()
            .resource_mut::<StreamingRuntime>()
            .decision
            .as_mut()
            .unwrap()
            .budgets
            .max_admission_micros = 0;
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(expensive)
                .unwrap()
                .handle
                .is_none()
        );
        assert!(
            app.world()
                .get::<SceneRequest>(affordable)
                .unwrap()
                .handle
                .is_none()
        );
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(expensive)
                .unwrap()
                .handle
                .is_none()
        );
        assert!(
            app.world()
                .get::<SceneRequest>(affordable)
                .unwrap()
                .handle
                .is_some()
        );
        assert_eq!(
            app.world()
                .resource::<SceneSchedulingState>()
                .dispatch_choices,
            1
        );
        assert!(
            app.world()
                .resource::<AssetServer>()
                .get_path_ids("a.glb")
                .is_empty()
        );
    }

    #[test]
    fn actual_loader_fanout_and_orphan_loading_keep_unique_cap() {
        let (mut app, _dir, gate, _) = fixture(true, false);
        let first = spawn_request(&mut app, "a.glb", 1);
        let shared = spawn_request(&mut app, "a.glb", 2);
        let next = spawn_request(&mut app, "b.glb", 3);
        app.update();
        let first_id = app
            .world()
            .get::<SceneRequest>(first)
            .unwrap()
            .handle
            .as_ref()
            .unwrap()
            .id();
        assert_eq!(
            app.world()
                .get::<SceneRequest>(shared)
                .unwrap()
                .handle
                .as_ref()
                .unwrap()
                .id(),
            first_id
        );
        assert!(
            app.world()
                .get::<SceneRequest>(next)
                .unwrap()
                .handle
                .is_none()
        );
        app.world_mut().despawn(first);
        app.world_mut().despawn(shared);
        app.update();
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .orphan_active_jobs,
            1
        );
        assert!(
            app.world()
                .get::<SceneRequest>(next)
                .unwrap()
                .handle
                .is_none()
        );
        gate.store(true, Ordering::Release);
        pump_until(&mut app, |world| {
            world.get::<SceneRequest>(next).unwrap().handle.is_some()
        });
        pump_until(&mut app, |world| {
            world.resource::<SceneAdmission>().active_jobs() == 0
        });
    }

    #[test]
    fn retiring_cell_waits_for_revival_before_dispatch() {
        let (mut app, _dir, _, _) = fixture(false, false);
        let entity = spawn_request(&mut app, "a.glb", 1);
        let cell = crate::world::database::CellKey::Exterior {
            worldspace_id: 1,
            grid_x: 0,
            grid_y: 0,
        };
        app.world_mut()
            .get_mut::<SceneRequest>(entity)
            .unwrap()
            .cell = Some(cell);
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(cell, CellStatus::Retiring { root: entity });
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(entity)
                .unwrap()
                .handle
                .is_none()
        );
        assert_eq!(app.world().resource::<SceneAdmission>().active_jobs(), 0);
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .cells
            .insert(cell, CellStatus::Resident { root: entity });
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(entity)
                .unwrap()
                .handle
                .is_some()
        );
    }

    #[test]
    fn stalled_loads_report_once_per_interval_and_restart_after_leaving() {
        let key = |path: &str| SceneKey {
            canonical_path: path.to_owned(),
            build_identity: None,
            content_identity: None,
        };
        let slow = key("slow.glb");
        let origin = Instant::now();
        let at = |secs: u64| origin + Duration::from_secs(secs);
        let mut stalled = StalledLoads::default();
        assert!(
            stalled
                .observe(at(0), std::slice::from_ref(&slow))
                .is_empty()
        );
        assert!(
            stalled
                .observe(at(9), std::slice::from_ref(&slow))
                .is_empty()
        );
        let due = stalled.observe(at(10), std::slice::from_ref(&slow));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, slow);
        assert!(
            stalled
                .observe(at(11), std::slice::from_ref(&slow))
                .is_empty(),
            "a report is throttled to one per interval"
        );
        assert_eq!(
            stalled.observe(at(70), std::slice::from_ref(&slow)).len(),
            1,
            "a still-stalled load reports again after the interval"
        );
        assert!(stalled.observe(at(71), &[]).is_empty());
        assert!(
            stalled
                .observe(at(72), std::slice::from_ref(&slow))
                .is_empty(),
            "a load that left the pass and returned starts a fresh clock"
        );
        assert_eq!(
            stalled.observe(at(82), std::slice::from_ref(&slow)).len(),
            1
        );
    }

    #[test]
    fn settled_admission_still_releases_removed_owners_and_serves_new_demand() {
        let (mut app, _dir, _, _) = fixture(false, false);
        let first = spawn_request(&mut app, "a.glb", 1);
        pump_until(&mut app, |world| {
            world.resource::<SceneAdmission>().stats().completed_total == 1
        });
        app.update(); // Same owners and terminal jobs use the settled path.
        assert_eq!(app.world().resource::<SceneAdmission>().stats().records, 1);
        app.world_mut().despawn(first);
        app.update();
        let stats = app.world().resource::<SceneAdmission>().stats();
        assert_eq!(stats.records, 0);
        assert_eq!(stats.subscribers, 0);
        let replacement = spawn_request(&mut app, "b.glb", 2);
        pump_until(&mut app, |world| {
            world.resource::<SceneAdmission>().stats().completed_total == 2
        });
        assert!(
            app.world()
                .get::<SceneRequest>(replacement)
                .unwrap()
                .handle
                .is_some()
        );
        assert_eq!(
            app.world().resource::<SceneAdmission>().stats().subscribers,
            1
        );
    }

    #[test]
    fn recursive_failure_retry_waits_for_asset_removal_before_repaired_load() {
        let (mut app, _dir, _, broken) = fixture(false, true);
        let first = spawn_request(&mut app, "a.glb", 1);
        pump_until(&mut app, |world| {
            let request = world.get::<SceneRequest>(first).unwrap();
            request.handle.as_ref().is_some_and(|handle| {
                matches!(
                    world.resource::<AssetServer>().get_load_states(handle.id()),
                    Some((
                        LoadState::Loaded,
                        _,
                        RecursiveDependencyLoadState::Failed(_)
                    ))
                )
            })
        });
        app.update(); // Reconcile the terminal failure into admission.
        let old_id = app
            .world()
            .get::<SceneRequest>(first)
            .unwrap()
            .handle
            .as_ref()
            .unwrap()
            .id();
        app.world_mut().despawn(first);
        broken.store(false, Ordering::Release);
        let retry = spawn_request(&mut app, "a.glb", 2);
        app.world_mut()
            .get_mut::<SceneRequest>(retry)
            .unwrap()
            .allow_retry = true;
        app.update();
        assert_eq!(
            app.world()
                .get::<SceneRequest>(retry)
                .unwrap()
                .retry_cleanup,
            Some(old_id)
        );
        assert!(
            app.world()
                .get::<SceneRequest>(retry)
                .unwrap()
                .handle
                .is_none()
        );
        pump_until(&mut app, |world| {
            world.get::<SceneRequest>(retry).unwrap().handle.is_some()
        });
        assert!(
            app.world()
                .resource::<AssetServer>()
                .get_load_states(old_id)
                .is_none()
        );
        pump_until(&mut app, |world| {
            world
                .get::<SceneRequest>(retry)
                .unwrap()
                .handle
                .as_ref()
                .is_some_and(|handle| {
                    world
                        .resource::<AssetServer>()
                        .is_loaded_with_dependencies(handle.id())
                })
        });
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .failed_total,
            1
        );
    }

    #[test]
    fn reference_bounds_stay_absolute_across_negative_grid_and_rebase() {
        let position = WorldPosition::from_creation_units(Vec3::new(-8100.0, -20500.0, 50.0));
        let bound = |origin| {
            let transform = Transform::from_translation(super::super::creation_to_bevy(
                position.relative_to(origin),
            ));
            let bounds = InstanceBounds::transformed(
                Vec3::splat(-10.0),
                Vec3::splat(10.0),
                transform.to_matrix(),
            );
            reference_geometry(position, &transform, Some(bounds))
        };
        assert_eq!(bound(IVec2::ZERO), bound(IVec2::new(-2, -5)));
        assert_eq!(bound(IVec2::ZERO).0, DVec3::new(-8100.0, 50.0, 20500.0));
    }

    #[test]
    fn near_model_queued_after_far_one_is_dispatched_first() {
        let (mut app, dir, gate, _) = fixture(true, false);
        std::fs::write(dir.path().join("c.glb"), []).unwrap();
        app.world_mut()
            .spawn((StreamingCamera, Transform::default()));
        // Hold the sole scene loader slot with an in-flight request.
        let blocker = spawn_request(&mut app, "a.glb", 0);
        app.update();
        assert_eq!(app.world().resource::<SceneAdmission>().active_jobs(), 1);

        // Queue a far model first, then a near model after it while the slot is busy.
        let far = app
            .world_mut()
            .spawn(SceneRequest {
                path: "b.glb".into(),
                cell: None,
                coarse_terrain: false,
                retry_cleanup: None,
                content_identity: None,
                sequence: 1,
                center: DVec3::new(0.0, 0.0, -30_000.0),
                radius: Some(10.0),
                collision_candidate: false,
                handle: None,
                started: Instant::now(),
                allow_retry: false,
            })
            .id();
        let near = app
            .world_mut()
            .spawn(SceneRequest {
                path: "c.glb".into(),
                cell: None,
                coarse_terrain: false,
                retry_cleanup: None,
                content_identity: None,
                sequence: 2,
                center: DVec3::new(0.0, 0.0, -500.0),
                radius: Some(10.0),
                collision_candidate: false,
                handle: None,
                started: Instant::now(),
                allow_retry: false,
            })
            .id();
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(far)
                .unwrap()
                .handle
                .is_none()
        );
        assert!(
            app.world()
                .get::<SceneRequest>(near)
                .unwrap()
                .handle
                .is_none()
        );

        gate.store(true, Ordering::Release);
        app.world_mut().despawn(blocker);
        pump_until(&mut app, |world| {
            world.get::<SceneRequest>(near).unwrap().handle.is_some()
                || world.get::<SceneRequest>(far).unwrap().handle.is_some()
        });
        assert!(
            app.world()
                .get::<SceneRequest>(near)
                .unwrap()
                .handle
                .is_some(),
            "near model queued after far model must be dispatched first"
        );
        assert!(
            app.world()
                .get::<SceneRequest>(far)
                .unwrap()
                .handle
                .is_none(),
            "far model must remain queued while the freed slot serves the near model"
        );
    }

    #[test]
    fn queued_scene_load_dropped_before_dispatch_never_starts_loading() {
        let (mut app, _dir, gate, _) = fixture(true, false);
        let blocker = spawn_request(&mut app, "a.glb", 0);
        app.update();
        assert_eq!(app.world().resource::<SceneAdmission>().active_jobs(), 1);

        let dropped = spawn_request(&mut app, "b.glb", 1);
        app.update();
        assert!(
            app.world()
                .get::<SceneRequest>(dropped)
                .unwrap()
                .handle
                .is_none()
        );
        assert_eq!(
            app.world().resource::<SceneAdmission>().stats().queued_jobs,
            1
        );

        // Unload drops the queued owner before dispatch.
        app.world_mut().despawn(dropped);
        app.update();
        gate.store(true, Ordering::Release);
        pump_until(&mut app, |world| {
            world
                .get::<SceneRequest>(blocker)
                .unwrap()
                .handle
                .as_ref()
                .is_some_and(|handle| {
                    world
                        .resource::<AssetServer>()
                        .is_loaded_with_dependencies(handle.id())
                })
        });
        app.update();
        assert_eq!(
            app.world()
                .resource::<SceneAdmission>()
                .stats()
                .dispatched_total,
            1
        );
        assert!(
            app.world()
                .resource::<AssetServer>()
                .get_path_ids("b.glb")
                .is_empty()
        );
    }

    fn reference_full_scan_order(
        world: &mut World,
        choices_start: u64,
        retries: &BTreeMap<SceneKey, u64>,
        slots: usize,
    ) -> Vec<SceneKey> {
        let prioritize = world.resource::<EngineConfig>().prioritize_streaming;
        let view = if prioritize {
            priority_view(world)
        } else {
            None
        }
        .unwrap_or_else(PriorityView::invalid);
        let mut priorities: BTreeMap<SceneKey, Vec<DemandPriority>> = BTreeMap::new();
        {
            let mut requests = world.query::<(&SceneRequestKey, &SceneRequest)>();
            for (key, request) in requests.iter(world) {
                if request.handle.is_some()
                    || !relevant(request, world.resource::<StreamingWorld>())
                {
                    continue;
                }
                let prio = DemandPriority::new(
                    view,
                    request.center,
                    request.radius,
                    request.collision_candidate,
                    request.sequence,
                )
                .with_coarse_terrain(request.coarse_terrain);
                priorities.entry(key.0.clone()).or_default().push(prio);
            }
        }
        let queued: Vec<_> = world
            .resource::<SceneAdmission>()
            .queued_keys(0)
            .into_iter()
            .filter_map(|key| {
                priority::shared_scene_priority(priorities.remove(&key)?)
                    .map(|priority| (key, priority))
            })
            .collect();
        let mut normal: Vec<_> = (0..queued.len()).collect();
        let mut aged = normal.clone();
        normal.sort_unstable_by(|&left, &right| {
            retries
                .get(&queued[left].0)
                .copied()
                .unwrap_or(0)
                .cmp(&retries.get(&queued[right].0).copied().unwrap_or(0))
                .then_with(|| {
                    if prioritize {
                        queued[left].1.compare(&queued[right].1)
                    } else {
                        left.cmp(&right)
                    }
                })
                .then_with(|| left.cmp(&right))
        });
        aged.sort_unstable_by(|&left, &right| {
            retries
                .get(&queued[left].0)
                .copied()
                .unwrap_or(0)
                .cmp(&retries.get(&queued[right].0).copied().unwrap_or(0))
                .then_with(|| queued[left].1.compare_age(&queued[right].1))
                .then_with(|| left.cmp(&right))
        });
        let mut normal_cursor = 0;
        let mut aged_cursor = 0;
        let mut used = vec![false; queued.len()];
        let mut choices = choices_start;
        let mut out = Vec::new();
        for _ in 0..slots.min(queued.len()) {
            let (order, cursor) = if prioritize
                && choices % priority::AGED_SERVICE_INTERVAL == priority::AGED_SERVICE_INTERVAL - 1
            {
                (&aged, &mut aged_cursor)
            } else {
                (&normal, &mut normal_cursor)
            };
            while *cursor < order.len() && used[order[*cursor]] {
                *cursor += 1;
            }
            if *cursor == order.len() {
                break;
            }
            let index = order[*cursor];
            *cursor += 1;
            used[index] = true;
            out.push(queued[index].0.clone());
            choices = choices.saturating_add(1);
        }
        out
    }

    #[test]
    fn incremental_admission_matches_full_scan_order_across_view_changes() {
        let (mut app, dir, gate, _) = fixture(true, false);
        let names: Vec<String> = (0..18).map(|i| format!("scene_{i:02}.glb")).collect();
        for name in &names {
            std::fs::write(dir.path().join(name), []).unwrap();
        }
        app.world_mut()
            .resource_mut::<EngineConfig>()
            .max_scene_loads = 2;
        app.world_mut().init_resource::<CameraMotionState>();
        app.world_mut().resource_mut::<CameraMotionState>().velocity = DVec3::new(0.0, 0.0, -500.0);
        let cam = app
            .world_mut()
            .spawn((
                StreamingCamera,
                Transform::from_translation(Vec3::new(100.0, 0.0, -100.0)),
                Projection::Perspective(PerspectiveProjection {
                    fov: 60.0_f32.to_radians(),
                    aspect_ratio: 16.0 / 9.0,
                    near: 1.0,
                    far: 100_000.0,
                    ..default()
                }),
            ))
            .id();

        let specs = [
            (
                "scene_00.glb",
                DVec3::new(0.0, 0.0, -9000.0),
                Some(10.0),
                false,
                false,
                1,
            ),
            (
                "scene_01.glb",
                DVec3::new(0.0, 0.0, -1500.0),
                Some(40.0),
                false,
                false,
                2,
            ),
            (
                "scene_02.glb",
                DVec3::new(0.0, 0.0, 200.0),
                Some(15.0),
                true,
                false,
                3,
            ),
            (
                "scene_03.glb",
                DVec3::new(1200.0, 0.0, -1500.0),
                Some(10.0),
                false,
                false,
                4,
            ),
            (
                "scene_04.glb",
                DVec3::new(0.0, 0.0, 2000.0),
                Some(20.0),
                false,
                false,
                5,
            ),
            (
                "scene_05.glb",
                DVec3::new(0.0, 0.0, -16000.0),
                Some(500.0),
                false,
                true,
                6,
            ),
            (
                "scene_06.glb",
                DVec3::new(-50.0, 0.0, -1400.0),
                Some(10.0),
                false,
                false,
                7,
            ),
            (
                "scene_07.glb",
                DVec3::new(50.0, 0.0, -1400.0),
                Some(10.0),
                false,
                false,
                7,
            ),
            (
                "scene_08.glb",
                DVec3::new(0.0, 0.0, -4500.0),
                None,
                false,
                false,
                0,
            ),
            (
                "scene_09.glb",
                DVec3::new(800.0, 0.0, -800.0),
                Some(30.0),
                false,
                false,
                9,
            ),
            (
                "scene_10.glb",
                DVec3::new(-800.0, 0.0, -800.0),
                Some(30.0),
                false,
                false,
                10,
            ),
            (
                "scene_11.glb",
                DVec3::new(0.0, 0.0, -2500.0),
                Some(5.0),
                false,
                false,
                11,
            ),
            // Shared scene key: distant placement plus near placement.
            (
                "scene_12.glb",
                DVec3::new(0.0, 0.0, 30_000.0),
                Some(10.0),
                false,
                false,
                12,
            ),
            (
                "scene_12.glb",
                DVec3::new(0.0, 0.0, -1200.0),
                Some(60.0),
                false,
                false,
                13,
            ),
        ];
        let mut entities = Vec::new();
        for &(path, center, radius, collision, coarse, seq) in &specs {
            let e = app
                .world_mut()
                .spawn(SceneRequest {
                    path: path.into(),
                    cell: None,
                    coarse_terrain: coarse,
                    retry_cleanup: None,
                    content_identity: None,
                    sequence: seq,
                    center,
                    radius,
                    collision_candidate: collision,
                    handle: None,
                    started: Instant::now(),
                    allow_retry: false,
                })
                .id();
            entities.push(e);
        }

        // First run: populate SceneRequestKey and compute reference order before dispatch.
        app.world_mut()
            .resource_mut::<EngineConfig>()
            .max_scene_loads = 0;
        app.world_mut().init_resource::<StreamingRuntime>();
        app.world_mut().resource_mut::<StreamingRuntime>().decision =
            Some(super::super::control::ControllerState::default().tick(
                &super::super::control::ControllerSettings::default(),
                super::super::control::ControllerInput {
                    delta_seconds: 0.05,
                    frame_ms: Some(8.0),
                    gpu_frame_ms: None,
                    streaming_work_ms: 0.5,
                    camera_moving: false,
                    camera_turning: false,
                    camera_discontinuity: false,
                    useful_nearby_ready: false,
                    demand_settled: false,
                    backlog: super::super::control::DownstreamBacklog {
                        ready_placements: 256,
                        ..default()
                    },
                    active_scene_jobs: 0,
                    hard_limits: super::super::control::StageBudgets {
                        max_scene_jobs: 0,
                        ..default()
                    },
                    memory_blocked: false,
                    mandatory_collision_pending: false,
                    loading_phase: false,
                },
            ));
        app.update();
        assert_eq!(app.world().resource::<SceneAdmission>().active_jobs(), 0);

        // Resume intake with cap = 1 and verify incremental dispatch order matches full scan step by step.
        app.world_mut().resource_mut::<StreamingRuntime>().decision = None;
        app.world_mut()
            .resource_mut::<EngineConfig>()
            .max_scene_loads = 1;
        for step in 0..12 {
            if step == 3 {
                // Cross a cell boundary to force full reprioritization, plus add and despawn.
                app.world_mut()
                    .get_mut::<Transform>(cam)
                    .unwrap()
                    .translation = Vec3::new(5000.0, 0.0, -5000.0);
                app.world_mut().despawn(entities[10]);
                app.world_mut().spawn(SceneRequest {
                    path: "scene_15.glb".into(),
                    cell: None,
                    coarse_terrain: false,
                    retry_cleanup: None,
                    content_identity: None,
                    sequence: 20,
                    center: DVec3::new(5000.0, 0.0, -5300.0),
                    radius: Some(80.0),
                    collision_candidate: false,
                    handle: None,
                    started: Instant::now(),
                    allow_retry: false,
                });
                // Sync the newly spawned key under paused intake so full-scan reference sees it too.
                app.world_mut()
                    .resource_mut::<EngineConfig>()
                    .max_scene_loads = 0;
                app.world_mut().resource_mut::<StreamingRuntime>().decision =
                    Some(super::super::control::ControllerState::default().tick(
                        &super::super::control::ControllerSettings::default(),
                        super::super::control::ControllerInput {
                            delta_seconds: 0.05,
                            frame_ms: Some(8.0),
                            gpu_frame_ms: None,
                            streaming_work_ms: 0.5,
                            camera_moving: false,
                            camera_turning: false,
                            camera_discontinuity: false,
                            useful_nearby_ready: false,
                            demand_settled: false,
                            backlog: super::super::control::DownstreamBacklog {
                                ready_placements: 256,
                                ..default()
                            },
                            active_scene_jobs: 0,
                            hard_limits: super::super::control::StageBudgets {
                                max_scene_jobs: 0,
                                ..default()
                            },
                            memory_blocked: false,
                            mandatory_collision_pending: false,
                            loading_phase: false,
                        },
                    ));
                app.update();
                app.world_mut().resource_mut::<StreamingRuntime>().decision = None;
                app.world_mut()
                    .resource_mut::<EngineConfig>()
                    .max_scene_loads = 1;
            }
            if step == 6 {
                // Rotate heading beyond threshold (> 5 deg).
                app.world_mut().get_mut::<Transform>(cam).unwrap().rotation =
                    Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
            }
            let choices_before = app
                .world()
                .resource::<SceneSchedulingState>()
                .dispatch_choices;
            let retries_before = app
                .world()
                .resource::<SceneSchedulingState>()
                .reservation_retries
                .clone();
            let expected =
                reference_full_scan_order(app.world_mut(), choices_before, &retries_before, 1);
            assert!(app.world().resource::<SceneAdmission>().jobs().is_empty());
            app.update();
            let dispatched_now: Vec<SceneKey> = app
                .world()
                .resource::<SceneAdmission>()
                .jobs()
                .into_iter()
                .map(|(k, _)| k)
                .collect();
            assert_eq!(
                dispatched_now, expected,
                "step {step} (choices={choices_before}) dispatched order mismatch"
            );
            gate.store(true, Ordering::Release);
            pump_until(&mut app, |world| {
                world.resource::<SceneAdmission>().active_jobs() == 0
            });
            gate.store(false, Ordering::Release);
        }
    }

    #[test]
    fn incremental_admission_bounds_work_with_thousands_of_pending_requests() {
        let (mut app, dir, _gate, _) = fixture(true, false);
        app.world_mut()
            .resource_mut::<EngineConfig>()
            .max_scene_loads = 8;
        let cam = app
            .world_mut()
            .spawn((
                StreamingCamera,
                Transform::from_translation(Vec3::new(1000.0, 0.0, -1000.0)),
            ))
            .id();
        // Spawn 4,000 pending requests across 2,000 unique SceneKeys.
        for i in 0..4000u64 {
            let path = format!("pending_{:04}.glb", i % 2000);
            if i < 2000 {
                std::fs::write(dir.path().join(&path), []).unwrap();
            }
            app.world_mut().spawn(SceneRequest {
                path,
                cell: None,
                coarse_terrain: false,
                retry_cleanup: None,
                content_identity: None,
                sequence: i,
                center: DVec3::new((i % 200) as f64 * 100.0, 0.0, -((i / 200) as f64) * 100.0),
                radius: Some(10.0),
                collision_candidate: false,
                handle: None,
                started: Instant::now(),
                allow_retry: false,
            });
        }
        app.update();
        assert_eq!(app.world().resource::<SceneAdmission>().active_jobs(), 8);
        assert_eq!(
            app.world()
                .resource::<SceneSchedulingState>()
                .reprioritization_count,
            1
        );

        // Steady frames and sub-threshold camera motion must not reprioritize or rescan all 4,000 requests.
        // Frame 0 after dispatch only sees the 16 fanned-out subscribers whose handle transitioned Some.
        let steady_started = Instant::now();
        for frame in 0..20u32 {
            let mut tx = app.world_mut().get_mut::<Transform>(cam).unwrap();
            tx.translation.x = 1000.0 + (frame as f32) * 20.0; // within cell [0, 4096)
            tx.rotation = Quat::from_rotation_y((frame as f32) * 0.002); // < 5 deg total
            app.update();
            let expected_max_deltas = if frame == 0 { 16 } else { 0 };
            assert!(
                app.world()
                    .resource::<SceneSchedulingState>()
                    .last_synced_deltas
                    <= expected_max_deltas,
                "frame {frame} synced {} deltas (expected <= {expected_max_deltas})",
                app.world()
                    .resource::<SceneSchedulingState>()
                    .last_synced_deltas
            );
        }
        let steady_elapsed = steady_started.elapsed();
        assert_eq!(
            app.world()
                .resource::<SceneSchedulingState>()
                .reprioritization_count,
            1,
            "sub-threshold motion must not trigger full reprioritization"
        );
        assert!(
            steady_elapsed < Duration::from_millis(250),
            "20 steady frames with 4,000 pending requests took {steady_elapsed:?}"
        );

        // Crossing a cell boundary triggers reprioritization.
        app.world_mut()
            .get_mut::<Transform>(cam)
            .unwrap()
            .translation
            .x = 5000.0;
        app.update();
        assert_eq!(
            app.world()
                .resource::<SceneSchedulingState>()
                .reprioritization_count,
            2
        );

        // Turning beyond the heading threshold triggers reprioritization.
        app.world_mut().get_mut::<Transform>(cam).unwrap().rotation =
            Quat::from_rotation_y(20.0_f32.to_radians());
        app.update();
        assert_eq!(
            app.world()
                .resource::<SceneSchedulingState>()
                .reprioritization_count,
            3
        );
    }
}
