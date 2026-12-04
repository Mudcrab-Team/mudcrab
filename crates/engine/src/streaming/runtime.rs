//! Admission, downstream pacing and retained byte estimates for one immutable pack.
//! Reservations are estimates; process pressure is an independent backstop.

use super::{
    CellStatus, PendingAssetProfile, PendingModel, StreamingMetrics, StreamingWorld,
    admission::{SceneAdmission, SceneKey},
    control::{
        ControllerDecision, ControllerInput, ControllerSettings, ControllerState,
        DownstreamBacklog, StageBudgets,
    },
    requests::{self, SceneRequest, SceneRequestKey},
    reservations::{MemoryLedger, ResourceReservation},
};
use crate::nif_depth::NifDepthMaterial;
use crate::skin_material::{SkyrimSkinDepthMaterial, SkyrimSkinMaterial};
use crate::{
    config::EngineConfig,
    profiling::ProfilingState,
    render::{TerrainMaterial, WaterMaterial},
    streaming_preparation::{
        PreparationDemand, PreparationKey, StreamingPreparationBridge, scene_demand,
        scene_dependencies_available,
    },
    world::{
        components::CELL_SIZE,
        database::{CellKey, DatabaseResponse, WorldDatabase},
    },
};
use bevy::{
    asset::{AssetId, LoadState},
    diagnostic::{DiagnosticsStore, SystemInfo, SystemInformationDiagnosticsPlugin},
    math::DVec3,
    prelude::*,
    render::render_asset::RenderAssetBytesPerFrame,
    tasks::{IoTaskPool, TaskPoolBuilder},
    world_serialization::WorldAsset,
};
use crossbeam_channel as mpsc;
use serde::Serialize;
use sha2::{Digest, Sha256};
use shared::streaming_costs::{
    ByteEstimate, EstimateQuality, ResolvedSceneCost, ResourceCost, ResourceKind,
    STREAMING_COST_FILE_NAME, StreamingCostCatalog, canonical_resource_key,
};
use std::{
    any::TypeId,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::Path,
};

const MIB: u64 = 1024 * 1024;
const UNKNOWN_BYTES: u64 = 64 * MIB;
/// Mudcrab tuning: 4 KiB per-placement Rapier Fixed RigidBody + Collider handle overhead when the
/// collision shape itself is shared once per unique model via `StaticCollisionCache` (choice:
/// conservatively covers per-instance body/collider bookkeeping instead of duplicating full shapes).
const SHARED_COLLISION_INSTANCE_BYTES: u64 = 4096;
/// Mudcrab tuning: 64 KiB minimum shared render-proxy collision bound for catalogued scenes lacking
/// authored collision metadata (choice: prevents undercharging tiny meshes while replacing the
/// 64 MiB `UNKNOWN_BYTES` per-placement fallback across 7,931 un-authored pack scenes).
const MIN_RENDER_PROXY_COLLISION_BYTES: u64 = 64 * 1024;
const COST_INSPECTION_WORKERS: usize = 8;
const COST_INSPECTION_BATCH_SIZE: usize = 128;
const COST_INSPECTION_MAX_WARNINGS: usize = 5;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct RuntimeSnapshot {
    pub frame: u64,
    pub control: ControllerDecision,
    pub backlog: DownstreamBacklog,
    pub resident_reserved_bytes: u64,
    pub transient_reserved_bytes: u64,
    pub orphan_reserved_bytes: u64,
    pub memory_limit_bytes: Option<u64>,
    pub memory_denied_total: u64,
    /// Admission denials since the preceding control update, not queued scenes.
    pub memory_denied_since_last_update: u64,
    /// Physical pressure or a reservation denial in the preceding interval.
    pub memory_blocked: bool,
    pub physical_memory_blocked: bool,
    pub unobserved_scene_dependencies: usize,
    pub unknown_scene_estimates: usize,
    pub cost_inspection_failures: u64,
    pub catalog_loaded: bool,
    pub process_rss_bytes: Option<u64>,
    pub system_free_estimate_bytes: Option<u64>,
    pub pressure_sample_fresh: bool,
    pub gpu_observation_available: bool,
}

#[derive(Clone)]
enum CostInspectionTarget {
    Texture,
    EmbeddedGlb(ByteEstimate),
}

struct CostInspectionBatch {
    adjusted: Vec<(String, ResourceCost)>,
    failures: u64,
    first_errors: Vec<(String, String)>,
}

struct SceneReservation {
    owner: String,
    canonical_path: String,
    resources: Vec<String>,
    cost: ResolvedSceneCost,
    shared_collision: Option<ByteEstimate>,
    id: Option<AssetId<WorldAsset>>,
    dependencies_cached: bool,
    prepared: bool,
}

struct AdjustedSceneCost {
    cost: ResolvedSceneCost,
    shared_collision: Option<ByteEstimate>,
}

struct CellReservation {
    owner: String,
    resource: String,
    root: Option<Entity>,
    dependencies_cached: bool,
}

struct ResourceWatch {
    demand: PreparationDemand,
    root_scene: Option<AssetId<WorldAsset>>,
    root_entity: Option<Entity>,
    texture_path: Option<String>,
    collision_path: Option<String>,
    orphaned_frame: Option<u64>,
    /// A loaded source scene had dependencies that we could not inspect.
    /// Keep its charge even after the root disappears; empty IDs prove nothing.
    unobserved_scenes: HashSet<AssetId<WorldAsset>>,
}

#[derive(Resource)]
pub(crate) struct StreamingRuntime {
    enabled: bool,
    pub decision: Option<ControllerDecision>,
    pub snapshot: Option<RuntimeSnapshot>,
    controller: ControllerState,
    settings: ControllerSettings,
    catalog: StreamingCostCatalog,
    catalog_loaded: bool,
    adjusted_resources: HashMap<String, ResourceCost>,
    cost_inspection_rx: Option<mpsc::Receiver<CostInspectionBatch>>,
    cost_inspection_failures: u64,
    cost_inspection_warned: usize,
    pack_identity: String,
    ledger: MemoryLedger,
    scenes: BTreeMap<SceneKey, SceneReservation>,
    cells: HashMap<CellKey, CellReservation>,
    placements: HashMap<Entity, String>,
    watches: BTreeMap<String, ResourceWatch>,
    prepared_resources: HashSet<String>,
    next_resource: u64,
    frame: u64,
    previous_camera: Option<(DVec3, DVec3, u32)>,
    /// Commit window from `collect_cells` through `finish_streaming_commit_budget`. It already
    /// contains the readiness scan, so it must not be added to `previous_validation_ms`.
    pub previous_commit_ms: f64,
    /// Scene spawn batch, measured outside the commit window.
    pub previous_spawn_ms: f64,
    /// Readiness scan diagnostic, a subset of `previous_commit_ms`. Not an additive input.
    pub previous_validation_ms: f64,
    pressure_blocked: bool,
    previous_denied_total: u64,
    memory_limit: Option<u64>,
    pub deferred_responses: VecDeque<DatabaseResponse>,
}

impl FromWorld for StreamingRuntime {
    fn from_world(world: &mut World) -> Self {
        let config = world.resource::<EngineConfig>();
        let enabled = config.streaming_controls_enabled();
        let manifest = enabled
            .then(|| std::fs::read(config.assets_dir.join("conversion-manifest.json")).ok())
            .flatten();
        let fingerprint = manifest
            .map(|bytes| format!("{:x}", Sha256::digest(bytes)))
            .unwrap_or_default();
        let path = config
            .streaming_costs
            .clone()
            .unwrap_or_else(|| config.assets_dir.join(STREAMING_COST_FILE_NAME));
        let loaded = enabled.then(|| StreamingCostCatalog::load(&path, &fingerprint));
        let catalog_loaded = loaded.as_ref().is_some_and(|result| result.is_ok());
        let catalog = match loaded {
            Some(Ok(catalog)) => catalog,
            Some(Err(error)) => {
                warn!(path = %path.display(), %error, unknown_resident_bytes = UNKNOWN_BYTES,
                    unknown_transient_bytes = UNKNOWN_BYTES,
                    "Streaming cost metadata unavailable; conservative reservations can leave required scenery queued indefinitely. Reconvert the pack or generate a sidecar with streaming-costs --assets <pack> --output <new-file-outside-pack> and pass --streaming-costs <new-file-outside-pack>");
                StreamingCostCatalog::empty(fingerprint.clone())
            }
            None => StreamingCostCatalog::empty(fingerprint.clone()),
        };
        let hard = configured_budgets(config);
        let limit = config.streaming_backlog_limit();
        let mut settings = ControllerSettings {
            adaptive: config.adaptive_streaming,
            fixed: hard,
            target_frame_ms: config.streaming_frame_ms,
            ..default()
        };
        if limit != 0 {
            settings.high_watermarks.ready_placements = limit;
            settings.high_watermarks.spawned_instances = limit;
            settings.high_watermarks.collider_jobs = limit;
            settings.high_watermarks.gpu_assets = limit.saturating_mul(4);
            settings.low_watermarks.ready_placements = limit / 4;
            settings.low_watermarks.spawned_instances = limit / 4;
            settings.low_watermarks.collider_jobs = limit / 4;
            settings.low_watermarks.gpu_assets = limit;
        } else {
            settings.high_watermarks = default();
            settings.low_watermarks = default();
        }
        let cost_inspection_rx = if enabled && catalog_loaded {
            spawn_background_cost_inspection(&config.assets_dir, &catalog)
        } else {
            None
        };
        Self {
            enabled,
            decision: None,
            snapshot: None,
            controller: default(),
            settings,
            catalog,
            catalog_loaded,
            adjusted_resources: default(),
            cost_inspection_rx,
            cost_inspection_failures: 0,
            cost_inspection_warned: 0,
            pack_identity: format!("{}#{fingerprint}", config.assets_dir.display()),
            ledger: default(),
            scenes: default(),
            cells: default(),
            placements: default(),
            watches: default(),
            prepared_resources: default(),
            next_resource: 0,
            frame: 0,
            previous_camera: None,
            previous_commit_ms: 0.0,
            previous_spawn_ms: 0.0,
            previous_validation_ms: 0.0,
            pressure_blocked: false,
            previous_denied_total: 0,
            memory_limit: automatic_memory_limit(config, world),
            deferred_responses: default(),
        }
    }
}

fn configured_budgets(config: &EngineConfig) -> StageBudgets {
    // Adaptive ceilings are finite even where the old fixed option meant unlimited.
    StageBudgets {
        max_scene_jobs: if config.max_scene_loads == 0 {
            128
        } else {
            config.max_scene_loads
        },
        max_model_activations: if config.max_model_spawns_per_frame == 0 {
            128
        } else {
            config.max_model_spawns_per_frame
        },
        max_cell_commits: config.max_cell_commits_per_frame.max(1),
        max_upload_bytes_per_frame: config
            .max_upload_bytes_per_frame()
            .map_or(32 * MIB, |bytes| bytes as u64),
        max_commit_micros: config.max_commit_micros_per_frame,
        ..default()
    }
}

fn physical_memory_bytes(world: &World) -> Option<u64> {
    world
        .get_resource::<SystemInfo>()
        .and_then(|info| info.memory.strip_suffix(" GiB")?.parse::<f64>().ok())
        .filter(|gib| gib.is_finite() && *gib > 0.0)
        .map(|gib| (gib * 1024.0 * 1024.0 * 1024.0) as u64)
}

fn automatic_memory_limit(config: &EngineConfig, world: &World) -> Option<u64> {
    if !config.adaptive_streaming || config.streaming_memory_mib != 0 {
        return config.memory_budget_bytes();
    }
    physical_memory_bytes(world)
        .map(|physical| {
            (physical / 2)
                .min(16 * 1024 * MIB)
                .min(physical.saturating_sub(config.streaming_headroom_bytes()))
                .max(1)
        })
        .or_else(|| config.memory_budget_bytes())
}

impl StreamingRuntime {
    #[cfg(test)]
    pub(super) fn release_placement_for_test(&mut self, entity: Entity) {
        if let Some(owner) = self.placements.remove(&entity) {
            self.abandon(&owner);
            let resource = format!("placement:{}", entity.to_bits());
            let _ = self.ledger.confirm_absent(&resource);
            self.watches.remove(&resource);
            self.prepared_resources.remove(&resource);
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn ledger_peak_bytes(&self) -> u64 {
        self.ledger.totals().peak_bytes().unwrap_or(u64::MAX)
    }

    pub(super) fn pressure_blocked(&self) -> bool {
        self.pressure_blocked
    }

    fn add_watch(
        &mut self,
        resource: String,
        root_scene: Option<AssetId<WorldAsset>>,
        root_entity: Option<Entity>,
        texture_path: Option<String>,
    ) {
        self.add_watch_with_collision(resource, root_scene, root_entity, texture_path, None);
    }

    fn add_watch_with_collision(
        &mut self,
        resource: String,
        root_scene: Option<AssetId<WorldAsset>>,
        root_entity: Option<Entity>,
        texture_path: Option<String>,
        collision_path: Option<String>,
    ) {
        if let Some(watch) = self.watches.get_mut(&resource) {
            watch.orphaned_frame = None;
            if root_scene.is_some() {
                watch.root_scene = root_scene;
            }
            if collision_path.is_some() {
                watch.collision_path = collision_path;
            }
            return;
        }
        self.next_resource = self.next_resource.saturating_add(1);
        self.watches.insert(
            resource,
            ResourceWatch {
                demand: PreparationDemand {
                    key: PreparationKey::Resource(self.next_resource),
                    meshes: vec![],
                    images: vec![],
                    materials: vec![],
                },
                root_scene,
                root_entity,
                texture_path,
                collision_path,
                orphaned_frame: None,
                unobserved_scenes: HashSet::new(),
            },
        );
    }

    fn resource_key(&self, path: &str, content: Option<&str>) -> String {
        format!("{}|{path}|{}", self.pack_identity, content.unwrap_or(""))
    }

    fn collision_resource_key(&self, canonical_path: &str) -> String {
        self.resource_key(&format!("collision:{canonical_path}"), None)
    }

    /// Return the in-memory catalog resource entry, preferring any completed background KTX2
    /// correction without performing synchronous I/O on the main thread.
    fn resolve_catalog_resource(&self, canonical_key: &str) -> Option<ResourceCost> {
        self.adjusted_resources
            .get(canonical_key)
            .or_else(|| self.catalog.resources.get(canonical_key))
            .cloned()
    }

    fn poll_cost_corrections(&mut self) {
        let Some(rx) = self.cost_inspection_rx.take() else {
            return;
        };
        let mut disconnected = false;
        let mut drained = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(batch) => drained.push(batch),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if !disconnected {
            self.cost_inspection_rx = Some(rx);
        }
        for batch in drained {
            self.cost_inspection_failures =
                self.cost_inspection_failures.saturating_add(batch.failures);
            for (path, error) in batch.first_errors {
                if self.cost_inspection_warned < COST_INSPECTION_MAX_WARNINGS {
                    self.cost_inspection_warned += 1;
                    warn!(
                        path = %path,
                        %error,
                        total_failures = self.cost_inspection_failures,
                        "streaming cost header inspection failed; retaining catalog estimate"
                    );
                }
            }
            for (key, cost) in batch.adjusted {
                let estimate = cost.estimate().with_fallback(UNKNOWN_BYTES);
                let ledger_key = self.resource_key(&key, None);
                self.ledger.adjust_resource_cost(
                    &ledger_key,
                    estimate.resident_bytes,
                    estimate.peak_transient_bytes,
                );
                if cost.kind == ResourceKind::SceneGeometry {
                    let pack_identity = self.pack_identity.clone();
                    for (scene_key, scene) in &mut self.scenes {
                        if scene_key.canonical_path == key {
                            if let Some(entry) = scene.cost.resources.get_mut(&key) {
                                *entry = cost.clone();
                            }
                            if let Some(content) = scene_key.content_identity.as_deref() {
                                let full_key = format!("{pack_identity}|{key}|{content}");
                                self.ledger.adjust_resource_cost(
                                    &full_key,
                                    estimate.resident_bytes,
                                    estimate.peak_transient_bytes,
                                );
                            }
                        }
                    }
                }
                self.adjusted_resources.insert(key, cost);
            }
        }
    }

    fn resolve_scene_cost(&self, path: &str) -> color_eyre::Result<(String, AdjustedSceneCost)> {
        let key = canonical_resource_key(path)?;
        let Some(scene_cost) = self.catalog.scenes.get(&key).cloned() else {
            let fallback = self.catalog.resolve_scene(path, UNKNOWN_BYTES)?;
            return Ok((
                key,
                AdjustedSceneCost {
                    cost: fallback,
                    shared_collision: None,
                },
            ));
        };
        let mut resources = BTreeMap::new();
        let mut used_unknown_fallback = false;
        for resource_key in &scene_cost.resource_keys {
            let original = self
                .resolve_catalog_resource(resource_key)
                .unwrap_or_else(|| {
                    ResourceCost::new(
                        ResourceKind::SceneGeometry,
                        ByteEstimate::unknown("Scene resource metadata is absent"),
                    )
                });
            used_unknown_fallback |= original.quality == EstimateQuality::Unknown;
            let resolved = ResourceCost::new(
                original.kind,
                original.estimate().with_fallback(UNKNOWN_BYTES),
            );
            color_eyre::eyre::ensure!(
                resolved
                    .resident_bytes
                    .checked_add(resolved.peak_transient_bytes)
                    .is_some(),
                "resolved resource cost overflows for {resource_key}"
            );
            resources.insert(resource_key.clone(), resolved);
        }
        used_unknown_fallback |= scene_cost.per_placement_ecs.quality == EstimateQuality::Unknown;
        let ecs = scene_cost.per_placement_ecs.with_fallback(UNKNOWN_BYTES);
        let adjust_collision = self.catalog_loaded
            || scene_cost.per_placement_collision.notes.iter().any(|note| {
                note.contains("Per-placement collision")
                    || note.contains("No authored collision metadata")
            });
        let (per_placement_collision, shared_collision) = if adjust_collision {
            match scene_cost.per_placement_collision.quality {
                EstimateQuality::Conservative => {
                    if scene_cost.per_placement_collision.resident_bytes == 0
                        && scene_cost.per_placement_collision.peak_transient_bytes == 0
                    {
                        (
                            ByteEstimate::conservative(0, 0, "Authored empty collision"),
                            None,
                        )
                    } else {
                        (
                            ByteEstimate::conservative(
                                SHARED_COLLISION_INSTANCE_BYTES,
                                SHARED_COLLISION_INSTANCE_BYTES,
                                "Per-placement collider instance overhead; shape is shared via StaticCollisionCache",
                            ),
                            Some(scene_cost.per_placement_collision),
                        )
                    }
                }
                EstimateQuality::Unknown => {
                    // Scenes without authored collision metadata use a render-mesh proxy cached
                    // once per model in StaticCollisionCache rather than 64 MiB per placement.
                    let geometry_resident = resources
                        .get(&key)
                        .map_or(MIN_RENDER_PROXY_COLLISION_BYTES, |res| res.resident_bytes)
                        .max(MIN_RENDER_PROXY_COLLISION_BYTES);
                    (
                        ByteEstimate::conservative(
                            SHARED_COLLISION_INSTANCE_BYTES,
                            SHARED_COLLISION_INSTANCE_BYTES,
                            "Per-placement render-proxy collider instance overhead",
                        ),
                        Some(ByteEstimate::conservative(
                            geometry_resident,
                            geometry_resident,
                            "Render-mesh proxy collision bounded by scene geometry and shared via StaticCollisionCache",
                        )),
                    )
                }
            }
        } else {
            used_unknown_fallback |=
                scene_cost.per_placement_collision.quality == EstimateQuality::Unknown;
            (
                scene_cost
                    .per_placement_collision
                    .with_fallback(UNKNOWN_BYTES),
                None,
            )
        };
        Ok((
            key,
            AdjustedSceneCost {
                cost: ResolvedSceneCost {
                    resources,
                    per_placement_collision,
                    per_placement_ecs: ecs,
                    used_unknown_fallback,
                },
                shared_collision,
            },
        ))
    }

    pub fn reserve_scene(&mut self, key: &SceneKey) -> bool {
        if self.scenes.contains_key(key) {
            return true;
        }
        self.reserve_scene_with_placements(key, &[])
    }

    pub fn reserve_scene_with_placements(
        &mut self,
        key: &SceneKey,
        placements: &[(Entity, bool)],
    ) -> bool {
        if !self.enabled {
            return true;
        }
        if let Some(scene) = self.scenes.get(key) {
            // A queued retry must first retire the previous loader generation.
            // Reusing its bytes for a new ID would undercount overlapping GPU data.
            return scene.id.is_none();
        }
        if self.pressure_blocked {
            return false;
        }
        let Ok((
            canonical_path,
            AdjustedSceneCost {
                cost,
                shared_collision,
            },
        )) = self.resolve_scene_cost(&key.canonical_path)
        else {
            return false;
        };
        let owner = format!("scene:{key:?}");
        let mut bundle = vec![];
        let mut keys = vec![];
        for (path, cost) in &cost.resources {
            let content = (cost.kind == ResourceKind::SceneGeometry)
                .then_some(key.content_identity.as_deref())
                .flatten();
            let resource = self.resource_key(path, content);
            // A disposed loader may create a new GPU generation while the old
            // one is still retiring. Wait rather than charging both copies once.
            if self.ledger.contains_resource(&resource)
                && !self.ledger.resource_has_owners(&resource)
            {
                return false;
            }
            bundle.push(ResourceReservation {
                key: resource.clone(),
                resident_bytes: cost.resident_bytes,
                transient_bytes: cost.peak_transient_bytes,
            });
            keys.push(resource);
        }
        let shared_collision_res = shared_collision.as_ref().map(|col| ResourceReservation {
            key: self.collision_resource_key(&canonical_path),
            resident_bytes: col.resident_bytes,
            transient_bytes: col.peak_transient_bytes,
        });
        let mut any_collision_placement = false;
        let mut planned = vec![];
        for &(entity, collision) in placements {
            if self.placements.contains_key(&entity) {
                continue;
            }
            let resource = format!("placement:{}", entity.to_bits());
            let placement_col = if collision {
                cost.per_placement_collision.clone()
            } else {
                ByteEstimate::conservative(0, 0, "Collision disabled")
            };
            let Some(resident_bytes) = cost
                .per_placement_ecs
                .resident_bytes
                .checked_add(placement_col.resident_bytes)
            else {
                return false;
            };
            let Some(transient_bytes) = cost
                .per_placement_ecs
                .peak_transient_bytes
                .checked_add(placement_col.peak_transient_bytes)
            else {
                return false;
            };
            let reservation = ResourceReservation {
                key: resource.clone(),
                resident_bytes,
                transient_bytes,
            };
            bundle.push(reservation.clone());
            if collision && let Some(shared_res) = &shared_collision_res {
                if !any_collision_placement {
                    bundle.push(shared_res.clone());
                }
                any_collision_placement = true;
            }
            planned.push((entity, resource, collision, reservation));
        }
        // Reserve the whole pipeline before loading. Otherwise decode could fill
        // the limit and leave no space to instantiate the work needed to drain it.
        if !self
            .ledger
            .reserve(owner.clone(), bundle, self.memory_limit.unwrap_or(0))
        {
            return false;
        }
        for ((path, cost), resource) in cost.resources.iter().zip(&keys) {
            self.add_watch(
                resource.clone(),
                None,
                None,
                (cost.kind == ResourceKind::Texture).then(|| path.clone()),
            );
        }
        if any_collision_placement && let Some(shared_res) = &shared_collision_res {
            self.add_watch_with_collision(
                shared_res.key.clone(),
                None,
                None,
                None,
                Some(canonical_path.clone()),
            );
        }
        for (entity, placement_owner, collision, reservation) in planned {
            // The first transaction already fitted these exact resources. Move
            // each claim to its actual placement without changing charged bytes.
            let mut placement_bundle = vec![reservation];
            if collision && let Some(shared_res) = &shared_collision_res {
                placement_bundle.push(shared_res.clone());
            }
            let accepted = self
                .ledger
                .reserve(placement_owner.clone(), placement_bundle, 0);
            debug_assert!(accepted);
            self.ledger.detach_resource(&owner, &placement_owner);
            self.add_watch(placement_owner.clone(), None, Some(entity), None);
            self.placements.insert(entity, placement_owner);
        }
        if any_collision_placement && let Some(shared_res) = &shared_collision_res {
            self.ledger.detach_resource(&owner, &shared_res.key);
        }
        self.scenes.insert(
            key.clone(),
            SceneReservation {
                owner,
                canonical_path,
                resources: keys,
                cost,
                shared_collision,
                id: None,
                dependencies_cached: false,
                prepared: false,
            },
        );
        true
    }

    pub fn bind_scene(&mut self, key: &SceneKey, id: AssetId<WorldAsset>) {
        if let Some(scene) = self.scenes.get_mut(key) {
            if scene.id.is_some_and(|previous| previous != id) {
                scene.dependencies_cached = false;
                scene.prepared = false;
                for resource in &scene.resources {
                    if let Some(watch) = self.watches.get_mut(resource)
                        && watch.texture_path.is_none()
                    {
                        watch.demand.meshes.clear();
                        watch.demand.images.clear();
                        watch.demand.materials.clear();
                    }
                    self.prepared_resources.remove(resource);
                }
            }
            scene.id = Some(id);
            for resource in &scene.resources {
                if let Some(watch) = self.watches.get_mut(resource)
                    && watch.texture_path.is_none()
                {
                    watch.root_scene = Some(id);
                }
            }
        }
    }

    /// Already-live work must be counted even if it exceeds the admission limit.
    pub fn adopt_scene(&mut self, key: &SceneKey, id: AssetId<WorldAsset>) {
        if !self.scenes.contains_key(key) {
            let limit = self.memory_limit.take();
            let blocked = self.pressure_blocked;
            self.pressure_blocked = false;
            self.reserve_scene(key);
            self.memory_limit = limit;
            self.pressure_blocked = blocked;
        }
        self.bind_scene(key, id);
    }

    fn reserve_placement_bundle(
        &mut self,
        entity: Entity,
        ecs: &ByteEstimate,
        per_placement_collision: &ByteEstimate,
        shared_collision: Option<(&str, &ByteEstimate)>,
    ) -> bool {
        let owner = format!("placement:{}", entity.to_bits());
        let Some(resident_bytes) = ecs
            .resident_bytes
            .checked_add(per_placement_collision.resident_bytes)
        else {
            return false;
        };
        let Some(transient_bytes) = ecs
            .peak_transient_bytes
            .checked_add(per_placement_collision.peak_transient_bytes)
        else {
            return false;
        };
        let mut bundle = vec![ResourceReservation {
            key: owner.clone(),
            resident_bytes,
            transient_bytes,
        }];
        let shared_key = shared_collision.map(|(canonical_path, col)| {
            let key = self.collision_resource_key(canonical_path);
            bundle.push(ResourceReservation {
                key: key.clone(),
                resident_bytes: col.resident_bytes,
                transient_bytes: col.peak_transient_bytes,
            });
            key
        });
        if !self
            .ledger
            .reserve(owner.clone(), bundle, self.memory_limit.unwrap_or(0))
        {
            return false;
        }
        self.add_watch(owner.clone(), None, Some(entity), None);
        if let (Some(shared_key), Some((canonical_path, _))) = (shared_key, shared_collision) {
            self.add_watch_with_collision(
                shared_key,
                None,
                None,
                None,
                Some(canonical_path.to_owned()),
            );
        }
        self.placements.insert(entity, owner);
        true
    }

    pub(super) fn reserve_placement(
        &mut self,
        entity: Entity,
        request: Option<&SceneRequest>,
        collision: bool,
    ) -> bool {
        if !self.enabled || self.placements.contains_key(&entity) {
            return true;
        }
        if self.pressure_blocked {
            return false;
        }
        let scene = request.and_then(|request| {
            self.scenes
                .values()
                .find(|scene| scene.id == request.handle.as_ref().map(Handle::id))
        });
        let ecs = scene.map_or_else(
            || self.catalog.generated.model_placement.clone(),
            |scene| scene.cost.per_placement_ecs.clone(),
        );
        let per_placement_collision = if collision {
            scene.map_or_else(
                || {
                    ByteEstimate::unknown("Missing placement collision estimate")
                        .with_fallback(UNKNOWN_BYTES)
                },
                |scene| scene.cost.per_placement_collision.clone(),
            )
        } else {
            ByteEstimate::conservative(0, 0, "Collision disabled")
        };
        let shared = if collision {
            scene.and_then(|scene| {
                scene
                    .shared_collision
                    .as_ref()
                    .map(|col| (scene.canonical_path.clone(), col.clone()))
            })
        } else {
            None
        };
        self.reserve_placement_bundle(
            entity,
            &ecs,
            &per_placement_collision,
            shared.as_ref().map(|(path, col)| (path.as_str(), col)),
        )
    }

    pub fn reserve_scene_placement(
        &mut self,
        key: &SceneKey,
        entity: Entity,
        collision: bool,
    ) -> bool {
        if !self.enabled || self.placements.contains_key(&entity) {
            return true;
        }
        if self.pressure_blocked {
            return false;
        }
        let Some(scene) = self.scenes.get(key) else {
            return false;
        };
        let ecs = scene.cost.per_placement_ecs.clone();
        let per_placement_collision = if collision {
            scene.cost.per_placement_collision.clone()
        } else {
            ByteEstimate::conservative(0, 0, "Collision disabled")
        };
        let shared = if collision {
            scene
                .shared_collision
                .as_ref()
                .map(|col| (scene.canonical_path.clone(), col.clone()))
        } else {
            None
        };
        self.reserve_placement_bundle(
            entity,
            &ecs,
            &per_placement_collision,
            shared.as_ref().map(|(path, col)| (path.as_str(), col)),
        )
    }

    pub fn reserve_cell(&mut self, key: CellKey, physics: bool) -> bool {
        if !self.enabled || self.cells.contains_key(&key) {
            return true;
        }
        if self.pressure_blocked {
            return false;
        }
        self.next_resource = self.next_resource.saturating_add(1);
        let owner = format!("cell:{key:?}:{}", self.next_resource);
        let resource = owner.clone();
        let mut estimates = vec![
            self.catalog
                .generated
                .full_cell_terrain
                .with_fallback(UNKNOWN_BYTES),
            self.catalog
                .generated
                .full_cell_water
                .with_fallback(UNKNOWN_BYTES),
        ];
        if physics {
            estimates.push(
                self.catalog
                    .generated
                    .full_cell_collision
                    .with_fallback(UNKNOWN_BYTES),
            );
        }
        let Some(resident_bytes) = estimates
            .iter()
            .try_fold(MIB, |sum, cost| sum.checked_add(cost.resident_bytes))
        else {
            return false;
        };
        let Some(transient_bytes) = estimates
            .iter()
            .try_fold(MIB, |sum, cost| sum.checked_add(cost.peak_transient_bytes))
        else {
            return false;
        };
        if !self.ledger.reserve(
            owner.clone(),
            vec![ResourceReservation {
                key: resource.clone(),
                resident_bytes,
                transient_bytes,
            }],
            self.memory_limit.unwrap_or(0),
        ) {
            return false;
        }
        self.add_watch(resource.clone(), None, None, None);
        self.cells.insert(
            key,
            CellReservation {
                owner,
                resource,
                root: None,
                dependencies_cached: false,
            },
        );
        true
    }

    pub fn reserve_cell_textures(&mut self, key: CellKey, paths: Vec<String>) -> bool {
        if !self.enabled {
            return true;
        }
        let Some(cell) = self.cells.get(&key) else {
            return false;
        };
        let owner = cell.owner.clone();
        let mut bundle = vec![];
        // reserve() extends this owner's existing bundle atomically.
        for path in &paths {
            let cost = self
                .resolve_catalog_resource(path)
                .map(|cost| cost.estimate())
                .unwrap_or_else(|| ByteEstimate::unknown("Generated texture metadata absent"))
                .with_fallback(UNKNOWN_BYTES);
            let resource = self.resource_key(path, None);
            if self.pressure_blocked
                && !self
                    .ledger
                    .owner_resources(&owner)
                    .is_some_and(|resources| resources.contains(&resource))
            {
                return false;
            }
            if self.ledger.contains_resource(&resource)
                && !self.ledger.resource_has_owners(&resource)
            {
                return false;
            }
            bundle.push(ResourceReservation {
                key: resource,
                resident_bytes: cost.resident_bytes,
                transient_bytes: cost.peak_transient_bytes,
            });
        }
        if !self
            .ledger
            .reserve(owner, bundle, self.memory_limit.unwrap_or(0))
        {
            return false;
        }
        for path in paths {
            self.add_watch(self.resource_key(&path, None), None, None, Some(path));
        }
        true
    }

    pub fn bind_cell(&mut self, key: CellKey, root: Entity) {
        if let Some(cell) = self.cells.get_mut(&key) {
            cell.root = Some(root);
            if let Some(watch) = self.watches.get_mut(&cell.resource) {
                watch.root_entity = Some(root);
            }
        }
    }

    fn abandon(&mut self, owner: &str) {
        for resource in self.ledger.abandon(owner) {
            if let Some(watch) = self.watches.get_mut(&resource) {
                watch.orphaned_frame = Some(self.frame);
            }
            self.prepared_resources.remove(&resource);
        }
    }

    pub fn cell_requests_allowed(&self) -> bool {
        self.decision
            .is_none_or(|decision| decision.allow_cell_requests)
    }

    pub(crate) fn compare_resident_estimates(
        &mut self,
        server: &AssetServer,
        meshes: &Assets<Mesh>,
        images: &Assets<Image>,
    ) -> ResidentEstimateComparison {
        self.poll_cost_corrections();
        let cpu = crate::profiling::cpu_asset_bytes(meshes, images);
        let total_cpu_asset_bytes = cpu.mesh_bytes.saturating_add(cpu.image_bytes);
        let ledger_resident_bytes = self.ledger.totals().resident_bytes;
        let mut matched_textures = 0usize;
        let mut matched_actual_image_bytes = 0u64;
        let mut matched_estimated_resident_bytes = 0u64;
        let mut matched_raw_catalog_bytes = 0u64;
        let mut matched_keys = HashSet::new();
        for (id, image) in images.iter() {
            let Some(asset_path) = server.get_path(id.untyped()) else {
                continue;
            };
            let raw_path = asset_path.path().to_string_lossy();
            let key = match canonical_resource_key(&raw_path) {
                Ok(key) => key,
                Err(_) => continue,
            };
            let Some(raw_cost) = self.catalog.resources.get(&key).cloned() else {
                continue;
            };
            if raw_cost.kind != ResourceKind::Texture || !matched_keys.insert(key.clone()) {
                continue;
            }
            let adjusted = self
                .resolve_catalog_resource(&key)
                .unwrap_or(raw_cost.clone());
            let actual = image.data.as_ref().map_or(0, Vec::len) as u64;
            matched_textures = matched_textures.saturating_add(1);
            matched_actual_image_bytes = matched_actual_image_bytes.saturating_add(actual);
            matched_estimated_resident_bytes =
                matched_estimated_resident_bytes.saturating_add(adjusted.resident_bytes);
            matched_raw_catalog_bytes =
                matched_raw_catalog_bytes.saturating_add(raw_cost.resident_bytes);
        }
        ResidentEstimateComparison {
            matched_textures,
            matched_actual_image_bytes,
            matched_estimated_resident_bytes,
            matched_raw_catalog_bytes,
            loaded_meshes: cpu.meshes,
            loaded_mesh_bytes: cpu.mesh_bytes,
            loaded_images: cpu.images,
            loaded_image_bytes: cpu.image_bytes,
            total_cpu_asset_bytes,
            ledger_resident_bytes,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct ResidentEstimateComparison {
    pub matched_textures: usize,
    pub matched_actual_image_bytes: u64,
    pub matched_estimated_resident_bytes: u64,
    pub matched_raw_catalog_bytes: u64,
    pub loaded_meshes: usize,
    pub loaded_mesh_bytes: u64,
    pub loaded_images: usize,
    pub loaded_image_bytes: u64,
    pub total_cpu_asset_bytes: u64,
    pub ledger_resident_bytes: u64,
}

fn diagnostic_bytes(
    world: &World,
    path: &bevy::diagnostic::DiagnosticPath,
    multiplier: f64,
) -> Option<u64> {
    let measurement = world
        .get_resource::<DiagnosticsStore>()?
        .get(path)?
        .measurement()?;
    (measurement.time.elapsed().as_secs_f64() <= 2.0
        && measurement.value.is_finite()
        && measurement.value >= 0.0)
        .then_some((measurement.value * multiplier) as u64)
}

pub(super) fn update_streaming_control(world: &mut World) {
    let Some(mut runtime) = world.remove_resource::<StreamingRuntime>() else {
        return;
    };
    if !runtime.enabled {
        world.insert_resource(runtime);
        return;
    }
    runtime.frame = runtime.frame.saturating_add(1);
    runtime.poll_cost_corrections();
    let config = world.resource::<EngineConfig>().clone();
    let view = requests::priority_view(world);
    let (moving, turning, discontinuity) = match (view, runtime.previous_camera) {
        (Some(view), Some((position, forward, space))) => {
            let distance = view.position.distance(position);
            (
                distance > 0.05,
                view.forward.dot(forward) < 0.99999,
                space != config.worldspace_id || distance > f64::from(CELL_SIZE) * 2.0,
            )
        }
        _ => (false, false, false),
    };
    runtime.previous_camera = view.map(|view| (view.position, view.forward, config.worldspace_id));
    let process = diagnostic_bytes(
        world,
        &SystemInformationDiagnosticsPlugin::PROCESS_MEM_USAGE,
        1024.0 * 1024.0 * 1024.0,
    )
    // sysinfo can report zero when the process observation is unavailable.
    // A running game cannot have zero RSS; do not present it as a fresh sample.
    .filter(|rss| *rss != 0);
    let used_percent = diagnostic_bytes(
        world,
        &SystemInformationDiagnosticsPlugin::SYSTEM_MEM_USAGE,
        1000.0,
    )
    .map(|value| value as f64 / 1000.0);
    let physical = physical_memory_bytes(world);
    let free = physical
        .zip(used_percent)
        .map(|(total, used)| (total as f64 * (1.0 - used / 100.0).clamp(0.0, 1.0)) as u64);
    runtime.pressure_blocked = runtime.memory_limit.is_some()
        && (physical.is_some_and(|total| total <= config.streaming_headroom_bytes())
            || free.is_some_and(|free| free < config.streaming_headroom_bytes())
            || process.zip(physical).is_some_and(|(rss, total)| {
                rss > total.saturating_sub(config.streaming_headroom_bytes())
            }));
    let mut models = world.query::<(&PendingModel, Option<&SceneRequest>)>();
    let server = world.resource::<AssetServer>();
    let ready = models
        .iter(world)
        .filter(|(model, _)| server.is_loaded_with_dependencies(model.handle.id()))
        .count();
    let mandatory = models
        .iter(world)
        .any(|(_, request)| request.is_some_and(|request| request.collision_candidate));
    let mut queued_requests = world.query::<&SceneRequest>();
    let mandatory = mandatory
        || queued_requests.iter(world).any(|request| {
            request.handle.is_none()
                && request.collision_candidate
                && requests::relevant(request, world.resource::<StreamingWorld>())
        });
    let mut pending =
        world.query_filtered::<(), (With<PendingAssetProfile>, With<WorldAssetRoot>)>();
    let spawned = pending.iter(world).count();
    let bridge = world.resource::<StreamingPreparationBridge>();
    let gpu = bridge
        .latest()
        .filter(|snapshot| runtime.frame.saturating_sub(snapshot.source_main_frame) <= 8);
    let backlog = DownstreamBacklog {
        ready_placements: ready,
        spawned_instances: spawned,
        collider_jobs: if config.interactive_world_physics() {
            spawned
        } else {
            0
        },
        gpu_assets: gpu
            .as_ref()
            .and_then(|snapshot| {
                snapshot
                    .pending_meshes
                    .zip(snapshot.pending_images)
                    .zip(snapshot.pending_materials)
                    .map(|((meshes, images), materials)| meshes + images + materials)
            })
            .unwrap_or(0),
        // Reserved decode bytes are not GPU backlog bytes; only IDs are observed here.
        gpu_bytes: 0,
        cell_responses: runtime.deferred_responses.len().saturating_add(
            world
                .get_resource::<WorldDatabase>()
                .map_or(0, WorldDatabase::pending_cell_responses),
        ),
    };
    let admission = world.resource::<SceneAdmission>();
    let metrics = world.resource::<StreamingMetrics>();
    let settled = admission.active_jobs() == 0
        && admission.queued_jobs() == 0
        && metrics.pending_asset_instances == 0
        && metrics.pending_surface_instances == 0
        && metrics.active_requests == 0
        && metrics.pending_lod_queries == 0
        && metrics.pending_lod_chunks == 0
        && runtime.deferred_responses.is_empty()
        && world
            .resource::<StreamingWorld>()
            .outstanding_cells
            .is_empty()
        && backlog.cell_responses == 0;
    let time = world
        .get_resource::<Time<Real>>()
        .map_or(0.0, Time::delta_secs_f64);
    let loading_phase = world
        .get_resource::<super::LoadingPhase>()
        .is_some_and(super::LoadingPhase::is_active);
    let mut hard_limits = configured_budgets(&config);
    if loading_phase {
        hard_limits.max_model_activations = usize::MAX;
        hard_limits.max_cell_commits = usize::MAX;
        hard_limits.max_upload_bytes_per_frame = u64::MAX;
        hard_limits.max_activation_micros = u64::MAX;
        hard_limits.max_collision_micros = config.max_commit_micros_per_frame;
        hard_limits.max_admission_micros = config.max_commit_micros_per_frame;
    }
    let decision = runtime.controller.tick(
        &runtime.settings,
        ControllerInput {
            delta_seconds: time,
            frame_ms: (time > 0.0).then_some(time * 1000.0),
            gpu_frame_ms: None,
            // Validation is already inside the commit window; adding it again would make a
            // healthy readiness scan look like a streaming spike.
            streaming_work_ms: runtime.previous_commit_ms + runtime.previous_spawn_ms,
            camera_moving: moving,
            camera_turning: turning,
            camera_discontinuity: discontinuity,
            useful_nearby_ready: settled
                || (metrics.terrain_patches_validated >= 4
                    && ready < 64
                    && !runtime.scenes.is_empty()
                    && runtime
                        .scenes
                        .values()
                        .filter(|scene| scene.prepared)
                        .count()
                        * 4
                        >= runtime
                            .scenes
                            .len()
                            .saturating_add(admission.queued_jobs())
                            .saturating_mul(3)),
            demand_settled: settled,
            backlog,
            active_scene_jobs: admission.active_jobs(),
            hard_limits,
            memory_blocked: runtime.pressure_blocked,
            mandatory_collision_pending: mandatory,
            loading_phase,
        },
    );
    if let Some(mut upload) = world.get_resource_mut::<RenderAssetBytesPerFrame>() {
        upload.max_bytes =
            if loading_phase && decision.mode != super::control::ControllerMode::Recovery {
                None
            } else {
                Some(decision.budgets.max_upload_bytes_per_frame as usize)
            };
    }
    let totals = runtime.ledger.totals();
    let denied = totals
        .denied_total
        .saturating_sub(runtime.previous_denied_total);
    runtime.previous_denied_total = totals.denied_total;
    runtime.snapshot = Some(RuntimeSnapshot {
        frame: runtime.frame,
        control: decision,
        backlog,
        resident_reserved_bytes: totals.resident_bytes,
        transient_reserved_bytes: totals.transient_bytes,
        orphan_reserved_bytes: totals.orphan_bytes().unwrap_or(u64::MAX),
        memory_limit_bytes: runtime.memory_limit,
        memory_denied_total: totals.denied_total,
        memory_denied_since_last_update: denied,
        memory_blocked: runtime.pressure_blocked || denied != 0,
        physical_memory_blocked: runtime.pressure_blocked,
        unobserved_scene_dependencies: runtime
            .watches
            .values()
            .flat_map(|watch| watch.unobserved_scenes.iter().copied())
            .collect::<HashSet<_>>()
            .len(),
        unknown_scene_estimates: runtime
            .scenes
            .values()
            .filter(|scene| scene.cost.used_unknown_fallback)
            .count(),
        cost_inspection_failures: runtime.cost_inspection_failures,
        catalog_loaded: runtime.catalog_loaded,
        process_rss_bytes: process,
        system_free_estimate_bytes: free,
        pressure_sample_fresh: process.is_some() && free.is_some(),
        gpu_observation_available: gpu
            .as_ref()
            .is_some_and(|snapshot| snapshot.observed_available),
    });
    runtime.decision = Some(decision);
    runtime.previous_commit_ms = 0.0;
    runtime.previous_validation_ms = 0.0;
    let mut profiler = world.resource_mut::<ProfilingState>();
    profiler.set_gauge(
        "streaming/resident_reserved_bytes",
        totals.resident_bytes as f64,
    );
    profiler.set_gauge(
        "streaming/transient_reserved_bytes",
        totals.transient_bytes as f64,
    );
    profiler.set_gauge("streaming/memory_denied_total", totals.denied_total as f64);
    profiler.set_gauge(
        "streaming/cost_inspection_failures",
        runtime.cost_inspection_failures as f64,
    );
    world.insert_resource(runtime);
}

fn spawn_background_cost_inspection(
    assets_dir: &Path,
    catalog: &StreamingCostCatalog,
) -> Option<mpsc::Receiver<CostInspectionBatch>> {
    let mut items = Vec::new();
    for (key, cost) in &catalog.resources {
        if cost.quality == EstimateQuality::Unknown {
            continue;
        }
        if cost.kind == ResourceKind::Texture
            && cost
                .notes
                .iter()
                .any(|note| note.contains("expanded to at least RGBA8"))
        {
            items.push((key.clone(), CostInspectionTarget::Texture));
        } else if cost.kind == ResourceKind::SceneGeometry
            && cost.notes.iter().any(|note| note.contains("Embedded KTX2"))
        {
            items.push((
                key.clone(),
                CostInspectionTarget::EmbeddedGlb(cost.estimate()),
            ));
        }
    }
    if items.is_empty() {
        return None;
    }
    let (tx, rx) = mpsc::unbounded();
    let pool = IoTaskPool::get_or_init(|| TaskPoolBuilder::new().num_threads(4).build());
    let chunk_size = items.len().div_ceil(COST_INSPECTION_WORKERS).max(1);
    for chunk in items.chunks(chunk_size) {
        let root = assets_dir.to_path_buf();
        let worker_items = chunk.to_vec();
        let sender = tx.clone();
        pool.spawn(async move {
            let mut batch = CostInspectionBatch {
                adjusted: Vec::new(),
                failures: 0,
                first_errors: Vec::new(),
            };
            for (key, target) in worker_items {
                let path = root.join(&key);
                let result = match target {
                    CostInspectionTarget::Texture => {
                        super::cost_inspection::inspect_ktx2_cost(&path)
                            .map(|opt| opt.map(|est| ResourceCost::new(ResourceKind::Texture, est)))
                    }
                    CostInspectionTarget::EmbeddedGlb(existing) => {
                        super::cost_inspection::adjust_embedded_ktx2_scene_cost(&path, &existing)
                            .map(|opt| {
                                opt.map(|est| ResourceCost::new(ResourceKind::SceneGeometry, est))
                            })
                    }
                };
                match result {
                    Ok(Some(cost)) => batch.adjusted.push((key, cost)),
                    Ok(None) => {}
                    Err(error) => {
                        batch.failures = batch.failures.saturating_add(1);
                        if batch.first_errors.len() < COST_INSPECTION_MAX_WARNINGS {
                            batch.first_errors.push((key, error.to_string()));
                        }
                    }
                }
                if batch.adjusted.len() >= COST_INSPECTION_BATCH_SIZE {
                    let next = CostInspectionBatch {
                        adjusted: Vec::new(),
                        failures: 0,
                        first_errors: Vec::new(),
                    };
                    let outgoing = std::mem::replace(&mut batch, next);
                    if sender.send(outgoing).is_err() {
                        return;
                    }
                }
            }
            if !batch.adjusted.is_empty() || batch.failures != 0 {
                drop(sender.send(batch));
            }
        })
        .detach();
    }
    Some(rx)
}

fn cpu_absent(world: &World, watch: &ResourceWatch) -> bool {
    if !watch.unobserved_scenes.is_empty() {
        return false;
    }
    if watch.collision_path.as_ref().is_some_and(|path| {
        world
            .get_resource::<super::StaticCollisionCache>()
            .is_some_and(|cache| {
                cache.0.keys().any(|(_, mesh_path)| {
                    matches!(canonical_resource_key(mesh_path), Ok(ref key) if key == path)
                })
            })
    }) {
        return false;
    }
    let server = world.resource::<AssetServer>();
    if watch
        .root_entity
        .is_some_and(|entity| world.get_entity(entity).is_ok())
    {
        return false;
    }
    if watch.root_scene.is_some_and(|id| {
        world.resource::<Assets<WorldAsset>>().contains(id)
            || server
                .get_load_state(id)
                .is_some_and(|state| !matches!(state, LoadState::NotLoaded))
    }) {
        return false;
    }
    if watch
        .demand
        .meshes
        .iter()
        .any(|id| world.resource::<Assets<Mesh>>().contains(*id))
        || watch.demand.images.iter().any(|id| {
            world.resource::<Assets<Image>>().contains(*id)
                || server
                    .get_load_state(*id)
                    .is_some_and(|state| matches!(state, LoadState::Loading))
        })
    {
        return false;
    }
    !watch.demand.materials.iter().any(|id| {
        if id.type_id() == TypeId::of::<StandardMaterial>() {
            world
                .resource::<Assets<StandardMaterial>>()
                .contains(id.typed_debug_checked::<StandardMaterial>())
        } else if id.type_id() == TypeId::of::<TerrainMaterial>() {
            world
                .resource::<Assets<TerrainMaterial>>()
                .contains(id.typed_debug_checked::<TerrainMaterial>())
        } else if id.type_id() == TypeId::of::<WaterMaterial>() {
            world
                .resource::<Assets<WaterMaterial>>()
                .contains(id.typed_debug_checked::<WaterMaterial>())
        } else if id.type_id() == TypeId::of::<NifDepthMaterial>() {
            world
                .get_resource::<Assets<NifDepthMaterial>>()
                .is_none_or(|assets| assets.contains(id.typed_debug_checked::<NifDepthMaterial>()))
        } else if id.type_id() == TypeId::of::<SkyrimSkinMaterial>() {
            world
                .get_resource::<Assets<SkyrimSkinMaterial>>()
                .is_none_or(|assets| {
                    assets.contains(id.typed_debug_checked::<SkyrimSkinMaterial>())
                })
        } else if id.type_id() == TypeId::of::<SkyrimSkinDepthMaterial>() {
            world
                .get_resource::<Assets<SkyrimSkinDepthMaterial>>()
                .is_none_or(|assets| {
                    assets.contains(id.typed_debug_checked::<SkyrimSkinDepthMaterial>())
                })
        } else {
            true
        }
    })
}

fn watch_prepared(
    world: &World,
    bridge: &StreamingPreparationBridge,
    snapshot: Option<&crate::streaming_preparation::PreparationSnapshot>,
    watch: &ResourceWatch,
) -> bool {
    // An undiscovered image list is unknown, even if the empty GPU list was ready.
    if watch.texture_path.is_some() && watch.demand.images.is_empty() {
        return false;
    }
    if !bridge.has_render_world() {
        return true;
    }
    let Some(snapshot) = snapshot else {
        return false;
    };
    if snapshot.readiness_for(&watch.demand) == Some(true) {
        return true;
    }
    // A failed optional normal has completed its loader work and owns no GPU
    // image. It stays resident-charged until its live owner releases the handle.
    watch.texture_path.is_some()
        && watch.demand.images.iter().all(|id| {
            matches!(
                world.resource::<AssetServer>().get_load_state(*id),
                Some(LoadState::Failed(_))
            )
        })
        && snapshot
            .presence_for(&watch.demand)
            .is_some_and(|presence| presence.all_absent())
}

fn surface_validated(world: &World, root: Entity) -> bool {
    let mut stack = vec![root];
    while let Some(entity) = stack.pop() {
        let Ok(entity) = world.get_entity(entity) else {
            return false;
        };
        if entity.contains::<super::PendingTerrainProfile>()
            || entity.contains::<super::PendingWaterProfile>()
        {
            return false;
        }
        if let Some(children) = entity.get::<Children>() {
            stack.extend(children.iter());
        }
    }
    true
}

fn colliders_installed(world: &World, root: Entity) -> bool {
    use bevy_rapier3d::prelude::{Collider, ColliderDisabled, RapierColliderHandle};
    if !world.resource::<EngineConfig>().interactive_world_physics() {
        return true;
    }
    let mut stack = vec![root];
    while let Some(entity) = stack.pop() {
        let Ok(entity) = world.get_entity(entity) else {
            return false;
        };
        if entity.contains::<Collider>()
            && !entity.contains::<ColliderDisabled>()
            && !entity.contains::<RapierColliderHandle>()
        {
            return false;
        }
        if let Some(children) = entity.get::<Children>() {
            stack.extend(children.iter());
        }
    }
    true
}

pub(super) fn observe_streaming_ownership(world: &mut World) {
    let Some(mut runtime) = world.remove_resource::<StreamingRuntime>() else {
        return;
    };
    if !runtime.enabled {
        world.insert_resource(runtime);
        return;
    }
    let jobs: BTreeMap<_, _> = world
        .resource::<SceneAdmission>()
        .tracked_jobs()
        .into_iter()
        .collect();
    let mut profiles = world.query::<(Entity, &SceneRequestKey, &SceneRequest)>();
    let pending_keys: HashSet<_> = profiles
        .iter(world)
        .filter(|(entity, _, request)| {
            request.handle.is_some()
                && (world.get::<PendingAssetProfile>(*entity).is_some()
                    || super::lod::scene_pending(world, *entity))
        })
        .map(|(_, key, _)| key.0.clone())
        .collect();
    let bridge = world.resource::<StreamingPreparationBridge>().clone();
    let gpu = bridge
        .latest()
        .filter(|snapshot| runtime.frame.saturating_sub(snapshot.source_main_frame) <= 8);
    let mut orphan_owners = vec![];
    for (key, scene) in &mut runtime.scenes {
        if !jobs.contains_key(key) {
            orphan_owners.push(scene.owner.clone());
            continue;
        }
        if let Some(id) = scene.id
            && !scene.dependencies_cached
            && let Some(asset) = world.resource::<Assets<WorldAsset>>().get(id)
        {
            let unavailable = !scene_dependencies_available(
                asset,
                world.resource::<Assets<StandardMaterial>>(),
                world.get_resource::<Assets<NifDepthMaterial>>(),
                world.get_resource::<Assets<SkyrimSkinMaterial>>(),
                world.get_resource::<Assets<SkyrimSkinDepthMaterial>>(),
            );
            for resource in &scene.resources {
                // Shared textures can have several source scenes. Discovering
                // one scene must not clear another scene's unknown ownership.
                let watch = runtime.watches.get_mut(resource).unwrap();
                if unavailable {
                    watch.unobserved_scenes.insert(id);
                } else {
                    watch.unobserved_scenes.remove(&id);
                }
            }
        }
        if let Some(id) = scene.id
            && !scene.dependencies_cached
            && let Some(asset) = world.resource::<Assets<WorldAsset>>().get(id)
            && world
                .resource::<AssetServer>()
                .is_loaded_with_dependencies(id)
            && scene_dependencies_available(
                asset,
                world.resource::<Assets<StandardMaterial>>(),
                world.get_resource::<Assets<NifDepthMaterial>>(),
                world.get_resource::<Assets<SkyrimSkinMaterial>>(),
                world.get_resource::<Assets<SkyrimSkinDepthMaterial>>(),
            )
        {
            let demand = scene_demand(
                PreparationKey::Scene(id),
                asset,
                world.resource::<Assets<StandardMaterial>>(),
                world.get_resource::<Assets<NifDepthMaterial>>(),
                world.get_resource::<Assets<SkyrimSkinMaterial>>(),
                world.get_resource::<Assets<SkyrimSkinDepthMaterial>>(),
            );
            // Every material dependency must have an exact loader identity
            // before catalog entries can be proved unused. Embedded images
            // stay with scene geometry; unknown identities retain all claims.
            let dependency_paths = (|| {
                let mut paths = HashMap::<String, Vec<AssetId<Image>>>::new();
                for image in &demand.images {
                    let path = world.resource::<AssetServer>().get_path(*image)?;
                    if path.label().is_some() {
                        continue;
                    }
                    let path = canonical_resource_key(&path.path().to_string_lossy()).ok()?;
                    paths.entry(path).or_default().push(*image);
                }
                Some(paths)
            })();
            scene.resources.retain(|resource| {
                let watch = runtime.watches.get_mut(resource).unwrap();
                if let Some(path) = &watch.texture_path {
                    if let Some(paths) = &dependency_paths {
                        let Some(images) = paths.get(path) else {
                            runtime.ledger.detach_resource(&scene.owner, resource);
                            if !runtime.ledger.resource_has_owners(resource) {
                                watch.orphaned_frame = Some(runtime.frame);
                                runtime.prepared_resources.remove(resource);
                            }
                            // Detaching a claim leaves last-owner bytes charged
                            // until CPU and render disposal are both observed.
                            return false;
                        };
                        watch.demand.images.extend(images);
                        return true;
                    }
                    watch.demand.images.extend(
                        demand
                            .images
                            .iter()
                            .filter(|image| {
                                world
                                    .resource::<AssetServer>()
                                    .get_path(**image)
                                    .is_some_and(|asset_path| {
                                        asset_path.path().to_string_lossy() == *path
                                    })
                            })
                            .copied(),
                    );
                } else {
                    watch.demand.meshes.extend(&demand.meshes);
                    watch.demand.materials.extend(&demand.materials);
                    // Embedded/unknown image allocations belong to scene geometry.
                    watch.demand.images.extend(
                        demand
                            .images
                            .iter()
                            .filter(|image| {
                                scene.cost.used_unknown_fallback
                                    || world
                                        .resource::<AssetServer>()
                                        .get_path(**image)
                                        .is_none_or(|path| path.label().is_some())
                            })
                            .copied(),
                    );
                }
                true
            });
            scene.dependencies_cached = true;
        }
        if !scene.prepared && scene.dependencies_cached && !pending_keys.contains(key) {
            let prepared = scene.resources.iter().all(|resource| {
                runtime.prepared_resources.contains(resource)
                    || watch_prepared(world, &bridge, gpu.as_ref(), &runtime.watches[resource])
            });
            if prepared {
                runtime.ledger.mark_prepared(&scene.owner);
                runtime
                    .prepared_resources
                    .extend(scene.resources.iter().cloned());
                scene.prepared = true;
            }
        }
    }
    runtime.scenes.retain(|key, _| jobs.contains_key(key));
    let had_orphan_owners = !orphan_owners.is_empty();
    for owner in orphan_owners {
        runtime.abandon(&owner);
    }
    let cells: HashSet<_> = world
        .resource::<StreamingWorld>()
        .cells
        .keys()
        .copied()
        .collect();
    let absent_cells: Vec<_> = runtime
        .cells
        .keys()
        .filter(|key| {
            let streaming = world.resource::<StreamingWorld>();
            !streaming.outstanding_cells.contains_key(key)
                && (!cells.contains(key)
                    || matches!(streaming.cells.get(key), Some(CellStatus::Failed)))
        })
        .copied()
        .collect();
    for key in absent_cells {
        if let Some(cell) = runtime.cells.remove(&key) {
            runtime.abandon(&cell.owner);
        }
    }
    for cell in runtime.cells.values_mut() {
        if runtime.prepared_resources.contains(&cell.resource) {
            continue;
        }
        if let Some(root) = cell.root {
            if !cell.dependencies_cached && world.get_entity(root).is_ok() {
                let demand = super::surface_costs::collect_surface_demand(world, root);
                let watch = runtime.watches.get_mut(&cell.resource).unwrap();
                watch.demand.meshes = demand.meshes;
                watch.demand.materials = demand.materials;
                cell.dependencies_cached = true;
            }
            let resources: Vec<_> = runtime
                .ledger
                .owner_resources(&cell.owner)
                .into_iter()
                .flatten()
                .cloned()
                .collect();
            let prepared = resources.iter().all(|resource| {
                runtime.prepared_resources.contains(resource)
                    || watch_prepared(world, &bridge, gpu.as_ref(), &runtime.watches[resource])
            });
            if cell.dependencies_cached
                && !runtime.prepared_resources.contains(&cell.resource)
                && surface_validated(world, root)
                && colliders_installed(world, root)
                && prepared
            {
                runtime.ledger.mark_prepared(&cell.owner);
                runtime.prepared_resources.extend(resources);
            }
        }
    }
    let absent_placements: Vec<_> = runtime
        .placements
        .keys()
        .filter(|entity| world.get_entity(**entity).is_err())
        .copied()
        .collect();
    let had_absent_placements = !absent_placements.is_empty();
    for entity in absent_placements {
        let owner = runtime.placements.remove(&entity).unwrap();
        runtime.abandon(&owner);
    }
    if (had_orphan_owners || had_absent_placements)
        && world.contains_resource::<super::StaticCollisionCache>()
    {
        let mut meshes = world.query::<&crate::world::components::MeshHandle>();
        let live_paths: HashSet<_> = meshes.iter(world).map(|mesh| mesh.0.clone()).collect();
        world
            .resource_mut::<super::StaticCollisionCache>()
            .0
            .retain(|(_, path), _| live_paths.contains(path));
    }
    for (entity, owner) in &runtime.placements {
        if !runtime.prepared_resources.contains(owner)
            && world.get::<PendingAssetProfile>(*entity).is_none()
            && !super::lod::scene_pending(world, *entity)
            && colliders_installed(world, *entity)
        {
            runtime.ledger.mark_prepared(owner);
            runtime.prepared_resources.insert(owner.clone());
        }
    }
    // Discover image loader IDs without taking a strong handle or triggering I/O.
    for (resource, watch) in &mut runtime.watches {
        if runtime.prepared_resources.contains(resource) && watch.orphaned_frame.is_none() {
            continue;
        }
        if let Some(path) = &watch.texture_path {
            let mut current: Vec<_> = world
                .resource::<AssetServer>()
                .get_path_ids(path.clone())
                .into_iter()
                .filter(|id| id.type_id() == TypeId::of::<Image>())
                .map(|id| id.typed_debug_checked::<Image>())
                .collect();
            current.sort_unstable();
            current.dedup();
            if !current.is_empty() {
                if watch.orphaned_frame.is_some() {
                    // A detached catalog image may still finish loading. Keep
                    // every generation until its exact GPU IDs disappear.
                    watch.demand.images.extend(current);
                } else if current != watch.demand.images {
                    watch.demand.images = current;
                    runtime.prepared_resources.remove(resource);
                }
            }
        }
        watch.demand.meshes.sort_unstable();
        watch.demand.meshes.dedup();
        watch.demand.images.sort_unstable();
        watch.demand.images.dedup();
        watch.demand.materials.sort_unstable();
        watch.demand.materials.dedup();
    }
    let reclaim: Vec<_> = runtime
        .ledger
        .orphan_keys()
        .filter_map(|resource| {
            let watch = runtime.watches.get(resource)?;
            let frame = watch.orphaned_frame?;
            if runtime.frame.saturating_sub(frame) < 2 || !cpu_absent(world, watch) {
                return None;
            }
            let absent = !bridge.has_render_world()
                || gpu
                    .as_ref()
                    .and_then(|snapshot| snapshot.presence_for(&watch.demand))
                    .is_some_and(|presence| presence.all_absent());
            absent.then(|| resource.to_owned())
        })
        .collect();
    for resource in reclaim {
        if runtime.ledger.confirm_absent(&resource) {
            runtime.watches.remove(&resource);
            runtime.prepared_resources.remove(&resource);
        }
    }
    let demands = runtime
        .watches
        .iter()
        .filter(|(resource, watch)| {
            watch.orphaned_frame.is_some() || !runtime.prepared_resources.contains(*resource)
        })
        .map(|(_, watch)| watch.demand.clone())
        .collect();
    bridge.replace_demands(runtime.frame, demands);
    world.insert_resource(runtime);
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
