use super::{
    ActiveSpace, HiddenTerrainQuadrants, MergedTerrainCoverage, RenderOrigin,
    StreamingCommitBudget, StreamingMetrics, StreamingWorld, TerrainBlockCoverage, TerrainCoverage,
    TerrainSurfaceReady, requests,
};
use crate::{
    config::{
        EngineConfig, LOD_LAND_DROP_AMOUNT, LodFadeSettings, TerrainBlock, TerrainLodDistances,
    },
    profiling::ProfilingState,
    render::{
        DEFAULT_WATER_DEEP_COLOR, WATER_LAYER, WaterExtension, WaterMaterial,
        WaterReflectionTexture, water_deep_color,
    },
    swap_bridge::{SwapDrawn, SwapPrepared, SwapWaiting},
    terrain_lod_noise::{
        LandNoise, LandNoiseMaterials, LodOverlapBuffer, LodOverlapUpload, NoisyTerrainLodMaterial,
        TerrainLodSettings,
    },
    visual_profile::VisualProfile,
    world::{
        components::{CELL_SIZE, StreamingCamera, WaterSurface},
        database::{CellKey, LodChunkMetadata, LodChunkQuery, WorldDatabase},
        environment::EnvironmentCatalog,
        water::FlatWaterBody,
    },
};
use bevy::{
    asset::{
        AssetEventSystems, AssetLoadError, LoadState, RecursiveDependencyLoadState,
        io::AssetReaderError,
    },
    camera::visibility::{RenderLayers, VisibilitySystems, VisibleEntities},
    ecs::system::SystemParam,
    gltf::{GltfAssetLabel, GltfMaterialName},
    light::{NotShadowCaster, NotShadowReceiver},
    math::DVec2,
    mesh::{Indices, PrimitiveTopology, VertexAttributeValues},
    prelude::*,
    tasks::{IoTaskPool, Task, block_on},
    world_serialization::{WorldAsset, WorldAssetRoot, WorldInstanceReady},
};
use sha2::{Digest, Sha256};
use shared::lod::{ChunkAnchor, ChunkKey, LodOrigin, LodTier, TERRAIN_QUADRANT_INDEX_COUNT, nodes};
use std::{
    any::TypeId,
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const LOD_UNLOAD_MARGIN_CELLS: i32 = 2;
const LOD_RESPONSE_SCAN_LIMIT: usize = 32;
const LOD_CHUNK_MAX_RETRIES: u8 = 3;
const LOD_CHUNK_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
const LOD_CHUNK_RETRY_MAX_DELAY: Duration = Duration::from_secs(4);
const MAX_IN_FLIGHT_TERRAIN_BATCH_TASKS: usize = 32;
const TERRAIN_BATCH_FRAME_BUDGET_MICROS: u64 = 4_000;
const TERRAIN_BATCH_FINALIZE_MAX_PATCHES_PER_FRAME: usize = 4_096;

/// Test override for [`TERRAIN_BATCH_FRAME_BUDGET_MICROS`] when running [`update_terrain_lod_visibility`].
#[derive(Resource, Clone, Copy, Debug)]
pub(super) struct TerrainBatchFinalizeBudget(pub(super) u64);

/// The terrain split tests that decided the current selection, with their answers. The selection
/// cannot change until one of these answers changes, so a frame in which none changes needs no
/// refresh and a tier change is never late (#1205). Retail instead refreshes part of the tree on
/// every update (RF-S9-A7-6, unreviewed transfer).
#[derive(Default)]
struct SplitTests {
    origin: IVec2,
    camera_cell: IVec2,
    answers: HashMap<TerrainBlock, bool>,
    /// The blocks whose own tier the walk chose for at least one cell: the blocks that were the
    /// wanted tier, whole. A block that only stands in over a finer tier that is not ready yet is
    /// not here, so a partial fallback is never mistaken for a block that drew whole.
    decided: HashSet<TerrainBlock>,
}

impl SplitTests {
    /// Whether the origin or the camera's cell moved, or any recorded test now has another answer.
    fn changed(&self, distances: &TerrainLodDistances, camera: DVec2, origin: IVec2) -> bool {
        self.origin != origin
            || self.camera_cell != camera_cell(camera)
            || self.answers.iter().any(|(&block, &answer)| {
                distances.terrain_block_splits(camera, origin, block) != answer
            })
    }

    /// The tier for `cell`, or `None` beyond the view reach, with each split test that the walk
    /// reaches recorded. A block in `held` stays whole although its test is true.
    fn tier(
        &mut self,
        distances: &TerrainLodDistances,
        camera: DVec2,
        cell: IVec2,
        held: &HashSet<TerrainBlock>,
    ) -> Option<LodTier> {
        let origin = self.origin;
        let tier = distances.terrain_within_view_reach(camera, cell).then(|| {
            distances.terrain_tier_walk(cell, origin, |block| {
                let splits = *self
                    .answers
                    .entry(block)
                    .or_insert_with(|| distances.terrain_block_splits(camera, origin, block));
                splits && !held.contains(&block)
            })
        })?;
        self.decided
            .insert(TerrainBlock::containing(cell, origin, tier.side_cells()));
        Some(tier)
    }
}

/// The exterior cell that holds the Creation world position `camera`.
fn camera_cell(camera: DVec2) -> IVec2 {
    (camera / f64::from(CELL_SIZE)).floor().as_ivec2()
}

/// The land fade value of each cell whose near land is drawn. A value starts at 0 (RF-S9-A7-3,
/// unreviewed transfer). While it is below 1, a probe of the cell moves its edge in.
///
/// STAND-IN(#1224): one value per cell, started when its whole near land is drawn. The retail
/// value is that of the first qualifying land quadrant (RF-S9-A7-2, unverified transfer), and two
/// unidentified conditions set it to 1 directly. Mudcrab draws the near land opaque while the
/// value rises.
#[derive(Default)]
struct LandFades {
    worldspace_id: Option<u32>,
    values: HashMap<IVec2, f32>,
}

impl LandFades {
    /// Whether `cell`, whose land is drawn, is still fading in. A cell with no value yet has just
    /// arrived, so its value is 0.
    fn is_fading(&self, cell: IVec2, settings: &LodFadeSettings) -> bool {
        settings.land_still_fading(self.values.get(&cell).copied())
    }

    /// One frame: a newly drawn cell starts at 0, a known cell advances, and a cell whose land is
    /// no longer drawn loses its value.
    fn advance(
        &mut self,
        worldspace_id: Option<u32>,
        drawn: &HashSet<IVec2>,
        settings: &LodFadeSettings,
        frame_seconds: f32,
    ) {
        if self.worldspace_id != worldspace_id {
            self.values.clear();
            self.worldspace_id = worldspace_id;
        }
        self.values.retain(|cell, _| drawn.contains(cell));
        for &cell in drawn {
            self.values
                .entry(cell)
                .and_modify(|value| *value = settings.advance_land_fade(*value, frame_seconds))
                .or_insert_with(|| settings.land_fade_start());
        }
    }

    /// The drawn cells whose value is still below 1.
    fn pending(&self, settings: &LodFadeSettings) -> usize {
        self.values
            .values()
            .filter(|&&value| settings.land_still_fading(Some(value)))
            .count()
    }
}

#[path = "terrain_batching.rs"]
pub(crate) mod terrain_batching;

pub(crate) use terrain_batching::LodTerrainBatch;

/// A far plane that keeps every cell within `reach_cells` of the camera's cell.
fn lod_camera_far(reach_cells: i32) -> f32 {
    CELL_SIZE * (reach_cells as f32 + 0.5) * std::f32::consts::SQRT_2
}

#[derive(Resource)]
pub(super) struct LodStreaming {
    generation: u64,
    center: Option<IVec2>,
    /// The worldspace `center` belongs to; a door into another worldspace moves the centre too.
    worldspace_id: Option<u32>,
    requested_queries: HashSet<LodTier>,
    pending_queries: HashSet<LodTier>,
    /// The tiers whose query was answered in the current generation. Until a tier is answered the
    /// chunks it lists are not known, whether its query is in flight, failed, waits for a retry,
    /// or was never submitted (requests paused, or the database queue refused it).
    answered_queries: HashSet<LodTier>,
    query_retries: HashMap<LodTier, (u8, Option<Instant>)>,
    chunks: HashMap<ChunkKey, LodChunkStatus>,
    pending_chunks: VecDeque<(u64, LodChunkMetadata, Option<u8>)>,
    queued_retry_chunks: HashSet<ChunkKey>,
    build_identity: Option<String>,
    pub(super) visibility_dirty: bool,
    submission_dirty: bool,
    // Exact generational source IDs replaced after the previous selector pass. Both removal
    // streams consume this set once on the next pass, even if one stream has no matching event.
    replaced_source_quadrants: HashSet<Entity>,
    visibility_revision: u64,
    terrain_batch_commit_used: bool,
    split_tests: SplitTests,
    /// The blocks that the last selection kept whole ([`resolve_holds`]).
    held_blocks: HashSet<TerrainBlock>,
    /// The selection of the last refresh for every quadrant it decided, including quadrants that
    /// only a finalized batch still draws. A finalized batch removes its source patches from the
    /// index, so this is the record of what drew. It decides which blocks were drawing
    /// ([`block_was_drawn`]) and which chunks may not be unloaded ([`chunk_is_drawn`]).
    applied_selection: AppliedSelection,
    /// Whether a level-32 chunk of the current worldspace is known. A pack converted without the
    /// level-32 tier holds none, and then tier 16 is the widest tier.
    level32_present: bool,
    land_fades: LandFades,
    pub(super) overlap_rect: Vec4,
    /// The inclusive cell bounds behind `overlap_rect`. Absolute cells, so a render-origin
    /// rebase does not change them.
    overlap_bounds: Option<(IVec2, IVec2)>,
    applied_overlap_rect: Option<Vec4>,
    overlap_admitted: HashSet<Entity>,
    /// The worldspace's LOD origin, in cells, taken from its chunks. LOD blocks align to it
    /// (RF-LOD-001). Zero until a chunk arrives.
    grid_origin: IVec2,
    visibility_stream_radius: Option<i32>,
    terrain_batch_prepared_chunks: u64,
    terrain_batch_activated_chunks: u64,
    terrain_batch_fallback_chunks: u64,
    terrain_batch_pending_cpu_chunks: usize,
    terrain_batch_completion_report: Option<(u64, u64, u64)>,
    terrain_batch_controls_warned: bool,
    lod_water_material: Option<(bool, bool, Handle<WaterMaterial>)>,
}

impl Default for LodStreaming {
    fn default() -> Self {
        Self {
            generation: 0,
            center: None,
            worldspace_id: None,
            requested_queries: HashSet::new(),
            pending_queries: HashSet::new(),
            answered_queries: HashSet::new(),
            query_retries: HashMap::new(),
            chunks: HashMap::new(),
            pending_chunks: VecDeque::new(),
            queued_retry_chunks: HashSet::new(),
            build_identity: None,
            visibility_dirty: false,
            submission_dirty: false,
            replaced_source_quadrants: HashSet::new(),
            visibility_revision: 0,
            terrain_batch_commit_used: false,
            split_tests: SplitTests::default(),
            held_blocks: HashSet::new(),
            applied_selection: AppliedSelection::default(),
            level32_present: false,
            land_fades: LandFades::default(),
            overlap_rect: LodOverlapBuffer::EMPTY_RECT,
            overlap_bounds: None,
            applied_overlap_rect: None,
            overlap_admitted: HashSet::new(),
            grid_origin: IVec2::ZERO,
            visibility_stream_radius: None,
            terrain_batch_prepared_chunks: 0,
            terrain_batch_activated_chunks: 0,
            terrain_batch_fallback_chunks: 0,
            terrain_batch_pending_cpu_chunks: 0,
            terrain_batch_completion_report: None,
            terrain_batch_controls_warned: false,
            lod_water_material: None,
        }
    }
}

impl LodStreaming {
    pub(super) fn near_terrain_overlay<'a>(
        &self,
        overlays: &'a Query<&TerrainLodOverlay>,
        worldspace: u32,
        environment: Option<&EnvironmentCatalog>,
        camera: DVec2,
        cell: IVec2,
        distances: &TerrainLodDistances,
    ) -> Option<(&'a Handle<Image>, IVec2, f32)> {
        let lod_worldspace = lod_data_worldspace(worldspace, environment)?;
        // stand-in(#939): The seam pairing is inferred. Query the loaded LOD tree at the
        // land cell centre using Mudcrab's tier selector before full-detail visibility hides it.
        let wanted =
            self.terrain_distances(*distances)
                .terrain_tier(camera, cell, self.grid_origin)?;
        let origin = LodOrigin::new(self.grid_origin.x, self.grid_origin.y);
        for tier in LodTier::ALL.into_iter().filter(|tier| *tier >= wanted) {
            let anchor = origin.chunk_for_cell(tier, cell.x, cell.y);
            let key = ChunkKey::new(lod_worldspace, tier, anchor);
            if let Some(LodChunkStatus::Ready { root, .. }) = self.chunks.get(&key) {
                let Ok(atlas) = overlays.get(*root) else {
                    continue;
                };
                let relative = anchor.min_cell(tier);
                let base = self.grid_origin + IVec2::new(relative.0, relative.1);
                return Some((&atlas.0, base, tier.side_cells() as f32));
            }
        }
        None
    }

    fn query_ready(&self, tier: LodTier, now: Instant) -> bool {
        !self.requested_queries.contains(&tier)
            && self
                .query_retries
                .get(&tier)
                .is_none_or(|(_, retry_at)| retry_at.is_some_and(|deadline| now >= deadline))
    }

    fn query_submitted(&mut self, tier: LodTier) {
        self.requested_queries.insert(tier);
        self.pending_queries.insert(tier);
        if let Some((count, retry_at)) = self.query_retries.get_mut(&tier) {
            *count = count.saturating_add(1);
            *retry_at = None;
        }
    }

    fn query_failed(&mut self, tier: LodTier, class: LodChunkFailureClass, now: Instant) {
        self.requested_queries.remove(&tier);
        self.pending_queries.remove(&tier);
        self.answered_queries.remove(&tier);
        let count = self.query_retries.get(&tier).map_or(0, |(count, _)| *count);
        let retry_at = lod_retry_deadline(class, count, now);
        self.query_retries.insert(tier, (count, retry_at));
    }

    /// The terrain distances in force for the current worldspace of the pack.
    fn terrain_distances(&self, distances: TerrainLodDistances) -> TerrainLodDistances {
        if self.level32_present {
            distances
        } else {
            distances.without_level32()
        }
    }

    /// The ready blocks whose children may not all be ready: a child chunk that the pack lists is
    /// not ready yet, or the query for the child tier has not answered, so the children that
    /// exist are not all known. [`resolve_holds`] decides which of them stay whole.
    fn blocks_waiting_for_children(&self) -> HashSet<TerrainBlock> {
        let queued = self
            .pending_chunks
            .iter()
            .filter(|(generation, _, _)| *generation == self.generation)
            .map(|(_, metadata, _)| metadata.key)
            .filter(|key| !self.chunks.contains_key(key));
        let listed = self
            .chunks
            .iter()
            .filter(|(_, status)| !matches!(status, LodChunkStatus::Ready { .. }))
            .map(|(key, _)| *key)
            .chain(queued)
            .filter_map(|child| {
                let tier = child.tier.coarser()?;
                let anchor =
                    ChunkAnchor::new(child.anchor.x.div_euclid(2), child.anchor.y.div_euclid(2));
                let parent = ChunkKey::new(child.worldspace_id, tier, anchor);
                matches!(self.chunks.get(&parent), Some(LodChunkStatus::Ready { .. }))
                    .then(|| TerrainBlock::of_chunk(tier, IVec2::new(anchor.x, anchor.y)))
            });
        // A tier whose query has not answered has not said which children exist, so a ready
        // parent cannot yet be released. This holds while the query is in flight, fails, waits for
        // a retry, or was never submitted. An empty answer releases the parent. A query that
        // failed for good keeps the parent: the children are never learned, and the whole block
        // is better than a gap. Without a centre there is no streaming and nothing to wait for.
        let unknown = self
            .chunks
            .iter()
            .filter(|(key, status)| {
                self.center.is_some()
                    && matches!(status, LodChunkStatus::Ready { .. })
                    && key
                        .tier
                        .finer()
                        .is_some_and(|child| !self.answered_queries.contains(&child))
            })
            .map(|(key, _)| {
                TerrainBlock::of_chunk(key.tier, IVec2::new(key.anchor.x, key.anchor.y))
            });
        listed.chain(unknown).collect()
    }

    fn has_queued_chunks(&self) -> bool {
        self.pending_chunks
            .iter()
            .any(|(generation, metadata, retry)| {
                *generation == self.generation
                    && (retry.is_some() || !self.chunks.contains_key(&metadata.key))
            })
    }

    fn move_center(&mut self, center: IVec2, worldspace_id: u32, distances: &TerrainLodDistances) {
        self.generation = self.generation.wrapping_add(1);
        self.requested_queries.clear();
        self.pending_queries.clear();
        self.answered_queries.clear();
        self.query_retries.clear();
        self.center = Some(center);
        self.worldspace_id = Some(worldspace_id);
        self.pending_chunks.retain_mut(|(generation, metadata, _)| {
            let keep = metadata.key.worldspace_id == worldspace_id
                && chunk_within_radius(
                    metadata.key,
                    metadata.origin,
                    (i64::from(center.x), i64::from(center.y)),
                    query_unload_radius(distances.reach_cells(metadata.key.tier)),
                );
            if keep {
                *generation = self.generation;
            }
            keep
        });
        self.queued_retry_chunks = self
            .pending_chunks
            .iter()
            .filter_map(|(_, metadata, retry)| retry.map(|_| metadata.key))
            .collect();
    }
}

#[derive(Clone)]
enum LodChunkStatus {
    Loading {
        root: Entity,
        generation: u64,
        origin: LodOrigin,
    },
    Ready {
        root: Entity,
        origin: LodOrigin,
    },
    Failed {
        origin: LodOrigin,
        metadata: LodChunkMetadata,
        retry_count: u8,
        retry_at: Option<Instant>,
    },
}

impl LodChunkStatus {
    fn origin(&self) -> LodOrigin {
        match self {
            Self::Loading { origin, .. }
            | Self::Ready { origin, .. }
            | Self::Failed { origin, .. } => *origin,
        }
    }

    fn root(&self) -> Option<Entity> {
        match self {
            Self::Loading { root, .. } | Self::Ready { root, .. } => Some(*root),
            Self::Failed { .. } => None,
        }
    }
}

#[derive(Component)]
pub(crate) struct LodChunkRoot {
    key: ChunkKey,
    generation: u64,
    origin: LodOrigin,
    retry_count: u8,
}

#[derive(Component)]
pub(super) struct LodChunkGridOrigin {
    pub(super) grid_x: i64,
    pub(super) grid_y: i64,
}

/// The converted block's diffuse atlas, retained when batching replaces the source scene.
#[derive(Component)]
pub(super) struct TerrainLodOverlay(Handle<Image>);

#[derive(Component)]
pub(super) struct PendingLodChunk {
    metadata: LodChunkMetadata,
    asset: Option<Handle<WorldAsset>>,
    scene_spawned: bool,
    hash_task: Option<Task<Result<(), LodChunkFailure>>>,
    hash_verified: bool,
    started: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LodChunkFailureClass {
    Transient,
    Terminal,
}

#[derive(Debug)]
pub(crate) struct LodChunkFailure {
    class: LodChunkFailureClass,
    reason: String,
}

impl LodChunkFailure {
    /// Why the check failed, with the path and both hashes where a hash differs.
    pub(crate) fn reason(&self) -> &str {
        &self.reason
    }

    pub(crate) fn is_transient(&self) -> bool {
        self.class == LodChunkFailureClass::Transient
    }

    pub(crate) fn retry_deadline(&self, retry_count: u8, now: Instant) -> Option<Instant> {
        lod_retry_deadline(self.class, retry_count, now)
    }

    pub(crate) fn transient(reason: impl Into<String>) -> Self {
        Self {
            class: LodChunkFailureClass::Transient,
            reason: reason.into(),
        }
    }

    pub(crate) fn terminal(reason: impl Into<String>) -> Self {
        Self {
            class: LodChunkFailureClass::Terminal,
            reason: reason.into(),
        }
    }
}

/// LOD land neither receives nor casts the sun shadow (`RF-SHADER-013`, `RF-SHADER-014`): the
/// tested retail LOD lighting shaders declare no shadow mask, and the base-game LOD properties
/// clear the cast bit (public skyrim_decomp finding, section 4:
/// <https://github.com/Mudcrab-Team/skyrim_decomp/blob/main/findings/sun-shadows-retail-facts.md>).
/// Near terrain, including the LOD-edge blend, still receives shadows and is not touched here.
///
/// Point and spot lights still light LOD land, but the same markers also take LOD out of their
/// shadows. The source for this part is
/// <https://github.com/Mudcrab-Team/skyrim_decomp/blob/main/findings/spec-shadows-retail-facts.md>
/// (transfer status UNREVIEWED). On the receiving side, retail applies shadow point lights through
/// the same mask that the tested LOD shaders do not declare (section 9). For casting, a clear cast
/// bit is not the reason: retail local lights draw such a geometry normally when it is in their
/// caster list (section 5.3). The expected reason is the list itself. A local light takes its own
/// restricted list or else the world object root, and LOD hangs under a separate LOD root (sections
/// 5.1 and 5.2). This casting part is not confirmed: the local list rule has one verification run,
/// it is inferred that every LOD block mesh hangs under the LOD root, and the contents of the
/// restricted lists are unverified.
///
/// LOD land never casts, even with `[Display] bDrawLandShadows=1`: that setting is retail's cast
/// bit for near land only (`RF-SHADER-011`), and no traced code or data gives LOD land a cast bit.
///
/// A LOD chunk's quadrant node carries [`TerrainCoverage`] and its single primitive child
/// carries the mesh, which draws until the chunk is batched. The loader attaches the markers to
/// that child once, when it validates the chunk and gives the node its coverage, so nothing scans
/// the world for LOD meshes afterwards. Generated batches and their fallbacks receive them in
/// `terrain_batching::spawn_render_mesh`.
fn unshadow_lod_primitives(
    node: Entity,
    children: &Query<&Children>,
    mesh_handles: &Query<&Mesh3d>,
    commands: &mut Commands,
) {
    for child in children.get(node).into_iter().flat_map(|c| c.iter()) {
        if mesh_handles.contains(child) {
            commands
                .entity(child)
                .insert((NotShadowCaster, NotShadowReceiver));
        }
    }
}

pub(super) fn mark_lod_world_instance_ready(
    ready: On<WorldInstanceReady>,
    mut pending: Query<&mut PendingLodChunk>,
) {
    if let Ok(mut pending) = pending.get_mut(ready.entity) {
        pending.scene_spawned = true;
    }
}

/// The worldspace whose distant terrain should be streamed, or `None` for none at all: a negative
/// stream radius turns LOD off, and an interior has no distant terrain. Otherwise LOD follows the
/// exterior the player is in, which a door may have changed from the configured one.
pub(super) fn lod_worldspace(
    stream_radius: i32,
    space: Option<&ActiveSpace>,
    configured: u32,
) -> Option<u32> {
    if stream_radius < 0 || space.is_some_and(|space| space.interior.is_some()) {
        return None;
    }
    Some(space.map_or(configured, |space| space.exterior_worldspace(configured)))
}

/// Resolve `WRLD PNAM` bit `0x02` (`Use LOD Data`) from the active exterior worldspace to the
/// worldspace whose LOD chunks and origin apply. Falls back to `active` when no catalog or
/// `worldspace_environment` row exists for legacy databases and minimal tests.
pub(super) fn lod_data_worldspace(
    active: u32,
    environment: Option<&EnvironmentCatalog>,
) -> Option<u32> {
    let Some(environment) = environment else {
        return Some(active);
    };
    if environment.worldspace(active).is_none() {
        return Some(active);
    }
    let resolved = environment.worldspace_lod(active);
    if resolved.is_none() {
        warn_unresolved_lod_parent_once(active);
    }
    resolved
}

fn warn_unresolved_lod_parent_once(worldspace: u32) {
    static WARNED: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
    let set = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut guard) = set.lock()
        && guard.insert(worldspace)
    {
        warn!(
            worldspace = format_args!("{worldspace:08X}"),
            "WRLD PNAM bit 0x2 inheritance failed due to a missing parent worldspace or cycle; LOD is disabled for this worldspace"
        );
    }
}

/// Whether a resident chunk stays: it must belong to the streamed worldspace and lie within its
/// tier's unload radius of the camera's cell.
fn keep_resident_chunk(
    key: ChunkKey,
    origin: LodOrigin,
    worldspace_id: u32,
    center: (i64, i64),
    distances: &TerrainLodDistances,
) -> bool {
    key.worldspace_id == worldspace_id
        && chunk_within_radius(
            key,
            origin,
            center,
            query_unload_radius(distances.reach_cells(key.tier)),
        )
}

/// The selection of one refresh by quadrant (cell, quadrant index).
type AppliedSelection = HashMap<(IVec2, u8), Option<LodTier>, bevy::platform::hash::FixedHasher>;

/// Whether the last selection drew a quadrant of the chunk's own tier in the cells that the chunk
/// covers.
fn chunk_is_drawn(key: ChunkKey, origin: LodOrigin, applied: &AppliedSelection) -> bool {
    let side = i64::from(key.tier.side_cells());
    let (min_x, min_y) = chunk_min_grid(key, origin);
    (0..side).any(|dy| {
        (0..side).any(|dx| {
            // A chunk of a cell range that does not fit i32 cannot have been selected.
            let (Ok(x), Ok(y)) = (i32::try_from(min_x + dx), i32::try_from(min_y + dy)) else {
                return false;
            };
            (0..4u8)
                .any(|quadrant| applied.get(&(IVec2::new(x, y), quadrant)) == Some(&Some(key.tier)))
        })
    })
}

/// Whether a resident chunk stays: it lies within its tier's unload radius, or the last selection
/// draws it. A drawn chunk goes only after the selection has moved off it, so a replacement is
/// attached before the old block is unloaded, and a quadrant that a ready parent omits keeps its
/// finer chunk (RF-S9-A3-9, unreviewed transfer).
fn retain_chunk(
    key: ChunkKey,
    origin: LodOrigin,
    worldspace_id: u32,
    center: (i64, i64),
    distances: &TerrainLodDistances,
    applied: &AppliedSelection,
) -> bool {
    key.worldspace_id == worldspace_id
        && (keep_resident_chunk(key, origin, worldspace_id, center, distances)
            || chunk_is_drawn(key, origin, applied))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scene_pending(world: &World, entity: Entity) -> bool {
    world.get::<PendingLodChunk>(entity).is_some()
}

#[cfg(test)]
pub(super) fn pending_fixture(metadata: LodChunkMetadata) -> PendingLodChunk {
    PendingLodChunk {
        metadata,
        asset: None,
        scene_spawned: false,
        hash_task: None,
        hash_verified: false,
        started: Instant::now(),
    }
}

/// Whether the distances in force changed since `previous`, which then holds them. The effective
/// distances count: the live full-detail radius forces splits and so decides which tiers a query
/// must reach (RF-S9-A3-5, unreviewed transfer).
fn take_distance_change(
    previous: &mut Option<crate::config::TerrainLodDistances>,
    config: &EngineConfig,
) -> bool {
    let current = config.lod_distances();
    let changed = previous.as_ref() != Some(&current);
    *previous = Some(current);
    changed
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_lod_chunks(
    mut commands: Commands,
    config: Res<EngineConfig>,
    space: Option<Res<ActiveSpace>>,
    environment: Option<Res<EnvironmentCatalog>>,
    database: Res<WorldDatabase>,
    origin: Res<RenderOrigin>,
    camera: Query<&Transform, With<StreamingCamera>>,
    mut streaming: ResMut<LodStreaming>,
    mut budget: ResMut<StreamingCommitBudget>,
    mut metrics: ResMut<StreamingMetrics>,
    mut profiler: ResMut<ProfilingState>,
    runtime: Option<Res<super::runtime::StreamingRuntime>>,
    loading_phase: Option<Res<super::LoadingPhase>>,
    mut previous_distances: Local<Option<crate::config::TerrainLodDistances>>,
) {
    let started = Instant::now();
    let Ok(camera) = camera.single() else {
        return;
    };
    let Some(worldspace_id) =
        lod_worldspace(config.stream_radius, space.as_deref(), config.worldspace_id)
            .and_then(|active| lod_data_worldspace(active, environment.as_deref()))
    else {
        if streaming.center.take().is_some() {
            streaming.generation = streaming.generation.wrapping_add(1);
        }
        streaming.worldspace_id = None;
        streaming.requested_queries.clear();
        streaming.pending_queries.clear();
        streaming.answered_queries.clear();
        streaming.applied_selection.clear();
        streaming.query_retries.clear();
        streaming.pending_chunks.clear();
        streaming.queued_retry_chunks.clear();
        streaming.chunks.retain(|key, status| {
            if let Some(root) = status.root() {
                commands.entity(root).try_despawn();
            }
            profiler.event(format!("{key:?}"), "unloaded", None);
            false
        });
        update_counts(&streaming, &mut metrics, &mut profiler);
        profiler.record_elapsed("lod/plan", started);
        return;
    };

    let center = streaming_center(config.acceptance_screenshot.is_some(), origin.0, camera);
    let distances_changed = take_distance_change(&mut previous_distances, &config);
    if distances_changed {
        // Resident patches keep their chunks when a distance changes, so no load or removal event
        // would otherwise re-select their tier while the camera stands still.
        streaming.visibility_dirty = true;
    }
    if streaming.worldspace_id != Some(worldspace_id) {
        streaming.level32_present = false;
    }
    let terrain = streaming.terrain_distances(config.lod_distances());
    if streaming.center != Some(center)
        || streaming.worldspace_id != Some(worldspace_id)
        || distances_changed
    {
        streaming.move_center(center, worldspace_id, &terrain);
    }
    let generation = streaming.generation;
    for tier in LodTier::ALL {
        if runtime
            .as_ref()
            .is_some_and(|runtime| !runtime.cell_requests_allowed())
        {
            break;
        }
        if !streaming.query_ready(tier, Instant::now()) {
            continue;
        }
        let query = query_for(
            worldspace_id,
            tier,
            center,
            query_unload_radius(terrain.reach_cells(tier)),
        );
        match database.request_lod_chunks(generation, query) {
            Ok(()) => {
                streaming.query_submitted(tier);
                metrics.lod_queries_submitted = metrics.lod_queries_submitted.saturating_add(1);
                profiler.increment("lod/queries_submitted", 1);
            }
            Err(error) => {
                metrics.lod_query_submission_failures =
                    metrics.lod_query_submission_failures.saturating_add(1);
                debug!(?tier, %error, "terrain LOD query will be retried");
            }
        }
    }
    metrics.pending_lod_queries = streaming.pending_queries.len();

    let center64 = (i64::from(center.x), i64::from(center.y));
    let applied = std::mem::take(&mut streaming.applied_selection);
    streaming.chunks.retain(|key, status| {
        let keep = retain_chunk(
            *key,
            status.origin(),
            worldspace_id,
            center64,
            &terrain,
            &applied,
        );
        if !keep {
            if let Some(root) = status.root() {
                commands.entity(root).try_despawn();
            }
            profiler.event(format!("{key:?}"), "unloaded", None);
        }
        keep
    });
    streaming.applied_selection = applied;
    let generation = streaming.generation;
    streaming
        .pending_chunks
        .retain(|(queued_generation, _, _)| *queued_generation == generation);
    let resident_keys: HashSet<_> = streaming.chunks.keys().copied().collect();
    streaming
        .queued_retry_chunks
        .retain(|key| resident_keys.contains(key));
    enqueue_due_lod_retries(&mut streaming, Instant::now());
    budget.reserve_for_lod(
        streaming.has_queued_chunks(),
        if loading_phase
            .as_deref()
            .is_some_and(super::LoadingPhase::is_active)
        {
            usize::MAX
        } else {
            runtime
                .as_ref()
                .and_then(|runtime| runtime.decision)
                .map_or(config.max_cell_commits_per_frame, |decision| {
                    decision.budgets.max_cell_commits
                })
        },
    );
    update_counts(&streaming, &mut metrics, &mut profiler);
    profiler.record_elapsed("lod/plan", started);
}

/// Collect LOD query results and request current chunks within the shared commit budget.
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_lod_chunks(
    mut commands: Commands,
    config: Res<EngineConfig>,
    database: Res<WorldDatabase>,
    asset_server: Res<AssetServer>,
    origin: Res<RenderOrigin>,
    mut camera_projection: Query<&mut Projection, With<StreamingCamera>>,
    mut full_streaming: ResMut<StreamingWorld>,
    mut streaming: ResMut<LodStreaming>,
    mut budget: ResMut<StreamingCommitBudget>,
    mut metrics: ResMut<StreamingMetrics>,
    mut profiler: ResMut<ProfilingState>,
    runtime: Option<Res<super::runtime::StreamingRuntime>>,
) {
    let started = Instant::now();
    for _ in 0..LOD_RESPONSE_SCAN_LIMIT {
        let Some(response) = database.try_lod_response() else {
            break;
        };
        if response.generation == streaming.generation {
            streaming.pending_queries.remove(&response.query.tier);
        }
        metrics.lod_query_responses = metrics.lod_query_responses.saturating_add(1);
        metrics.total_lod_query_micros = metrics
            .total_lod_query_micros
            .saturating_add(response.query_micros);
        metrics.max_lod_query_micros = metrics.max_lod_query_micros.max(response.query_micros);
        profiler.record_completed_latency_micros("lod/db_queue_wait", response.queue_wait_micros);
        profiler.record_completed_latency_micros("lod/db_query", response.query_micros);
        profiler
            .record_completed_latency_micros("lod/db_request_total", response.total_request_micros);

        if !is_current_query(&streaming, response.generation) {
            metrics.stale_lod_query_responses = metrics.stale_lod_query_responses.saturating_add(1);
            profiler.increment("lod/stale_query_responses", 1);
            continue;
        }
        match response.result {
            Err(error) => {
                metrics.failed_lod_queries = metrics.failed_lod_queries.saturating_add(1);
                let class = if error.transient {
                    LodChunkFailureClass::Transient
                } else {
                    LodChunkFailureClass::Terminal
                };
                streaming.query_failed(response.query.tier, class, Instant::now());
                warn!(?response.query.tier, %error, "terrain LOD query failed");
            }
            Ok(chunks) => {
                streaming.query_retries.remove(&response.query.tier);
                streaming.answered_queries.insert(response.query.tier);
                if response.query.tier == LodTier::Tier32
                    && !chunks.is_empty()
                    && !streaming.level32_present
                {
                    streaming.level32_present = true;
                    streaming.visibility_dirty = true;
                }
                if !chunks.is_empty()
                    && let Ok(mut projection) = camera_projection.single_mut()
                    && let Projection::Perspective(perspective) = &mut *projection
                {
                    perspective.far = perspective
                        .far
                        .max(lod_camera_far(config.terrain_lod.max_reach_cells()));
                }
                if let Some(first) = chunks.first() {
                    let next_origin = IVec2::new(first.origin.grid_x, first.origin.grid_y);
                    if streaming.grid_origin != next_origin {
                        streaming.grid_origin = next_origin;
                        streaming.visibility_dirty = true;
                    }
                }
                streaming.pending_chunks.extend(
                    chunks
                        .into_iter()
                        .map(|metadata| (response.generation, metadata, None)),
                );
            }
        }
    }

    if config.prioritize_streaming
        && let Some(center) = streaming.center
    {
        streaming
            .pending_chunks
            .make_contiguous()
            .sort_by_key(|(_, metadata, _)| {
                let min = chunk_min_grid(metadata.key, metadata.origin);
                let side = i64::from(metadata.key.tier.side_cells());
                let dx = min.0 + side / 2 - i64::from(center.x);
                let dy = min.1 + side / 2 - i64::from(center.y);
                (
                    i128::from(dx) * i128::from(dx) + i128::from(dy) * i128::from(dy),
                    metadata.key.tier,
                    metadata.key.anchor.y,
                    metadata.key.anchor.x,
                )
            });
    }
    while budget.remaining > 0 {
        if budget.elapsed_limit_reached(runtime.as_deref(), &config) {
            break;
        }
        let Some((generation, metadata, retry_attempt)) = streaming.pending_chunks.pop_front()
        else {
            break;
        };
        if retry_attempt.is_some() {
            streaming.queued_retry_chunks.remove(&metadata.key);
        }
        if generation != streaming.generation || streaming.center.is_none() {
            metrics.stale_lod_query_responses = metrics.stale_lod_query_responses.saturating_add(1);
            continue;
        }
        let center = streaming.center.unwrap();
        if !chunk_within_radius(
            metadata.key,
            metadata.origin,
            (i64::from(center.x), i64::from(center.y)),
            query_unload_radius(
                streaming
                    .terrain_distances(config.lod_distances())
                    .reach_cells(metadata.key.tier),
            ),
        ) {
            continue;
        }
        let retry_count = match retry_attempt {
            Some(retry_attempt) => {
                let Some(LodChunkStatus::Failed {
                    retry_count,
                    retry_at: Some(retry_at),
                    ..
                }) = streaming.chunks.get(&metadata.key)
                else {
                    continue;
                };
                if retry_count.saturating_add(1) != retry_attempt || Instant::now() < *retry_at {
                    continue;
                }
                retry_attempt
            }
            None => {
                if streaming.chunks.contains_key(&metadata.key) {
                    continue;
                }
                0
            }
        };
        if let Some(identity) = &streaming.build_identity {
            if identity != &metadata.build_identity {
                metrics.failed_lod_chunks = metrics.failed_lod_chunks.saturating_add(1);
                error!(
                    ?metadata.key,
                    expected = identity,
                    actual = metadata.build_identity,
                    "terrain LOD chunk belongs to a different asset build"
                );
                streaming.chunks.insert(
                    metadata.key,
                    LodChunkStatus::Failed {
                        origin: metadata.origin,
                        metadata,
                        retry_count: 0,
                        retry_at: None,
                    },
                );
                continue;
            }
        } else {
            streaming.build_identity = Some(metadata.build_identity.clone());
        }

        let key = metadata.key;
        let chunk_origin = metadata.origin;
        let min_grid = chunk_min_grid(key, metadata.origin);
        let schedule_scenes = requests::enabled(&config);
        let asset = if schedule_scenes {
            None
        } else {
            let scene_path = GltfAssetLabel::Scene(0).from_asset(metadata.payload_path.clone());
            // Bevy's load request restarts an asset whose cached load state is Failed.
            let handle = asset_server.load(scene_path);
            profiler.observe_scene(handle.id(), &asset_server);
            Some(handle)
        };
        let hash_task = if schedule_scenes {
            None
        } else {
            let expected_hash = metadata.content_hash.clone();
            let hash_path = config.assets_dir.join(&metadata.payload_path);
            Some(
                IoTaskPool::get()
                    .spawn(async move { verify_payload_hash(hash_path, expected_hash) }),
            )
        };
        let request = schedule_scenes.then(|| {
            use bevy::math::DVec3;
            let sequence = full_streaming.next_model_sequence;
            full_streaming.next_model_sequence = sequence.saturating_add(1);
            let side = f64::from(metadata.key.tier.side_cells()) * f64::from(CELL_SIZE);
            requests::SceneRequest {
                path: metadata.payload_path.clone(),
                cell: None,
                coarse_terrain: true,
                retry_cleanup: None,
                content_identity: Some(metadata.content_hash.clone()),
                sequence,
                center: DVec3::new(
                    min_grid.0 as f64 * f64::from(CELL_SIZE) + side * 0.5,
                    0.0,
                    -(min_grid.1 as f64 * f64::from(CELL_SIZE) + side * 0.5),
                ),
                radius: Some(side * std::f64::consts::SQRT_2 * 0.5),
                collision_candidate: false,
                handle: None,
                started: Instant::now(),
                allow_retry: retry_count > 0,
            }
        });
        let local_grid_x = min_grid.0 - i64::from(origin.0.x);
        let local_grid_y = min_grid.1 - i64::from(origin.0.y);
        let root = commands
            .spawn((
                Name::new(format!(
                    "LOD {:?} chunk {},{}",
                    key.tier, key.anchor.x, key.anchor.y
                )),
                LodChunkRoot {
                    key,
                    generation,
                    origin: metadata.origin,
                    retry_count,
                },
                LodChunkGridOrigin {
                    grid_x: min_grid.0,
                    grid_y: min_grid.1,
                },
                Transform::from_xyz(
                    local_grid_x as f32 * CELL_SIZE,
                    0.0,
                    -(local_grid_y as f32) * CELL_SIZE,
                ),
                Visibility::Hidden,
                PendingLodChunk {
                    metadata,
                    asset: asset.clone(),
                    scene_spawned: false,
                    hash_task,
                    hash_verified: false,
                    started: Instant::now(),
                },
            ))
            .id();
        if let Some(handle) = asset {
            commands.entity(root).insert(WorldAssetRoot(handle));
        }
        if let Some(request) = request {
            commands.entity(root).insert(request);
        }
        streaming.chunks.insert(
            key,
            LodChunkStatus::Loading {
                root,
                generation,
                origin: chunk_origin,
            },
        );
        budget.remaining -= 1;
        budget.commits = budget.commits.saturating_add(1);
        metrics.lod_chunks_requested = metrics.lod_chunks_requested.saturating_add(1);
        profiler.increment("lod/chunks_requested", 1);
        profiler.event(format!("{key:?}"), "requested", None);
    }
    update_counts(&streaming, &mut metrics, &mut profiler);
    profiler.record_elapsed("lod/collect", started);
}

/// Start the existing integrity check only after this chunk's shared scene job is admitted.
pub(super) fn start_admitted_chunk(world: &mut World, entity: Entity, handle: Handle<WorldAsset>) {
    let assets = world.resource::<EngineConfig>().assets_dir.clone();
    let Some(mut pending) = world.get_mut::<PendingLodChunk>(entity) else {
        return;
    };
    if pending.asset.is_some() {
        return;
    }
    let path = assets.join(&pending.metadata.payload_path);
    let expected_hash = pending.metadata.content_hash.clone();
    pending.asset = Some(handle);
    pending.hash_task =
        Some(IoTaskPool::get().spawn(async move { verify_payload_hash(path, expected_hash) }));
}

/// Component marking one LOD water node (`water_cell_<x>_<y>` or `water_block`) discovered from
/// a `.btr`-imported terrain chunk GLB (SPEC-9 A4).
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LodWaterSurface {
    pub tier: LodTier,
    pub block_origin: IVec2,
    /// `Some(cell)` for segmented width-4 water (RF-S9-A4-12), `None` for whole-block water
    /// (RF-S9-A4-13).
    pub segment_cell: Option<IVec2>,
}

#[derive(SystemParam)]
pub(super) struct LodWaterMaterials<'w, 's> {
    config: Option<Res<'w, EngineConfig>>,
    materials: Option<ResMut<'w, Assets<WaterMaterial>>>,
    reflection: Option<Res<'w, WaterReflectionTexture>>,
    transforms: Query<'w, 's, &'static Transform>,
    parents: Query<'w, 's, &'static ChildOf>,
}

impl LodWaterMaterials<'_, '_> {
    fn material_handle(&mut self, streaming: &mut LodStreaming) -> Option<Handle<WaterMaterial>> {
        let (use_reflections, use_cubemap) = self.config.as_deref().map_or((true, true), |c| {
            (c.use_water_reflections, c.use_cube_map_reflections)
        });
        if let Some((cached_refl, cached_cube, handle)) = &streaming.lod_water_material
            && *cached_refl == use_reflections
            && *cached_cube == use_cubemap
        {
            return Some(handle.clone());
        }
        let materials = self.materials.as_deref_mut()?;
        let reflection = self.reflection.as_deref().map(|r| r.0.clone());
        let handle = materials.add(WaterMaterial {
            base: StandardMaterial {
                base_color: water_deep_color(DEFAULT_WATER_DEEP_COLOR, [255, 255, 255]),
                metallic: 0.15,
                perceptual_roughness: 0.06,
                reflectance: 0.9,
                alpha_mode: AlphaMode::Opaque,
                // STAND-IN(#1236): opaque without blending/transmission until RF-S9-A4-11 is captured.
                specular_transmission: 0.0,
                ..default()
            },
            extension: WaterExtension::for_lod(reflection, use_reflections, use_cubemap),
        });
        streaming.lod_water_material = Some((use_reflections, use_cubemap, handle.clone()));
        Some(handle)
    }
}

/// Validate loaded LOD chunks and record completion latency or schedule retries for failures.
#[allow(clippy::too_many_arguments)]
pub(super) fn track_lod_readiness(
    mut commands: Commands,
    asset_server: Res<AssetServer>,
    world_assets: Res<Assets<WorldAsset>>,
    meshes: Res<Assets<Mesh>>,
    children: Query<&Children>,
    names: (Query<&Name>, Query<&GltfMaterialName>),
    mesh_handles: Query<&Mesh3d>,
    materials: Query<&MeshMaterial3d<StandardMaterial>>,
    mut material_assets: ResMut<Assets<StandardMaterial>>,
    mut images: ResMut<Assets<Image>>,
    mut noise: LandNoiseMaterials,
    mut water: LodWaterMaterials,
    profile: Res<VisualProfile>,
    mut pending_chunks: Query<(Entity, &LodChunkRoot, &mut PendingLodChunk)>,
    mut streaming: ResMut<LodStreaming>,
    telemetry: (ResMut<StreamingMetrics>, ResMut<ProfilingState>),
) {
    let (names, material_names) = names;
    let (mut metrics, mut profiler) = telemetry;
    let started = Instant::now();
    if noise.loading(&asset_server) {
        return;
    }
    // A failed or dimension-mismatched noise load leaves the chunks on their original materials.
    let noise_image = noise.loaded(&asset_server).filter(|handle| {
        let Some(image) = images.get(handle) else {
            return true;
        };
        match crate::texture_binding::check_image(
            image,
            crate::texture_binding::TextureSlotExpectation::FLAT_2D_LINEAR,
        ) {
            Ok(()) => true,
            Err(mismatch) => {
                crate::texture_binding::report_mismatch(
                    "terrain_lod",
                    "terrain_lod.land_noise",
                    &crate::texture_binding::texture_path_label(handle),
                    &mismatch,
                );
                false
            }
        }
    });
    for (entity, root, mut pending) in &mut pending_chunks {
        let Some(asset) = pending.asset.clone() else {
            continue;
        };
        let load_failure =
            asset_server
                .get_load_states(asset.id())
                .and_then(|(load, _, recursive)| match (load, recursive) {
                    (LoadState::Failed(error), _) => Some(classify_asset_load_failure(&error)),
                    (_, RecursiveDependencyLoadState::Failed(error)) => {
                        Some(classify_asset_load_failure(&error))
                    }
                    _ => None,
                });
        if let Some(failure) = load_failure {
            fail_chunk(
                (entity, root),
                &pending.metadata,
                failure,
                &mut commands,
                &mut streaming,
                &mut metrics,
                &mut profiler,
            );
            continue;
        }

        if !pending.hash_verified {
            let Some(task) = pending.hash_task.as_ref() else {
                continue;
            };
            if !task.is_finished() {
                continue;
            }
            let task = pending.hash_task.take().expect("finished hash task exists");
            match block_on(task) {
                Ok(()) => pending.hash_verified = true,
                Err(reason) => {
                    fail_chunk(
                        (entity, root),
                        &pending.metadata,
                        reason,
                        &mut commands,
                        &mut streaming,
                        &mut metrics,
                        &mut profiler,
                    );
                    continue;
                }
            }
        }

        if !pending.scene_spawned
            || !asset_server.is_loaded_with_dependencies(asset.id())
            || world_assets.get(&asset).is_none()
        {
            continue;
        }

        let ValidatedScene { patches, block } = match validate_lod_scene(
            entity,
            &pending.metadata,
            &children,
            &names,
            &mesh_handles,
            &meshes,
        ) {
            Ok(scene) => scene,
            Err(reason) => {
                fail_chunk(
                    (entity, root),
                    &pending.metadata,
                    LodChunkFailure::terminal(reason),
                    &mut commands,
                    &mut streaming,
                    &mut metrics,
                    &mut profiler,
                );
                continue;
            }
        };
        if !profile.decodes_colour_srgb()
            && adopt_raw_lod_colour_textures(
                entity,
                &children,
                &materials,
                &material_assets,
                &mut images,
            ) > 0
        {
            warn!(
                "LOD chunk {} reached readiness with an sRGB albedo; it was retagged here and \
                 uploads a second time",
                pending.metadata.payload_path
            );
        }
        // Every node that carries a terrain mesh: a quadrant of the cut layout, or the block of a
        // whole-block chunk.
        let surfaces: Vec<Entity> = patches
            .iter()
            .map(|(node, _)| *node)
            .chain(block.iter().map(|(node, _)| *node))
            .collect();
        if !profile.decodes_colour_srgb() {
            mark_retail_lod_materials(&surfaces, &children, &materials, &mut material_assets);
        }
        let mut chunk_materials = HashMap::new();
        let mut overlay = None;
        let noise_enabled = f32::from(noise_image.is_some());
        // Retail subtracts (230 + transformedZ / 1e9) before multiplying by block width (4, 8, or
        // 16); Mudcrab converter pre-scales chunk positions into world units (`Transform::IDENTITY`).
        let width_scale = root.key.tier.side_cells() as f32;
        for patch in &surfaces {
            if let (Some(noisy_materials), Some(overlap), Ok(primitives)) = (
                noise.materials.as_deref_mut(),
                noise.overlap.as_deref(),
                children.get(*patch),
            ) {
                for primitive in primitives.iter() {
                    if let Ok(material) = materials.get(primitive)
                        && let Some(base) = material_assets.get(&material.0)
                    {
                        if overlay.is_none()
                            && let Some(diffuse) = &base.base_color_texture
                            && material_names.get(primitive).is_ok_and(|name| {
                                name.0 == shared::lod::RETAIL_TERRAIN_MATERIAL_NAME
                            })
                        {
                            overlay = Some(TerrainLodOverlay(diffuse.clone()));
                        }
                        let handle = chunk_materials.entry(material.0.id()).or_insert_with(|| {
                            let mut base = base.clone();
                            // Bevy skips Group 3 on `Opaque` depth-only prepasses, which strips the
                            // vertex-shader uniform binding (`@binding(102)`) needed by
                            // `terrain_lod_prepass.wgsl`. `Mask(0.0)` keeps Group 3 bound without
                            // discarding any texels.
                            if base.alpha_mode == AlphaMode::Opaque {
                                base.alpha_mode = AlphaMode::Mask(0.0);
                            }
                            noisy_materials.add(NoisyTerrainLodMaterial {
                                base,
                                extension: LandNoise {
                                    image: noise_image.clone(),
                                    overlap: overlap.0.clone(),
                                    settings: TerrainLodSettings {
                                        flags: Vec4::new(
                                            noise_enabled,
                                            LOD_LAND_DROP_AMOUNT,
                                            width_scale,
                                            0.0,
                                        ),
                                    },
                                },
                            })
                        });
                        commands
                            .entity(primitive)
                            .remove::<MeshMaterial3d<StandardMaterial>>()
                            .insert(MeshMaterial3d(handle.clone()));
                    }
                }
            }
            unshadow_lod_primitives(*patch, &children, &mesh_handles, &mut commands);
        }
        for (patch, coverage) in &patches {
            commands
                .entity(*patch)
                .insert((*coverage, TerrainSurfaceReady, Visibility::Hidden));
        }
        if let Some((node, coverage)) = &block {
            commands
                .entity(*node)
                .insert((*coverage, TerrainSurfaceReady, Visibility::Hidden));
        }
        collect_lod_water_nodes(
            entity,
            root.key,
            &children,
            &names,
            &mesh_handles,
            &mut water,
            &mut streaming,
            &mut commands,
        );
        if let Some(overlay) = overlay {
            commands.entity(entity).insert(overlay);
        }
        commands.entity(entity).insert(Visibility::Inherited);
        commands.entity(entity).remove::<PendingLodChunk>();
        if let Some(LodChunkStatus::Loading {
            root: expected_root,
            generation,
            origin,
        }) = streaming.chunks.get(&root.key).cloned()
            && expected_root == entity
            && generation == root.generation
        {
            streaming.chunks.insert(
                root.key,
                LodChunkStatus::Ready {
                    root: entity,
                    origin,
                },
            );
        }
        metrics.lod_chunks_ready = metrics.lod_chunks_ready.saturating_add(1);
        metrics.ready_lod_terrain_patches = metrics
            .ready_lod_terrain_patches
            .saturating_add(surfaces.len() as u64);
        profiler.increment("lod/chunks_ready", 1);
        profiler.increment("lod/terrain_patches_ready", surfaces.len() as u64);
        profiler.record_completed_latency_elapsed("lod/chunk_ready", pending.started);
        profiler.event(format!("{:?}", root.key), "ready", None);
        // A whole block is one mesh and one draw: there is nothing to merge.
        if !patches.is_empty() {
            commands
                .entity(entity)
                .insert(terrain_batching::PendingLodTerrainBatching {
                    source: asset,
                    patches,
                });
        }
    }
    update_counts(&streaming, &mut metrics, &mut profiler);
    profiler.record_elapsed("lod/readiness", started);
}

/// Batching shares the streaming commit time budget and offloads `Mesh::merge` onto
/// `AsyncComputeTaskPool`. Multiple prepared chunks can install per frame within the time budget.
#[allow(clippy::too_many_arguments)]
pub(super) fn batch_ready_lod_chunks(
    mut commands: Commands,
    config: Res<EngineConfig>,
    mut budget: ResMut<StreamingCommitBudget>,
    mut meshes: ResMut<Assets<Mesh>>,
    preparation: terrain_batching::LodBatchPreparation,
    activation: terrain_batching::LodBatchActivation,
    children: Query<&Children>,
    names: Query<&Name>,
    mesh_handles: Query<&Mesh3d>,
    pending: Query<(
        Entity,
        &LodChunkRoot,
        &terrain_batching::PendingLodTerrainBatching,
    )>,
    mut in_flight: Query<(
        Entity,
        &LodChunkRoot,
        &mut terrain_batching::LodTerrainBatchTask,
    )>,
    mut streaming: ResMut<LodStreaming>,
    mut profiler: ResMut<ProfilingState>,
) {
    streaming.terrain_batch_commit_used = false;
    let pending_dispatch = pending.iter().len();
    let mut in_flight_count = in_flight.iter().len();
    let pending_cpu = pending_dispatch + in_flight_count;
    let pending_gpu = activation.pending_count();
    // Derived batches retain source scene assets and allocate additional meshes outside the
    // scene-admission ledger. While request controls are enabled, the original hierarchy stays
    // active and no batch is activated. Fixed mode can batch when request controls are off.
    if requests::enabled(&config) {
        if pending_cpu != 0 && !streaming.terrain_batch_controls_warned {
            warn!(
                "terrain LOD batching disabled with streaming admission/control limits; original meshes remain active until generated retained-byte reservations are supported"
            );
            streaming.terrain_batch_controls_warned = true;
        }
        for (entity, _, _) in &pending {
            commands
                .entity(entity)
                .remove::<terrain_batching::PendingLodTerrainBatching>();
        }
        for (entity, _, _) in &in_flight {
            commands
                .entity(entity)
                .remove::<terrain_batching::LodTerrainBatchTask>();
        }
        record_terrain_batch_progress(&mut streaming, &mut profiler, 0, pending_gpu);
        return;
    }
    record_terrain_batch_progress(&mut streaming, &mut profiler, pending_cpu, pending_gpu);
    if !preparation.has_render_backend() {
        for (entity, _, _) in &pending {
            commands
                .entity(entity)
                .remove::<terrain_batching::PendingLodTerrainBatching>();
        }
        for (entity, _, _) in &in_flight {
            commands
                .entity(entity)
                .remove::<terrain_batching::LodTerrainBatchTask>();
        }
        return;
    }
    if !terrain_batch_time_available(&budget, config.max_commit_micros_per_frame) {
        return;
    }

    let started = Instant::now();
    let batch_budget_micros = config
        .max_commit_micros_per_frame
        .min(TERRAIN_BATCH_FRAME_BUDGET_MICROS);

    let mut finished: Vec<_> = in_flight
        .iter()
        .filter_map(|(entity, root, task)| {
            task.task
                .as_ref()
                .is_some_and(Task::is_finished)
                .then_some((root.generation, root.key, entity))
        })
        .collect();
    finished.sort_unstable();

    let mut installed_or_failed = 0usize;
    let mut committed = 0u64;
    for (_, key, entity) in finished {
        if installed_or_failed > 0
            && (started.elapsed().as_micros() >= u128::from(batch_budget_micros)
                || !terrain_batch_time_available(&budget, config.max_commit_micros_per_frame))
        {
            break;
        }
        let Ok((_, _, mut task)) = in_flight.get_mut(entity) else {
            continue;
        };
        let source = task.source.clone();
        let prepared_visibility_revision = task.visibility_revision;
        let Some(completed) = task.task.take() else {
            continue;
        };
        match block_on(completed) {
            Ok(batches) => {
                streaming.terrain_batch_prepared_chunks += 1;
                profiler.increment("lod/terrain_batch_chunks_prepared", 1);
                profiler.increment("lod/terrain_batches_created", batches.len() as u64);
                terrain_batching::install(
                    entity,
                    source,
                    batches,
                    &children,
                    Some(&names),
                    &mut commands,
                    &mut meshes,
                    preparation.upload_readiness(),
                );
                streaming.submission_dirty = true;
                if prepared_visibility_revision != streaming.visibility_revision {
                    streaming.visibility_dirty = true;
                }
                budget.commits = budget.commits.saturating_add(1);
                committed += 1;
            }
            Err(reason) => {
                streaming.terrain_batch_fallback_chunks += 1;
                debug!(?key, %reason, "terrain LOD keeps its original scene hierarchy");
                profiler.increment("lod/terrain_batch_fallback_chunks", 1);
            }
        }
        commands
            .entity(entity)
            .remove::<terrain_batching::LodTerrainBatchTask>();
        in_flight_count = in_flight_count.saturating_sub(1);
        installed_or_failed += 1;
    }

    let mut queued: Vec<_> = pending
        .iter()
        .map(|(entity, root, _)| (root.generation, root.key, entity))
        .collect();
    queued.sort_unstable();

    let mut dispatched_or_failed = 0usize;
    for (_, key, entity) in queued {
        if in_flight_count >= MAX_IN_FLIGHT_TERRAIN_BATCH_TASKS {
            break;
        }
        if (installed_or_failed > 0 || dispatched_or_failed > 0)
            && (started.elapsed().as_micros() >= u128::from(batch_budget_micros)
                || !terrain_batch_time_available(&budget, config.max_commit_micros_per_frame))
        {
            break;
        }
        let Ok((_, _, item)) = pending.get(entity) else {
            continue;
        };
        match preparation.start_task(
            entity,
            item.source.clone(),
            streaming.visibility_revision,
            &item.patches,
            &children,
            &names,
            &mesh_handles,
            &meshes,
        ) {
            Ok(task) => {
                commands
                    .entity(entity)
                    .remove::<terrain_batching::PendingLodTerrainBatching>()
                    .insert(task);
                in_flight_count += 1;
            }
            Err(reason) => {
                streaming.terrain_batch_fallback_chunks += 1;
                debug!(?key, %reason, "terrain LOD keeps its original scene hierarchy");
                profiler.increment("lod/terrain_batch_fallback_chunks", 1);
                commands
                    .entity(entity)
                    .remove::<terrain_batching::PendingLodTerrainBatching>();
            }
        }
        dispatched_or_failed += 1;
    }

    let remaining_cpu = pending_dispatch.saturating_sub(dispatched_or_failed) + in_flight_count;
    record_terrain_batch_progress(&mut streaming, &mut profiler, remaining_cpu, pending_gpu);
    if committed > 0 {
        streaming.terrain_batch_commit_used = true;
        profiler.increment("lod/terrain_batch_chunks_committed", committed);
    }
    if installed_or_failed > 0 || dispatched_or_failed > 0 {
        profiler.record_elapsed("lod/terrain_batch_commit", started);
    }
}

fn record_terrain_batch_progress(
    streaming: &mut LodStreaming,
    profiler: &mut ProfilingState,
    pending_cpu: usize,
    pending_gpu: usize,
) {
    streaming.terrain_batch_pending_cpu_chunks = pending_cpu;
    profiler.set_gauge("lod/pending_terrain_batch_chunks", pending_cpu as f64);
    profiler.set_gauge(
        "lod/pending_initial_terrain_upload_chunks",
        pending_gpu as f64,
    );
    let report = (
        streaming.terrain_batch_prepared_chunks,
        streaming.terrain_batch_activated_chunks,
        streaming.terrain_batch_fallback_chunks,
    );
    if pending_cpu == 0
        && pending_gpu == 0
        && report.0 != 0
        && streaming.terrain_batch_completion_report != Some(report)
    {
        streaming.terrain_batch_completion_report = Some(report);
        info!(
            prepared_chunks = report.0,
            activated_chunks = report.1,
            fallback_chunks = report.2,
            "terrain LOD batching queue drained; current initial replacements are GPU-ready"
        );
        profiler.event(
            "terrain LOD batching",
            "initial_uploads_drained",
            Some(report.1 as f64),
        );
    }
}

fn terrain_batch_time_available(budget: &StreamingCommitBudget, max_micros: u64) -> bool {
    budget.frame_started.elapsed().as_micros() < u128::from(max_micros)
}

/// One terrain patch that is ready to draw, as the index remembers it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct IndexedPatch {
    key: (IVec2, u8),
    tier: LodTier,
}

/// The ready LOD patches of one grid cell quadrant.
#[derive(Default)]
struct QuadrantPatches {
    /// Ready LOD patches of the quadrant, one per tier in practice.
    lod: Vec<(LodTier, Entity)>,
    /// The tier last applied to the `lod` patches' visibility.
    selected: Option<LodTier>,
    /// How many of the `lod` patches that selection draws.
    visible: usize,
}

impl QuadrantPatches {
    fn is_empty(&self) -> bool {
        self.lod.is_empty()
    }
}

/// Ready terrain LOD patches grouped by grid cell quadrant, kept up to date from component
/// additions and removals instead of being rebuilt from every patch entity.
///
/// A far terrain ring holds tens of thousands of LOD patch entities, and the camera moving used
/// to scan all of them twice and rebuild two hash maps (about 12 ms, up to 40 ms). Here a move
/// only recomputes the selected tier of each quadrant and writes the visibility of the quadrants
/// whose selection changed, which is a ring of patches around the tier boundaries. Batched
/// coverage is reselected from the full index map on each refresh, so a refresh visits every held
/// quadrant even though it writes only the changed ones.
///
/// Near-to-LOD takeover does not hide LOD land here (#948): [`update_terrain_lod_overlap`] passes
/// the loaded near-terrain rectangle to the LOD vertex shader, which lowers LOD vertices inside it.
/// Only `XCLC` land-hide flags ([`HiddenTerrainQuadrants`]) suppress LOD quadrants on the CPU.
///
/// This system owns the `Visibility` of ready LOD patches: a patch that something else shows or
/// hides is not corrected until its quadrant's selection changes or a patch in it comes or goes.
/// A patch enters the index only through `Added<TerrainSurfaceReady>` (a patch is never given
/// coverage after readiness), and leaves it through the removal messages, which Bevy keeps for
/// about two updates, so the system must run every `Update`, not behind a run condition.
#[derive(Default)]
pub(super) struct TerrainLodIndex {
    patches: HashMap<Entity, IndexedPatch>,
    quadrants: HashMap<(IVec2, u8), QuadrantPatches>,
    /// Quadrants whose patches changed since their visibility was last applied.
    changed: HashSet<(IVec2, u8)>,
    /// Quadrants that retained batches covered at the last refresh: the next refresh's capacity.
    batch_quadrants: usize,
    ready_lod_patches: usize,
    visible_lod_patches: usize,
    /// Level-32 chunks drawn whole, by their block node.
    blocks: HashMap<Entity, TerrainBlockCoverage>,
    /// A block came or went since the last refresh: the quadrants it stands for must be selected
    /// again.
    blocks_changed: bool,
}

/// The ready level-32 blocks, as the quadrant selection sees them: a ready block counts as an
/// available level-32 tier for every quadrant it covers (RF-S9-A3-9, unreviewed transfer).
struct BlockAvailability {
    origin: IVec2,
    ready: HashSet<IVec2>,
}

impl BlockAvailability {
    /// The availability bit of the level-32 tier at `cell`, or 0.
    fn bits(&self, cell: IVec2) -> u8 {
        if self.ready.is_empty() {
            return 0;
        }
        let anchor = (cell - self.origin).div_euclid(IVec2::splat(LodTier::Tier32.side_cells()));
        if self.ready.contains(&anchor) {
            LodTier::Tier32 as u8
        } else {
            0
        }
    }
}

impl TerrainLodIndex {
    /// Records a ready whole-block node.
    fn insert_block(&mut self, entity: Entity, coverage: TerrainBlockCoverage) {
        if self.blocks.insert(entity, coverage) != Some(coverage) {
            self.blocks_changed = true;
        }
    }

    /// Forgets a whole-block node that is gone or no longer ready. Returns whether it was indexed.
    fn remove_block(&mut self, entity: Entity) -> bool {
        let removed = self.blocks.remove(&entity).is_some();
        self.blocks_changed |= removed;
        removed
    }

    /// Records a ready LOD patch, moving it when the entity was already indexed under another key.
    fn insert(&mut self, entity: Entity, patch: IndexedPatch) {
        if let Some(known) = self.patches.get(&entity) {
            if *known == patch {
                return;
            }
            self.remove(entity, true);
        }
        let quadrant = self.quadrants.entry(patch.key).or_default();
        quadrant.lod.push((patch.tier, entity));
        self.ready_lod_patches += 1;
        self.patches.insert(entity, patch);
        self.changed.insert(patch.key);
    }

    /// Forgets a patch that is no longer ready or no longer exists. `invalidate` stays false for
    /// sources a batch just replaced: the transfer set vouches for those removals, so their
    /// quadrant must not be treated as externally changed and the visibility revision must not
    /// move. The ready and visible tallies still track the departure either way, because the
    /// replacement pass may skip applying that quadrant for the rest of the frame. A quiet
    /// removal that empties its quadrant drops the quadrant too: nothing would mark it changed,
    /// and the batch-only selection answers the same key from the replacement's retained tiers.
    fn remove(&mut self, entity: Entity, invalidate: bool) -> Option<IndexedPatch> {
        let patch = self.patches.remove(&entity)?;
        let mut drop_quadrant = false;
        if let Some(quadrant) = self.quadrants.get_mut(&patch.key) {
            if let Some(position) = quadrant.lod.iter().position(|(_, e)| *e == entity) {
                quadrant.lod.swap_remove(position);
                self.ready_lod_patches = self.ready_lod_patches.saturating_sub(1);
                if quadrant.selected == Some(patch.tier) {
                    quadrant.visible = quadrant.visible.saturating_sub(1);
                    self.visible_lod_patches = self.visible_lod_patches.saturating_sub(1);
                }
            }
            drop_quadrant = !invalidate && quadrant.is_empty();
        }
        if drop_quadrant {
            self.quadrants.remove(&patch.key);
        }
        if invalidate {
            self.changed.insert(patch.key);
        }
        Some(patch)
    }
}

type LodPatchFilter = (With<TerrainCoverage>, Without<super::TerrainPatch>);

/// Whether each block that the hold walk asked about was drawing, at one selection revision.
type HeldCache = Option<(u64, HashMap<TerrainBlock, bool>)>;

/// Whether the last selection drew `block`'s own tier: a whole level-32 block is visible, or a
/// quadrant of the block selected its tier. The selection record includes quadrants that a
/// finalized batch draws, and the quadrants of a level-32 chunk in the older quadrant layout, which
/// has no block node. This says that the block draws somewhere; whether it owned the selection is
/// [`SplitTests::decided`]. A block that no selection drew has nothing to hold (RF-S9-A3-9,
/// unreviewed transfer).
fn block_was_drawn(
    applied: &AppliedSelection,
    blocks: &HashMap<Entity, TerrainBlockCoverage>,
    block: TerrainBlock,
    origin: IVec2,
    block_visible: impl Fn(Entity) -> bool,
) -> bool {
    let Some(tier) = LodTier::from_side_cells(block.level()) else {
        return false;
    };
    let min = block.min_cell(origin);
    if tier == LodTier::Tier32
        && blocks
            .iter()
            .any(|(&entity, coverage)| coverage.min == min && block_visible(entity))
    {
        return true;
    }
    (0..block.level()).any(|dy| {
        (0..block.level()).any(|dx| {
            let cell = min + IVec2::new(dx, dy);
            (0..4u8).any(|quadrant| applied.get(&(cell, quadrant)) == Some(&Some(tier)))
        })
    })
}

/// Decides which blocks stay whole although their split test is true: the handoff rule of the
/// terrain tree.
///
/// Invariant (RF-S9-A3-9, unreviewed transfer; the retail time between attach and removal is
/// unknown, so this rule is Mudcrab's): a block that was drawing is replaced by its children only
/// in a pass where every child it lists is ready and its child tier has answered. The `candidates`
/// are the ready blocks for which that is not so. A candidate stays whole when it drew whole in the
/// last selection (it was the wanted block, [`SplitTests::decided`], and it drew), or when it is the
/// successor of a block that did: every ancestor between them splits
/// and is not itself held, so the candidate is the surface that takes over. The walk runs from the
/// widest block down and decides each block once, so a chain of handoffs (32, then 16, then 8)
/// resolves in one pass and the next pass finds the same answer. A candidate that neither drew nor
/// succeeds a drawn block is not held: it is a parent that became ready over finer terrain that
/// already draws, or one that only stands in over a sibling that is still loading.
fn resolve_holds(
    candidates: &HashSet<TerrainBlock>,
    mut drew: impl FnMut(TerrainBlock) -> bool,
    splits: impl Fn(TerrainBlock) -> bool,
) -> HashSet<TerrainBlock> {
    let mut order: Vec<TerrainBlock> = candidates.iter().copied().collect();
    order.sort_by_key(|block| std::cmp::Reverse(block.level()));
    let mut held = HashSet::new();
    for block in order {
        let mut successor = false;
        let mut ancestor = block.parent();
        while let Some(parent) = ancestor {
            if !splits(parent) || held.contains(&parent) {
                break;
            }
            if drew(parent) {
                successor = true;
                break;
            }
            ancestor = parent.parent();
        }
        if successor || drew(block) {
            held.insert(block);
        }
    }
    held
}

/// Picks the tier a quadrant draws and, when that changed (or `apply` asks), writes the patches'
/// visibility. Returns false once the quadrant holds no patches and can be dropped.
#[allow(clippy::too_many_arguments)]
fn apply_quadrant_selection(
    key: (IVec2, u8),
    quadrant: &mut QuadrantPatches,
    wanted: Option<LodTier>,
    apply: bool,
    batch_available: &HashMap<(IVec2, u8), u8, bevy::platform::hash::FixedHasher>,
    blocks: &BlockAvailability,
    hidden_quadrants: &HashSet<(IVec2, u8)>,
    patch_visibility: &mut Query<&mut Visibility, LodPatchFilter>,
    visible_total: &mut usize,
) -> bool {
    // The index's ready tiers, any retained batch's member tiers and a ready whole block share
    // one availability byte.
    let available = quadrant
        .lod
        .iter()
        .fold(0u8, |bits, (tier, _)| bits | *tier as u8)
        | batch_available.get(&key).copied().unwrap_or(0);
    let available = available | blocks.bits(key.0);
    let selected = if hidden_quadrants.contains(&key) {
        None
    } else {
        select_tier_for_wanted(wanted, available)
    };
    if apply || selected != quadrant.selected {
        for (tier, entity) in &quadrant.lod {
            let next = if Some(*tier) == selected {
                Visibility::Inherited
            } else {
                Visibility::Hidden
            };
            if let Ok(mut visibility) = patch_visibility.get_mut(*entity)
                && *visibility != next
            {
                *visibility = next;
            }
        }
        quadrant.selected = selected;
    }
    let visible = quadrant
        .lod
        .iter()
        .filter(|(tier, _)| Some(*tier) == selected)
        .count();
    *visible_total = (*visible_total + visible).saturating_sub(quadrant.visible);
    quadrant.visible = visible;
    !quadrant.is_empty()
}

#[derive(bevy::ecs::system::SystemParam)]
pub(super) struct LodVisibilityRemovals<'w, 's> {
    coverage: RemovedComponents<'w, 's, TerrainCoverage>,
    readiness: RemovedComponents<'w, 's, TerrainSurfaceReady>,
    /// With `near_patches`, tells which of those removals were near terrain.
    removed_near_patches: RemovedComponents<'w, 's, super::TerrainPatch>,
    near_patches: Query<'w, 's, (), With<super::TerrainPatch>>,
    blocks: RemovedComponents<'w, 's, TerrainBlockCoverage>,
}

#[derive(bevy::ecs::system::SystemParam)]
pub(super) struct HiddenTerrainState<'w, 's> {
    removed: RemovedComponents<'w, 's, HiddenTerrainQuadrants>,
    added: Query<'w, 's, (), Added<HiddenTerrainQuadrants>>,
    quadrants: Query<'w, 's, &'static HiddenTerrainQuadrants>,
}

type AddedLodSurfaceFilter = (Added<TerrainSurfaceReady>, Without<super::TerrainPatch>);
type NearTerrainQuadrantItem<'a> = (
    Entity,
    &'a TerrainCoverage,
    Has<TerrainSurfaceReady>,
    Has<SwapWaiting>,
    Has<SwapPrepared>,
    Has<SwapDrawn>,
);
type NearMergedTerrainItem<'a> = (
    Entity,
    &'a MergedTerrainCoverage,
    Has<TerrainSurfaceReady>,
    Has<SwapWaiting>,
    Has<SwapPrepared>,
    Has<SwapDrawn>,
);

#[allow(clippy::too_many_arguments)]
pub(super) fn update_terrain_lod_visibility(
    config: Res<EngineConfig>,
    origin: Res<RenderOrigin>,
    camera: Query<&Transform, With<StreamingCamera>>,
    mut removals: LodVisibilityRemovals,
    mut hidden_terrain: HiddenTerrainState,
    mut streaming: ParamSet<(Res<LodStreaming>, ResMut<LodStreaming>)>,
    ready_patches: Query<(Entity, &TerrainCoverage), AddedLodSurfaceFilter>,
    ready_blocks: Query<(Entity, &TerrainBlockCoverage), AddedLodSurfaceFilter>,
    mut patch_visibility: Query<&mut Visibility, LodPatchFilter>,
    mut block_visibility: Query<
        &mut Visibility,
        (With<TerrainBlockCoverage>, Without<TerrainCoverage>),
    >,
    mut index: Local<TerrainLodIndex>,
    mut held_cache: Local<HeldCache>,
    mut batches: terrain_batching::LodBatchVisibility,
    mut budget: Option<ResMut<StreamingCommitBudget>>,
    mut metrics: ResMut<StreamingMetrics>,
    mut profiler: ResMut<ProfilingState>,
) {
    let started = Instant::now();
    let replaced_sources = std::mem::take(&mut streaming.p1().replaced_source_quadrants);
    // Drain the readers completely before expiring the transfer set. Removals the transfer set
    // vouches for leave the index quietly; any other coverage/readiness removal outside near
    // terrain is a real semantic invalidation, and absent events cannot leak tracking. Near
    // terrain readiness moves only the lowering rectangle (LOD-CV4).
    let removed_near: HashSet<Entity> = removals.removed_near_patches.read().collect();
    let mut real_removals = false;
    for entity in removals
        .coverage
        .read()
        .chain(removals.readiness.read())
        .chain(removals.blocks.read())
    {
        if index.remove_block(entity) {
            real_removals = true;
            // A block that stays alive without readiness no longer draws: the finer tiers get
            // its quadrants back, so the block must not draw over them. A despawned node has no
            // visibility to write.
            if let Ok(mut visibility) = block_visibility.get_mut(entity)
                && *visibility != Visibility::Hidden
            {
                *visibility = Visibility::Hidden;
            }
        }
        let expected = replaced_sources.contains(&entity);
        if !expected && !removals.near_patches.contains(entity) && !removed_near.contains(&entity) {
            real_removals = true;
        }
        // A patch that stays alive without readiness no longer draws. A replaced source is
        // already being despawned by its batch, so only real departures hide it here.
        if index.remove(entity, !expected).is_some()
            && !expected
            && let Ok(mut visibility) = patch_visibility.get_mut(entity)
            && *visibility != Visibility::Hidden
        {
            *visibility = Visibility::Hidden;
        }
    }
    for (entity, coverage) in &ready_patches {
        let Some(tier) = coverage.tier else {
            continue;
        };
        index.insert(
            entity,
            IndexedPatch {
                key: (coverage.grid, coverage.quadrant),
                tier,
            },
        );
    }
    for (entity, coverage) in &ready_blocks {
        index.insert_block(entity, *coverage);
    }
    let batches_removed = batches.removed();
    let hidden_changed =
        !hidden_terrain.added.is_empty() || hidden_terrain.removed.read().count() != 0;
    let Ok(camera) = camera.single() else {
        if real_removals || batches_removed || hidden_changed {
            streaming.p1().visibility_dirty = true;
        }
        return;
    };
    let camera_pos = streaming_camera_xy(config.acceptance_screenshot.is_some(), origin.0, camera);
    let upload_completed = batches.upload_completed();
    let distances = streaming.p0().terrain_distances(config.lod_distances());
    let grid_origin = streaming.p0().grid_origin;
    let split_started = Instant::now();
    // A whole block cannot hide one quadrant, so a whole level-32 block over a land-hide quadrant
    // is not an available tier. It cannot draw whole, so it holds nothing: the finer tiers answer
    // for its cells in the same pass. A level-32 chunk in the quadrant layout has no block node
    // and hides one quadrant on its own, so it is never blocked.
    let whole_blocks: HashSet<IVec2> = index.blocks.values().map(|block| block.anchor).collect();
    let blocked_blocks: HashSet<IVec2> = hidden_terrain
        .quadrants
        .iter()
        .filter(|coverage| coverage.mask & 0b1111 != 0)
        .map(|coverage| {
            (coverage.grid - grid_origin).div_euclid(IVec2::splat(LodTier::Tier32.side_cells()))
        })
        .collect();
    let is_blocked = |block: TerrainBlock| {
        block.level() == LodTier::Tier32.side_cells()
            && blocked_blocks.contains(&block.index())
            && whole_blocks.contains(&block.index())
    };
    let candidates: HashSet<TerrainBlock> = streaming
        .p0()
        .blocks_waiting_for_children()
        .into_iter()
        .filter(|block| !is_blocked(*block))
        .collect();
    let revision = streaming.p0().visibility_revision;
    // Whether a block was drawing is a scan of its quadrants, so the answers are kept until the
    // selection changes.
    if held_cache
        .as_ref()
        .is_some_and(|(cached, _)| *cached != revision)
    {
        *held_cache = None;
    }
    let (_, drew_cache) = held_cache.get_or_insert_with(|| (revision, HashMap::new()));
    let held = {
        let state = streaming.p0();
        resolve_holds(
            &candidates,
            |block| {
                // The block can become blocked in a pass that keeps the revision, so the cached
                // answer is never read for a blocked block.
                !is_blocked(block)
                    && *drew_cache.entry(block).or_insert_with(|| {
                        state.split_tests.decided.contains(&block)
                            && block_was_drawn(
                                &state.applied_selection,
                                &index.blocks,
                                block,
                                grid_origin,
                                |entity| {
                                    block_visibility
                                        .get(entity)
                                        .is_ok_and(|visibility| *visibility != Visibility::Hidden)
                                },
                            )
                    })
            },
            |block| distances.terrain_block_splits(camera_pos, grid_origin, block),
        )
    };
    let held_changed = held != streaming.p0().held_blocks;
    let (force_apply, split_changed, radius_changed) = {
        let state = streaming.p0();
        (
            state.visibility_dirty,
            state
                .split_tests
                .changed(&distances, camera_pos, grid_origin),
            state.visibility_stream_radius != Some(config.stream_radius),
        )
    };
    profiler.record_elapsed("lod/split_tests", split_started);
    let full_refresh = force_apply
        || split_changed
        || held_changed
        || radius_changed
        || batches_removed
        || hidden_changed
        || index.blocks_changed;
    // The index's own change set joins the semantic event flags: a patch that just became ready
    // or departed is exactly what a refresh exists to apply.
    let refresh = full_refresh || real_removals || !index.changed.is_empty();
    let submission_dirty = streaming.p0().submission_dirty;
    {
        let mut state = streaming.p1();
        state.submission_dirty = false;
        // A dirty flag can only exist when it forced this refresh, or it was set while no camera
        // could run selection; either way it is consumed now that a pass is possible.
        state.visibility_dirty = false;
    }
    if refresh {
        // Retained batches keep drawing their members' tiers until finalize; for quadrants the
        // index no longer holds, their member masks are the only availability left.
        let mut batch_available: HashMap<(IVec2, u8), u8, bevy::platform::hash::FixedHasher> =
            HashMap::with_capacity_and_hasher(
                index.batch_quadrants,
                bevy::platform::hash::FixedHasher,
            );
        let mut batch_ready_patches = 0usize;
        for coverage in batches.coverage() {
            if let Some(tier) = coverage.tier {
                *batch_available
                    .entry((coverage.grid, coverage.quadrant))
                    .or_default() |= tier as u8;
                batch_ready_patches += 1;
            }
        }

        // Quadrants hidden by `XCLC` land-hide flags without a `TerrainPatch` or
        // `MergedTerrainCoverage` stay suppressed so intentional ground holes remain open.
        let hidden_quadrants: HashSet<(IVec2, u8)> = hidden_terrain
            .quadrants
            .iter()
            .flat_map(|coverage| {
                (0..4u8)
                    .filter(move |&quadrant| (coverage.mask & (1 << quadrant)) != 0)
                    .map(move |quadrant| (coverage.grid, quadrant))
            })
            .collect();
        let index = &mut *index;
        index.blocks_changed = false;
        // A whole block cannot hide one quadrant. A block that holds a land-hide quadrant is not
        // an available tier: the finer tiers stand in, as they do for a block not yet ready. The
        // forced split of the loaded grid keeps such a block from being the wanted tier.
        let ready_blocks_unblocked: HashSet<IVec2> = index
            .blocks
            .values()
            .map(|coverage| coverage.anchor)
            .filter(|anchor| !blocked_blocks.contains(anchor))
            .collect();
        index.batch_quadrants = batch_available.len();
        let changed = std::mem::take(&mut index.changed);
        let mut visible_patches = index.visible_lod_patches;
        let mut cell_tiers: HashMap<IVec2, Option<LodTier>, bevy::platform::hash::FixedHasher> =
            HashMap::with_hasher(bevy::platform::hash::FixedHasher);
        // A full refresh records its split tests afresh. A partial one only runs while every
        // recorded answer still holds, so it adds to them.
        let mut split_tests = std::mem::take(&mut streaming.p1().split_tests);
        if full_refresh {
            split_tests.answers.clear();
            split_tests.decided.clear();
            split_tests.origin = grid_origin;
            split_tests.camera_cell = camera_cell(camera_pos);
        }
        let mut wanted_for_cell = |cell: IVec2| -> Option<LodTier> {
            *cell_tiers
                .entry(cell)
                .or_insert_with(|| split_tests.tier(&distances, camera_pos, cell, &held))
        };
        // A ready block is an available tier only where it draws: it draws when it is the wanted
        // tier at its nearest cell. A block splits as a whole, so every cell of it wants the same
        // tier. The decision is made before the quadrants select, so a block that has split gives
        // up its availability bit and the finer tiers answer for their quadrants
        // (RF-S9-A3-9, unreviewed transfer).
        let camera_in_cells = camera_cell(camera_pos);
        let blocks = BlockAvailability {
            origin: grid_origin,
            ready: index
                .blocks
                .values()
                .filter(|coverage| {
                    let nearest = camera_in_cells
                        .clamp(coverage.min, coverage.min + IVec2::splat(coverage.side - 1));
                    ready_blocks_unblocked.contains(&coverage.anchor)
                        && wanted_for_cell(nearest) == Some(LodTier::Tier32)
                })
                .map(|coverage| coverage.anchor)
                .collect(),
        };
        // A move recomputes every quadrant's selection but writes only the quadrants whose
        // selection changed, matching the index's external-mutation contract; an explicit
        // refresh (visibility_dirty) or a radius change corrects every patch unconditionally. A
        // batch removal also recomputes every quadrant (a held quadrant's tier bits may have
        // come from the removed batch) but still writes only the ones whose selection moved.
        let apply_all = force_apply || radius_changed || hidden_changed;
        if full_refresh {
            index.quadrants.retain(|key, quadrant| {
                let wanted = wanted_for_cell(key.0);
                apply_quadrant_selection(
                    *key,
                    quadrant,
                    wanted,
                    apply_all || changed.contains(key),
                    &batch_available,
                    &blocks,
                    &hidden_quadrants,
                    &mut patch_visibility,
                    &mut visible_patches,
                )
            });
        } else {
            for key in changed {
                let Some(quadrant) = index.quadrants.get_mut(&key) else {
                    continue;
                };
                let wanted = wanted_for_cell(key.0);
                if !apply_quadrant_selection(
                    key,
                    quadrant,
                    wanted,
                    true,
                    &batch_available,
                    &blocks,
                    &hidden_quadrants,
                    &mut patch_visibility,
                    &mut visible_patches,
                ) {
                    index.quadrants.remove(&key);
                }
            }
        }
        index.visible_lod_patches = visible_patches;

        // A whole block draws exactly where it is an available tier.
        let mut visible_blocks = 0usize;
        for (&entity, &coverage) in &index.blocks {
            let draws = blocks.ready.contains(&coverage.anchor);
            // Few blocks exist, so each is compared with its actual visibility.
            if let Ok(mut visibility) = block_visibility.get_mut(entity) {
                let next = if draws {
                    Visibility::Inherited
                } else {
                    Visibility::Hidden
                };
                if *visibility != next {
                    *visibility = next;
                }
            }
            visible_blocks += usize::from(draws);
        }

        // The batch selector takes the index's answer for every quadrant it still holds, plus a
        // fresh selection from retained member tiers alone for batch-only quadrants whose
        // sources were already finalized away.
        let mut selected: HashMap<(IVec2, u8), Option<LodTier>, bevy::platform::hash::FixedHasher> =
            HashMap::with_capacity_and_hasher(
                index.quadrants.len() + batch_available.len(),
                bevy::platform::hash::FixedHasher,
            );
        selected.extend(
            index
                .quadrants
                .iter()
                .map(|(key, quadrant)| (*key, quadrant.selected)),
        );
        for (&key, &available) in &batch_available {
            selected.entry(key).or_insert_with(|| {
                if hidden_quadrants.contains(&key) {
                    return None;
                }
                let wanted = wanted_for_cell(key.0);
                select_tier_for_wanted(wanted, available | blocks.bits(key.0))
            });
        }

        let (batched_quadrants, _, changed_batches) = batches.update(&selected);
        {
            let mut state = streaming.p1();
            state.applied_selection = selected;
            state.split_tests = split_tests;
            state.held_blocks = held;
            state.visibility_stream_radius = Some(config.stream_radius);
            state.visibility_revision = state.visibility_revision.wrapping_add(1);
        }
        let visible_total = visible_patches + batched_quadrants + visible_blocks;
        let ready_lod_patches = index.ready_lod_patches + batch_ready_patches + index.blocks.len();
        profiler.increment("lod/terrain_batches_updated", changed_batches as u64);
        profiler.increment("lod/selection_refreshes", 1);
        metrics.visible_lod_terrain_patches = visible_total;
        profiler.set_gauge("lod/ready_terrain_patches", ready_lod_patches as f64);
        profiler.set_gauge("lod/visible_terrain_patches", visible_total as f64);
        profiler.record_elapsed("lod/visibility", started);
    } else if upload_completed {
        let upload_started = Instant::now();
        batches.finish_uploads();
        profiler.record_elapsed("lod/terrain_batch_upload_activation", upload_started);
    }

    // Initial hierarchy transfer is a budgeted commit AFTER current semantic masks have
    // superseded any stale immutable IDs. Multiple uploaded chunks can finalize per frame
    // within the commit time and despawn budget.
    let mut activated = false;
    if let Some(budget) = budget.as_deref_mut() {
        let max_commit_micros = config.max_commit_micros_per_frame;
        let mut state = streaming.p1();
        if terrain_batch_time_available(budget, max_commit_micros) {
            let activation_started = Instant::now();
            let frame_budget_micros =
                batches.finalize_budget_micros(TERRAIN_BATCH_FRAME_BUDGET_MICROS);
            let finalize_budget_micros = max_commit_micros.min(frame_budget_micros);
            let finalized = batches.finalize_within_budget(
                &mut state.replaced_source_quadrants,
                budget.frame_started,
                max_commit_micros,
                finalize_budget_micros,
                TERRAIN_BATCH_FINALIZE_MAX_PATCHES_PER_FRAME,
            );
            if finalized > 0 {
                state.terrain_batch_commit_used = true;
                state.terrain_batch_activated_chunks += finalized as u64;
                budget.commits = budget.commits.saturating_add(finalized);
                profiler.increment("lod/terrain_batch_chunks_activated", finalized as u64);
                profiler.record_elapsed("lod/terrain_batch_activation", activation_started);
                activated = true;
            } else {
                profiler.record_elapsed("lod/terrain_batch_gpu_poll", activation_started);
            }
            let pending_gpu = batches.pending_count();
            let pending_cpu = state.terrain_batch_pending_cpu_chunks;
            record_terrain_batch_progress(&mut state, &mut profiler, pending_cpu, pending_gpu);
        }
    }
    if refresh || submission_dirty || upload_completed || activated {
        let inventory_started = Instant::now();
        let (retained_quadrants, generated_batches, batched_quadrants, visible_batches) =
            batches.counts();
        profiler.set_gauge("lod/batched_terrain_quadrants", retained_quadrants as f64);
        profiler.set_gauge("lod/resident_terrain_batches", generated_batches as f64);
        profiler.set_gauge("lod/visible_terrain_batches", visible_batches as f64);
        profiler.set_gauge(
            "lod/pending_terrain_selection_uploads",
            batches.pending_selection_uploads() as f64,
        );
        // An estimate from the self-built quadrant's fixed fan: quadrants cut from a `.btr` block
        // have their own triangle counts, so for them this is a quadrant count in disguise.
        profiler.set_gauge(
            "lod/batched_selected_triangles",
            (batched_quadrants * TERRAIN_QUADRANT_INDEX_COUNT / 3) as f64,
        );
        profiler.record_elapsed("lod/terrain_batch_inventory", inventory_started);
    }
}

fn fail_chunk(
    chunk: (Entity, &LodChunkRoot),
    metadata: &LodChunkMetadata,
    failure: LodChunkFailure,
    commands: &mut Commands,
    streaming: &mut LodStreaming,
    metrics: &mut StreamingMetrics,
    profiler: &mut ProfilingState,
) {
    let (entity, root) = chunk;
    let retry_at = lod_retry_deadline(failure.class, root.retry_count, Instant::now());
    warn!(
        ?root.key,
        class = ?failure.class,
        reason = %failure.reason,
        retrying = retry_at.is_some(),
        "terrain LOD chunk failed validation or loading"
    );
    metrics.failed_lod_chunks = metrics.failed_lod_chunks.saturating_add(1);
    profiler.increment("lod/chunks_failed", 1);
    profiler.event(format!("{:?}", root.key), "failed", None);
    if let Some(LodChunkStatus::Loading {
        root: expected_root,
        generation,
        ..
    }) = streaming.chunks.get(&root.key).cloned()
        && expected_root == entity
        && generation == root.generation
    {
        streaming.chunks.insert(
            root.key,
            LodChunkStatus::Failed {
                origin: root.origin,
                metadata: metadata.clone(),
                retry_count: root.retry_count,
                retry_at,
            },
        );
    }
    commands.entity(entity).try_despawn();
}

/// Marks a chunk's terrain materials as retail surfaces under the `skyrim` profile, so distant
/// land takes the same unitless light sum as near land.
///
/// STAND-IN(#946): the specification excludes the LOD techniques. Distant land takes the plain
/// near sum with no specular.
fn mark_retail_lod_materials(
    surfaces: &[Entity],
    children: &Query<&Children>,
    materials: &Query<&MeshMaterial3d<StandardMaterial>>,
    material_assets: &mut Assets<StandardMaterial>,
) {
    for surface in surfaces {
        let Ok(primitives) = children.get(*surface) else {
            continue;
        };
        for primitive in primitives.iter() {
            let Ok(material) = materials.get(primitive) else {
                continue;
            };
            let unmarked = material_assets
                .get(&material.0)
                .is_some_and(|asset| asset.retail_surface.is_none());
            if unmarked && let Some(mut asset) = material_assets.get_mut(&material.0) {
                asset.retail_surface = Some(bevy::pbr::RetailSurface::MATTE);
            }
        }
    }
}

/// Retags any albedo of a spawned chunk that is still sRGB, returning how many it changed.
///
/// A chunk GLB carries its albedo as a bufferView image, which the raw-texel glTF handler tags
/// UNORM while the GLB loads, so this normally finds nothing to do. It stays as the guard that
/// keeps distant terrain matching near terrain under `skyrim` if a chunk's image ever misses
/// that handler. A retag made here comes after the image was added and extracted, so it costs a
/// second upload; the caller reports it.
fn adopt_raw_lod_colour_textures(
    root: Entity,
    children: &Query<&Children>,
    materials: &Query<&MeshMaterial3d<StandardMaterial>>,
    material_assets: &Assets<StandardMaterial>,
    images: &mut Assets<Image>,
) -> usize {
    let mut retagged = 0;
    let mut stack = vec![root];
    while let Some(entity) = stack.pop() {
        if let Ok(material_handle) = materials.get(entity)
            && let Some(material) = material_assets.get(&material_handle.0)
            && let Some(base_color) = material.base_color_texture.as_ref()
            && crate::raw_texel::retag_to_raw_texels(images, base_color)
        {
            retagged += 1;
        }
        if let Ok(direct) = children.get(entity) {
            stack.extend(direct.iter());
        }
    }
    retagged
}

fn validate_lod_scene(
    root: Entity,
    metadata: &LodChunkMetadata,
    children: &Query<&Children>,
    names: &Query<&Name>,
    mesh_handles: &Query<&Mesh3d>,
    meshes: &Assets<Mesh>,
) -> Result<ValidatedScene, String> {
    let key = metadata.key;
    let source_cells: HashSet<_> = metadata
        .source_cells
        .iter()
        .map(|[x, y]| IVec2::new(*x, *y))
        .collect();
    if source_cells.is_empty() || source_cells.len() != metadata.source_cells.len() {
        return Err(format!(
            "{key:?} has empty or duplicate source-cell metadata"
        ));
    }
    let origin = metadata.origin;
    if source_cells
        .iter()
        .any(|cell| !chunk_contains_cell(key, origin, *cell))
    {
        return Err(format!(
            "{key:?} source-cell metadata lies outside its chunk"
        ));
    }

    let mut stack = vec![(root, None)];
    let mut seen = HashSet::new();
    let mut patches = Vec::with_capacity(source_cells.len() * 4);
    let mut block = None;
    while let Some((entity, inherited_grid)) = stack.pop() {
        let name = names.get(entity).ok().map(Name::as_str);
        let source_grid = match name.filter(|name| name.starts_with("cell_")) {
            Some(name) => {
                let Some((x, y)) = nodes::parse_source_cell(name) else {
                    return Err(format!("{key:?} has malformed source-cell node {name:?}"));
                };
                let grid = IVec2::new(x, y);
                if !source_cells.contains(&grid) {
                    return Err(format!("{key:?} has unexpected source cell {grid:?}"));
                }
                Some(grid)
            }
            None => inherited_grid,
        };
        if name == Some(nodes::terrain_block()) {
            if key.tier != LodTier::Tier32 {
                return Err(format!(
                    "{key:?} has a whole-block terrain node, which only level 32 uses"
                ));
            }
            if block.is_some() {
                return Err(format!(
                    "{key:?} has more than one whole-block terrain node"
                ));
            }
            let primitive_children = mesh_primitives(entity, children, mesh_handles);
            let [primitive] = primitive_children.as_slice() else {
                return Err(format!(
                    "{key:?} whole-block node has {} mesh primitives, expected 1",
                    primitive_children.len()
                ));
            };
            let mesh_handle = mesh_handles
                .get(*primitive)
                .map_err(|_| format!("{key:?} whole-block node has no mesh"))?;
            let mesh = meshes
                .get(&mesh_handle.0)
                .ok_or_else(|| format!("{key:?} whole-block node mesh is missing"))?;
            validate_lod_quadrant_mesh(mesh)
                .map_err(|reason| format!("{key:?} whole block: {reason}"))?;
            let min = chunk_min_grid(key, origin);
            let min = IVec2::new(
                i32::try_from(min.0).map_err(|_| format!("{key:?} block start is out of range"))?,
                i32::try_from(min.1).map_err(|_| format!("{key:?} block start is out of range"))?,
            );
            block = Some((
                entity,
                TerrainBlockCoverage {
                    anchor: IVec2::new(key.anchor.x, key.anchor.y),
                    min,
                    side: key.tier.side_cells(),
                },
            ));
        }
        if let Some(name) = name.filter(|name| name.starts_with("terrain_quadrant_")) {
            let quadrant = quadrant_from_node_name(name)
                .ok_or_else(|| format!("{key:?} has unknown terrain quadrant node {name:?}"))?;
            let grid = source_grid
                .ok_or_else(|| format!("{key:?} quadrant node has no source-cell parent"))?;
            // Bevy's glTF loader spawns each mesh primitive as a child of the
            // glTF node entity, not on the node itself: the quadrant node
            // carries the name, its single primitive child carries the Mesh3d.
            let primitive_children = mesh_primitives(entity, children, mesh_handles);
            let [primitive] = primitive_children.as_slice() else {
                return Err(format!(
                    "{key:?} quadrant node {name:?} has {} mesh primitives, expected 1",
                    primitive_children.len()
                ));
            };
            let mesh_handle = mesh_handles
                .get(*primitive)
                .map_err(|_| format!("{key:?} quadrant node {name:?} has no mesh"))?;
            let mesh = meshes
                .get(&mesh_handle.0)
                .ok_or_else(|| format!("{key:?} quadrant node {name:?} mesh is missing"))?;
            validate_lod_quadrant_mesh(mesh)
                .map_err(|reason| format!("{key:?} {grid:?} quadrant {quadrant}: {reason}"))?;
            if !seen.insert((grid, quadrant)) {
                return Err(format!("{key:?} duplicates {grid:?} quadrant {quadrant}"));
            }
            patches.push((
                entity,
                TerrainCoverage {
                    grid,
                    quadrant,
                    tier: Some(key.tier),
                },
            ));
        }
        if let Ok(direct_children) = children.get(entity) {
            for child in direct_children.iter() {
                stack.push((child, source_grid));
            }
        }
    }

    if block.is_some() {
        // A whole block has no per-cell parts: its one mesh stands for every source cell.
        if !patches.is_empty() {
            return Err(format!(
                "{key:?} mixes a whole-block terrain node with quadrant nodes"
            ));
        }
        return Ok(ValidatedScene { patches, block });
    }
    // The self-built chunk has four quadrants per source cell. A chunk cut from a `.btr` block has
    // one to four: the retail mesh does not reach every quadrant at the edge of a worldspace. Every
    // source cell still needs at least one, and none may be missing.
    let covered: HashSet<IVec2> = seen.iter().map(|(grid, _)| *grid).collect();
    if covered != source_cells || seen.len() > source_cells.len() * 4 {
        return Err(format!(
            "{key:?} contains {} terrain quadrants over {} of {} source cells; every source cell needs one to four",
            seen.len(),
            covered.len(),
            source_cells.len()
        ));
    }
    Ok(ValidatedScene { patches, block })
}

/// The children of `node` that carry a mesh.
fn mesh_primitives(
    node: Entity,
    children: &Query<&Children>,
    mesh_handles: &Query<&Mesh3d>,
) -> Vec<Entity> {
    children
        .get(node)
        .map(|direct| {
            direct
                .iter()
                .filter(|child| mesh_handles.contains(*child))
                .collect()
        })
        .unwrap_or_default()
}

/// What a validated LOD chunk scene holds: the quadrant nodes of the cut layout, or the one block
/// node of a level-32 whole-block chunk. Never both.
struct ValidatedScene {
    patches: Vec<(Entity, TerrainCoverage)>,
    block: Option<(Entity, TerrainBlockCoverage)>,
}

/// Discovers `water_cell_<x>_<y>` and `water_block` nodes under a ready chunk root, reparents
/// them directly onto `root` (so terrain batching finalization leaves them intact), swaps their
/// material to the LOD `WaterMaterial`, and tags them with [`LodWaterSurface`].
#[allow(clippy::too_many_arguments)]
fn collect_lod_water_nodes(
    root: Entity,
    key: ChunkKey,
    children: &Query<&Children>,
    names: &Query<&Name>,
    mesh_handles: &Query<&Mesh3d>,
    water: &mut LodWaterMaterials,
    streaming: &mut LodStreaming,
    commands: &mut Commands,
) {
    let relative = key.anchor.min_cell(key.tier);
    let grid_origin = streaming
        .chunks
        .get(&key)
        .map(|status| {
            let origin = status.origin();
            IVec2::new(origin.grid_x, origin.grid_y)
        })
        .unwrap_or(streaming.grid_origin);
    let block_origin = grid_origin + IVec2::new(relative.0, relative.1);
    let mut stack = vec![root];
    let mut discovered = Vec::new();
    while let Some(node) = stack.pop() {
        if node != root
            && let Ok(name) = names.get(node)
        {
            let s = name.as_str();
            if let Some((gx, gy)) = shared::lod::nodes::parse_water_cell(s) {
                discovered.push((node, Some(IVec2::new(gx, gy))));
                continue;
            }
            if s == shared::lod::nodes::water_block() {
                discovered.push((node, None));
                continue;
            }
        }
        if let Ok(direct) = children.get(node) {
            for child in direct.iter() {
                stack.push(child);
            }
        }
    }
    if discovered.is_empty() {
        return;
    }
    let material_handle = water.material_handle(streaming);
    for (node, segment_cell) in discovered {
        let local = water.transforms.get(node).copied().unwrap_or_default();
        let combined = match water.parents.get(node) {
            Ok(parent) if parent.parent() != root => {
                let parent_tx = water
                    .transforms
                    .get(parent.parent())
                    .copied()
                    .unwrap_or_default();
                parent_tx.mul_transform(local)
            }
            _ => local,
        };
        commands.entity(node).insert((
            ChildOf(root),
            combined,
            LodWaterSurface {
                tier: key.tier,
                block_origin,
                segment_cell,
            },
            Visibility::Hidden,
        ));
        if let Ok(direct) = children.get(node) {
            for child in direct.iter() {
                if mesh_handles.contains(child) {
                    commands.entity(child).insert((
                        RenderLayers::layer(WATER_LAYER),
                        NotShadowCaster,
                        NotShadowReceiver,
                    ));
                    if let Some(handle) = material_handle.as_ref() {
                        commands
                            .entity(child)
                            .remove::<MeshMaterial3d<StandardMaterial>>()
                            .insert(MeshMaterial3d(handle.clone()));
                    }
                }
            }
        }
    }
}

fn effective_terrain_tier(
    distances: &TerrainLodDistances,
    camera_pos: DVec2,
    cell: IVec2,
    grid_origin: IVec2,
    held_blocks: &HashSet<TerrainBlock>,
) -> Option<LodTier> {
    distances
        .terrain_within_view_reach(camera_pos, cell)
        .then(|| {
            distances.terrain_tier_walk(cell, grid_origin, |block| {
                distances.terrain_block_splits(camera_pos, grid_origin, block)
                    && !held_blocks.contains(&block)
            })
        })
}

fn block_tier_active(
    distances: &TerrainLodDistances,
    camera_pos: DVec2,
    grid_origin: IVec2,
    block_origin: IVec2,
    tier: LodTier,
    held_blocks: &HashSet<TerrainBlock>,
) -> bool {
    let cam = camera_cell(camera_pos);
    let side = tier.side_cells();
    let nearest_cell = cam.clamp(block_origin, block_origin + IVec2::splat(side - 1));
    effective_terrain_tier(
        distances,
        camera_pos,
        nearest_cell,
        grid_origin,
        held_blocks,
    ) == Some(tier)
}

/// Evaluates whether a single LOD water node should draw (RF-S9-A4-4, RF-S9-A4-12, RF-S9-A4-13,
/// Rule 11).
#[allow(clippy::too_many_arguments)]
pub(crate) fn lod_water_visible(
    surface: LodWaterSurface,
    use_water: bool,
    distances: &TerrainLodDistances,
    camera_pos: DVec2,
    grid_origin: IVec2,
    stream_radius: i32,
    attached_water_cells: &HashSet<IVec2>,
    held_blocks: &HashSet<TerrainBlock>,
) -> bool {
    if !use_water {
        return false;
    }
    match surface.segment_cell {
        Some(cell) => {
            if effective_terrain_tier(distances, camera_pos, cell, grid_origin, held_blocks)
                != Some(surface.tier)
            {
                return false;
            }
            let cam_cell = camera_cell(camera_pos);
            let inside_grids = (cell - cam_cell).abs().max_element() <= stream_radius;
            !(inside_grids && attached_water_cells.contains(&cell))
        }
        None => block_tier_active(
            distances,
            camera_pos,
            grid_origin,
            surface.block_origin,
            surface.tier,
            held_blocks,
        ),
    }
}

type ReadyNearWaterQuery<'w, 's> = Query<
    'w,
    's,
    (&'static FlatWaterBody, &'static Visibility),
    (
        With<WaterSurface>,
        Without<super::PendingWaterProfile>,
        Without<LodWaterSurface>,
    ),
>;

/// Updates visibility on all [`LodWaterSurface`] nodes according to `[Water] bUseWater`, terrain
/// tier selection, and the width-4 `uGridsToLoad` segment filter (RF-S9-A4-4, RF-S9-A4-12,
/// RF-S9-A4-13; Rule 11 omits `uLargeRefLODGridSize`).
pub(super) fn update_lod_water_visibility(
    config: Res<EngineConfig>,
    origin: Res<RenderOrigin>,
    streaming: Res<LodStreaming>,
    camera: Query<&Transform, With<StreamingCamera>>,
    attached_waters: ReadyNearWaterQuery,
    mut surfaces: Query<(&LodWaterSurface, &mut Visibility)>,
) {
    if surfaces.is_empty() {
        return;
    }
    let Ok(camera) = camera.single() else {
        return;
    };
    let camera_pos = streaming_camera_xy(config.acceptance_screenshot.is_some(), origin.0, camera);
    let distances = streaming.terrain_distances(config.lod_distances());
    let grid_origin = streaming.grid_origin;
    let attached_cells: HashSet<IVec2> = attached_waters
        .iter()
        .filter(|(_, visibility)| **visibility != Visibility::Hidden)
        .map(|(body, _)| body.grid())
        .collect();
    for (surface, mut visibility) in &mut surfaces {
        let visible = lod_water_visible(
            *surface,
            config.use_water,
            &distances,
            camera_pos,
            grid_origin,
            config.stream_radius,
            &attached_cells,
            &streaming.held_blocks,
        );
        let target = if visible {
            Visibility::Inherited
        } else {
            Visibility::Hidden
        };
        if *visibility != target {
            *visibility = target;
        }
    }
}

/// Checks one terrain quadrant mesh. Two chunk kinds reach this: the converter's self-built
/// quadrant (a fixed 65-vertex fan with vertex colours) and a quadrant cut from a `.btr` block
/// (any vertex count, no vertex colours, with the tangent frame its normal map is stored in).
/// Both need finite positions, UVs in 0..1, normals that match the positions, and whole
/// triangles that index inside the mesh. Colours and tangents are optional but checked when present.
fn validate_lod_quadrant_mesh(mesh: &Mesh) -> Result<(), String> {
    if mesh.primitive_topology() != PrimitiveTopology::TriangleList {
        return Err("mesh is not a triangle list".to_owned());
    }
    let positions = match mesh.attribute(Mesh::ATTRIBUTE_POSITION) {
        Some(VertexAttributeValues::Float32x3(values)) if values.len() >= 3 => values,
        _ => return Err("mesh has an invalid Float32x3 position count".to_owned()),
    };
    if !positions.iter().flatten().all(|value| value.is_finite()) {
        return Err("mesh positions contain non-finite values".to_owned());
    }
    match mesh.attribute(Mesh::ATTRIBUTE_NORMAL) {
        Some(VertexAttributeValues::Float32x3(values))
            if values.len() == positions.len()
                && values.iter().flatten().all(|value| value.is_finite()) => {}
        _ => return Err("mesh normals do not match its positions".to_owned()),
    }
    match mesh.attribute(Mesh::ATTRIBUTE_UV_0) {
        Some(VertexAttributeValues::Float32x2(values))
            if values.len() == positions.len()
                && values
                    .iter()
                    .flatten()
                    .all(|value| value.is_finite() && (0.0..=1.0).contains(value)) => {}
        _ => return Err("mesh UVs are missing, non-finite, or outside 0..1".to_owned()),
    }
    match mesh.attribute(Mesh::ATTRIBUTE_COLOR) {
        None => {}
        Some(VertexAttributeValues::Float32x4(values))
            if values.len() == positions.len()
                && values
                    .iter()
                    .flatten()
                    .all(|value| value.is_finite() && (0.0..=1.0).contains(value)) => {}
        Some(_) => return Err("mesh colors are non-finite, outside 0..1, or mismatched".to_owned()),
    }
    match mesh.attribute(Mesh::ATTRIBUTE_TANGENT) {
        None => {}
        Some(VertexAttributeValues::Float32x4(values))
            if values.len() == positions.len()
                && values.iter().flatten().all(|value| value.is_finite()) => {}
        Some(_) => return Err("mesh tangents are non-finite or mismatched".to_owned()),
    }
    let in_range = |count: usize, any_out: bool| -> Result<(), String> {
        if count < 3 || !count.is_multiple_of(3) {
            return Err("mesh indices do not form complete triangles".to_owned());
        }
        if any_out {
            return Err("mesh has an out-of-range index".to_owned());
        }
        Ok(())
    };
    match mesh.indices() {
        Some(Indices::U16(indices)) => in_range(
            indices.len(),
            indices
                .iter()
                .any(|index| usize::from(*index) >= positions.len()),
        ),
        Some(Indices::U32(indices)) => in_range(
            indices.len(),
            indices
                .iter()
                .any(|index| *index as usize >= positions.len()),
        ),
        None => Err("mesh has an invalid triangle index count".to_owned()),
    }
}

/// The tier to draw for a cell that wants `wanted` ([`TerrainLodDistances::terrain_tier`]), or
/// `None` when no tier is ready. The finest ready tier at least as coarse stands in first: retail
/// keeps the parent block until its children are loaded (RF-LOD-011, apply list item 7). Without
/// one, the coarsest ready finer tier stays until the parent arrives, because retail attaches the
/// replacement before it unloads the old blocks (RF-S9-A3-9, unreviewed transfer).
///
/// Near-to-LOD takeover never hides LOD land here (#948): the LOD vertex shader lowers vertices
/// strictly inside the loaded-grid rectangle instead.
fn select_tier_for_wanted(wanted: Option<LodTier>, available: u8) -> Option<LodTier> {
    let wanted = wanted?;
    let ready = |tier: &LodTier| available & (*tier as u8) != 0;
    LodTier::ALL
        .into_iter()
        .filter(|tier| *tier >= wanted)
        .find(ready)
        .or_else(|| {
            LodTier::ALL
                .into_iter()
                .rev()
                .filter(|tier| *tier < wanted)
                .find(ready)
        })
}

#[cfg(test)]
fn select_terrain_lod_tier(
    camera: DVec2,
    cell: IVec2,
    origin: IVec2,
    available: u8,
    distances: &TerrainLodDistances,
) -> Option<LodTier> {
    select_tier_for_wanted(distances.terrain_tier(camera, cell, origin), available)
}

/// RF-S9-A7-1 and RF-S9-A7-2 (unreviewed transfer): retail's lowering rectangle is the whole
/// loaded grid square around `centre`. On each edge it probes one boundary cell, on the centre row
/// or column. When that cell has land that is still fading in, the edge moves in by one cell. A
/// missing cell and a cell without land leave their edge in place. `None` when nothing is left.
fn retail_overlap_bounds(
    centre: IVec2,
    radius: i32,
    fading: impl Fn(IVec2) -> bool,
) -> Option<(IVec2, IVec2)> {
    if radius < 0 {
        return None;
    }
    let (mut min, mut max) = (centre - radius, centre + radius);
    let west = fading(IVec2::new(centre.x - radius, centre.y));
    let east = fading(IVec2::new(centre.x + radius, centre.y));
    let south = fading(IVec2::new(centre.x, centre.y - radius));
    let north = fading(IVec2::new(centre.x, centre.y + radius));
    min += IVec2::new(i32::from(west), i32::from(south));
    max -= IVec2::new(i32::from(east), i32::from(north));
    min.cmple(max).all().then_some((min, max))
}

/// The cells that Mudcrab's streaming allows in the lowering rectangle: inclusive bounds grown
/// outward from `centre` within `radius`.
///
/// STAND-IN(#1223): Mudcrab streams cells in any order, while the retail rule (RF-S9-A7-1,
/// unreviewed transfer) knows no cell that is still loading. So the rectangle is also limited to
/// cells whose near land is drawn or that have no land, and it is empty while `centre` still
/// waits. With the whole grid loaded this changes nothing.
///
/// Returns `None` when no cell in the grid has ready near land or when `centre` itself is waiting
/// for terrain. A cell that is proven to have no near land ([`StreamingWorld::has_no_unloaded_land`]
/// and no terrain patch) does not stop an edge. A cell whose load failed otherwise does (#1208).
fn streamed_cell_bounds(
    centre: IVec2,
    radius: i32,
    cell_ready: impl Fn(IVec2) -> bool,
    cell_allows_edge: impl Fn(IVec2) -> bool,
) -> Option<(IVec2, IVec2)> {
    if radius < 0 || !cell_allows_edge(centre) {
        return None;
    }
    let mut min_x = centre.x;
    let mut max_x = centre.x;
    let mut min_y = centre.y;
    let mut max_y = centre.y;
    // Grow each side only when every enclosed cell along that edge (including diagonal corners)
    // is ready or has no land, so LOD is never lowered under an unloaded corner cell.
    loop {
        let mut grew = false;
        if min_x > centre.x - radius
            && (min_y..=max_y).all(|y| cell_allows_edge(IVec2::new(min_x - 1, y)))
        {
            min_x -= 1;
            grew = true;
        }
        if max_x < centre.x + radius
            && (min_y..=max_y).all(|y| cell_allows_edge(IVec2::new(max_x + 1, y)))
        {
            max_x += 1;
            grew = true;
        }
        if min_y > centre.y - radius
            && (min_x..=max_x).all(|x| cell_allows_edge(IVec2::new(x, min_y - 1)))
        {
            min_y -= 1;
            grew = true;
        }
        if max_y < centre.y + radius
            && (min_x..=max_x).all(|x| cell_allows_edge(IVec2::new(x, max_y + 1)))
        {
            max_y += 1;
            grew = true;
        }
        if !grew {
            break;
        }
    }
    let any_ready = (min_y..=max_y).any(|y| (min_x..=max_x).any(|x| cell_ready(IVec2::new(x, y))));
    any_ready.then_some((IVec2::new(min_x, min_y), IVec2::new(max_x, max_y)))
}

/// Converts inclusive cell bounds to the render-origin-relative `(centre.xy, half_extents.zw - 15)`
/// rectangle consumed by the LOD land vertex shader (`LodOverlapBuffer`).
fn overlap_rect_for_bounds(bounds: Option<(IVec2, IVec2)>, origin: IVec2) -> Vec4 {
    let Some((min_cell, max_cell)) = bounds else {
        return LodOverlapBuffer::EMPTY_RECT;
    };
    let min_xy = (min_cell - origin).as_vec2() * CELL_SIZE;
    let max_xy = (max_cell + IVec2::ONE - origin).as_vec2() * CELL_SIZE;
    let rect_centre = 0.5 * (min_xy + max_xy);
    let half_extents = 0.5 * (max_xy - min_xy) - Vec2::splat(15.0);
    Vec4::new(rect_centre.x, rect_centre.y, half_extents.x, half_extents.y)
}

/// What both lowering-rectangle passes read.
#[derive(bevy::ecs::system::SystemParam)]
pub(super) struct TerrainOverlapInputs<'w, 's> {
    config: Res<'w, EngineConfig>,
    origin: Res<'w, RenderOrigin>,
    space: Option<Res<'w, ActiveSpace>>,
    full_streaming: Option<Res<'w, StreamingWorld>>,
    camera: Query<
        'w,
        's,
        (&'static Transform, Option<&'static VisibleEntities>),
        With<StreamingCamera>,
    >,
    quadrant_patches: Query<'w, 's, NearTerrainQuadrantItem<'static>, With<super::TerrainPatch>>,
    merged_patches: Query<'w, 's, NearMergedTerrainItem<'static>, With<super::TerrainPatch>>,
    hidden_terrain: Query<'w, 's, &'static HiddenTerrainQuadrants>,
}

/// Adds the two passes that own the LOD land lowering rectangle.
///
/// The asset events of a frame leave in [`AssetEventSystems`], which Bevy runs before
/// `CalculateBounds` and therefore before `CheckVisibility`. A material that changes after them
/// reaches the render world one frame late. [`shrink_terrain_lod_overlap`] runs before the events
/// and delivers everything that must not be late. [`update_terrain_lod_overlap`] needs this
/// frame's visibility, so it runs after `CheckVisibility`; what it adds may be one frame late.
pub(super) fn register_terrain_lod_overlap(app: &mut App) {
    app.add_systems(
        PostUpdate,
        (
            shrink_terrain_lod_overlap.before(AssetEventSystems),
            update_terrain_lod_overlap.after(VisibilitySystems::CheckVisibility),
        ),
    );
}

/// Takes cells out of the lowering rectangle, and moves it to a new render origin, in the frame
/// that unloads near terrain or rebases the origin. Without this pass the render world would hold
/// the previous rectangle for one frame: lowered LOD land under a cell whose near terrain is gone,
/// or a rectangle expressed from the previous origin while every transform uses the new one.
///
/// The result is the part of the previous rectangle that is still allowed without a visibility
/// result, from the patches that are latched or drawn. It never adds a cell.
pub(super) fn shrink_terrain_lod_overlap(
    inputs: TerrainOverlapInputs,
    mut lod: ResMut<LodStreaming>,
    upload: LodOverlapUpload,
) {
    let allowed = inputs
        .survey(&lod.overlap_admitted, CulledPatches::Wait)
        .bounds(&lod.land_fades, &inputs.config.lod_fade);
    let bounds = intersect_cell_bounds(lod.overlap_bounds, allowed);
    publish_overlap_bounds(&mut lod, bounds, inputs.origin.0, upload);
}

/// Advances the land fades, computes the lowering rectangle from this frame's visibility and
/// latches the admitted patches.
pub(super) fn update_terrain_lod_overlap(
    inputs: TerrainOverlapInputs,
    time: Res<Time>,
    mut lod: ResMut<LodStreaming>,
    mut metrics: ResMut<StreamingMetrics>,
    upload: LodOverlapUpload,
) {
    let survey = inputs.survey(&lod.overlap_admitted, CulledPatches::LowerWhenPrepared);
    let fade = &inputs.config.lod_fade;
    let worldspace_id = survey.grid.and_then(|grid| grid.worldspace_id);
    lod.land_fades
        .advance(worldspace_id, &survey.drawn_land, fade, time.delta_secs());
    metrics.pending_land_fades = lod.land_fades.pending(fade);
    let bounds = survey.bounds(&lod.land_fades, fade);
    lod.overlap_admitted = survey.admitted;
    publish_overlap_bounds(&mut lod, bounds, inputs.origin.0, upload);
}

/// The loaded grid that the lowering rectangle covers.
#[derive(Clone, Copy)]
struct LoadedGrid {
    worldspace_id: Option<u32>,
    centre: IVec2,
    radius: i32,
}

/// What one pass found in the loaded grid.
struct OverlapSurvey {
    /// Near patches admitted for lowering.
    admitted: HashSet<Entity>,
    /// Cells whose near land is admitted as a whole and has a drawn surface: the cells that hold a
    /// land fade value.
    drawn_land: HashSet<IVec2>,
    /// `None` in an interior and without a camera or a stream radius.
    grid: Option<LoadedGrid>,
    /// The bounds that Mudcrab's streaming allows ([`streamed_cell_bounds`]).
    streamed: Option<(IVec2, IVec2)>,
}

impl OverlapSurvey {
    /// The inclusive cell bounds that may be lowered with these land fades.
    fn bounds(&self, fades: &LandFades, settings: &LodFadeSettings) -> Option<(IVec2, IVec2)> {
        let grid = self.grid?;
        let retail = retail_overlap_bounds(grid.centre, grid.radius, |cell| {
            self.drawn_land.contains(&cell) && fades.is_fading(cell, settings)
        });
        intersect_cell_bounds(retail, self.streamed)
    }
}

/// How a prepared patch that still waits for its swap counts when the camera culls it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CulledPatches {
    /// It does not count yet: no visibility result of this frame exists.
    Wait,
    /// It counts: it is outside this frame's `VisibleEntities`.
    LowerWhenPrepared,
}

fn intersect_cell_bounds(
    left: Option<(IVec2, IVec2)>,
    right: Option<(IVec2, IVec2)>,
) -> Option<(IVec2, IVec2)> {
    let ((left_min, left_max), (right_min, right_max)) = left.zip(right)?;
    let min = left_min.max(right_min);
    let max = left_max.min(right_max);
    min.cmple(max).all().then_some((min, max))
}

fn publish_overlap_bounds(
    lod: &mut LodStreaming,
    bounds: Option<(IVec2, IVec2)>,
    origin: IVec2,
    mut upload: LodOverlapUpload,
) {
    let overlap_rect = overlap_rect_for_bounds(bounds, origin);
    lod.overlap_bounds = bounds;
    lod.overlap_rect = overlap_rect;
    if lod.applied_overlap_rect != Some(overlap_rect) && upload.write(overlap_rect) {
        lod.applied_overlap_rect = Some(overlap_rect);
    }
}

impl TerrainOverlapInputs<'_, '_> {
    /// The loaded grid as it may be lowered now. `latched` are patches that an earlier pass
    /// admitted.
    fn survey(&self, latched: &HashSet<Entity>, culled: CulledPatches) -> OverlapSurvey {
        let Self {
            config,
            origin,
            space,
            full_streaming,
            camera,
            quadrant_patches,
            merged_patches,
            hidden_terrain,
        } = self;
        let interior = space
            .as_deref()
            .is_some_and(|space| space.interior.is_some());
        // silent-ok: test worlds and pre-camera frames have no StreamingCamera yet
        let camera_entry = camera.single().ok();
        let centre = if config.stream_radius < 0 || interior {
            None
        } else {
            full_streaming
                .as_deref()
                .and_then(|streaming| streaming.planned_center)
                .or_else(|| {
                    camera_entry.map(|(cam, _)| {
                        streaming_center(config.acceptance_screenshot.is_some(), origin.0, cam)
                    })
                })
        };
        let mut survey = OverlapSurvey {
            admitted: HashSet::new(),
            drawn_land: HashSet::new(),
            grid: None,
            streamed: None,
        };
        if let Some(centre) = centre {
            let worldspace_id =
                lod_worldspace(config.stream_radius, space.as_deref(), config.worldspace_id);
            let needs_visibility_check =
                |entity: Entity, ready: bool, waiting: bool, prepared: bool, drawn: bool| {
                    ready && waiting && prepared && !drawn && !latched.contains(&entity)
                };
            let any_unadmitted_waiting_prepared = culled == CulledPatches::LowerWhenPrepared
                && (quadrant_patches
                    .iter()
                    .any(|(entity, _, ready, waiting, prepared, drawn)| {
                        needs_visibility_check(entity, ready, waiting, prepared, drawn)
                    })
                    || merged_patches.iter().any(
                        |(entity, _, ready, waiting, prepared, drawn)| {
                            needs_visibility_check(entity, ready, waiting, prepared, drawn)
                        },
                    ));
            let visible_entities: Option<HashSet<Entity>> = any_unadmitted_waiting_prepared
                .then(|| {
                    camera_entry
                        .and_then(|(_, visible)| visible)
                        .map(|visible| {
                            visible
                                .get(TypeId::of::<Mesh3d>())
                                .iter()
                                .copied()
                                .collect()
                        })
                })
                .flatten();
            // Visible near patches must wait for SwapDrawn / SwapWaiting removal before lowering LOD
            // underneath them; frustum-culled patches only need GPU assets prepared (SwapPrepared)
            // since early lowering inside a culled cell is outside the camera frustum. Once a ready
            // patch is admitted, keep it admitted while it remains ready so turning a culled waiting
            // quadrant into view does not flicker lowering off before SwapDrawn arrives.
            let mut admit_for_overlap =
                |entity: Entity, ready: bool, waiting: bool, prepared: bool, drawn: bool| -> bool {
                    if !ready {
                        return false;
                    }
                    let in_view = visible_entities
                        .as_ref()
                        .is_none_or(|set| set.contains(&entity));
                    let admitted =
                        latched.contains(&entity) || !waiting || drawn || (prepared && !in_view);
                    if admitted {
                        survey.admitted.insert(entity);
                    }
                    admitted
                };
            let mut has_terrain = HashSet::new();
            let mut quadrant_mask: HashMap<IVec2, u8> = HashMap::new();
            let mut drawn_quadrants = HashSet::new();
            for (entity, coverage, ready, waiting, prepared, drawn) in quadrant_patches {
                if coverage.tier.is_some() || coverage.quadrant >= 4 {
                    continue;
                }
                has_terrain.insert(coverage.grid);
                if admit_for_overlap(entity, ready, waiting, prepared, drawn) {
                    *quadrant_mask.entry(coverage.grid).or_default() |= 1 << coverage.quadrant;
                    drawn_quadrants.insert(coverage.grid);
                }
            }
            for coverage in hidden_terrain {
                let masked = coverage.mask & 0x0F;
                if masked != 0 {
                    has_terrain.insert(coverage.grid);
                    *quadrant_mask.entry(coverage.grid).or_default() |= masked;
                }
            }
            let mut merged_ready = HashSet::new();
            for (entity, coverage, ready, waiting, prepared, drawn) in merged_patches {
                has_terrain.insert(coverage.grid);
                if admit_for_overlap(entity, ready, waiting, prepared, drawn) {
                    merged_ready.insert(coverage.grid);
                }
            }
            let cell_ready = |cell: IVec2| {
                merged_ready.contains(&cell) || quadrant_mask.get(&cell).copied() == Some(0x0F)
            };
            let cell_no_land = |cell: IVec2| {
                !has_terrain.contains(&cell)
                    && worldspace_id.is_some_and(|worldspace_id| {
                        full_streaming.as_deref().is_some_and(|streaming| {
                            let key = CellKey::Exterior {
                                worldspace_id,
                                grid_x: cell.x,
                                grid_y: cell.y,
                            };
                            streaming.has_no_unloaded_land(key)
                        })
                    })
            };
            survey.streamed =
                streamed_cell_bounds(centre, config.stream_radius, cell_ready, |cell| {
                    cell_ready(cell) || cell_no_land(cell)
                });
            survey.drawn_land = merged_ready
                .iter()
                .chain(drawn_quadrants.iter().filter(|&&cell| cell_ready(cell)))
                .copied()
                .collect();
            survey.grid = Some(LoadedGrid {
                worldspace_id,
                centre,
                radius: config.stream_radius,
            });
        }
        survey
    }
}

pub(super) fn streaming_camera_xy(screenshot: bool, origin: IVec2, camera: &Transform) -> DVec2 {
    if screenshot {
        return (origin.as_dvec2() + 0.5) * f64::from(CELL_SIZE);
    }
    origin.as_dvec2() * f64::from(CELL_SIZE)
        + DVec2::new(
            f64::from(camera.translation.x),
            -f64::from(camera.translation.z),
        )
}

fn quadrant_from_node_name(name: &str) -> Option<u8> {
    let direction = name.strip_prefix("terrain_quadrant_")?;
    ["sw", "se", "nw", "ne"]
        .iter()
        .position(|candidate| *candidate == direction)
        .map(|index| index as u8)
}

pub(super) fn streaming_center(screenshot: bool, origin: IVec2, camera: &Transform) -> IVec2 {
    if screenshot {
        return origin;
    }
    let global_x = camera.translation.x + origin.x as f32 * CELL_SIZE;
    let global_y = -camera.translation.z + origin.y as f32 * CELL_SIZE;
    IVec2::new(
        (global_x / CELL_SIZE).floor() as i32,
        (global_y / CELL_SIZE).floor() as i32,
    )
}

fn query_for(worldspace_id: u32, tier: LodTier, center: IVec2, radius: i32) -> LodChunkQuery {
    let min_x = (i64::from(center.x) - i64::from(radius)) as f64 * f64::from(CELL_SIZE);
    let min_y = (i64::from(center.y) - i64::from(radius)) as f64 * f64::from(CELL_SIZE);
    let max_x = (i64::from(center.x) + i64::from(radius) + 1) as f64 * f64::from(CELL_SIZE);
    let max_y = (i64::from(center.y) + i64::from(radius) + 1) as f64 * f64::from(CELL_SIZE);
    LodChunkQuery {
        worldspace_id,
        tier,
        bounds_min: [min_x, min_y],
        bounds_max: [max_x, max_y],
    }
}

fn is_current_query(streaming: &LodStreaming, generation: u64) -> bool {
    streaming.center.is_some() && generation == streaming.generation
}

fn query_unload_radius(reach_cells: i32) -> i32 {
    reach_cells.saturating_add(LOD_UNLOAD_MARGIN_CELLS)
}

pub(super) fn chunk_min_grid(key: ChunkKey, origin: LodOrigin) -> (i64, i64) {
    let side = i64::from(key.tier.side_cells());
    (
        i64::from(origin.grid_x) + i64::from(key.anchor.x) * side,
        i64::from(origin.grid_y) + i64::from(key.anchor.y) * side,
    )
}

fn chunk_contains_cell(key: ChunkKey, origin: LodOrigin, cell: IVec2) -> bool {
    let side = i64::from(key.tier.side_cells());
    let min = chunk_min_grid(key, origin);
    let x = i64::from(cell.x);
    let y = i64::from(cell.y);
    x >= min.0 && x < min.0 + side && y >= min.1 && y < min.1 + side
}

fn chunk_within_radius(key: ChunkKey, origin: LodOrigin, center: (i64, i64), radius: i32) -> bool {
    let side = i64::from(key.tier.side_cells());
    let min = chunk_min_grid(key, origin);
    let max = (min.0 + side - 1, min.1 + side - 1);
    let distance = |value: i64, low: i64, high: i64| {
        if value < low {
            low - value
        } else if value > high {
            value - high
        } else {
            0
        }
    };
    distance(center.0, min.0, max.0).max(distance(center.1, min.1, max.1)) <= i64::from(radius)
}

fn enqueue_due_lod_retries(streaming: &mut LodStreaming, now: Instant) {
    let generation = streaming.generation;
    let due: Vec<_> = streaming
        .chunks
        .iter()
        .filter_map(|(&key, status)| match status {
            LodChunkStatus::Failed {
                metadata,
                retry_count,
                retry_at: Some(retry_at),
                ..
            } if *retry_at <= now && !streaming.queued_retry_chunks.contains(&key) => {
                Some((key, metadata.clone(), retry_count.saturating_add(1)))
            }
            _ => None,
        })
        .collect();
    for (key, metadata, retry_attempt) in due {
        if streaming.queued_retry_chunks.insert(key) {
            streaming
                .pending_chunks
                .push_back((generation, metadata, Some(retry_attempt)));
        }
    }
}

pub(crate) fn transient_retry_deadline(retry_count: u8, now: Instant) -> Option<Instant> {
    lod_retry_deadline(LodChunkFailureClass::Transient, retry_count, now)
}

fn lod_retry_deadline(
    class: LodChunkFailureClass,
    retry_count: u8,
    now: Instant,
) -> Option<Instant> {
    if class != LodChunkFailureClass::Transient || retry_count >= LOD_CHUNK_MAX_RETRIES {
        return None;
    }
    let multiplier = 1_u32 << u32::from(retry_count.min(2));
    Some(
        now + LOD_CHUNK_RETRY_BASE_DELAY
            .saturating_mul(multiplier)
            .min(LOD_CHUNK_RETRY_MAX_DELAY),
    )
}

fn classify_asset_load_failure(error: &AssetLoadError) -> LodChunkFailure {
    let class = match error {
        AssetLoadError::AssetReaderError(AssetReaderError::Io(error))
            if error.kind() != std::io::ErrorKind::NotFound =>
        {
            LodChunkFailureClass::Transient
        }
        AssetLoadError::AssetReaderError(AssetReaderError::HttpError(408 | 429 | 500..=599)) => {
            LodChunkFailureClass::Transient
        }
        _ => LodChunkFailureClass::Terminal,
    };
    let reason = error.to_string();
    match class {
        LodChunkFailureClass::Transient => LodChunkFailure::transient(reason),
        LodChunkFailureClass::Terminal => LodChunkFailure::terminal(reason),
    }
}

pub(crate) fn read_and_verify_payload(
    path: &std::path::Path,
    expected: &str,
) -> Result<Vec<u8>, LodChunkFailure> {
    let bytes = std::fs::read(path).map_err(|error| {
        let reason = format!("failed to read LOD payload {}: {error}", path.display());
        if error.kind() == std::io::ErrorKind::NotFound {
            LodChunkFailure::terminal(reason)
        } else {
            LodChunkFailure::transient(reason)
        }
    })?;
    let digest = Sha256::digest(&bytes);
    let actual: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if actual == expected {
        Ok(bytes)
    } else {
        Err(LodChunkFailure::terminal(format!(
            "LOD payload {} has SHA-256 {actual}, expected {expected}",
            path.display()
        )))
    }
}

pub(crate) fn verify_payload_hash(path: PathBuf, expected: String) -> Result<(), LodChunkFailure> {
    read_and_verify_payload(&path, &expected).map(|_| ())
}

fn update_counts(
    streaming: &LodStreaming,
    metrics: &mut StreamingMetrics,
    profiler: &mut ProfilingState,
) {
    metrics.pending_lod_queries = streaming.pending_queries.len()
        + if streaming.center.is_some() {
            LodTier::ALL
                .into_iter()
                .filter(|tier| {
                    !streaming.requested_queries.contains(tier)
                        && streaming
                            .query_retries
                            .get(tier)
                            .is_none_or(|(_, retry_at)| retry_at.is_some())
                })
                .count()
        } else {
            0
        };
    metrics.unrecovered_lod_queries = streaming
        .query_retries
        .iter()
        .filter(|(tier, (_, retry_at))| {
            retry_at.is_none() && !streaming.pending_queries.contains(tier)
        })
        .count();
    metrics.unrecovered_lod_chunks = streaming
        .chunks
        .values()
        .filter(|status| matches!(status, LodChunkStatus::Failed { retry_at: None, .. }))
        .count();
    metrics.resident_lod_chunks = streaming
        .chunks
        .values()
        .filter(|status| matches!(status, LodChunkStatus::Ready { .. }))
        .count();
    let mut pending_keys: HashSet<_> = streaming
        .chunks
        .iter()
        .filter_map(|(key, status)| {
            matches!(
                status,
                LodChunkStatus::Loading { .. }
                    | LodChunkStatus::Failed {
                        retry_at: Some(_),
                        ..
                    }
            )
            .then_some(*key)
        })
        .collect();
    pending_keys.extend(
        streaming
            .pending_chunks
            .iter()
            .filter(|(generation, metadata, _)| {
                *generation == streaming.generation && !streaming.chunks.contains_key(&metadata.key)
            })
            .map(|(_, metadata, _)| metadata.key),
    );
    metrics.pending_lod_chunks = pending_keys.len();
    profiler.set_gauge("lod/resident_chunks", metrics.resident_lod_chunks as f64);
    profiler.set_gauge("lod/pending_chunks", metrics.pending_lod_chunks as f64);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::database::LodChunkBounds;
    use bevy::render::storage::ShaderBuffer;

    #[test]
    fn near_terrain_overlay_skips_a_ready_tier_without_an_atlas() {
        use bevy::ecs::system::SystemState;

        let mut world = World::new();
        let mut images = Assets::<Image>::default();
        let fine_atlas = images.add(Image::default());
        let coarse_atlas = images.add(Image::default());
        let fine_root = world.spawn_empty().id();
        let coarse_root = world.spawn(TerrainLodOverlay(coarse_atlas.clone())).id();
        let origin = LodOrigin::new(1, -3);
        let centre = IVec2::new(origin.grid_x, origin.grid_y);
        let cell = centre + IVec2::splat(4);
        let worldspace = 1;
        let distances = TerrainLodDistances::default();
        let mut streaming = LodStreaming {
            grid_origin: centre,
            ..default()
        };
        for (tier, root) in [(LodTier::Tier4, fine_root), (LodTier::Tier8, coarse_root)] {
            let anchor = origin.chunk_for_cell(tier, cell.x, cell.y);
            streaming.chunks.insert(
                ChunkKey::new(worldspace, tier, anchor),
                LodChunkStatus::Ready { root, origin },
            );
        }
        let mut state = SystemState::<Query<&TerrainLodOverlay>>::new(&mut world);
        let overlays = state.get(&world).expect("the overlay query is valid");
        let camera = (centre.as_dvec2() + 0.5) * f64::from(CELL_SIZE);
        assert_eq!(
            streaming.near_terrain_overlay(&overlays, worldspace, None, camera, cell, &distances),
            Some((&coarse_atlas, centre, 8.0))
        );

        world
            .entity_mut(fine_root)
            .insert(TerrainLodOverlay(fine_atlas.clone()));
        let overlays = state.get(&world).expect("the overlay query is valid");
        assert_eq!(
            streaming.near_terrain_overlay(&overlays, worldspace, None, camera, cell, &distances),
            Some((&fine_atlas, cell, 4.0))
        );

        let catalog = EnvironmentCatalog::with_worldspace_lod_for_tests([
            (worldspace, None, Some(0), Some(1.0)),
            (107119, Some(worldspace), Some(0x7f), Some(0.25)),
            (93553, Some(worldspace), Some(0x44), Some(0.25)),
        ]);
        assert_eq!(
            streaming.near_terrain_overlay(
                &overlays,
                107119,
                Some(&catalog),
                camera,
                cell,
                &distances
            ),
            Some((&fine_atlas, cell, 4.0))
        );
        assert_eq!(
            streaming.near_terrain_overlay(
                &overlays,
                93553,
                Some(&catalog),
                camera,
                cell,
                &distances
            ),
            None
        );

        let broken = EnvironmentCatalog::with_worldspace_lod_for_tests([
            (201, Some(9999), Some(0x02), Some(1.0)),
            (202, Some(202), Some(0x02), Some(1.0)),
        ]);
        assert_eq!(lod_data_worldspace(201, Some(&broken)), None);
        assert_eq!(lod_data_worldspace(202, Some(&broken)), None);
    }

    #[test]
    fn a_change_of_the_live_full_detail_radius_counts_as_a_change_of_the_lod_distances() {
        let mut config = EngineConfig::default();
        let mut previous = None;
        assert!(take_distance_change(&mut previous, &config), "first frame");
        assert!(!take_distance_change(&mut previous, &config), "no change");
        config.stream_radius += 1;
        assert!(
            take_distance_change(&mut previous, &config),
            "the forced split follows the loaded grid, so queries must follow it too"
        );
        config.terrain_lod.split_distance_mult += 0.5;
        assert!(take_distance_change(&mut previous, &config));
        assert!(!take_distance_change(&mut previous, &config));
    }

    #[test]
    fn near_terrain_overlay_follows_the_forced_split_of_the_loaded_grid() {
        use bevy::ecs::system::SystemState;

        let mut world = World::new();
        let mut images = Assets::<Image>::default();
        let fine_atlas = images.add(Image::default());
        let coarse_atlas = images.add(Image::default());
        let fine_root = world.spawn(TerrainLodOverlay(fine_atlas)).id();
        let coarse_root = world.spawn(TerrainLodOverlay(coarse_atlas)).id();
        let origin = LodOrigin::new(0, 0);
        let worldspace = 1;
        // The level-8 block that starts at cell 8 touches the 5x5 loaded grid of a camera at
        // cell 6, so it splits whatever the split distance says (RF-S9-A3-5).
        let cell = IVec2::new(8, 0);
        let camera = DVec2::new(6.5, 0.5) * f64::from(CELL_SIZE);
        let mut streaming = LodStreaming::default();
        for (tier, root) in [(LodTier::Tier4, fine_root), (LodTier::Tier8, coarse_root)] {
            let anchor = origin.chunk_for_cell(tier, cell.x, cell.y);
            streaming.chunks.insert(
                ChunkKey::new(worldspace, tier, anchor),
                LodChunkStatus::Ready { root, origin },
            );
        }
        let mut state = SystemState::<Query<&TerrainLodOverlay>>::new(&mut world);
        let overlays = state.get(&world).expect("the overlay query is valid");
        let short = TerrainLodDistances {
            split_distance_mult: 0.25,
            ..TerrainLodDistances::default()
        };
        let with_grid = TerrainLodDistances {
            near_grid_radius: Some(2),
            ..short
        };
        assert_eq!(
            streaming
                .near_terrain_overlay(&overlays, worldspace, None, camera, cell, &with_grid)
                .map(|(_, _, width)| width),
            Some(4.0),
            "the loaded grid forces the split, as the visibility selection does"
        );
        assert_eq!(
            streaming
                .near_terrain_overlay(&overlays, worldspace, None, camera, cell, &short)
                .map(|(_, _, width)| width),
            Some(8.0),
            "without the grid the block stays whole"
        );
    }

    /// A quadrant mesh the way the `.btr` importer writes it: any vertex count, a reference
    /// normal and tangent for the normal map, and no vertex colours.
    fn retail_quadrant_mesh(vertices: usize, indices: Vec<u32>) -> Mesh {
        Mesh::new(
            PrimitiveTopology::TriangleList,
            bevy::asset::RenderAssetUsages::default(),
        )
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            (0..vertices)
                .map(|i| [i as f32, 0.0, 1.0])
                .collect::<Vec<_>>(),
        )
        .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0, 0.0, 1.0]; vertices])
        .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, vec![[0.5, 0.5]; vertices])
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_TANGENT,
            vec![[1.0, 0.0, 0.0, 1.0]; vertices],
        )
        .with_inserted_indices(Indices::U32(indices))
    }

    #[test]
    fn a_quadrant_cut_from_a_retail_block_validates_with_any_vertex_count() {
        assert_eq!(
            validate_lod_quadrant_mesh(&retail_quadrant_mesh(5, vec![0, 1, 2, 2, 3, 4])),
            Ok(())
        );
        assert_eq!(
            validate_lod_quadrant_mesh(&retail_quadrant_mesh(3, vec![0, 1, 2])),
            Ok(())
        );
    }

    #[test]
    fn a_malformed_quadrant_mesh_is_refused_with_its_reason() {
        let reason = |mesh: Mesh| validate_lod_quadrant_mesh(&mesh).unwrap_err();
        assert!(reason(retail_quadrant_mesh(5, vec![0, 1, 5])).contains("out-of-range"));
        assert!(reason(retail_quadrant_mesh(5, vec![0, 1, 2, 3])).contains("complete triangles"));
        assert!(reason(retail_quadrant_mesh(5, vec![])).contains("complete triangles"));
        assert!(reason(retail_quadrant_mesh(2, vec![0, 1, 1])).contains("position count"));
        let mut no_uv = retail_quadrant_mesh(3, vec![0, 1, 2]);
        no_uv.remove_attribute(Mesh::ATTRIBUTE_UV_0);
        assert!(reason(no_uv).contains("UVs"));
        let outside = retail_quadrant_mesh(3, vec![0, 1, 2])
            .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, vec![[1.5, 0.5]; 3]);
        assert!(reason(outside).contains("UVs"));
        let bad_tangent = retail_quadrant_mesh(3, vec![0, 1, 2])
            .with_inserted_attribute(Mesh::ATTRIBUTE_TANGENT, vec![[f32::NAN, 0.0, 0.0, 1.0]; 3]);
        assert!(reason(bad_tangent).contains("tangents"));
        let bad_colour = retail_quadrant_mesh(3, vec![0, 1, 2])
            .with_inserted_attribute(Mesh::ATTRIBUTE_COLOR, vec![[2.0, 0.0, 0.0, 1.0]; 3]);
        assert!(reason(bad_colour).contains("colors"));
    }

    #[test]
    fn a_spawned_lod_chunks_srgb_albedo_is_retagged_once_and_counted() {
        use bevy::ecs::system::RunSystemOnce;

        #[derive(Resource)]
        struct Root(Entity);

        fn adopt(
            root: Res<Root>,
            children: Query<&Children>,
            materials: Query<&MeshMaterial3d<StandardMaterial>>,
            material_assets: Res<Assets<StandardMaterial>>,
            mut images: ResMut<Assets<Image>>,
        ) -> usize {
            adopt_raw_lod_colour_textures(
                root.0,
                &children,
                &materials,
                &material_assets,
                &mut images,
            )
        }

        let mut app = App::new();
        app.init_resource::<Assets<Image>>()
            .init_resource::<Assets<StandardMaterial>>();
        let albedo = app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .add(Image::new(
                bevy::render::render_resource::Extent3d {
                    width: 4,
                    height: 4,
                    depth_or_array_layers: 1,
                },
                bevy::render::render_resource::TextureDimension::D2,
                vec![0u8; 8],
                bevy::render::render_resource::TextureFormat::Bc1RgbaUnormSrgb,
                bevy::asset::RenderAssetUsages::default(),
            ));
        let material = app
            .world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .add(StandardMaterial {
                base_color_texture: Some(albedo.clone()),
                ..default()
            });
        let root = app.world_mut().spawn_empty().id();
        app.world_mut()
            .spawn((MeshMaterial3d(material), ChildOf(root)));
        app.insert_resource(Root(root));
        assert_eq!(app.world_mut().run_system_once(adopt).unwrap(), 1);
        // An albedo that is already raw is left alone, so it raises no further change.
        assert_eq!(app.world_mut().run_system_once(adopt).unwrap(), 0);

        assert_eq!(
            app.world()
                .resource::<Assets<Image>>()
                .get(&albedo)
                .unwrap()
                .texture_descriptor
                .format,
            bevy::render::render_resource::TextureFormat::Bc1RgbaUnorm
        );
    }
    use bevy::ecs::system::RunSystemOnce;

    /// A reach equal to each tier's chunk side (4/8/16 cells), the smallest
    /// nesting the residency tests below exercise.
    fn side_reach() -> TerrainLodDistances {
        TerrainLodDistances {
            block_level0_distance: 4.0 * CELL_SIZE,
            block_level1_distance: 8.0 * CELL_SIZE,
            block_maximum_distance: 16.0 * CELL_SIZE,
            split_distance_mult: 1.0,
            ..TerrainLodDistances::default()
        }
    }

    fn default_unload_radius(tier: LodTier) -> i32 {
        query_unload_radius(side_reach().reach_cells(tier))
    }

    fn tier_mask(tiers: impl IntoIterator<Item = LodTier>) -> u8 {
        tiers.into_iter().fold(0, |mask, tier| mask | tier as u8)
    }

    /// The pre-bitmask selection rule is the oracle for every legal ready set: the finest ready
    /// tier at least as coarse as the tier the retail terrain rule wants.
    fn reference_tier_selection(
        camera: DVec2,
        cell: IVec2,
        available: &HashSet<LodTier>,
        distances: &TerrainLodDistances,
    ) -> Option<LodTier> {
        let wanted = distances.terrain_tier(camera, cell, IVec2::ZERO)?;
        LodTier::ALL
            .into_iter()
            .find(|tier| *tier >= wanted && available.contains(tier))
            .or_else(|| {
                LodTier::ALL
                    .into_iter()
                    .rfind(|tier| *tier < wanted && available.contains(tier))
            })
    }

    #[test]
    fn ready_tier_bitmask_matches_all_subsets_and_reach_boundaries() {
        let configurations = [
            side_reach(),
            TerrainLodDistances::default(),
            TerrainLodDistances {
                block_level0_distance: 20.0 * CELL_SIZE,
                block_level1_distance: 5.0 * CELL_SIZE,
                block_maximum_distance: 10.0 * CELL_SIZE,
                split_distance_mult: 1.0,
                ..TerrainLodDistances::default()
            },
        ];
        let camera = DVec2::splat(f64::from(CELL_SIZE) * 0.5);
        for subset in 0u8..(1 << LodTier::ALL.len()) {
            let reference: HashSet<_> = LodTier::ALL
                .into_iter()
                .enumerate()
                .filter_map(|(index, tier)| (subset & (1 << index) != 0).then_some(tier))
                .collect();
            let available = tier_mask(reference.iter().copied());
            assert_eq!(
                available,
                tier_mask(reference.iter().copied().chain(reference.iter().copied())),
                "duplicate source coverage must not change the ready set"
            );
            for distances in &configurations {
                let mut boundaries = vec![0, i32::MAX];
                for tier in LodTier::ALL {
                    let reach = distances.reach_cells(tier);
                    boundaries.extend([reach.saturating_sub(1), reach, reach.saturating_add(1)]);
                }
                for distance in boundaries {
                    let cell = IVec2::new(distance, 0);
                    assert_eq!(
                        select_terrain_lod_tier(camera, cell, IVec2::ZERO, available, distances),
                        reference_tier_selection(camera, cell, &reference, distances),
                        "subset {subset:04b}, distance {distance}"
                    );
                }
            }
        }
    }

    #[test]
    fn ready_tier_bitmask_preserves_negative_rebased_quadrant_coverage() {
        let distances = side_reach();
        let center = IVec2::new(-32, -16);
        let camera = (center.as_dvec2() + 0.5) * f64::from(CELL_SIZE);
        for subset in 0u8..(1 << LodTier::ALL.len()) {
            let reference: HashSet<_> = LodTier::ALL
                .into_iter()
                .enumerate()
                .filter_map(|(index, tier)| (subset & (1 << index) != 0).then_some(tier))
                .collect();
            let mut world = World::new();
            world.insert_resource(EngineConfig {
                terrain_lod: distances,
                ..default()
            });
            world.insert_resource(RenderOrigin(center));
            world.insert_resource(StreamingMetrics::default());
            world.insert_resource(ProfilingState::default());
            world.insert_resource(LodStreaming {
                level32_present: true,
                ..default()
            });
            world.spawn((
                StreamingCamera,
                Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
            ));
            let mut patches = Vec::new();
            let mut expected_visible = 0;
            for (index, distance) in [0, 4, 5, 8, 9, 16, 17].into_iter().enumerate() {
                let grid = center + IVec2::new(distance, 0);
                let quadrant = (index % 4) as u8;
                let expected = reference_tier_selection(camera, grid, &reference, &distances);
                expected_visible += usize::from(expected.is_some());
                for tier in LodTier::ALL {
                    let mut entity = world.spawn((
                        TerrainCoverage {
                            grid,
                            quadrant,
                            tier: Some(tier),
                        },
                        Visibility::Inherited,
                    ));
                    let ready = reference.contains(&tier);
                    if ready {
                        entity.insert(TerrainSurfaceReady);
                    }
                    // The index owns ready patches only. Coverage arrives together with
                    // readiness in production and the chunk root hides everything until then,
                    // so a never-ready patch keeps the visibility it spawned with.
                    let expected_visibility = if ready && expected != Some(tier) {
                        Visibility::Hidden
                    } else {
                        Visibility::Inherited
                    };
                    patches.push((entity.id(), expected_visibility));
                }
            }
            world
                .run_system_once(update_terrain_lod_visibility)
                .unwrap();
            for (entity, expected_visibility) in patches {
                assert_eq!(
                    *world.get::<Visibility>(entity).unwrap(),
                    expected_visibility,
                    "subset {subset:04b} changed rebased negative-grid coverage"
                );
            }
            assert_eq!(
                world
                    .resource::<StreamingMetrics>()
                    .visible_lod_terrain_patches,
                expected_visible
            );
        }
    }

    /// Selection for a cell `distance` cells east of the camera's cell, camera at cell zero centre
    /// and LOD origin at zero.
    fn select_east(
        distance: i32,
        available: u8,
        distances: &TerrainLodDistances,
    ) -> Option<LodTier> {
        select_terrain_lod_tier(
            DVec2::splat(f64::from(CELL_SIZE) * 0.5),
            IVec2::new(distance, 0),
            IVec2::ZERO,
            available,
            distances,
        )
    }

    /// The retail terrain rule (RF-LOD-003) with the default `fSplitDistanceMult` of 1.5: a
    /// level-8 block splits to tier 4 below 34,756 units, a level-16 block to tier 8 below
    /// 69,512, a level-32 block to tier 16 below 139,023, and the rest is tier 32 out to the
    /// view reach. The camera is the centre of cell zero.
    #[test]
    fn configured_skyrim_distances_set_each_tier_reach() {
        let skyrim = TerrainLodDistances::default();
        // Query radius: split distance of the parent level plus the parent's cells. Level 16
        // reaches the view: a cell whose level-32 block cannot draw has no other surface.
        assert_eq!(
            LodTier::ALL.map(|tier| skyrim.reach_cells(tier)),
            [17, 33, 92, 92]
        );
        let available = tier_mask(LodTier::ALL);
        // The level-8 block [8, 16) starts 30,720 units from the camera: split, so tier 4.
        assert_eq!(select_east(12, available, &skyrim), Some(LodTier::Tier4));
        // The level-8 block [16, 24) starts 63,488 units away: not split. The level-16 block
        // [16, 32) is under 69,512 units: split, so tier 8 draws.
        assert_eq!(select_east(17, available, &skyrim), Some(LodTier::Tier8));
        // The level-16 block [32, 48) starts 129,024 units away: not split, so tier 16. Its
        // level-32 block is under 139,023 units.
        assert_eq!(select_east(40, available, &skyrim), Some(LodTier::Tier16));
        // The level-32 block [64, 96) starts 260,096 units away: not split.
        assert_eq!(select_east(92, available, &skyrim), Some(LodTier::Tier32));
        assert_eq!(select_east(93, available, &skyrim), None);
        // A smaller `fSplitDistanceMult` shortens the terrain tiers, not the chunk sizes.
        let short = side_reach();
        assert_eq!(
            LodTier::ALL.map(|tier| short.reach_cells(tier)),
            [14, 28, 16, 16]
        );
        assert_eq!(select_east(12, available, &short), Some(LodTier::Tier8));
        assert_eq!(query_unload_radius(skyrim.reach_cells(LodTier::Tier4)), 19);
        assert!(lod_camera_far(skyrim.max_reach_cells()) > lod_camera_far(16));
        let unbounded = TerrainLodDistances {
            block_maximum_distance: f32::MAX,
            split_distance_mult: f32::MAX,
            ..skyrim
        };
        assert_eq!(unbounded.reach_cells(LodTier::Tier16), i32::MAX);
        assert_eq!(unbounded.reach_cells(LodTier::Tier32), i32::MAX);
        assert_eq!(query_unload_radius(i32::MAX), i32::MAX);
    }

    #[test]
    fn failed_queries_retry_with_bounded_backoff_in_the_same_generation() {
        let mut streaming = LodStreaming::default();
        let tier = LodTier::Tier4;
        let mut now = Instant::now();
        assert!(streaming.query_ready(tier, now));
        for delay in [1, 2, 4] {
            streaming.query_submitted(tier);
            assert!(!streaming.query_ready(tier, now));
            streaming.query_failed(tier, LodChunkFailureClass::Transient, now);
            assert!(!streaming.query_ready(tier, now));
            now += Duration::from_secs(delay);
            assert!(streaming.query_ready(tier, now));
        }
        streaming.query_submitted(tier);
        streaming.query_failed(tier, LodChunkFailureClass::Transient, now);
        assert!(!streaming.query_ready(tier, now + Duration::from_secs(100)));
        assert!(streaming.pending_queries.is_empty());
        streaming.move_center(IVec2::ZERO, 1, &TerrainLodDistances::default());
        assert!(streaming.query_ready(tier, now));
    }

    #[test]
    fn terminal_query_failure_never_schedules_a_retry() {
        let mut streaming = LodStreaming::default();
        let now = Instant::now();
        streaming.query_submitted(LodTier::Tier4);
        streaming.query_failed(LodTier::Tier4, LodChunkFailureClass::Terminal, now);
        assert!(!streaming.query_ready(LodTier::Tier4, now + Duration::from_secs(100)));
        assert!(streaming.pending_queries.is_empty());
        assert_eq!(streaming.query_retries[&LodTier::Tier4].1, None);
    }

    #[test]
    fn tier_residency_bounds_near_chunks_and_preserves_coarse_inner_fallback() {
        // The query radius of each tier plus the unload margin: 14, 28, 16 and 16 cells of reach.
        assert_eq!(LodTier::ALL.map(default_unload_radius), [16, 30, 18, 18]);
        for tier in LodTier::ALL {
            let origin = LodOrigin::new(-4, -4);
            let inner = ChunkKey::new(1, tier, origin.chunk_for_cell(tier, -1, -1));
            assert!(chunk_within_radius(
                inner,
                origin,
                (-1, -1),
                default_unload_radius(tier)
            ));
            let outer = ChunkKey::new(1, tier, origin.chunk_for_cell(tier, 60, 60));
            assert!(!chunk_within_radius(
                outer,
                origin,
                (-1, -1),
                default_unload_radius(tier)
            ));
        }
    }

    #[test]
    fn tier_residency_covers_moving_positive_and_negative_boundaries_with_less_work() {
        let origin = LodOrigin::new(-4, 3);
        for x in [-33, -17, -16, -5, -4, -1, 0, 3, 4, 15, 16, 31, 32] {
            let center = IVec2::new(x, -x);
            for tier in LodTier::ALL {
                let radius = default_unload_radius(tier);
                let query = query_for(1, tier, center, radius);
                let mut bounded = 0;
                let mut previous = 0;
                for ax in -20..=20 {
                    for ay in -20..=20 {
                        let key = ChunkKey::new(1, tier, shared::lod::ChunkAnchor::new(ax, ay));
                        let within = chunk_within_radius(
                            key,
                            origin,
                            (i64::from(center.x), i64::from(center.y)),
                            radius,
                        );
                        bounded += usize::from(within);
                        previous += usize::from(chunk_within_radius(
                            key,
                            origin,
                            (i64::from(center.x), i64::from(center.y)),
                            radius + 2 * tier.side_cells(),
                        ));
                        if within {
                            let min = chunk_min_grid(key, origin);
                            let side = i64::from(tier.side_cells());
                            assert!((min.0 as f64 * f64::from(CELL_SIZE)) < query.bounds_max[0]);
                            assert!(
                                ((min.0 + side) as f64 * f64::from(CELL_SIZE))
                                    > query.bounds_min[0]
                            );
                            assert!((min.1 as f64 * f64::from(CELL_SIZE)) < query.bounds_max[1]);
                            assert!(
                                ((min.1 + side) as f64 * f64::from(CELL_SIZE))
                                    > query.bounds_min[1]
                            );
                        }
                    }
                }
                assert!(bounded < previous, "a wider radius keeps more chunks");
                // The side reach of the widest tier is shorter than its own side.
                let span = tier.side_cells().min(radius);
                for dx in -span..=span {
                    for dy in -span..=span {
                        let cell = center + IVec2::new(dx, dy);
                        let key =
                            ChunkKey::new(1, tier, origin.chunk_for_cell(tier, cell.x, cell.y));
                        assert!(chunk_contains_cell(key, origin, cell));
                        assert!(chunk_within_radius(
                            key,
                            origin,
                            (i64::from(center.x), i64::from(center.y)),
                            radius
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn lod_follows_the_active_exterior_and_stops_in_an_interior() {
        assert_eq!(lod_worldspace(3, None, 60), Some(60));
        assert_eq!(lod_worldspace(-1, None, 60), None, "LOD turned off");
        let configured = ActiveSpace::default();
        assert_eq!(lod_worldspace(3, Some(&configured), 60), Some(60));
        let other = ActiveSpace {
            worldspace_id: Some(61),
            interior: None,
        };
        assert_eq!(lod_worldspace(3, Some(&other), 60), Some(61));
        let inside = ActiveSpace {
            worldspace_id: None,
            interior: Some(7),
        };
        assert_eq!(lod_worldspace(3, Some(&inside), 60), None);
    }

    #[test]
    fn lod_data_worldspace_follows_pnam_use_lod_data() {
        let catalog = EnvironmentCatalog::with_worldspace_lod_for_tests([
            (60, None, Some(0), Some(1.0)),
            (107119, Some(60), Some(0x7f), Some(0.25)),
            (93553, Some(60), Some(0x44), Some(0.25)),
            (998, Some(998), Some(0x02), Some(1.0)),
        ]);
        assert_eq!(lod_data_worldspace(107119, None), Some(107119));
        assert_eq!(lod_data_worldspace(999, Some(&catalog)), Some(999));
        assert_eq!(lod_data_worldspace(107119, Some(&catalog)), Some(60));
        assert_eq!(lod_data_worldspace(93553, Some(&catalog)), Some(93553));
        assert_eq!(lod_data_worldspace(998, Some(&catalog)), None);
    }

    #[test]
    fn resident_chunks_of_another_worldspace_are_dropped() {
        let metadata = retry_test_metadata();
        let distances = TerrainLodDistances::default();
        let at = |worldspace_id| {
            keep_resident_chunk(
                metadata.key,
                metadata.origin,
                worldspace_id,
                (0, 0),
                &distances,
            )
        };
        assert!(at(metadata.key.worldspace_id));
        assert!(!at(metadata.key.worldspace_id.wrapping_add(1)));
    }

    #[test]
    fn a_worldspace_change_moves_the_centre_even_on_the_same_grid() {
        let metadata = retry_test_metadata();
        let mut streaming = LodStreaming {
            generation: 3,
            center: Some(IVec2::ZERO),
            worldspace_id: Some(metadata.key.worldspace_id),
            pending_chunks: VecDeque::from([(3, metadata.clone(), None)]),
            ..default()
        };
        let other = metadata.key.worldspace_id.wrapping_add(1);
        streaming.move_center(IVec2::ZERO, other, &TerrainLodDistances::default());
        assert_eq!(streaming.worldspace_id, Some(other));
        assert!(
            streaming.pending_chunks.is_empty(),
            "queued chunks of the old worldspace are dropped"
        );
    }

    #[test]
    fn movement_retains_in_range_queued_metadata_but_discards_teleport_work() {
        let metadata = retry_test_metadata();
        let mut streaming = LodStreaming {
            generation: 7,
            center: Some(IVec2::ZERO),
            pending_chunks: VecDeque::from([(7, metadata.clone(), None)]),
            ..default()
        };
        streaming.move_center(
            IVec2::new(1, 0),
            metadata.key.worldspace_id,
            &TerrainLodDistances::default(),
        );
        assert_eq!(
            streaming.pending_chunks.front(),
            Some(&(8, metadata.clone(), None))
        );
        assert!(!is_current_query(&streaming, 7));
        streaming.move_center(
            IVec2::new(1000, 1000),
            metadata.key.worldspace_id,
            &TerrainLodDistances::default(),
        );
        assert!(streaming.pending_chunks.is_empty());
    }

    #[test]
    fn pending_counts_include_queued_and_retry_work_without_duplicates() {
        let metadata = retry_test_metadata();
        let key = metadata.key;
        let mut streaming = LodStreaming {
            generation: 7,
            center: Some(IVec2::ZERO),
            requested_queries: LodTier::ALL.into_iter().collect(),
            pending_chunks: VecDeque::from([
                (7, metadata.clone(), None),
                (7, metadata.clone(), None),
            ]),
            ..default()
        };
        let mut metrics = StreamingMetrics::default();
        let mut profiler = ProfilingState::default();
        update_counts(&streaming, &mut metrics, &mut profiler);
        assert_eq!(metrics.pending_lod_chunks, 1);
        streaming.chunks.insert(
            key,
            LodChunkStatus::Failed {
                origin: metadata.origin,
                metadata,
                retry_count: 0,
                retry_at: Some(Instant::now() + Duration::from_secs(1)),
            },
        );
        update_counts(&streaming, &mut metrics, &mut profiler);
        assert_eq!(metrics.pending_lod_chunks, 1);
        streaming.pending_chunks.clear();
        streaming.query_failed(
            LodTier::Tier4,
            LodChunkFailureClass::Transient,
            Instant::now(),
        );
        update_counts(&streaming, &mut metrics, &mut profiler);
        assert_eq!(metrics.pending_lod_queries, 1);
        assert_eq!(metrics.pending_lod_chunks, 1);
        if let Some(LodChunkStatus::Failed { retry_at, .. }) = streaming.chunks.get_mut(&key) {
            *retry_at = None;
        }
        update_counts(&streaming, &mut metrics, &mut profiler);
        assert_eq!(metrics.pending_lod_chunks, 0);
        assert_eq!(metrics.unrecovered_lod_chunks, 1);
        streaming.chunks.remove(&key);
        update_counts(&streaming, &mut metrics, &mut profiler);
        assert_eq!(metrics.unrecovered_lod_chunks, 0);
    }

    #[test]
    fn lod_payload_hash_checks_keep_bad_and_missing_content_terminal() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("payload.glb");
        let bytes = b"fixture payload";
        std::fs::write(&path, bytes).unwrap();
        let digest = Sha256::digest(bytes);
        let expected: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert!(verify_payload_hash(path.clone(), expected.clone()).is_ok());
        std::fs::write(&path, b"changed payload").unwrap();
        assert_eq!(
            verify_payload_hash(path.clone(), expected.clone())
                .unwrap_err()
                .class,
            LodChunkFailureClass::Terminal
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            verify_payload_hash(path, expected).unwrap_err().class,
            LodChunkFailureClass::Terminal
        );
    }

    fn retry_test_metadata() -> LodChunkMetadata {
        LodChunkMetadata {
            key: ChunkKey::new(0x3c, LodTier::Tier16, shared::lod::ChunkAnchor::new(0, 0)),
            payload_path: "worlds/test/lod/tier16_0_0.glb".to_owned(),
            content_hash: "expected-hash".to_owned(),
            bounds: LodChunkBounds {
                min: [0.0; 3],
                max: [1.0; 3],
            },
            source_cells: vec![[0, 0]],
            build_identity: "test-build".to_owned(),
            origin: LodOrigin::new(0, 0),
        }
    }

    #[test]
    fn elapsed_shared_commit_budget_stops_lod_commits_but_drains_query_responses() {
        use crate::{
            streaming::{
                admission::SceneAdmission,
                runtime::{StreamingRuntime, update_streaming_control},
            },
            streaming_preparation::StreamingPreparationBridge,
        };
        use bevy::asset::{AssetApp, AssetPlugin};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lod-collector.db");
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE schema_info(version INTEGER NOT NULL);
                 INSERT INTO schema_info VALUES({});",
                shared::WORLD_DATABASE_SCHEMA_VERSION,
            ))
            .unwrap();
        drop(connection);
        let first = retry_test_metadata();
        let mut second = first.clone();
        second.key.anchor.x = 1;
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            AssetPlugin {
                file_path: directory.path().to_string_lossy().into_owned(),
                ..default()
            },
        ))
        .init_asset::<WorldAsset>()
        .insert_resource(EngineConfig {
            assets_dir: directory.path().into(),
            headless: true,
            max_streaming_backlog: 256,
            streaming_memory_mib: 64,
            max_commit_micros_per_frame: 1_000,
            ..default()
        })
        .insert_resource(WorldDatabase::open(&path).unwrap())
        .insert_resource(RenderOrigin(IVec2::ZERO))
        .insert_resource(LodStreaming {
            generation: 7,
            center: Some(IVec2::ZERO),
            pending_queries: HashSet::from([LodTier::Tier4]),
            pending_chunks: VecDeque::from([(7, first, None), (7, second, None)]),
            ..default()
        })
        .insert_resource(StreamingCommitBudget {
            frame_started: Instant::now() - Duration::from_secs(1),
            remaining: 3,
            commits: 1,
            ..default()
        })
        .init_resource::<StreamingWorld>()
        .init_resource::<StreamingMetrics>()
        .init_resource::<SceneAdmission>()
        .init_resource::<StreamingPreparationBridge>()
        .init_resource::<ProfilingState>()
        .init_resource::<StreamingRuntime>();
        update_streaming_control(app.world_mut());
        assert_eq!(
            app.world()
                .resource::<StreamingRuntime>()
                .decision
                .unwrap()
                .budgets
                .max_commit_micros,
            1_000
        );
        app.world()
            .resource::<WorldDatabase>()
            .request_lod_chunks(
                7,
                LodChunkQuery {
                    worldspace_id: 0x3c,
                    tier: LodTier::Tier4,
                    bounds_min: [0.0, 0.0],
                    bounds_max: [10.0, 10.0],
                },
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            app.world_mut().run_system_once(collect_lod_chunks).unwrap();
            if app
                .world()
                .resource::<StreamingMetrics>()
                .lod_query_responses
                == 1
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "LOD query response was not reconciled"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let streaming = app.world().resource::<LodStreaming>();
        assert!(!streaming.pending_queries.contains(&LodTier::Tier4));
        assert_eq!(streaming.pending_chunks.len(), 2);
        assert!(streaming.chunks.is_empty());
        assert_eq!(app.world().resource::<StreamingCommitBudget>().remaining, 3);
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .lod_chunks_requested,
            0
        );

        // An expired clock still allows the first total commit of a frame.
        app.world_mut()
            .resource_mut::<StreamingCommitBudget>()
            .commits = 0;
        app.world_mut().run_system_once(collect_lod_chunks).unwrap();
        assert_eq!(
            app.world().resource::<LodStreaming>().pending_chunks.len(),
            1
        );
        let budget = app.world().resource::<StreamingCommitBudget>();
        assert_eq!((budget.remaining, budget.commits), (2, 1));
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .lod_chunks_requested,
            1
        );
        assert_eq!(
            app.world_mut()
                .query::<&requests::SceneRequest>()
                .iter(app.world())
                .count(),
            1
        );
    }

    #[test]
    fn lod_asset_failures_separate_missing_payloads_from_transient_io() {
        let missing = AssetLoadError::AssetReaderError(AssetReaderError::NotFound(PathBuf::from(
            "missing.glb",
        )));
        assert_eq!(
            classify_asset_load_failure(&missing).class,
            LodChunkFailureClass::Terminal
        );

        let interrupted =
            AssetLoadError::AssetReaderError(AssetReaderError::Io(std::sync::Arc::new(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "temporary read failure"),
            )));
        assert_eq!(
            classify_asset_load_failure(&interrupted).class,
            LodChunkFailureClass::Transient
        );
    }

    #[test]
    fn transient_lod_failures_back_off_and_requeue_saved_metadata() {
        let metadata = retry_test_metadata();
        let key = metadata.key;
        let failed_at = Instant::now();
        let first_retry_at =
            lod_retry_deadline(LodChunkFailureClass::Transient, 0, failed_at).unwrap();
        assert_eq!(first_retry_at, failed_at + Duration::from_secs(1));

        let mut streaming = LodStreaming {
            generation: 7,
            center: Some(IVec2::new(16, 0)),
            chunks: HashMap::from([(
                key,
                LodChunkStatus::Failed {
                    origin: metadata.origin,
                    metadata: metadata.clone(),
                    retry_count: 0,
                    retry_at: Some(first_retry_at),
                },
            )]),
            ..default()
        };

        enqueue_due_lod_retries(&mut streaming, first_retry_at - Duration::from_millis(1));
        assert!(streaming.pending_chunks.is_empty());
        enqueue_due_lod_retries(&mut streaming, first_retry_at);
        assert_eq!(
            streaming.pending_chunks.front(),
            Some(&(7, metadata.clone(), Some(1)))
        );
        assert!(streaming.queued_retry_chunks.contains(&key));
        enqueue_due_lod_retries(&mut streaming, first_retry_at);
        assert_eq!(streaming.pending_chunks.len(), 1, "a due retry queues once");

        let second_failed_at = first_retry_at + Duration::from_millis(200);
        let second_retry_at =
            lod_retry_deadline(LodChunkFailureClass::Transient, 1, second_failed_at).unwrap();
        assert_eq!(second_retry_at, second_failed_at + Duration::from_secs(2));
        streaming.pending_chunks.clear();
        streaming.queued_retry_chunks.clear();
        streaming.chunks.insert(
            key,
            LodChunkStatus::Failed {
                origin: metadata.origin,
                metadata: metadata.clone(),
                retry_count: 1,
                retry_at: Some(second_retry_at),
            },
        );
        enqueue_due_lod_retries(&mut streaming, second_retry_at - Duration::from_millis(1));
        assert!(streaming.pending_chunks.is_empty());
        enqueue_due_lod_retries(&mut streaming, second_retry_at);
        assert_eq!(
            streaming.pending_chunks.front(),
            Some(&(7, metadata, Some(2)))
        );

        assert_eq!(
            lod_retry_deadline(LodChunkFailureClass::Transient, 2, failed_at),
            Some(failed_at + Duration::from_secs(4))
        );
        assert_eq!(
            lod_retry_deadline(
                LodChunkFailureClass::Transient,
                LOD_CHUNK_MAX_RETRIES,
                failed_at
            ),
            None,
            "retry attempts are bounded"
        );
        assert_eq!(
            lod_retry_deadline(LodChunkFailureClass::Terminal, 0, failed_at),
            None,
            "terminal payload failures are not retried"
        );
    }

    #[test]
    fn tier_handoff_is_per_quadrant_and_falls_back_to_ready_coarser_data() {
        let defaults = side_reach();
        let available = tier_mask(LodTier::ALL);
        // With multiplier 1.0 a level-8 block splits below 23,170 units and a level-16 block
        // below 46,341, so the tier is 4 inside the first, 8 inside the second, 16 beyond.
        assert_eq!(select_east(2, available, &defaults), Some(LodTier::Tier4));
        assert_eq!(select_east(8, available, &defaults), Some(LodTier::Tier8));
        assert_eq!(select_east(12, available, &defaults), Some(LodTier::Tier8));
        assert_eq!(select_east(16, available, &defaults), Some(LodTier::Tier16));

        let coarse_only = tier_mask([LodTier::Tier16]);
        assert_eq!(
            select_east(2, coarse_only, &defaults),
            Some(LodTier::Tier16)
        );
        assert_eq!(select_east(17, coarse_only, &defaults), None);
        assert_eq!(select_east(2, 0, &defaults), None);

        // Until the wanted tier or a coarser one is ready, the coarsest ready finer tier stays
        // (RF-S9-A3-9, unreviewed transfer).
        assert_eq!(
            select_east(16, tier_mask([LodTier::Tier4, LodTier::Tier8]), &defaults),
            Some(LodTier::Tier8)
        );
        assert_eq!(
            select_east(16, tier_mask([LodTier::Tier4]), &defaults),
            Some(LodTier::Tier4)
        );
    }

    /// RF-S9-A3-9 (unreviewed transfer): a drawn parent block stays whole while a listed child
    /// chunk is not ready, and splits when every listed child is ready.
    #[test]
    fn a_drawn_parent_block_waits_for_all_listed_children() {
        let ready = || LodChunkStatus::Ready {
            root: Entity::PLACEHOLDER,
            origin: LodOrigin::new(0, 0),
        };
        let key = |tier, x, y| ChunkKey::new(1, tier, ChunkAnchor::new(x, y));
        let mut streaming = LodStreaming::default();
        streaming
            .chunks
            .insert(key(LodTier::Tier16, -1, 0), ready());
        streaming.chunks.insert(key(LodTier::Tier8, -2, 0), ready());
        assert!(streaming.blocks_waiting_for_children().is_empty());
        let late = key(LodTier::Tier8, -1, 1);
        streaming.chunks.insert(
            late,
            LodChunkStatus::Loading {
                root: Entity::PLACEHOLDER,
                generation: 0,
                origin: LodOrigin::new(0, 0),
            },
        );
        assert_eq!(
            streaming.blocks_waiting_for_children(),
            HashSet::from([TerrainBlock::of_chunk(LodTier::Tier16, IVec2::new(-1, 0))])
        );
        // A held block draws its own tier although its split test is true.
        let distances = TerrainLodDistances::default();
        let camera = DVec2::new(-0.5, 0.5) * f64::from(CELL_SIZE);
        let cell = IVec2::new(-1, 0);
        let mut tests = SplitTests::default();
        assert_eq!(
            tests.tier(
                &distances,
                camera,
                cell,
                &streaming.blocks_waiting_for_children()
            ),
            Some(LodTier::Tier16)
        );
        streaming.chunks.insert(late, ready());
        assert_eq!(
            tests.tier(
                &distances,
                camera,
                cell,
                &streaming.blocks_waiting_for_children()
            ),
            Some(LodTier::Tier4)
        );
    }

    #[test]
    fn terrain_lod_visibility_skips_unchanged_frames() {
        let mut app = App::new();
        app.insert_resource(EngineConfig::default())
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(StreamingMetrics::default())
            .insert_resource(ProfilingState::default())
            .insert_resource(LodStreaming::default())
            .add_systems(Update, update_terrain_lod_visibility);
        let world = app.world_mut();
        world.spawn((
            StreamingCamera,
            Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
        ));
        let patches: Vec<_> = (0..22_000)
            .map(|_| {
                world
                    .spawn((
                        TerrainCoverage {
                            grid: IVec2::new(3, 0),
                            quadrant: 0,
                            tier: Some(LodTier::Tier4),
                        },
                        TerrainSurfaceReady,
                        Visibility::Hidden,
                    ))
                    .id()
            })
            .collect();
        let patch = patches[0];

        app.update();
        assert_eq!(
            *app.world().get::<Visibility>(patch).unwrap(),
            Visibility::Inherited
        );
        app.world_mut().entity_mut(patch).insert(Visibility::Hidden);
        app.update();
        assert_eq!(
            *app.world().get::<Visibility>(patch).unwrap(),
            Visibility::Hidden,
            "unchanged coverage leaves visibility untouched"
        );
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .visible_lod_terrain_patches,
            22_000,
            "cached handoff metrics remain unchanged on skipped frames"
        );

        let started = Instant::now();
        for _ in 0..32 {
            app.update();
        }
        eprintln!(
            "terrain_lod_visibility_noop_22k_mean_us={}",
            started.elapsed().as_micros() / 32
        );

        app.world_mut().resource_mut::<EngineConfig>().stream_radius += 1;
        app.update();
        assert_eq!(
            *app.world().get::<Visibility>(patch).unwrap(),
            Visibility::Inherited,
            "stream-radius changes trigger a visibility refresh"
        );
        app.world_mut().entity_mut(patch).despawn();
        app.update();
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .visible_lod_terrain_patches,
            21_999,
            "removing a patch refreshes visibility metrics"
        );
    }

    #[test]
    fn stationary_camera_reselects_resident_tiers_when_lod_distances_change() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lod-distances.db");
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE schema_info(version INTEGER NOT NULL);
                 INSERT INTO schema_info VALUES({});",
                shared::WORLD_DATABASE_SCHEMA_VERSION,
            ))
            .unwrap();
        drop(connection);
        let mut config = EngineConfig {
            headless: true,
            ..default()
        };
        // Cell reach 4 for the fine tier and 8 for the coarse one, so a patch six cells away
        // selects the coarse tier until the fine tier's distance is raised.
        config.terrain_lod = TerrainLodDistances {
            block_level0_distance: 4.0 * CELL_SIZE,
            block_level1_distance: 8.0 * CELL_SIZE,
            block_maximum_distance: 16.0 * CELL_SIZE,
            split_distance_mult: 1.0,
            ..TerrainLodDistances::default()
        };
        let mut app = App::new();
        app.insert_resource(config)
            .insert_resource(WorldDatabase::open(&path).unwrap())
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(LodStreaming::default())
            .insert_resource(StreamingCommitBudget::default())
            .insert_resource(StreamingMetrics::default())
            .insert_resource(ProfilingState::default())
            .add_systems(
                Update,
                (plan_lod_chunks, update_terrain_lod_visibility).chain(),
            );
        let camera = Transform::from_xyz(CELL_SIZE * 0.5, 0.0, CELL_SIZE * 0.5);
        let center = streaming_center(false, IVec2::ZERO, &camera);
        // Twelve cells east: its level-8 block starts 30,720 units from the camera's cell centre,
        // inside the split distance at multiplier 1.5 (34,756) and outside it at 1.0 (23,170).
        let grid = center + IVec2::new(12, 0);
        let world = app.world_mut();
        world.spawn((StreamingCamera, camera));
        // Both tiers are resident for the same quadrant, and neither the camera nor any readiness
        // or removal event changes after the first frame.
        let fine = world
            .spawn((
                TerrainCoverage {
                    grid,
                    quadrant: 0,
                    tier: Some(LodTier::Tier4),
                },
                TerrainSurfaceReady,
                Visibility::Hidden,
            ))
            .id();
        let coarse = world
            .spawn((
                TerrainCoverage {
                    grid,
                    quadrant: 0,
                    tier: Some(LodTier::Tier8),
                },
                TerrainSurfaceReady,
                Visibility::Hidden,
            ))
            .id();
        let visibility =
            |app: &App, entity: Entity| *app.world().get::<Visibility>(entity).unwrap();

        app.update();
        assert_eq!(visibility(&app, fine), Visibility::Hidden);
        assert_eq!(
            visibility(&app, coarse),
            Visibility::Inherited,
            "at multiplier 1.0 the level-8 block is not split, so the coarse tier draws"
        );

        app.world_mut()
            .resource_mut::<EngineConfig>()
            .terrain_lod
            .split_distance_mult = 1.5;
        app.update();
        assert_eq!(
            visibility(&app, fine),
            Visibility::Inherited,
            "raising the split multiplier re-selects the fine tier on the next frame"
        );
        assert_eq!(visibility(&app, coarse), Visibility::Hidden);
    }

    #[test]
    fn terrain_lod_cell_crossing_only_writes_quadrants_whose_selection_changes() {
        let mut app = App::new();
        app.insert_resource(EngineConfig::default())
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(StreamingMetrics::default())
            .insert_resource(ProfilingState::default())
            .insert_resource(LodStreaming::default())
            .add_systems(Update, update_terrain_lod_visibility);
        let world = app.world_mut();
        let camera = world
            .spawn((
                StreamingCamera,
                Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
            ))
            .id();
        // Tier 16 reaches 92 cells with the default distances (the box of cell 92 is 374,784 units
        // from the camera cell's centre, under the 375,000 outer reach): cell 92 draws, cell 93
        // does not until the camera crosses one cell east.
        let patches: HashMap<i32, Entity> = (-3..=95)
            .map(|x| {
                let patch = world
                    .spawn((
                        TerrainCoverage {
                            grid: IVec2::new(x, 0),
                            quadrant: 0,
                            tier: Some(LodTier::Tier16),
                        },
                        TerrainSurfaceReady,
                        Visibility::Hidden,
                    ))
                    .id();
                (x, patch)
            })
            .collect();
        let visibility = |app: &App, x: i32| *app.world().get::<Visibility>(patches[&x]).unwrap();

        app.update();
        assert_eq!(visibility(&app, 92), Visibility::Inherited);
        assert_eq!(visibility(&app, 93), Visibility::Hidden);
        let visible_before = app
            .world()
            .resource::<StreamingMetrics>()
            .visible_lod_terrain_patches;

        // A quadrant whose tier does not change keeps whatever visibility it has: the crossing
        // does not rescan or rewrite it.
        app.world_mut()
            .entity_mut(patches[&5])
            .insert(Visibility::Hidden);
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .x += CELL_SIZE;
        app.update();
        assert_eq!(visibility(&app, 93), Visibility::Inherited);
        assert_eq!(
            visibility(&app, 5),
            Visibility::Hidden,
            "an unchanged selection is not rewritten on a crossing"
        );
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .visible_lod_terrain_patches,
            visible_before + 1,
            "cell 93 enters the reach"
        );
    }

    #[test]
    fn terrain_lod_index_follows_removals_and_returns_on_scheduled_updates() {
        let mut app = App::new();
        app.insert_resource(EngineConfig::default())
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(StreamingMetrics::default())
            .insert_resource(ProfilingState::default())
            .insert_resource(LodStreaming::default())
            .add_systems(Update, update_terrain_lod_visibility);
        let world = app.world_mut();
        world.spawn((
            StreamingCamera,
            Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
        ));
        let spawn = |world: &mut World, tier| {
            world
                .spawn((
                    TerrainCoverage {
                        grid: IVec2::new(3, 0),
                        quadrant: 0,
                        tier: Some(tier),
                    },
                    TerrainSurfaceReady,
                    Visibility::Hidden,
                ))
                .id()
        };
        let fine = spawn(world, LodTier::Tier4);
        let coarse = spawn(world, LodTier::Tier8);
        let visible = |app: &App, entity| *app.world().get::<Visibility>(entity).unwrap();

        app.update();
        assert_eq!(visible(&app, fine), Visibility::Inherited);
        assert_eq!(visible(&app, coarse), Visibility::Hidden);

        // The finer tier goes away: the coarser one covers the quadrant.
        app.world_mut().entity_mut(fine).despawn();
        app.update();
        assert_eq!(visible(&app, coarse), Visibility::Inherited);

        // A live patch that loses readiness stops drawing and the quadrant has nothing left.
        app.world_mut()
            .entity_mut(coarse)
            .remove::<TerrainSurfaceReady>();
        app.update();
        assert_eq!(visible(&app, coarse), Visibility::Hidden);
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .visible_lod_terrain_patches,
            0
        );

        // Readiness returns: the patch is indexed again and draws.
        app.world_mut()
            .entity_mut(coarse)
            .insert(TerrainSurfaceReady);
        app.update();
        assert_eq!(visible(&app, coarse), Visibility::Inherited);
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .visible_lod_terrain_patches,
            1
        );
    }

    #[test]
    fn terrain_lod_index_drops_patches_when_their_chunk_root_is_despawned() {
        let mut app = App::new();
        app.insert_resource(EngineConfig::default())
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(StreamingMetrics::default())
            .insert_resource(ProfilingState::default())
            .insert_resource(LodStreaming::default())
            .add_systems(Update, update_terrain_lod_visibility);
        let world = app.world_mut();
        world.spawn((
            StreamingCamera,
            Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
        ));
        let root = world.spawn(Visibility::Inherited).id();
        for quadrant in 0..4 {
            world.spawn((
                ChildOf(root),
                TerrainCoverage {
                    grid: IVec2::new(3, 0),
                    quadrant,
                    tier: Some(LodTier::Tier4),
                },
                TerrainSurfaceReady,
                Visibility::Hidden,
            ));
        }
        app.update();
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .visible_lod_terrain_patches,
            4
        );
        // Production retires a chunk by despawning its root; the patches go with it.
        app.world_mut().entity_mut(root).despawn();
        app.update();
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .visible_lod_terrain_patches,
            0
        );
    }

    #[test]
    fn terrain_lod_index_quiet_removal_drops_an_emptied_quadrant() {
        let mut index = TerrainLodIndex::default();
        let entity = Entity::from_raw_u32(1).unwrap();
        let key = (IVec2::new(-2, 3), 2);
        index.insert(
            entity,
            IndexedPatch {
                key,
                tier: LodTier::Tier4,
            },
        );
        assert_eq!(index.ready_lod_patches, 1);
        {
            let quadrant = index.quadrants.get_mut(&key).unwrap();
            quadrant.selected = Some(LodTier::Tier4);
            quadrant.visible = 1;
        }
        index.visible_lod_patches = 1;
        index.changed.clear();

        // A batch-replaced source leaves quietly: tallies drop, the revision's changed set
        // stays empty, and the emptied quadrant is forgotten so a stationary camera cannot
        // accumulate ghost quadrants across a long startup.
        assert_eq!(
            index.remove(entity, false).map(|patch| patch.key),
            Some(key)
        );
        assert!(
            index.quadrants.is_empty(),
            "a quiet removal must not leave an empty quadrant behind"
        );
        assert!(index.patches.is_empty());
        assert!(index.changed.is_empty());
        assert_eq!(index.ready_lod_patches, 0);
        assert_eq!(index.visible_lod_patches, 0);

        // A quadrant that still holds a neighbour keeps its entry through a quiet removal.
        let held = Entity::from_raw_u32(2).unwrap();
        index.insert(
            held,
            IndexedPatch {
                key,
                tier: LodTier::Tier8,
            },
        );
        assert!(index.quadrants.contains_key(&key));
        assert!(index.remove(held, false).is_some());
        assert!(index.quadrants.is_empty());

        // Real removals still mark the emptied quadrant changed for the rebuild pass.
        let real = Entity::from_raw_u32(3).unwrap();
        index.insert(
            real,
            IndexedPatch {
                key,
                tier: LodTier::Tier4,
            },
        );
        index.changed.clear();
        assert!(index.remove(real, true).is_some());
        assert!(index.changed.contains(&key));
    }

    #[test]
    fn terrain_overlap_tracks_near_readiness_removal_and_cardinal_probes() {
        let mut app = App::new();
        app.insert_resource(EngineConfig {
            stream_radius: 1,
            lod_fade: instant_land(),
            ..default()
        })
        .init_resource::<Time>()
        .init_resource::<StreamingMetrics>()
        .insert_resource(RenderOrigin(IVec2::ZERO))
        .insert_resource(LodStreaming::default())
        .add_systems(Update, update_terrain_lod_overlap);
        let world = app.world_mut();
        let camera = world
            .spawn((
                StreamingCamera,
                Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
                VisibleEntities::default(),
            ))
            .id();
        let set_visible_meshes = |app: &mut App, entities: Vec<Entity>| {
            let mut visible = VisibleEntities::default();
            if !entities.is_empty() {
                visible.entities.insert(TypeId::of::<Mesh3d>(), entities);
            }
            app.world_mut().entity_mut(camera).insert(visible);
        };
        let mut centre_patches = Vec::new();
        for quadrant in 0..4 {
            centre_patches.push(
                world
                    .spawn((
                        super::super::TerrainPatch,
                        TerrainCoverage {
                            grid: IVec2::ZERO,
                            quadrant,
                            tier: None,
                        },
                        TerrainSurfaceReady,
                        SwapWaiting,
                    ))
                    .id(),
            );
        }
        // Waiting patches without SwapPrepared keep LOD un-lowered even when culled.
        app.update();
        assert_eq!(
            app.world().resource::<LodStreaming>().overlap_rect,
            LodOverlapBuffer::EMPTY_RECT
        );

        // Once GPU resources are prepared (SwapPrepared): while in view (`VisibleEntities`
        // Mesh3d class), lowering holds off until SwapWaiting clears.
        for &patch in &centre_patches {
            app.world_mut().entity_mut(patch).insert(SwapPrepared {
                stand_in: None,
                since: 1,
            });
        }
        set_visible_meshes(&mut app, vec![centre_patches[0]]);
        app.update();
        assert_eq!(
            app.world().resource::<LodStreaming>().overlap_rect,
            LodOverlapBuffer::EMPTY_RECT
        );

        // Once SwapWaiting clears on that visible quadrant, the remaining prepared culled
        // quadrants + drawn quadrant satisfy all 4 quadrants and activate lowering.
        app.world_mut()
            .entity_mut(centre_patches[0])
            .remove::<SwapWaiting>();
        set_visible_meshes(&mut app, Vec::new());
        app.update();
        assert_eq!(
            app.world().resource::<LodStreaming>().overlap_rect,
            Vec4::new(
                0.5 * CELL_SIZE,
                0.5 * CELL_SIZE,
                0.5 * CELL_SIZE - 15.0,
                0.5 * CELL_SIZE - 15.0
            )
        );

        // Even if the camera later sees a still-waiting culled quadrant, admission stays latched.
        set_visible_meshes(&mut app, vec![centre_patches[1]]);
        app.update();
        assert_eq!(
            app.world().resource::<LodStreaming>().overlap_rect,
            Vec4::new(
                0.5 * CELL_SIZE,
                0.5 * CELL_SIZE,
                0.5 * CELL_SIZE - 15.0,
                0.5 * CELL_SIZE - 15.0
            )
        );

        // Once the east cardinal cell (1, 0) becomes ready, the east edge expands by one cell.
        for quadrant in 0..4 {
            app.world_mut().spawn((
                super::super::TerrainPatch,
                TerrainCoverage {
                    grid: IVec2::new(1, 0),
                    quadrant,
                    tier: None,
                },
                TerrainSurfaceReady,
            ));
        }
        app.update();
        assert_eq!(
            app.world().resource::<LodStreaming>().overlap_rect,
            Vec4::new(
                CELL_SIZE,
                0.5 * CELL_SIZE,
                CELL_SIZE - 15.0,
                0.5 * CELL_SIZE - 15.0
            )
        );

        // Losing readiness on one centre quadrant clears the lowering rectangle so LOD stays up.
        app.world_mut()
            .entity_mut(centre_patches[0])
            .remove::<TerrainSurfaceReady>();
        app.update();
        assert_eq!(
            app.world().resource::<LodStreaming>().overlap_rect,
            LodOverlapBuffer::EMPTY_RECT
        );
    }

    /// #1208: the lowering rectangle must not cross a cell whose terrain failed to load. Its LOD
    /// land is the only ground there.
    #[test]
    fn terrain_overlap_never_treats_a_failed_or_unknown_cell_as_land_free() {
        let config = EngineConfig {
            stream_radius: 1,
            lod_fade: instant_land(),
            ..default()
        };
        let worldspace_id = config.worldspace_id;
        let mut app = App::new();
        app.insert_resource(config)
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(LodStreaming::default())
            .init_resource::<StreamingWorld>()
            .init_resource::<Time>()
            .init_resource::<StreamingMetrics>()
            .add_systems(Update, update_terrain_lod_overlap);
        app.world_mut().spawn((
            StreamingCamera,
            Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
        ));
        for quadrant in 0..4 {
            app.world_mut().spawn((
                super::super::TerrainPatch,
                TerrainCoverage {
                    grid: IVec2::ZERO,
                    quadrant,
                    tier: None,
                },
                TerrainSurfaceReady,
            ));
        }
        let east = CellKey::Exterior {
            worldspace_id,
            grid_x: 1,
            grid_y: 0,
        };
        let centre_only = overlap_rect_for_bounds(Some((IVec2::ZERO, IVec2::ZERO)), IVec2::ZERO);
        let with_east = overlap_rect_for_bounds(Some((IVec2::ZERO, IVec2::X)), IVec2::ZERO);
        let rect = |app: &mut App| {
            app.update();
            app.world().resource::<LodStreaming>().overlap_rect
        };

        // Never requested: unknown.
        assert_eq!(rect(&mut app), centre_only);
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .set_failed_for_test(east);
        assert_eq!(rect(&mut app), centre_only);
        // The database holds no `CELL` there: proven to have no land.
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .set_without_cell_record_for_test(east);
        assert_eq!(rect(&mut app), with_east);
        // A resident cell without terrain patches has no near land.
        let root = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .set_resident_for_test(east, root);
        assert_eq!(rect(&mut app), with_east);
    }

    /// Each LOD tier's wrapped land material carries its own block width, which scales the drop.
    #[test]
    fn wrapped_lod_land_material_carries_the_width_of_its_tier() {
        use bevy::asset::AssetPlugin;

        for (tier, width) in [
            (LodTier::Tier4, 4.0),
            (LodTier::Tier8, 8.0),
            (LodTier::Tier16, 16.0),
        ] {
            let mut app = App::new();
            app.add_plugins((MinimalPlugins, AssetPlugin::default()))
                .init_asset::<WorldAsset>()
                .init_asset::<Mesh>()
                .init_asset::<Image>()
                .init_asset::<StandardMaterial>()
                .init_asset::<NoisyTerrainLodMaterial>()
                .init_asset::<ShaderBuffer>()
                .insert_resource(VisualProfile::default())
                .insert_resource(LodStreaming::default())
                .insert_resource(StreamingMetrics::default())
                .insert_resource(ProfilingState::default())
                .add_systems(Update, track_lod_readiness);
            let overlap = app
                .world_mut()
                .resource_mut::<Assets<ShaderBuffer>>()
                .add(ShaderBuffer::from(LodOverlapBuffer::EMPTY_RECT));
            app.insert_resource(LodOverlapBuffer(overlap.clone()));
            let asset = app
                .world()
                .resource::<AssetServer>()
                .add(WorldAsset::new(World::new()));
            let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(
                Mesh::new(PrimitiveTopology::TriangleList, default())
                    .with_inserted_attribute(
                        Mesh::ATTRIBUTE_POSITION,
                        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]],
                    )
                    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0, 1.0, 0.0]; 3])
                    .with_inserted_attribute(
                        Mesh::ATTRIBUTE_UV_0,
                        vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
                    )
                    .with_inserted_indices(Indices::U32(vec![0, 1, 2])),
            );
            let material = app
                .world_mut()
                .resource_mut::<Assets<StandardMaterial>>()
                .add(StandardMaterial::default());
            let metadata = LodChunkMetadata {
                key: ChunkKey::new(0x3c, tier, shared::lod::ChunkAnchor::new(0, 0)),
                origin: LodOrigin::new(0, 0),
                source_cells: vec![[0, 0]],
                ..retry_test_metadata()
            };
            let mut pending = pending_fixture(metadata.clone());
            pending.asset = Some(asset);
            pending.scene_spawned = true;
            pending.hash_verified = true;
            let world = app.world_mut();
            let root = world
                .spawn((
                    LodChunkRoot {
                        key: metadata.key,
                        generation: 0,
                        origin: metadata.origin,
                        retry_count: 0,
                    },
                    pending,
                ))
                .id();
            let cell = world.spawn((Name::new("cell_0_0"), ChildOf(root))).id();
            let quadrant = world
                .spawn((Name::new("terrain_quadrant_sw"), ChildOf(cell)))
                .id();
            let primitive = world
                .spawn((Mesh3d(mesh), MeshMaterial3d(material), ChildOf(quadrant)))
                .id();
            // The asset server reports the added scene as loaded after its events run.
            app.update();
            app.update();

            let wrapped = app
                .world()
                .get::<MeshMaterial3d<NoisyTerrainLodMaterial>>(primitive)
                .unwrap_or_else(|| panic!("{tier:?} primitive was not wrapped"));
            let extension = &app
                .world()
                .resource::<Assets<NoisyTerrainLodMaterial>>()
                .get(&wrapped.0)
                .unwrap()
                .extension;
            // Every material reads the lowering rectangle from the one shared buffer.
            assert_eq!(extension.overlap, overlap, "{tier:?}");
            let settings = extension.settings;
            assert_eq!(settings.flags.y, LOD_LAND_DROP_AMOUNT, "{tier:?}");
            assert_eq!(settings.flags.z, width, "{tier:?}");
        }
    }

    /// A level-32 chunk that holds one `terrain_block` node is one drawn surface: the node gets the
    /// block coverage, the primitive gets the wrapped land material, and the chunk is never queued
    /// for batching. A block node on any other tier, or beside quadrant nodes, is refused.
    #[test]
    fn a_whole_block_chunk_is_ready_as_one_surface_and_is_never_batched() {
        use bevy::asset::AssetPlugin;

        for (tier, with_quadrant, expect_ready) in [
            (LodTier::Tier32, false, true),
            (LodTier::Tier16, false, false),
            (LodTier::Tier32, true, false),
        ] {
            let mut app = App::new();
            app.add_plugins((MinimalPlugins, AssetPlugin::default()))
                .init_asset::<WorldAsset>()
                .init_asset::<Mesh>()
                .init_asset::<Image>()
                .init_asset::<StandardMaterial>()
                .init_asset::<NoisyTerrainLodMaterial>()
                .init_asset::<ShaderBuffer>()
                .insert_resource(VisualProfile::default())
                .insert_resource(LodStreaming::default())
                .insert_resource(StreamingMetrics::default())
                .insert_resource(ProfilingState::default())
                .add_systems(Update, track_lod_readiness);
            let overlap = app
                .world_mut()
                .resource_mut::<Assets<ShaderBuffer>>()
                .add(ShaderBuffer::from(LodOverlapBuffer::EMPTY_RECT));
            app.insert_resource(LodOverlapBuffer(overlap));
            let asset = app
                .world()
                .resource::<AssetServer>()
                .add(WorldAsset::new(World::new()));
            let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(
                Mesh::new(PrimitiveTopology::TriangleList, default())
                    .with_inserted_attribute(
                        Mesh::ATTRIBUTE_POSITION,
                        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]],
                    )
                    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0, 1.0, 0.0]; 3])
                    .with_inserted_attribute(
                        Mesh::ATTRIBUTE_UV_0,
                        vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
                    )
                    .with_inserted_indices(Indices::U32(vec![0, 1, 2])),
            );
            let material = app
                .world_mut()
                .resource_mut::<Assets<StandardMaterial>>()
                .add(StandardMaterial::default());
            let metadata = LodChunkMetadata {
                key: ChunkKey::new(0x3c, tier, shared::lod::ChunkAnchor::new(1, -1)),
                origin: LodOrigin::new(0, 0),
                // The lowest cell of the chunk, so that validation reaches the tier check.
                source_cells: vec![[tier.side_cells(), -tier.side_cells()]],
                ..retry_test_metadata()
            };
            let mut pending = pending_fixture(metadata.clone());
            pending.asset = Some(asset);
            pending.scene_spawned = true;
            pending.hash_verified = true;
            let world = app.world_mut();
            let root = world
                .spawn((
                    LodChunkRoot {
                        key: metadata.key,
                        generation: 0,
                        origin: metadata.origin,
                        retry_count: 0,
                    },
                    pending,
                ))
                .id();
            let block = world
                .spawn((Name::new(nodes::terrain_block()), ChildOf(root)))
                .id();
            let primitive = world
                .spawn((
                    Mesh3d(mesh.clone()),
                    MeshMaterial3d(material.clone()),
                    ChildOf(block),
                ))
                .id();
            if with_quadrant {
                let cell = world.spawn((Name::new("cell_32_-32"), ChildOf(root))).id();
                let quadrant = world
                    .spawn((Name::new("terrain_quadrant_sw"), ChildOf(cell)))
                    .id();
                world.spawn((Mesh3d(mesh), MeshMaterial3d(material), ChildOf(quadrant)));
            }
            app.update();
            app.update();

            let world = app.world();
            if expect_ready {
                assert_eq!(
                    world.get::<TerrainBlockCoverage>(block),
                    Some(&TerrainBlockCoverage {
                        anchor: IVec2::new(1, -1),
                        min: IVec2::new(32, -32),
                        side: 32,
                    })
                );
                assert!(world.get::<TerrainSurfaceReady>(block).is_some());
                assert_eq!(world.get::<Visibility>(block), Some(&Visibility::Hidden));
                assert!(
                    world
                        .get::<terrain_batching::PendingLodTerrainBatching>(root)
                        .is_none(),
                    "a whole block is one draw and is not batched"
                );
                let wrapped = world
                    .get::<MeshMaterial3d<NoisyTerrainLodMaterial>>(primitive)
                    .expect("the block primitive takes the LOD land material");
                let width = world
                    .resource::<Assets<NoisyTerrainLodMaterial>>()
                    .get(&wrapped.0)
                    .unwrap()
                    .extension
                    .settings
                    .flags
                    .z;
                assert_eq!(width, 32.0);
            } else {
                assert!(
                    world.get::<TerrainBlockCoverage>(block).is_none(),
                    "{tier:?} with quadrant node {with_quadrant}: the chunk must be refused"
                );
                assert!(
                    world.get::<TerrainSurfaceReady>(block).is_none(),
                    "a refused chunk gives no surface"
                );
                assert_eq!(
                    world.resource::<StreamingMetrics>().failed_lod_chunks,
                    1,
                    "{tier:?} with quadrant node {with_quadrant}: the chunk fails once"
                );
            }
        }
    }

    /// The reason a whole-block node is refused names the cause: a level-16 chunk with a source
    /// cell inside its block reaches the tier check, and a level-32 chunk with a quadrant node
    /// beside the block does not pass.
    #[test]
    fn a_whole_block_node_is_refused_with_the_tier_as_the_reason() {
        let mut world = World::new();
        let mut meshes = Assets::<Mesh>::default();
        let mesh = meshes.add(
            Mesh::new(PrimitiveTopology::TriangleList, default())
                .with_inserted_attribute(
                    Mesh::ATTRIBUTE_POSITION,
                    vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]],
                )
                .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0, 1.0, 0.0]; 3])
                .with_inserted_attribute(
                    Mesh::ATTRIBUTE_UV_0,
                    vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
                )
                .with_inserted_indices(Indices::U32(vec![0, 1, 2])),
        );
        world.insert_resource(meshes);
        for (tier, expected) in [
            (LodTier::Tier16, Err("which only level 32 uses")),
            (LodTier::Tier32, Ok(())),
        ] {
            let metadata = LodChunkMetadata {
                key: ChunkKey::new(0x3c, tier, shared::lod::ChunkAnchor::new(1, -1)),
                origin: LodOrigin::new(0, 0),
                source_cells: vec![[tier.side_cells(), -tier.side_cells()]],
                ..retry_test_metadata()
            };
            let root = world.spawn_empty().id();
            let block = world
                .spawn((Name::new(nodes::terrain_block()), ChildOf(root)))
                .id();
            world.spawn((Mesh3d(mesh.clone()), ChildOf(block)));
            let outcome = world
                .run_system_once(
                    move |children: Query<&Children>,
                          names: Query<&Name>,
                          mesh_handles: Query<&Mesh3d>,
                          meshes: Res<Assets<Mesh>>| {
                        validate_lod_scene(
                            root,
                            &metadata,
                            &children,
                            &names,
                            &mesh_handles,
                            &meshes,
                        )
                        .map(|scene| scene.block.is_some())
                    },
                )
                .unwrap();
            match expected {
                Ok(()) => assert_eq!(outcome, Ok(true), "{tier:?}"),
                Err(reason) => {
                    let error = outcome.expect_err("a block node on another tier is refused");
                    assert!(error.contains(reason), "{tier:?}: {error}");
                    assert!(
                        !error.contains("outside its chunk"),
                        "the source cell is inside the block: {error}"
                    );
                }
            }
        }
    }

    #[test]
    fn terrain_overlap_excludes_unready_diagonal_corner_cells() {
        let bounds = streamed_cell_bounds(
            IVec2::ZERO,
            1,
            |cell| matches!((cell.x, cell.y), (0, 0) | (1, 0) | (0, 1)),
            |cell| matches!((cell.x, cell.y), (0, 0) | (1, 0) | (0, 1)),
        );
        // (1, 0) and (0, 1) are ready while diagonal (1, 1) is still loading: the rectangle
        // must not enclose (1, 1) and instead grows only where the full edge is ready.
        assert_eq!(bounds, Some((IVec2::ZERO, IVec2::new(1, 0))));

        // Once the diagonal corner (1, 1) finishes loading, all four cells in [0..=1] x [0..=1]
        // qualify and the rectangle expands over the full 2x2 quadrant corner.
        let full_quad = streamed_cell_bounds(
            IVec2::ZERO,
            1,
            |cell| matches!((cell.x, cell.y), (0, 0) | (1, 0) | (0, 1) | (1, 1)),
            |cell| matches!((cell.x, cell.y), (0, 0) | (1, 0) | (0, 1) | (1, 1)),
        );
        assert_eq!(full_quad, Some((IVec2::ZERO, IVec2::new(1, 1))));
    }

    #[test]
    fn lod_grid_rebase_and_unload_bounds_handle_negative_anchors() {
        let origin = LodOrigin::new(8, -8);
        let key = ChunkKey::new(0x3c, LodTier::Tier4, shared::lod::ChunkAnchor::new(-1, 2));
        assert_eq!(chunk_min_grid(key, origin), (4, 0));
        assert!(chunk_contains_cell(key, origin, IVec2::new(7, 3)));
        assert!(!chunk_contains_cell(key, origin, IVec2::new(8, 3)));
        assert!(chunk_within_radius(key, origin, (3, 1), 1));
        assert!(!chunk_within_radius(key, origin, (10, 1), 1));
    }

    /// A world with a ready whole level-32 block over cells 0..31 on each axis, one ready level-16
    /// quadrant inside it, and a camera `cells_east` cells east of the block's west edge. Returns
    /// the world, the camera, the block node and the level-16 quadrant.
    fn whole_block_world(cells_east: f32) -> (World, Entity, Entity, Entity) {
        let mut world = World::new();
        world.insert_resource(EngineConfig::default());
        world.insert_resource(RenderOrigin(IVec2::ZERO));
        world.insert_resource(StreamingMetrics::default());
        world.insert_resource(ProfilingState::default());
        world.insert_resource(LodStreaming {
            level32_present: true,
            ..default()
        });
        let camera = world
            .spawn((
                StreamingCamera,
                Transform::from_xyz(CELL_SIZE * (cells_east + 0.5), 0.0, -CELL_SIZE * 0.5),
            ))
            .id();
        let block = world
            .spawn((
                TerrainBlockCoverage {
                    anchor: IVec2::ZERO,
                    min: IVec2::ZERO,
                    side: 32,
                },
                TerrainSurfaceReady,
                Visibility::Hidden,
            ))
            .id();
        let finer = world
            .spawn((
                TerrainCoverage {
                    grid: IVec2::new(1, 1),
                    quadrant: 0,
                    tier: Some(LodTier::Tier16),
                },
                TerrainSurfaceReady,
                Visibility::Hidden,
            ))
            .id();
        (world, camera, block, finer)
    }

    #[test]
    fn a_whole_level_32_block_draws_as_one_unit_and_hides_the_finer_tier_under_it() {
        // 80 cells east: 49 cells past the block's last cell, beyond its split distance (about 34
        // cells) and inside the view reach (91 cells).
        let (mut world, camera, block, finer) = whole_block_world(80.0);
        world
            .run_system_once(update_terrain_lod_visibility)
            .unwrap();
        assert_eq!(
            *world.get::<Visibility>(block).unwrap(),
            Visibility::Inherited,
            "the far block draws whole"
        );
        assert_eq!(
            *world.get::<Visibility>(finer).unwrap(),
            Visibility::Hidden,
            "the ready block stands for every quadrant under it, so the level-16 quadrant hides"
        );

        // Inside the block the block splits, and its children replace it as a whole.
        world.get_mut::<Transform>(camera).unwrap().translation.x = CELL_SIZE * 20.5;
        world
            .run_system_once(update_terrain_lod_visibility)
            .unwrap();
        assert_eq!(
            *world.get::<Visibility>(block).unwrap(),
            Visibility::Hidden,
            "a split block does not draw"
        );
        assert_eq!(
            *world.get::<Visibility>(finer).unwrap(),
            Visibility::Inherited
        );

        // Beyond the view reach nothing draws.
        world.get_mut::<Transform>(camera).unwrap().translation.x = CELL_SIZE * 400.5;
        world
            .run_system_once(update_terrain_lod_visibility)
            .unwrap();
        assert_eq!(*world.get::<Visibility>(block).unwrap(), Visibility::Hidden);
    }

    #[test]
    fn a_whole_block_that_is_removed_or_loses_readiness_gives_its_quadrants_back() {
        let (mut app, _, block, finer) = held_block_app(80.0);
        app.update();
        assert_eq!(visibility_of(&app, finer), Visibility::Hidden);
        assert_eq!(visibility_of(&app, block), Visibility::Inherited);
        app.world_mut()
            .entity_mut(block)
            .remove::<TerrainSurfaceReady>();
        app.update();
        assert_eq!(
            visibility_of(&app, finer),
            Visibility::Inherited,
            "without the block, the level-16 quadrant is the best ready tier"
        );
        assert_eq!(
            visibility_of(&app, block),
            Visibility::Hidden,
            "the block that stays alive without readiness stops drawing over the finer tier"
        );
    }

    /// An app that runs the visibility selection over `whole_block_world`'s block and level-16
    /// quadrant, with the block's chunk ready and the camera `cells_east` cells east of its west
    /// edge. Returns the app, the camera, the block node and the quadrant.
    fn held_block_app(cells_east: f32) -> (App, Entity, Entity, Entity) {
        let mut app = App::new();
        app.insert_resource(EngineConfig::default())
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(StreamingMetrics::default())
            .insert_resource(ProfilingState::default())
            .insert_resource(LodStreaming {
                level32_present: true,
                ..default()
            })
            .add_systems(Update, update_terrain_lod_visibility);
        let world = app.world_mut();
        let camera = world
            .spawn((
                StreamingCamera,
                Transform::from_xyz(CELL_SIZE * (cells_east + 0.5), 0.0, -CELL_SIZE * 0.5),
            ))
            .id();
        let block = world
            .spawn((
                TerrainBlockCoverage {
                    anchor: IVec2::ZERO,
                    min: IVec2::ZERO,
                    side: 32,
                },
                TerrainSurfaceReady,
                Visibility::Hidden,
            ))
            .id();
        let finer = world
            .spawn((
                TerrainCoverage {
                    grid: IVec2::new(1, 1),
                    quadrant: 0,
                    tier: Some(LodTier::Tier16),
                },
                TerrainSurfaceReady,
                Visibility::Hidden,
            ))
            .id();
        let parent = ChunkKey::new(0x3c, LodTier::Tier32, ChunkAnchor::new(0, 0));
        world.resource_mut::<LodStreaming>().chunks.insert(
            parent,
            LodChunkStatus::Ready {
                root: block,
                origin: LodOrigin::new(0, 0),
            },
        );
        (app, camera, block, finer)
    }

    fn move_camera_east(app: &mut App, camera: Entity, cells_east: f32) {
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .x = CELL_SIZE * (cells_east + 0.5);
    }

    fn visibility_of(app: &App, entity: Entity) -> Visibility {
        *app.world().get::<Visibility>(entity).unwrap()
    }

    #[test]
    fn a_drawn_block_stays_whole_while_a_listed_child_loads() {
        let (mut app, camera, block, finer) = held_block_app(80.0);
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Inherited);
        let child = ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(0, 0));
        app.world_mut()
            .resource_mut::<LodStreaming>()
            .chunks
            .insert(
                child,
                LodChunkStatus::Loading {
                    root: finer,
                    generation: 0,
                    origin: LodOrigin::new(0, 0),
                },
            );
        move_camera_east(&mut app, camera, 5.0);
        app.update();
        assert_eq!(
            visibility_of(&app, block),
            Visibility::Inherited,
            "the block that was drawing waits for its child"
        );
        assert_eq!(visibility_of(&app, finer), Visibility::Hidden);
        app.world_mut()
            .resource_mut::<LodStreaming>()
            .chunks
            .insert(
                child,
                LodChunkStatus::Ready {
                    root: finer,
                    origin: LodOrigin::new(0, 0),
                },
            );
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Hidden);
        assert_eq!(visibility_of(&app, finer), Visibility::Inherited);
    }

    #[test]
    fn tier32_lod_water_stays_visible_while_held_parent_waits_for_loading_child() {
        let (mut app, camera, block, finer) = held_block_app(80.0);
        app.add_systems(
            Update,
            update_lod_water_visibility.after(update_terrain_lod_visibility),
        );
        let water_block = app
            .world_mut()
            .spawn((
                LodWaterSurface {
                    tier: LodTier::Tier32,
                    block_origin: IVec2::ZERO,
                    segment_cell: None,
                },
                Visibility::Hidden,
            ))
            .id();

        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Inherited);
        assert_eq!(visibility_of(&app, water_block), Visibility::Inherited);

        let child = ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(0, 0));
        app.world_mut()
            .resource_mut::<LodStreaming>()
            .chunks
            .insert(
                child,
                LodChunkStatus::Loading {
                    root: finer,
                    generation: 0,
                    origin: LodOrigin::new(0, 0),
                },
            );
        move_camera_east(&mut app, camera, 5.0);
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Inherited);
        assert_eq!(
            visibility_of(&app, water_block),
            Visibility::Inherited,
            "held Tier32 parent keeps its water visible while Tier16 child loads"
        );

        app.world_mut()
            .resource_mut::<LodStreaming>()
            .chunks
            .insert(
                child,
                LodChunkStatus::Ready {
                    root: finer,
                    origin: LodOrigin::new(0, 0),
                },
            );
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Hidden);
        assert_eq!(visibility_of(&app, water_block), Visibility::Hidden);
    }

    #[test]
    fn a_block_that_was_not_drawing_is_not_held_for_a_loading_child() {
        // The camera starts inside the block: the finer tier draws and the block never did.
        let (mut app, _, block, finer) = held_block_app(5.0);
        let child = ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(1, 0));
        let other = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<LodStreaming>()
            .chunks
            .insert(
                child,
                LodChunkStatus::Loading {
                    root: other,
                    generation: 0,
                    origin: LodOrigin::new(0, 0),
                },
            );
        app.update();
        assert_eq!(
            visibility_of(&app, block),
            Visibility::Hidden,
            "a block that was not drawing is not held"
        );
        assert_eq!(visibility_of(&app, finer), Visibility::Inherited);
    }

    #[test]
    fn a_drawn_block_stays_whole_until_its_child_tier_answers() {
        let (mut app, camera, block, finer) = held_block_app(80.0);
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Inherited);
        // The camera moved, so no tier has answered: the query was never submitted (requests
        // paused or refused), and no pending or retry record exists.
        app.world_mut().resource_mut::<LodStreaming>().center = Some(IVec2::ZERO);
        move_camera_east(&mut app, camera, 5.0);
        app.update();
        assert_eq!(
            visibility_of(&app, block),
            Visibility::Inherited,
            "the block waits until the query says which children exist"
        );
        assert_eq!(visibility_of(&app, finer), Visibility::Hidden);
        // The query is in flight.
        app.world_mut()
            .resource_mut::<LodStreaming>()
            .query_submitted(LodTier::Tier16);
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Inherited);
        // The query fails and waits for its retry.
        app.world_mut().resource_mut::<LodStreaming>().query_failed(
            LodTier::Tier16,
            LodChunkFailureClass::Transient,
            Instant::now(),
        );
        app.update();
        assert_eq!(
            visibility_of(&app, block),
            Visibility::Inherited,
            "a failed query has not said which children exist, so the block stays"
        );
        assert_eq!(visibility_of(&app, finer), Visibility::Hidden);
        // The retry answers with no child: now the block is released.
        {
            let mut streaming = app.world_mut().resource_mut::<LodStreaming>();
            streaming.query_submitted(LodTier::Tier16);
            streaming.pending_queries.remove(&LodTier::Tier16);
            streaming.query_retries.remove(&LodTier::Tier16);
            streaming.answered_queries.insert(LodTier::Tier16);
        }
        app.update();
        assert_eq!(
            visibility_of(&app, block),
            Visibility::Hidden,
            "an answered query that lists no child releases the block"
        );
        assert_eq!(visibility_of(&app, finer), Visibility::Inherited);
    }

    #[test]
    fn a_drawn_legacy_level_32_chunk_stays_whole_while_a_listed_child_loads() {
        // A level-32 chunk in the quadrant layout has no block node: its patches select tier 32.
        let (mut app, camera, block, finer) = held_block_app(80.0);
        app.world_mut().despawn(block);
        let legacy = app
            .world_mut()
            .spawn((
                TerrainCoverage {
                    grid: IVec2::new(1, 1),
                    quadrant: 0,
                    tier: Some(LodTier::Tier32),
                },
                TerrainSurfaceReady,
                Visibility::Hidden,
            ))
            .id();
        let parent = ChunkKey::new(0x3c, LodTier::Tier32, ChunkAnchor::new(0, 0));
        app.world_mut()
            .resource_mut::<LodStreaming>()
            .chunks
            .insert(
                parent,
                LodChunkStatus::Ready {
                    root: legacy,
                    origin: LodOrigin::new(0, 0),
                },
            );
        app.update();
        assert_eq!(visibility_of(&app, legacy), Visibility::Inherited);
        let other = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<LodStreaming>()
            .chunks
            .insert(
                ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(0, 0)),
                LodChunkStatus::Loading {
                    root: other,
                    generation: 0,
                    origin: LodOrigin::new(0, 0),
                },
            );
        move_camera_east(&mut app, camera, 5.0);
        app.update();
        assert_eq!(
            visibility_of(&app, legacy),
            Visibility::Inherited,
            "the legacy parent that was drawing waits for its child"
        );
        assert_eq!(visibility_of(&app, finer), Visibility::Hidden);
    }

    fn tree_block(tier: LodTier, x: i32, y: i32) -> TerrainBlock {
        TerrainBlock::of_chunk(tier, IVec2::new(x, y))
    }

    #[test]
    fn a_block_drawn_only_by_a_batch_counts_as_drawn() {
        // A finalized batch removes its source patches, so the index holds no quadrant of the
        // block. The last applied selection still records what drew.
        let blocks = HashMap::new();
        let mut applied = AppliedSelection::default();
        let block = tree_block(LodTier::Tier16, 1, 0);
        let cell = block.min_cell(IVec2::ZERO);
        let drawn = |applied: &AppliedSelection| {
            block_was_drawn(applied, &blocks, block, IVec2::ZERO, |_| false)
        };
        assert!(!drawn(&applied));
        applied.insert((cell, 2), Some(LodTier::Tier16));
        assert!(drawn(&applied));
        // A selection of another tier, or of nothing, is not a draw of this block's tier.
        applied.clear();
        applied.insert((cell, 2), Some(LodTier::Tier8));
        applied.insert((cell, 3), None);
        assert!(!drawn(&applied));
    }

    /// The rule of `dacbd4f34`: a candidate is held only when it drew itself.
    fn legacy_holds(
        candidates: &HashSet<TerrainBlock>,
        mut drew: impl FnMut(TerrainBlock) -> bool,
    ) -> HashSet<TerrainBlock> {
        candidates
            .iter()
            .copied()
            .filter(|block| drew(*block))
            .collect()
    }

    #[test]
    fn the_successor_of_a_drawn_block_is_held_over_its_own_loading_children() {
        // Tier 32 drew. Its children are ready, so it is released. One level-16 child has a
        // level-8 child that still loads: that successor must stay whole in the same pass.
        let (wide, successor) = (
            tree_block(LodTier::Tier32, 0, 0),
            tree_block(LodTier::Tier16, 1, 0),
        );
        let candidates = HashSet::from([successor]);
        let drew = |block: TerrainBlock| block == wide;
        let held = resolve_holds(&candidates, drew, |_| true);
        assert!(held.contains(&successor), "the successor takes over whole");
        assert!(
            legacy_holds(&candidates, drew).is_empty(),
            "the rule of dacbd4f34 released it and let a partial level-8 draw show"
        );
        // A parent that became ready over finer terrain that already draws is not held.
        assert!(resolve_holds(&candidates, |_| false, |_| true).is_empty());
        // The wide block that still draws whole is not released, so no successor exists.
        assert!(resolve_holds(&candidates, drew, |block| block != wide).is_empty());
        // A wide block that is held draws whole: its children are not successors yet.
        let both = HashSet::from([wide, successor]);
        let held = resolve_holds(&both, drew, |_| true);
        assert!(held.contains(&wide) && !held.contains(&successor));
    }

    #[test]
    fn a_chain_of_handoffs_resolves_in_one_pass() {
        // 32 drew; its child 16 has no pending child; 16's child 8 has a pending child. The
        // level-8 block succeeds the level-32 block through the level-16 block.
        let wide = tree_block(LodTier::Tier32, 0, 0);
        let middle = tree_block(LodTier::Tier16, 0, 0);
        let deep = tree_block(LodTier::Tier8, 1, 1);
        assert_eq!(deep.parent(), Some(middle));
        assert_eq!(middle.parent(), Some(wide));
        let candidates = HashSet::from([deep]);
        let held = resolve_holds(&candidates, |block| block == wide, |_| true);
        assert!(held.contains(&deep));
        // The level-16 block stays whole: the walk stops there, the level-8 block is not reached.
        let held = resolve_holds(&candidates, |block| block == wide, |block| block != middle);
        assert!(held.is_empty());
    }

    /// A random terrain tree under one level-32 block: which chunks the pack lists and which are
    /// ready, which split tests pass, which child tiers have answered, and what the last
    /// selection drew.
    struct TreeModel {
        listed: HashSet<TerrainBlock>,
        ready: HashSet<TerrainBlock>,
        splits: HashMap<TerrainBlock, bool>,
        unanswered: [bool; 4],
        prev_drew: HashSet<TerrainBlock>,
    }

    const TREE_TIERS: [LodTier; 4] = [
        LodTier::Tier32,
        LodTier::Tier16,
        LodTier::Tier8,
        LodTier::Tier4,
    ];

    fn tree_children(block: TerrainBlock) -> Vec<TerrainBlock> {
        let Some(tier) = LodTier::from_side_cells(block.level()).and_then(LodTier::finer) else {
            return Vec::new();
        };
        let base = block.min_cell(IVec2::ZERO) / tier.side_cells();
        (0..4)
            .map(|i| TerrainBlock::of_chunk(tier, base + IVec2::new(i % 2, i / 2)))
            .collect()
    }

    impl TreeModel {
        fn new(entropy: &[u8]) -> Self {
            let mut bits = entropy.iter().copied().cycle();
            let mut flip = move || bits.next().unwrap_or(0) & 1 == 1;
            let root = tree_block(LodTier::Tier32, 0, 0);
            let mut model = Self {
                listed: HashSet::from([root]),
                ready: HashSet::new(),
                splits: HashMap::from([(root, flip())]),
                unanswered: std::array::from_fn(|_| flip() && flip()),
                prev_drew: HashSet::new(),
            };
            if flip() || flip() {
                model.ready.insert(root);
            }
            let mut level = vec![root];
            while !level.is_empty() {
                let mut next = Vec::new();
                for block in level {
                    for child in tree_children(block) {
                        // A chunk the pack does not list is never ready. A child splits only
                        // where its parent splits: its box lies inside the parent's box.
                        let listed = flip() || flip();
                        if listed {
                            model.listed.insert(child);
                            if flip() || flip() {
                                model.ready.insert(child);
                            }
                        }
                        let parent_splits = model.splits[&block];
                        model.splits.insert(child, parent_splits && flip());
                        next.push(child);
                    }
                }
                level = next;
            }
            // The last selection: an antichain of ready blocks.
            let mut stack = vec![root];
            while let Some(block) = stack.pop() {
                if model.ready.contains(&block) && (flip() || tree_children(block).is_empty()) {
                    model.prev_drew.insert(block);
                } else {
                    stack.extend(tree_children(block));
                }
            }
            model
        }

        fn unanswered(&self, tier: LodTier) -> bool {
            TREE_TIERS
                .iter()
                .position(|candidate| *candidate == tier)
                .is_some_and(|index| self.unanswered[index])
        }

        /// A ready block whose children are not all known to be ready.
        fn pending(&self, block: TerrainBlock) -> bool {
            let Some(child_tier) = LodTier::from_side_cells(block.level()).and_then(LodTier::finer)
            else {
                return false;
            };
            self.ready.contains(&block)
                && (self.unanswered(child_tier)
                    || tree_children(block)
                        .iter()
                        .any(|child| self.listed.contains(child) && !self.ready.contains(child)))
        }

        fn candidates(&self) -> HashSet<TerrainBlock> {
            self.listed
                .iter()
                .copied()
                .filter(|block| self.pending(*block))
                .collect()
        }

        /// The blocks that draw and the blocks the walk reaches, for a set of held blocks. A
        /// ready block draws unless it splits and is not held; a block that is not ready lets its
        /// children answer for it, as the per-quadrant fallback does.
        fn walk(
            &self,
            held: &HashSet<TerrainBlock>,
        ) -> (HashSet<TerrainBlock>, HashSet<TerrainBlock>) {
            let (mut draws, mut reached) = (HashSet::new(), HashSet::new());
            let mut stack = vec![tree_block(LodTier::Tier32, 0, 0)];
            while let Some(block) = stack.pop() {
                reached.insert(block);
                let children = tree_children(block);
                if self.ready.contains(&block)
                    && (children.is_empty() || !self.splits[&block] || held.contains(&block))
                {
                    draws.insert(block);
                } else {
                    stack.extend(children);
                }
            }
            (draws, reached)
        }
    }

    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4096))]

        /// The handoff invariant over random readiness, listing, split and selection states:
        /// 1. a drawn block with a child that is not ready or not answered stays whole;
        /// 2. a held block either drew or succeeds a drawn block through splitting, unheld blocks;
        /// 3. a block that draws is replaced by its children only when all of them are ready;
        /// 4. the answer is stable: the next pass over the selection this pass made gives the same
        ///    selection, so no handoff reverses without a change of input.
        #[test]
        fn the_handoff_rule_keeps_its_invariant(entropy in proptest::collection::vec(any::<u8>(), 64..256)) {
            let model = TreeModel::new(&entropy);
            let candidates = model.candidates();
            let held = resolve_holds(
                &candidates,
                |block| model.prev_drew.contains(&block),
                |block| model.splits[&block],
            );
            for block in &candidates {
                if model.prev_drew.contains(block) {
                    prop_assert!(held.contains(block), "a drawn block with pending children is held");
                }
            }
            for block in &held {
                prop_assert!(candidates.contains(block));
                let drew = model.prev_drew.contains(block);
                let mut successor = false;
                let mut ancestor = block.parent();
                while let Some(parent) = ancestor {
                    if !model.splits[&parent] || held.contains(&parent) {
                        break;
                    }
                    if model.prev_drew.contains(&parent) {
                        successor = true;
                        break;
                    }
                    ancestor = parent.parent();
                }
                prop_assert!(drew || successor, "a held block drew or succeeds a drawn block");
            }
            let (draws, reached) = model.walk(&held);
            for block in &model.prev_drew {
                if reached.contains(block) && !draws.contains(block) {
                    prop_assert!(!model.pending(*block), "a drawn block leaves only when its children are all ready");
                }
            }
            let held_again = resolve_holds(
                &candidates,
                |block| draws.contains(&block),
                |block| model.splits[&block],
            );
            prop_assert_eq!(model.walk(&held_again).0, draws, "the next pass keeps the selection");
        }
    }

    #[test]
    fn the_rule_of_dacbd4f34_reverses_a_handoff_without_new_input() {
        // The counter-example the property test searches for, on the old rule: level 32 drew,
        // its level-16 successor has a pending level-8 child. The old rule does not hold the
        // successor, so a partial draw shows; its own next pass then holds it.
        let (wide, successor) = (
            tree_block(LodTier::Tier32, 0, 0),
            tree_block(LodTier::Tier16, 0, 0),
        );
        let candidates = HashSet::from([successor]);
        let first = legacy_holds(&candidates, |block| block == wide);
        let second = legacy_holds(&candidates, |block| block == successor);
        assert_ne!(
            first, second,
            "the old rule changed its answer with no new input"
        );
        let first = resolve_holds(&candidates, |block| block == wide, |_| true);
        let second = resolve_holds(&candidates, |block| block == successor, |_| true);
        assert_eq!(first, second);
    }

    /// The retention rule of `dacbd4f34`.
    fn legacy_keep_until_parent_ready(
        key: ChunkKey,
        origin: LodOrigin,
        worldspace_id: u32,
        center: (i64, i64),
        distances: &TerrainLodDistances,
        ready: &HashSet<ChunkKey>,
    ) -> bool {
        let Some(parent_tier) = key.tier.coarser() else {
            return false;
        };
        let parent = ChunkKey::new(
            key.worldspace_id,
            parent_tier,
            ChunkAnchor::new(key.anchor.x.div_euclid(2), key.anchor.y.div_euclid(2)),
        );
        key.worldspace_id == worldspace_id
            && !ready.contains(&parent)
            && chunk_within_radius(
                key,
                origin,
                center,
                query_unload_radius(distances.reach_cells(parent_tier)),
            )
    }

    /// A level-8 chunk over cells 0 to 7, and a camera beyond its own radius but inside its
    /// parent's.
    fn retention_case() -> (ChunkKey, LodOrigin, (i64, i64), TerrainLodDistances) {
        let distances = TerrainLodDistances::default();
        let key = ChunkKey::new(0x3c, LodTier::Tier8, ChunkAnchor::new(0, 0));
        let own = i64::from(query_unload_radius(distances.reach_cells(LodTier::Tier8)));
        let parent = i64::from(query_unload_radius(distances.reach_cells(LodTier::Tier16)));
        let center = (own + 10, 0);
        assert!(center.0 - 7 > own && center.0 - 7 <= parent);
        (key, LodOrigin::new(0, 0), center, distances)
    }

    #[test]
    fn a_drawn_chunk_stays_beyond_its_radius_whether_or_not_its_parent_is_ready() {
        // The ready level-16 parent omits quadrant 1 of cell (1, 0); the level-8 chunk draws it.
        let (key, origin, center, distances) = retention_case();
        let mut applied = AppliedSelection::default();
        applied.insert((IVec2::new(1, 0), 1), Some(LodTier::Tier8));
        let parent = ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(0, 0));
        assert!(
            !legacy_keep_until_parent_ready(
                key,
                origin,
                0x3c,
                center,
                &distances,
                &HashSet::from([parent])
            ),
            "the rule of dacbd4f34 evicted the chunk once the parent was ready"
        );
        assert!(retain_chunk(
            key, origin, 0x3c, center, &distances, &applied
        ));
        // Once the selection stops drawing it, it goes.
        applied.clear();
        assert!(!retain_chunk(
            key, origin, 0x3c, center, &distances, &applied
        ));
    }

    #[test]
    fn a_failed_chunk_beyond_its_radius_is_dropped_and_not_retried() {
        // A failed chunk draws nothing. The rule of dacbd4f34 kept it while its parent loaded, and
        // the retry that planning queued was refused at admission every frame.
        let (key, origin, center, distances) = retention_case();
        assert!(legacy_keep_until_parent_ready(
            key,
            origin,
            0x3c,
            center,
            &distances,
            &HashSet::new()
        ));
        assert!(!retain_chunk(
            key,
            origin,
            0x3c,
            center,
            &distances,
            &AppliedSelection::default()
        ));
    }

    #[test]
    fn a_chunk_of_another_worldspace_is_never_kept_as_drawn() {
        let (key, origin, center, distances) = retention_case();
        let mut applied = AppliedSelection::default();
        applied.insert((IVec2::new(1, 0), 1), Some(LodTier::Tier8));
        assert!(!retain_chunk(
            key, origin, 0x3d, center, &distances, &applied
        ));
    }

    #[test]
    fn every_cell_in_the_view_reach_keeps_its_level_16_fallback_in_range() {
        // A cell whose level-32 block cannot draw (missing, failed or not ready) has only the
        // level-16 chunk. Level 16 must therefore reach as far as the view, for any settings.
        for (maximum, mult) in [
            (250_000.0f32, 1.5f32),
            (250_000.0, 0.25),
            (100_000.0, 1.0),
            (1_000_000.0, 2.0),
        ] {
            let distances = TerrainLodDistances {
                block_maximum_distance: maximum,
                split_distance_mult: mult,
                ..TerrainLodDistances::default()
            };
            let camera = DVec2::splat(f64::from(CELL_SIZE) * 0.5);
            let reach = distances.reach_cells(LodTier::Tier16);
            assert_eq!(reach, distances.reach_cells(LodTier::Tier32));
            for x in -(reach + 3)..=(reach + 3) {
                let cell = IVec2::new(x, 0);
                if distances.terrain_within_view_reach(camera, cell) {
                    assert!(
                        x.abs() <= reach,
                        "cell {x} is in view but beyond reach {reach}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_tier_that_has_not_answered_after_a_move_keeps_a_ready_parent_unreleased() {
        let mut streaming = LodStreaming {
            center: Some(IVec2::ZERO),
            ..default()
        };
        let root = Entity::from_raw_u32(1).unwrap();
        streaming.chunks.insert(
            ChunkKey::new(0x3c, LodTier::Tier32, ChunkAnchor::new(0, 0)),
            LodChunkStatus::Ready {
                root,
                origin: LodOrigin::new(0, 0),
            },
        );
        let block = tree_block(LodTier::Tier32, 0, 0);
        assert!(
            streaming.blocks_waiting_for_children().contains(&block),
            "no record of the query exists, and the tier has not answered"
        );
        streaming.answered_queries.insert(LodTier::Tier16);
        assert!(!streaming.blocks_waiting_for_children().contains(&block));
        streaming.move_center(IVec2::new(1, 0), 0x3c, &TerrainLodDistances::default());
        assert!(
            streaming.blocks_waiting_for_children().contains(&block),
            "a move clears the answers"
        );
    }

    #[test]
    fn a_partial_fallback_is_not_turned_into_a_whole_block_hold() {
        // One level-4 child draws and its sibling still loads, so the ready level-8 parent
        // answers only for the sibling's quadrant. The camera stands still. The parent never drew
        // whole, so the next pass must keep the level-4 terrain that already draws.
        let mut app = App::new();
        app.insert_resource(EngineConfig::default())
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(StreamingMetrics::default())
            .insert_resource(ProfilingState::default())
            .insert_resource(LodStreaming {
                level32_present: true,
                ..default()
            })
            .add_systems(Update, update_terrain_lod_visibility);
        let world = app.world_mut();
        world.spawn((
            StreamingCamera,
            Transform::from_xyz(CELL_SIZE * 1.5, 0.0, -CELL_SIZE * 0.5),
        ));
        let patch = |world: &mut World, quadrant: u8, tier: LodTier| {
            world
                .spawn((
                    TerrainCoverage {
                        grid: IVec2::new(1, 1),
                        quadrant,
                        tier: Some(tier),
                    },
                    TerrainSurfaceReady,
                    Visibility::Hidden,
                ))
                .id()
        };
        let fine = patch(world, 0, LodTier::Tier4);
        let parent_at_fine = patch(world, 0, LodTier::Tier8);
        let parent_at_sibling = patch(world, 1, LodTier::Tier8);
        let (root, other) = (world.spawn_empty().id(), world.spawn_empty().id());
        let origin = LodOrigin::new(0, 0);
        let mut streaming = world.resource_mut::<LodStreaming>();
        streaming.chunks.insert(
            ChunkKey::new(0x3c, LodTier::Tier8, ChunkAnchor::new(0, 0)),
            LodChunkStatus::Ready { root, origin },
        );
        streaming.chunks.insert(
            ChunkKey::new(0x3c, LodTier::Tier4, ChunkAnchor::new(1, 0)),
            LodChunkStatus::Loading {
                root: other,
                generation: 0,
                origin,
            },
        );
        app.update();
        assert_eq!(visibility_of(&app, fine), Visibility::Inherited);
        assert_eq!(
            visibility_of(&app, parent_at_sibling),
            Visibility::Inherited
        );
        assert_eq!(visibility_of(&app, parent_at_fine), Visibility::Hidden);
        for pass in 0..3 {
            app.update();
            assert_eq!(
                visibility_of(&app, fine),
                Visibility::Inherited,
                "pass {pass}: the level-4 terrain keeps drawing with no change of input"
            );
            assert_eq!(visibility_of(&app, parent_at_fine), Visibility::Hidden);
        }
    }

    #[test]
    fn a_parent_stays_until_the_western_child_is_discovered_and_ready() {
        // Level 32 draws over cells 0 to 31. The camera moves in; the eastern level-16 child is
        // ready, the western one is not listed yet because its query has not answered.
        let (mut app, camera, block, finer) = held_block_app(88.0);
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Inherited);
        let origin = LodOrigin::new(0, 0);
        let east = app.world_mut().spawn_empty().id();
        {
            let mut streaming = app.world_mut().resource_mut::<LodStreaming>();
            streaming.center = Some(IVec2::ZERO);
            streaming.chunks.insert(
                ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(1, 0)),
                LodChunkStatus::Ready { root: east, origin },
            );
        }
        move_camera_east(&mut app, camera, 60.0);
        app.update();
        assert_eq!(
            visibility_of(&app, block),
            Visibility::Inherited,
            "the western child is not discovered: the eastern one cannot take over alone"
        );
        assert_eq!(visibility_of(&app, finer), Visibility::Hidden);
        // The query answers and lists the western child, which is still loading.
        let west = ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(0, 0));
        let loading = app.world_mut().spawn_empty().id();
        {
            let mut streaming = app.world_mut().resource_mut::<LodStreaming>();
            streaming.answered_queries.insert(LodTier::Tier16);
            streaming.chunks.insert(
                west,
                LodChunkStatus::Loading {
                    root: loading,
                    generation: 0,
                    origin,
                },
            );
        }
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Inherited);
        app.world_mut()
            .resource_mut::<LodStreaming>()
            .chunks
            .insert(
                west,
                LodChunkStatus::Ready {
                    root: loading,
                    origin,
                },
            );
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Hidden);
    }

    #[test]
    fn a_quadrant_that_the_children_omit_is_filled_by_the_ready_coarser_patch() {
        // The selector takes the finest ready tier at least as coarse as the wanted tier, so a
        // level-16 patch fills a quadrant that no level-8 patch covers. Only a whole level-32
        // block cannot fill one quadrant.
        let ready = LodTier::Tier16 as u8;
        assert_eq!(
            select_tier_for_wanted(Some(LodTier::Tier8), ready),
            Some(LodTier::Tier16)
        );
        assert_eq!(select_tier_for_wanted(Some(LodTier::Tier8), 0), None);
        let both = ready | LodTier::Tier8 as u8;
        assert_eq!(
            select_tier_for_wanted(Some(LodTier::Tier8), both),
            Some(LodTier::Tier8)
        );
    }

    #[test]
    fn a_split_block_does_not_hide_the_finer_tier_for_a_quadrant_it_cannot_cover() {
        // The camera is 40 cells east: the level-32 block has split (its box is 8 cells away) and
        // the level-16 block under it has not (24 cells away), so the quadrant wants level 16. Only
        // a level-8 patch is ready there, and no child chunk is known, so nothing holds the block.
        // The block's availability bit must go with its drawing: the finer patch draws.
        let (mut app, _, block, finer) = held_block_app(40.0);
        app.world_mut()
            .get_mut::<TerrainCoverage>(finer)
            .unwrap()
            .tier = Some(LodTier::Tier8);
        app.update();
        assert_eq!(
            visibility_of(&app, block),
            Visibility::Hidden,
            "the split block does not draw"
        );
        assert_eq!(
            visibility_of(&app, finer),
            Visibility::Inherited,
            "the ready finer patch stands in instead of a block that does not draw"
        );
    }

    #[test]
    fn a_whole_block_with_a_land_hide_quadrant_is_not_an_available_tier() {
        let (mut world, _, block, finer) = whole_block_world(80.0);
        world.spawn(HiddenTerrainQuadrants {
            grid: IVec2::new(5, 5),
            mask: 0b0001,
        });
        world
            .run_system_once(update_terrain_lod_visibility)
            .unwrap();
        assert_eq!(
            *world.get::<Visibility>(block).unwrap(),
            Visibility::Hidden,
            "a whole block cannot leave one quadrant out"
        );
        assert_eq!(
            *world.get::<Visibility>(finer).unwrap(),
            Visibility::Inherited,
            "the finer tier stands in"
        );
    }

    #[test]
    fn a_held_block_that_gains_a_land_hide_quadrant_gives_up_its_hold_in_the_same_pass() {
        // Level 32 draws whole and is held while its level-16 child loads. A land-hide quadrant
        // then lands under it: the block cannot draw whole any more, so its hold must end in that
        // pass and the ready level-4 patch must win at once, not after one level-16 frame.
        let (mut app, camera, block, finer) = held_block_app(80.0);
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Inherited);
        let child = ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(0, 0));
        app.world_mut()
            .resource_mut::<LodStreaming>()
            .chunks
            .insert(
                child,
                LodChunkStatus::Loading {
                    root: finer,
                    generation: 0,
                    origin: LodOrigin::new(0, 0),
                },
            );
        let patch = |world: &mut World, tier: LodTier| {
            world
                .spawn((
                    TerrainCoverage {
                        grid: IVec2::new(5, 5),
                        // Quadrant 0 is the land-hide quadrant below, which no tier draws.
                        quadrant: 1,
                        tier: Some(tier),
                    },
                    TerrainSurfaceReady,
                    Visibility::Hidden,
                ))
                .id()
        };
        let (near, middle) = (
            patch(app.world_mut(), LodTier::Tier4),
            patch(app.world_mut(), LodTier::Tier16),
        );
        move_camera_east(&mut app, camera, 5.0);
        app.update();
        assert_eq!(
            visibility_of(&app, block),
            Visibility::Inherited,
            "the drawn block waits for its loading child"
        );
        app.world_mut().spawn(HiddenTerrainQuadrants {
            grid: IVec2::new(5, 5),
            mask: 0b0001,
        });
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Hidden);
        assert_eq!(
            visibility_of(&app, near),
            Visibility::Inherited,
            "the ready level-4 patch draws in the first pass"
        );
        assert_eq!(visibility_of(&app, middle), Visibility::Hidden);
    }

    #[test]
    fn a_legacy_level_32_chunk_keeps_its_hold_over_a_land_hide_quadrant() {
        // A level-32 chunk in the quadrant layout hides one quadrant on its own, so a land-hide
        // quadrant does not stop it from drawing or from holding its cells.
        let (mut app, camera, block, finer) = held_block_app(80.0);
        app.world_mut().despawn(block);
        let legacy = app
            .world_mut()
            .spawn((
                TerrainCoverage {
                    grid: IVec2::new(1, 1),
                    quadrant: 0,
                    tier: Some(LodTier::Tier32),
                },
                TerrainSurfaceReady,
                Visibility::Hidden,
            ))
            .id();
        let origin = LodOrigin::new(0, 0);
        let mut streaming = app.world_mut().resource_mut::<LodStreaming>();
        streaming.chunks.insert(
            ChunkKey::new(0x3c, LodTier::Tier32, ChunkAnchor::new(0, 0)),
            LodChunkStatus::Ready {
                root: legacy,
                origin,
            },
        );
        app.update();
        assert_eq!(visibility_of(&app, legacy), Visibility::Inherited);
        let other = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<LodStreaming>()
            .chunks
            .insert(
                ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(0, 0)),
                LodChunkStatus::Loading {
                    root: other,
                    generation: 0,
                    origin,
                },
            );
        move_camera_east(&mut app, camera, 5.0);
        app.world_mut().spawn(HiddenTerrainQuadrants {
            grid: IVec2::new(5, 5),
            mask: 0b0001,
        });
        app.update();
        assert_eq!(
            visibility_of(&app, legacy),
            Visibility::Inherited,
            "the legacy parent keeps drawing while its child loads"
        );
        assert_eq!(visibility_of(&app, finer), Visibility::Hidden);
    }

    #[test]
    fn a_land_hide_arrival_does_not_hold_a_successor_from_a_cached_draw_answer() {
        // Level 32 draws whole and is held while one level-16 child loads. A ready level-16 block
        // under it waits for its own level-8 child. Passes with no change warm the draw answer of
        // the level-32 block. A land-hide quadrant then lands under it as the camera moves in: the
        // block cannot draw whole, so the cached answer must not hold the level-16 block.
        let (mut app, camera, block, _) = held_block_app(80.0);
        let origin = LodOrigin::new(0, 0);
        let (ready, loading_16, loading_8) = {
            let world = app.world_mut();
            (
                world.spawn_empty().id(),
                world.spawn_empty().id(),
                world.spawn_empty().id(),
            )
        };
        let loading = |root| LodChunkStatus::Loading {
            root,
            generation: 0,
            origin,
        };
        {
            let mut streaming = app.world_mut().resource_mut::<LodStreaming>();
            streaming.chunks.insert(
                ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(0, 0)),
                LodChunkStatus::Ready {
                    root: ready,
                    origin,
                },
            );
            streaming.chunks.insert(
                ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(1, 0)),
                loading(loading_16),
            );
            streaming.chunks.insert(
                ChunkKey::new(0x3c, LodTier::Tier8, ChunkAnchor::new(0, 0)),
                loading(loading_8),
            );
        }
        let patch = |world: &mut World, tier: LodTier| {
            world
                .spawn((
                    TerrainCoverage {
                        grid: IVec2::new(5, 5),
                        // Quadrant 0 is the land-hide quadrant below, which no tier draws.
                        quadrant: 1,
                        tier: Some(tier),
                    },
                    TerrainSurfaceReady,
                    Visibility::Hidden,
                ))
                .id()
        };
        let (near, middle) = (
            patch(app.world_mut(), LodTier::Tier4),
            patch(app.world_mut(), LodTier::Tier16),
        );
        for _ in 0..4 {
            app.update();
        }
        assert_eq!(
            visibility_of(&app, block),
            Visibility::Inherited,
            "the block draws and is held while a level-16 child loads"
        );
        move_camera_east(&mut app, camera, 5.0);
        app.world_mut().spawn(HiddenTerrainQuadrants {
            grid: IVec2::new(5, 5),
            mask: 0b0001,
        });
        app.update();
        assert_eq!(visibility_of(&app, block), Visibility::Hidden);
        assert_eq!(
            visibility_of(&app, near),
            Visibility::Inherited,
            "the ready level-4 patch draws in the first pass"
        );
        assert_eq!(visibility_of(&app, middle), Visibility::Hidden);
    }

    #[test]
    fn two_cell_handoff_is_independent_and_falls_back_after_a_tier_failure() {
        let mut world = World::new();
        // The tier boundaries below are written for each tier reaching its chunk side.
        world.insert_resource(EngineConfig {
            terrain_lod: side_reach(),
            ..EngineConfig::default()
        });
        world.insert_resource(RenderOrigin(IVec2::ZERO));
        world.insert_resource(StreamingMetrics::default());
        world.insert_resource(ProfilingState::default());
        world.insert_resource(LodStreaming {
            level32_present: true,
            ..default()
        });
        let camera = world
            .spawn((
                StreamingCamera,
                Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
            ))
            .id();

        let full_patches: Vec<_> = (0..4)
            .map(|quadrant| {
                world
                    .spawn((
                        super::super::TerrainPatch,
                        TerrainCoverage {
                            grid: IVec2::ZERO,
                            quadrant,
                            tier: None,
                        },
                        TerrainSurfaceReady,
                        Visibility::Inherited,
                    ))
                    .id()
            })
            .collect();
        let mut lod_patches = HashMap::new();
        for quadrant in 0..4 {
            for tier in LodTier::ALL {
                let zero = world
                    .spawn((
                        TerrainCoverage {
                            grid: IVec2::ZERO,
                            quadrant,
                            tier: Some(tier),
                        },
                        TerrainSurfaceReady,
                        Visibility::Hidden,
                    ))
                    .id();
                let three = world
                    .spawn((
                        TerrainCoverage {
                            grid: IVec2::new(3, 0),
                            quadrant,
                            tier: Some(tier),
                        },
                        TerrainSurfaceReady,
                        Visibility::Hidden,
                    ))
                    .id();
                lod_patches.insert((IVec2::ZERO, tier, quadrant), zero);
                lod_patches.insert((IVec2::new(3, 0), tier, quadrant), three);
            }
        }

        world
            .run_system_once(update_terrain_lod_visibility)
            .unwrap();
        assert!(
            full_patches.iter().all(|entity| {
                *world.get::<Visibility>(*entity).unwrap() == Visibility::Inherited
            })
        );
        for quadrant in 0..4 {
            assert_eq!(
                *world
                    .get::<Visibility>(lod_patches[&(IVec2::ZERO, LodTier::Tier4, quadrant)])
                    .unwrap(),
                Visibility::Inherited,
                "near-to-LOD takeover lowers LOD vertices instead of hiding quadrants ({quadrant})"
            );
            assert_eq!(
                *world
                    .get::<Visibility>(lod_patches[&(IVec2::new(3, 0), LodTier::Tier4, quadrant)])
                    .unwrap(),
                Visibility::Inherited,
                "cell three independently selects tier 4 for quadrant {quadrant}"
            );
        }

        world
            .entity_mut(full_patches[1])
            .remove::<TerrainSurfaceReady>();
        for quadrant in 0..4 {
            world
                .entity_mut(lod_patches[&(IVec2::new(3, 0), LodTier::Tier4, quadrant)])
                .remove::<TerrainSurfaceReady>();
        }
        world
            .run_system_once(update_terrain_lod_visibility)
            .unwrap();
        assert_eq!(
            *world
                .get::<Visibility>(lod_patches[&(IVec2::ZERO, LodTier::Tier4, 1)])
                .unwrap(),
            Visibility::Inherited,
            "LOD remains visible when a full-detail quadrant loses readiness"
        );
        for quadrant in 0..4 {
            assert_eq!(
                *world
                    .get::<Visibility>(lod_patches[&(IVec2::new(3, 0), LodTier::Tier8, quadrant)])
                    .unwrap(),
                Visibility::Inherited,
                "ready tier 8 covers failed tier 4 in quadrant {quadrant}"
            );
        }

        // Cell zero is 14 cells west of the camera's cell: its level-8 block is 26,624 units away,
        // past the level-8 split distance (23,170), inside the level-16 one (46,341).
        world.get_mut::<Transform>(camera).unwrap().translation.x = CELL_SIZE * 14.5;
        world
            .run_system_once(update_terrain_lod_visibility)
            .unwrap();
        assert_eq!(
            *world
                .get::<Visibility>(lod_patches[&(IVec2::ZERO, LodTier::Tier8, 1)])
                .unwrap(),
            Visibility::Inherited,
            "teleporting outward selects tier 8 for cell zero"
        );
        assert_eq!(
            *world
                .get::<Visibility>(lod_patches[&(IVec2::new(3, 0), LodTier::Tier8, 0)])
                .unwrap(),
            Visibility::Inherited,
            "cell three retains its independent tier selection"
        );

        let visible_before_removal = world
            .resource::<StreamingMetrics>()
            .visible_lod_terrain_patches;
        let visible = |world: &mut World| {
            world
                .run_system_once(update_terrain_lod_visibility)
                .unwrap();
            world
                .resource::<StreamingMetrics>()
                .visible_lod_terrain_patches
        };
        // Cell zero wants tier 8. Without it the coarser tiers stand in, finest first (retail
        // keeps the parent). Without those the ready finer tier stays (RF-S9-A3-9, unreviewed
        // transfer).
        for (removed, shown) in [
            (LodTier::Tier8, LodTier::Tier16),
            (LodTier::Tier16, LodTier::Tier32),
            (LodTier::Tier32, LodTier::Tier4),
        ] {
            world.despawn(lod_patches[&(IVec2::ZERO, removed, 1)]);
            assert_eq!(
                visible(&mut world),
                visible_before_removal,
                "a ready tier stands in for removed {removed:?}"
            );
            assert_eq!(
                *world
                    .get::<Visibility>(lod_patches[&(IVec2::ZERO, shown, 1)])
                    .unwrap(),
                Visibility::Inherited,
                "{shown:?} stands in for removed {removed:?}"
            );
        }
        world.despawn(lod_patches[&(IVec2::ZERO, LodTier::Tier4, 1)]);
        assert_eq!(
            visible(&mut world),
            visible_before_removal - 1,
            "removing the last ready patch updates visibility metrics"
        );

        let current = LodStreaming {
            generation: 2,
            center: Some(IVec2::new(10, 0)),
            ..default()
        };
        assert!(
            !is_current_query(&current, 1),
            "pre-teleport results are stale"
        );
        assert!(is_current_query(&current, 2));

        let fine_chunk = ChunkKey::new(0x3c, LodTier::Tier4, shared::lod::ChunkAnchor::new(0, 0));
        assert!(!chunk_within_radius(
            fine_chunk,
            LodOrigin::new(0, 0),
            (40, 0),
            side_reach().max_reach_cells() + LOD_UNLOAD_MARGIN_CELLS,
        ));
    }

    /// Retail near-to-LOD handover (#948): LOD land stays visible in the scene index and is
    /// lowered by the vertex shader inside the loaded-grid rectangle computed by
    /// `update_terrain_lod_overlap`.
    struct SeamWorld {
        world: World,
        schedule: bevy::ecs::schedule::Schedule,
    }

    impl SeamWorld {
        /// A world whose camera stands in cell (0, 0) with every tier in reach of the cells used.
        fn new() -> Self {
            let mut world = World::new();
            world.insert_resource(EngineConfig {
                terrain_lod: side_reach(),
                stream_radius: 0,
                lod_fade: instant_land(),
                ..EngineConfig::default()
            });
            world.insert_resource(RenderOrigin(IVec2::ZERO));
            world.insert_resource(StreamingMetrics::default());
            world.insert_resource(ProfilingState::default());
            world.init_resource::<Time>();
            world.insert_resource(LodStreaming::default());
            world.spawn((
                StreamingCamera,
                Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
            ));
            let mut schedule = bevy::ecs::schedule::Schedule::default();
            schedule
                .add_systems((update_terrain_lod_visibility, update_terrain_lod_overlap).chain());
            Self { world, schedule }
        }

        /// One full-detail quadrant, optionally already surface-ready.
        fn full_quadrant(&mut self, grid: IVec2, quadrant: u8, ready: bool) -> Entity {
            let mut entity = self.world.spawn((
                super::super::TerrainPatch,
                TerrainCoverage {
                    grid,
                    quadrant,
                    tier: None,
                },
                Visibility::Inherited,
            ));
            if ready {
                entity.insert(TerrainSurfaceReady);
            }
            entity.id()
        }

        /// One tier-4 LOD quadrant, hidden until the selector shows it.
        fn lod_quadrant(&mut self, grid: IVec2, quadrant: u8) -> Entity {
            self.world
                .spawn((
                    TerrainCoverage {
                        grid,
                        quadrant,
                        tier: Some(LodTier::Tier4),
                    },
                    TerrainSurfaceReady,
                    Visibility::Hidden,
                ))
                .id()
        }

        fn run(&mut self) {
            self.schedule.run(&mut self.world);
        }

        fn visibility(&self, entity: Entity) -> Visibility {
            *self.world.get::<Visibility>(entity).unwrap()
        }

        fn overlap_rect(&self) -> Vec4 {
            self.world.resource::<LodStreaming>().overlap_rect
        }
    }

    #[test]
    fn seam_lod_arriving_after_full_detail_stays_visible_with_lowering_rect() {
        let mut seam = SeamWorld::new();
        for quadrant in 0..4 {
            seam.full_quadrant(IVec2::ZERO, quadrant, true);
        }
        seam.run();
        let lod: Vec<_> = (0..4)
            .map(|quadrant| seam.lod_quadrant(IVec2::ZERO, quadrant))
            .collect();
        seam.run();
        for entity in lod {
            assert_eq!(
                seam.visibility(entity),
                Visibility::Inherited,
                "LOD land is lowered in the vertex shader instead of hidden per quadrant"
            );
        }
        assert_eq!(
            seam.overlap_rect(),
            Vec4::new(
                0.5 * CELL_SIZE,
                0.5 * CELL_SIZE,
                0.5 * CELL_SIZE - 15.0,
                0.5 * CELL_SIZE - 15.0
            )
        );
    }

    #[test]
    fn seam_full_detail_arriving_after_lod_activates_lowering_rect_only_once_ready() {
        let mut seam = SeamWorld::new();
        let lod: Vec<_> = (0..4)
            .map(|quadrant| seam.lod_quadrant(IVec2::ZERO, quadrant))
            .collect();
        seam.run();
        for entity in &lod {
            assert_eq!(seam.visibility(*entity), Visibility::Inherited);
        }
        assert_eq!(seam.overlap_rect(), LodOverlapBuffer::EMPTY_RECT);
        // The full-detail quadrants exist but are not surface-ready: LOD stays un-lowered.
        let full: Vec<_> = (0..4)
            .map(|quadrant| seam.full_quadrant(IVec2::ZERO, quadrant, false))
            .collect();
        seam.run();
        for entity in &lod {
            assert_eq!(seam.visibility(*entity), Visibility::Inherited);
        }
        assert_eq!(seam.overlap_rect(), LodOverlapBuffer::EMPTY_RECT);
        for entity in full {
            seam.world.entity_mut(entity).insert(TerrainSurfaceReady);
        }
        seam.run();
        for entity in &lod {
            assert_eq!(seam.visibility(*entity), Visibility::Inherited);
        }
        assert_ne!(seam.overlap_rect(), LodOverlapBuffer::EMPTY_RECT);
    }

    #[test]
    fn seam_edge_between_a_full_detail_cell_and_a_lod_cell_lowers_only_the_ready_cell() {
        let mut seam = SeamWorld::new();
        let full_cell = IVec2::ZERO;
        let lod_cell = IVec2::new(1, 0);
        let mut full_lod = Vec::new();
        let mut far_lod = Vec::new();
        for quadrant in 0..4 {
            seam.full_quadrant(full_cell, quadrant, true);
            full_lod.push(seam.lod_quadrant(full_cell, quadrant));
            far_lod.push(seam.lod_quadrant(lod_cell, quadrant));
        }
        seam.run();
        for quadrant in 0..4 {
            assert_eq!(seam.visibility(full_lod[quadrant]), Visibility::Inherited);
            assert_eq!(seam.visibility(far_lod[quadrant]), Visibility::Inherited);
        }
        let rect = seam.overlap_rect();
        assert!((2048.0 - rect.x).abs() < rect.z && (2048.0 - rect.y).abs() < rect.w);
        // Cell (1, 0) centre (6144, 2048) is outside the lowering rectangle.
        assert!((6144.0 - rect.x).abs() >= rect.z);
    }

    #[test]
    fn seam_lowers_per_cell_only_once_all_four_quadrants_are_ready() {
        let mut seam = SeamWorld::new();
        seam.full_quadrant(IVec2::ZERO, 0, true);
        let lod: Vec<_> = (0..4)
            .map(|quadrant| seam.lod_quadrant(IVec2::ZERO, quadrant))
            .collect();
        seam.run();
        assert_eq!(seam.overlap_rect(), LodOverlapBuffer::EMPTY_RECT);
        for quadrant in 1..4 {
            seam.full_quadrant(IVec2::ZERO, quadrant, true);
        }
        seam.run();
        assert_ne!(seam.overlap_rect(), LodOverlapBuffer::EMPTY_RECT);
        for entity in &lod {
            assert_eq!(seam.visibility(*entity), Visibility::Inherited);
        }
    }

    #[test]
    fn seam_lod_unlowers_when_full_detail_unloads() {
        let mut seam = SeamWorld::new();
        let full: Vec<_> = (0..4)
            .map(|quadrant| seam.full_quadrant(IVec2::ZERO, quadrant, true))
            .collect();
        let lod: Vec<_> = (0..4)
            .map(|quadrant| seam.lod_quadrant(IVec2::ZERO, quadrant))
            .collect();
        seam.run();
        assert_ne!(seam.overlap_rect(), LodOverlapBuffer::EMPTY_RECT);
        for entity in full {
            seam.world.entity_mut(entity).despawn();
        }
        seam.run();
        assert_eq!(seam.overlap_rect(), LodOverlapBuffer::EMPTY_RECT);
        for entity in &lod {
            assert_eq!(seam.visibility(*entity), Visibility::Inherited);
        }
    }

    #[test]
    fn hidden_terrain_quadrants_suppress_near_lod_tiles_without_a_terrain_patch() {
        let mut seam = SeamWorld::new();
        let lod: Vec<_> = (0..4)
            .map(|quadrant| seam.lod_quadrant(IVec2::ZERO, quadrant))
            .collect();
        seam.world.spawn(HiddenTerrainQuadrants {
            grid: IVec2::ZERO,
            mask: 0x04,
        });
        seam.run();
        assert_eq!(seam.visibility(lod[2]), Visibility::Hidden);
        for quadrant in [0usize, 1, 3] {
            assert_eq!(seam.visibility(lod[quadrant]), Visibility::Inherited);
        }

        let all_hidden_grid = IVec2::new(1, 0);
        let lod_all: Vec<_> = (0..4)
            .map(|quadrant| seam.lod_quadrant(all_hidden_grid, quadrant))
            .collect();
        let root = seam
            .world
            .spawn(HiddenTerrainQuadrants {
                grid: all_hidden_grid,
                mask: 0x0F,
            })
            .id();
        seam.run();
        for entity in &lod_all {
            assert_eq!(seam.visibility(*entity), Visibility::Hidden);
        }
        seam.world.entity_mut(root).despawn();
        seam.run();
        for entity in &lod_all {
            assert_eq!(seam.visibility(*entity), Visibility::Inherited);
        }

        let camera = seam
            .world
            .query_filtered::<Entity, With<StreamingCamera>>()
            .single(&seam.world)
            .unwrap();
        seam.world.entity_mut(camera).despawn();
        seam.world.spawn(HiddenTerrainQuadrants {
            grid: IVec2::ZERO,
            mask: 0x01,
        });
        seam.run();
        assert!(
            seam.world.resource::<LodStreaming>().visibility_dirty,
            "hidden-quadrant changes while camera is absent must mark visibility dirty"
        );
        seam.world.spawn((
            StreamingCamera,
            Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
        ));
        seam.run();
        assert_eq!(seam.visibility(lod[0]), Visibility::Hidden);
    }

    /// The rectangle the render world holds: `ExtractSchedule` copies the buffer only in a frame
    /// whose asset events name it, and it copies the value the frame ends with.
    #[derive(Resource)]
    struct UploadedRect(Vec4);

    /// LOD land materials that were marked as modified.
    #[derive(Resource, Default)]
    struct ModifiedLodMaterials(usize);

    fn record_uploaded_rect(
        mut uploaded: ResMut<UploadedRect>,
        mut events: bevy::ecs::message::MessageReader<AssetEvent<ShaderBuffer>>,
        buffers: Res<Assets<ShaderBuffer>>,
        mut modified: ResMut<ModifiedLodMaterials>,
        mut material_events: bevy::ecs::message::MessageReader<AssetEvent<NoisyTerrainLodMaterial>>,
    ) {
        for event in events.read() {
            if let AssetEvent::Added { id } | AssetEvent::Modified { id } = event
                && let Some(data) = buffers.get(*id).and_then(|buffer| buffer.data.as_ref())
            {
                let value = |index: usize| {
                    f32::from_le_bytes(data[index * 4..index * 4 + 4].try_into().unwrap())
                };
                uploaded.0 = Vec4::new(value(0), value(1), value(2), value(3));
            }
        }
        modified.0 += material_events
            .read()
            .filter(|event| matches!(event, AssetEvent::Modified { .. }))
            .count();
    }

    /// Nine prepared cells around cell (0, 0). Their quadrants still wait for the swap and the
    /// camera does not see them, so only latched admission keeps them lowered.
    fn upload_timing_app(register: fn(&mut App)) -> (App, Entity, Vec<Entity>) {
        use bevy::{asset::AssetPlugin, camera::CameraPlugin, mesh::MeshPlugin};

        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            AssetPlugin::default(),
            MeshPlugin,
            TransformPlugin,
            CameraPlugin,
        ))
        .init_asset::<NoisyTerrainLodMaterial>()
        .init_asset::<ShaderBuffer>()
        .insert_resource(EngineConfig {
            stream_radius: 1,
            lod_fade: instant_land(),
            ..default()
        })
        .init_resource::<StreamingMetrics>()
        .insert_resource(RenderOrigin(IVec2::ZERO))
        .insert_resource(LodStreaming::default())
        .insert_resource(UploadedRect(LodOverlapBuffer::EMPTY_RECT))
        .init_resource::<ModifiedLodMaterials>()
        .add_systems(Last, record_uploaded_rect);
        let overlap = app
            .world_mut()
            .resource_mut::<Assets<ShaderBuffer>>()
            .add(ShaderBuffer::from(LodOverlapBuffer::EMPTY_RECT));
        app.insert_resource(LodOverlapBuffer(overlap));
        register(&mut app);
        let material = app
            .world_mut()
            .resource_mut::<Assets<NoisyTerrainLodMaterial>>()
            .add(NoisyTerrainLodMaterial {
                base: StandardMaterial::default(),
                extension: LandNoise::default(),
            });
        // The strong handle keeps the material alive for the whole test.
        app.world_mut().spawn(MeshMaterial3d(material));
        let camera = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                StreamingCamera,
                Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
            ))
            .id();
        let mut east = Vec::new();
        for x in -1..=1 {
            for y in -1..=1 {
                for quadrant in 0..4u8 {
                    let patch = app
                        .world_mut()
                        .spawn((
                            super::super::TerrainPatch,
                            TerrainCoverage {
                                grid: IVec2::new(x, y),
                                quadrant,
                                tier: None,
                            },
                            TerrainSurfaceReady,
                            SwapWaiting,
                            SwapPrepared {
                                stand_in: None,
                                since: 1,
                            },
                        ))
                        .id();
                    if x == 1 && y == 0 {
                        east.push(patch);
                    }
                }
            }
        }
        for _ in 0..3 {
            app.update();
        }
        (app, camera, east)
    }

    /// The asset events of a frame leave before `CheckVisibility`, so a rectangle that only the
    /// visibility pass writes reaches the render world one frame late. A render-origin rebase and
    /// a lost near cell must reach it in their own frame. The second app, with the visibility pass
    /// alone, shows that the probe sees that delay.
    #[test]
    fn a_rebase_or_a_lost_near_cell_reaches_the_lod_materials_in_the_same_frame() {
        fn visibility_pass_only(app: &mut App) {
            app.add_systems(
                PostUpdate,
                update_terrain_lod_overlap.after(VisibilitySystems::CheckVisibility),
            );
        }
        let all = (IVec2::splat(-1), IVec2::splat(1));
        let without_east = (IVec2::splat(-1), IVec2::new(0, 1));
        let rebased = IVec2::new(1, 0);
        for (register, same_frame) in [
            (register_terrain_lod_overlap as fn(&mut App), true),
            (visibility_pass_only as fn(&mut App), false),
        ] {
            let (mut app, camera, east) = upload_timing_app(register);
            let mut held = overlap_rect_for_bounds(Some(all), IVec2::ZERO);
            assert_eq!(app.world().resource::<UploadedRect>().0, held);

            // A render-origin rebase, as `update_render_origin` applies it in `Update`.
            app.world_mut().resource_mut::<RenderOrigin>().0 = rebased;
            app.world_mut()
                .get_mut::<Transform>(camera)
                .unwrap()
                .translation
                .x -= CELL_SIZE;
            let after_rebase = overlap_rect_for_bounds(Some(all), rebased);
            assert_ne!(after_rebase, held);
            app.update();
            let uploaded = app.world().resource::<UploadedRect>().0;
            assert_eq!(uploaded, if same_frame { after_rebase } else { held });
            app.update();
            assert_eq!(app.world().resource::<UploadedRect>().0, after_rebase);
            held = after_rebase;

            // Near terrain unloads under the east edge of the rectangle.
            app.world_mut().despawn(east[0]);
            let after_loss = overlap_rect_for_bounds(Some(without_east), rebased);
            app.update();
            let uploaded = app.world().resource::<UploadedRect>().0;
            assert_eq!(uploaded, if same_frame { after_loss } else { held });
            app.update();
            assert_eq!(app.world().resource::<UploadedRect>().0, after_loss);

            // The whole grid unloads, as a teleport or a space change does.
            let mut patches = app
                .world_mut()
                .query_filtered::<Entity, With<super::super::TerrainPatch>>();
            let patches: Vec<Entity> = patches.iter(app.world()).collect();
            for patch in patches {
                app.world_mut().despawn(patch);
            }
            app.update();
            let uploaded = app.world().resource::<UploadedRect>().0;
            assert_eq!(
                uploaded,
                if same_frame {
                    LodOverlapBuffer::EMPTY_RECT
                } else {
                    after_loss
                }
            );
            // A modified material is prepared again, and every entity that draws with it is
            // specialized again. The rectangle changes while land fades in, so it must not do that.
            assert_eq!(app.world().resource::<ModifiedLodMaterials>().0, 0);
        }
    }

    #[test]
    fn the_shrink_pass_only_keeps_cells_of_the_previous_rectangle() {
        let rect = |min: (i32, i32), max: (i32, i32)| Some((IVec2::from(min), IVec2::from(max)));
        let previous = rect((-1, -1), (1, 1));
        assert_eq!(
            intersect_cell_bounds(previous, rect((0, -2), (2, 2))),
            rect((0, -1), (1, 1))
        );
        assert_eq!(intersect_cell_bounds(previous, rect((3, 3), (4, 4))), None);
        assert_eq!(intersect_cell_bounds(None, previous), None);
        assert_eq!(intersect_cell_bounds(previous, None), None);
    }

    #[test]
    fn terrain_overlap_uses_real_camera3d_visibility_and_latches_admission() {
        use bevy::{
            asset::AssetPlugin,
            camera::{CameraPlugin, primitives::Aabb},
            mesh::MeshPlugin,
        };

        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            AssetPlugin::default(),
            MeshPlugin,
            TransformPlugin,
            CameraPlugin,
        ))
        .insert_resource(EngineConfig {
            stream_radius: 0,
            lod_fade: instant_land(),
            ..default()
        })
        .init_resource::<StreamingMetrics>()
        .insert_resource(RenderOrigin(IVec2::ZERO))
        .insert_resource(LodStreaming::default());
        register_terrain_lod_overlap(&mut app);

        let mesh = app
            .world_mut()
            .resource_mut::<Assets<Mesh>>()
            .add(Mesh::from(Cuboid::new(100.0, 10.0, 100.0)));
        let look_at_center = Transform::from_xyz(CELL_SIZE * 0.5, 500.0, -CELL_SIZE * 0.5 + 1500.0)
            .looking_at(Vec3::new(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5), Vec3::Y);
        let look_away = Transform::from_xyz(CELL_SIZE * 0.5, 500.0, -CELL_SIZE * 0.5 + 1500.0)
            .looking_at(Vec3::new(CELL_SIZE * 0.5, 0.0, 5000.0), Vec3::Y);

        let camera = app
            .world_mut()
            .spawn((Camera3d::default(), StreamingCamera, look_at_center))
            .id();
        let patches: Vec<Entity> = (0..4u8)
            .map(|quadrant| {
                app.world_mut()
                    .spawn((
                        super::super::TerrainPatch,
                        TerrainCoverage {
                            grid: IVec2::ZERO,
                            quadrant,
                            tier: None,
                        },
                        Mesh3d(mesh.clone()),
                        Aabb::from_min_max(Vec3::splat(-50.0), Vec3::splat(50.0)),
                        Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
                        Visibility::Inherited,
                        TerrainSurfaceReady,
                        SwapWaiting,
                        SwapPrepared {
                            stand_in: None,
                            since: 1,
                        },
                    ))
                    .id()
            })
            .collect();

        // While Camera3d's real VisibleEntities contains prepared+waiting patches, LOD stays un-lowered.
        app.update();
        let visible_now = app
            .world()
            .get::<VisibleEntities>(camera)
            .unwrap()
            .get(TypeId::of::<Mesh3d>());
        assert!(
            patches.iter().all(|patch| visible_now.contains(patch)),
            "real Camera3d VisibleEntities should track ready TerrainPatch meshes"
        );
        assert_eq!(
            app.world().resource::<LodStreaming>().overlap_rect,
            LodOverlapBuffer::EMPTY_RECT,
            "in-view prepared+waiting quadrants must keep LOD un-lowered until SwapWaiting clears"
        );

        // Turn the camera away so real CheckVisibility culls those prepared patches -> lowering activates.
        app.world_mut().entity_mut(camera).insert(look_away);
        app.update();
        let visible_culled = app
            .world()
            .get::<VisibleEntities>(camera)
            .unwrap()
            .get(TypeId::of::<Mesh3d>());
        assert!(visible_culled.is_empty());
        assert_ne!(
            app.world().resource::<LodStreaming>().overlap_rect,
            LodOverlapBuffer::EMPTY_RECT,
            "frustum-culled prepared quadrants admit into overlap_rect"
        );

        // Turn the camera back onto the still-waiting patches: latched admission avoids lowering flicker.
        app.world_mut().entity_mut(camera).insert(look_at_center);
        app.update();
        assert_ne!(
            app.world().resource::<LodStreaming>().overlap_rect,
            LodOverlapBuffer::EMPTY_RECT,
            "previously admitted patches turning back into view must stay lowered while SwapWaiting"
        );
    }

    /// LOD-CV4: near terrain that loses readiness does not recompute the LOD selection. A LOD
    /// patch that does lose it, does.
    #[test]
    fn only_an_indexed_lod_departure_recomputes_the_selection() {
        let mut app = App::new();
        app.insert_resource(EngineConfig {
            terrain_lod: side_reach(),
            ..EngineConfig::default()
        })
        .insert_resource(RenderOrigin(IVec2::ZERO))
        .insert_resource(LodStreaming::default())
        .insert_resource(StreamingCommitBudget::default())
        .insert_resource(StreamingMetrics::default())
        .insert_resource(ProfilingState::default())
        .add_systems(Update, update_terrain_lod_visibility);
        app.world_mut().spawn((
            StreamingCamera,
            Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
        ));
        let near = app
            .world_mut()
            .spawn((
                super::super::TerrainPatch,
                TerrainCoverage {
                    grid: IVec2::ZERO,
                    quadrant: 0,
                    tier: None,
                },
                TerrainSurfaceReady,
            ))
            .id();
        let far = app
            .world_mut()
            .spawn((
                TerrainCoverage {
                    grid: IVec2::new(2, 0),
                    quadrant: 0,
                    tier: Some(LodTier::Tier4),
                },
                TerrainSurfaceReady,
                Visibility::Hidden,
            ))
            .id();
        let revision = |app: &mut App| {
            app.update();
            app.world().resource::<LodStreaming>().visibility_revision
        };
        assert_eq!(revision(&mut app), 1);

        app.world_mut()
            .entity_mut(near)
            .remove::<TerrainSurfaceReady>();
        assert_eq!(revision(&mut app), 1);
        app.world_mut().entity_mut(near).despawn();
        assert_eq!(revision(&mut app), 1);

        app.world_mut()
            .entity_mut(far)
            .remove::<TerrainSurfaceReady>();
        assert_eq!(revision(&mut app), 2);
        assert_eq!(
            app.world().get::<Visibility>(far),
            Some(&Visibility::Hidden)
        );
    }

    /// An app that runs only the LOD selection, with the camera at the middle of cell (0, 0).
    fn selection_app(distances: TerrainLodDistances) -> (App, Entity) {
        let mut app = App::new();
        app.insert_resource(EngineConfig {
            terrain_lod: distances,
            ..EngineConfig::default()
        })
        .insert_resource(RenderOrigin(IVec2::ZERO))
        .insert_resource(LodStreaming {
            level32_present: true,
            ..default()
        })
        .insert_resource(StreamingCommitBudget::default())
        .insert_resource(StreamingMetrics::default())
        .insert_resource(ProfilingState::default())
        .add_systems(Update, update_terrain_lod_visibility);
        let camera = app
            .world_mut()
            .spawn((
                StreamingCamera,
                Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
            ))
            .id();
        (app, camera)
    }

    /// One ready quadrant of every tier for `cell`.
    fn every_tier(app: &mut App, cell: IVec2) -> Vec<(LodTier, Entity)> {
        LodTier::ALL
            .into_iter()
            .map(|tier| {
                let entity = app
                    .world_mut()
                    .spawn((
                        TerrainCoverage {
                            grid: cell,
                            quadrant: 0,
                            tier: Some(tier),
                        },
                        TerrainSurfaceReady,
                        Visibility::Hidden,
                    ))
                    .id();
                (tier, entity)
            })
            .collect()
    }

    fn shown(app: &App, patches: &[(LodTier, Entity)]) -> Vec<LodTier> {
        patches
            .iter()
            .filter(|(_, entity)| {
                *app.world().get::<Visibility>(*entity).unwrap() != Visibility::Hidden
            })
            .map(|(tier, _)| *tier)
            .collect()
    }

    fn revision(app: &App) -> u64 {
        app.world().resource::<LodStreaming>().visibility_revision
    }

    fn move_camera_x(app: &mut App, camera: Entity, x: f32) {
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .x = x;
    }

    /// #1205: a tier changes in the frame the camera crosses its split distance, by any amount,
    /// and motion that changes no split test refreshes nothing.
    #[test]
    fn a_tier_changes_exactly_at_its_split_distance_and_not_before() {
        let distances = TerrainLodDistances::high_preset();
        let (mut app, camera) = selection_app(distances);
        let patches = every_tier(&mut app, IVec2::new(16, 0));
        // Block [16, 24) starts at x = 65,536 and splits strictly under its split distance.
        let edge = 16.0 * CELL_SIZE - distances.terrain_split_distance(8);
        move_camera_x(&mut app, camera, edge - 1.0);
        app.update();
        assert_eq!(shown(&app, &patches), [LodTier::Tier8]);
        let first = revision(&app);
        move_camera_x(&mut app, camera, edge - 600.0);
        app.update();
        assert_eq!(revision(&app), first, "no split test changed");
        move_camera_x(&mut app, camera, edge + 1.0);
        app.update();
        assert_eq!(shown(&app, &patches), [LodTier::Tier4]);
        assert_eq!(revision(&app), first + 1);
        move_camera_x(&mut app, camera, edge - 1.0);
        app.update();
        assert_eq!(shown(&app, &patches), [LodTier::Tier8]);
    }

    /// The regression case on #1205: a partial refresh at a new camera position must not leave an
    /// old anchor behind. Patches arrive while the camera walks and turns back, and after every
    /// frame every cell shows the tier that the rule gives for the camera of that frame.
    #[test]
    fn every_frame_shows_the_tier_of_the_current_camera_through_arrivals_and_reversals() {
        let distances = TerrainLodDistances::high_preset();
        let (mut app, camera) = selection_app(distances);
        let mut cells: Vec<(IVec2, Vec<(LodTier, Entity)>)> = Vec::new();
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut random = move |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        let mut x = CELL_SIZE * 0.5;
        let mut step = 700.0f32;
        let (mut frames, mut refreshes) = (0u32, 0u64);
        for frame in 0..600 {
            if frame % 7 == 0 {
                let cell = IVec2::new(random(80) as i32 - 40, random(5) as i32 - 2);
                if cells.iter().all(|(known, _)| *known != cell) {
                    let patches = every_tier(&mut app, cell);
                    cells.push((cell, patches));
                }
            }
            if random(23) == 0 {
                step = -step;
            }
            x += step;
            move_camera_x(&mut app, camera, x);
            let before = revision(&app);
            app.update();
            frames += 1;
            refreshes += revision(&app) - before;
            let position = DVec2::new(f64::from(x), f64::from(CELL_SIZE) * 0.5);
            for (cell, patches) in &cells {
                assert_eq!(
                    shown(&app, patches),
                    distances
                        .terrain_tier(position, *cell, IVec2::ZERO)
                        .into_iter()
                        .collect::<Vec<_>>(),
                    "frame {frame}, cell {cell}, camera x {x}"
                );
            }
        }
        assert!(
            refreshes < u64::from(frames) / 2,
            "{refreshes} refreshes in {frames} frames"
        );
    }

    /// RF-S9-A7-1: the whole loaded grid, with each probed edge cell moving its edge in by one.
    #[test]
    fn retail_overlap_bounds_move_only_probed_edges_in() {
        let centre = IVec2::new(10, -4);
        let bounds = |fading: &[IVec2]| {
            retail_overlap_bounds(centre, 2, |cell| fading.contains(&(cell - centre)))
        };
        let full = (centre - 2, centre + 2);
        assert_eq!(bounds(&[]), Some(full));
        // Corners and other boundary cells are not probed.
        assert_eq!(
            bounds(&[IVec2::new(2, 2), IVec2::new(-2, 1), IVec2::new(1, -2)]),
            Some(full)
        );
        assert_eq!(
            bounds(&[IVec2::new(-2, 0)]),
            Some((full.0 + IVec2::X, full.1))
        );
        assert_eq!(
            bounds(&[IVec2::new(2, 0), IVec2::new(0, 2)]),
            Some((full.0, full.1 - 1))
        );
        assert_eq!(
            bounds(&[
                IVec2::new(-2, 0),
                IVec2::new(2, 0),
                IVec2::new(0, -2),
                IVec2::new(0, 2)
            ]),
            Some((centre - 1, centre + 1))
        );
        // Each probe moves its edge by at most one cell: the cell behind it is not read.
        assert_eq!(
            bounds(&[IVec2::new(-2, 0), IVec2::new(-1, 0)]),
            Some((full.0 + IVec2::X, full.1))
        );
        assert_eq!(retail_overlap_bounds(centre, 0, |_| true), None);
        assert_eq!(
            retail_overlap_bounds(centre, 0, |_| false),
            Some((centre, centre))
        );
    }

    /// RF-S9-A7-3: a step adds `min(frame time / fFadeInTime, 0.1)` and stops at 1.
    #[test]
    fn land_fade_steps_by_frame_time_capped_at_a_tenth() {
        let fade = LodFadeSettings::default();
        assert_eq!(fade.land_fade_start(), 0.0);
        assert_eq!(fade.advance_land_fade(0.0, 0.012), 0.012 / 1.2);
        assert_eq!(fade.advance_land_fade(0.0, 5.0), 0.1);
        assert_eq!(fade.advance_land_fade(0.95, 5.0), 1.0);
        assert_eq!(fade.advance_land_fade(0.5, 0.0), 0.5);
        assert!(fade.land_still_fading(None));
        assert!(!fade.land_still_fading(Some(1.0)));
        assert!(!instant_land().land_still_fading(None));
    }

    /// A radius-1 grid around cell (0, 0) with the retail land fade on, run through
    /// `update_terrain_lod_overlap` with one second per frame, so that each step is 0.1.
    fn fading_grid_app() -> App {
        let mut app = App::new();
        app.insert_resource(EngineConfig {
            stream_radius: 1,
            ..default()
        })
        .insert_resource(RenderOrigin(IVec2::ZERO))
        .insert_resource(LodStreaming::default())
        .insert_resource(StreamingMetrics::default())
        .init_resource::<StreamingWorld>()
        .init_resource::<Time>()
        .add_systems(Update, update_terrain_lod_overlap);
        app.world_mut().spawn((
            StreamingCamera,
            Transform::from_xyz(CELL_SIZE * 0.5, 0.0, -CELL_SIZE * 0.5),
        ));
        app
    }

    fn ready_cell(app: &mut App, grid: IVec2) -> Vec<Entity> {
        (0..4)
            .map(|quadrant| {
                app.world_mut()
                    .spawn((
                        super::super::TerrainPatch,
                        TerrainCoverage {
                            grid,
                            quadrant,
                            tier: None,
                        },
                        TerrainSurfaceReady,
                    ))
                    .id()
            })
            .collect()
    }

    fn one_second_frame(app: &mut App) -> Option<(IVec2, IVec2)> {
        app.world_mut()
            .resource_mut::<Time>()
            .advance_by(Duration::from_secs(1));
        app.update();
        app.world().resource::<LodStreaming>().overlap_bounds
    }

    fn grid_cells() -> impl Iterator<Item = IVec2> {
        (-1..=1).flat_map(|x| (-1..=1).map(move |y| IVec2::new(x, y)))
    }

    /// RF-S9-A7-2 and RF-S9-A7-3: a probed cell holds its edge in until its land fade reaches 1.
    /// A cell that no probe reads does not.
    #[test]
    fn a_fading_probe_cell_holds_its_edge_in_until_the_fade_ends() {
        let mut app = fading_grid_app();
        let mut patches: HashMap<IVec2, Vec<Entity>> = grid_cells()
            .map(|cell| (cell, ready_cell(&mut app, cell)))
            .collect();
        let full = Some((IVec2::splat(-1), IVec2::splat(1)));
        let centre_only = Some((IVec2::ZERO, IVec2::ZERO));
        // The first frame starts every value at 0; ten more steps of 0.1 end them.
        assert_eq!(one_second_frame(&mut app), centre_only);
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .pending_land_fades,
            9
        );
        for _ in 0..9 {
            assert_eq!(one_second_frame(&mut app), centre_only);
        }
        // Ten additions of 0.1 in f32 pass 1.
        one_second_frame(&mut app);
        assert_eq!(one_second_frame(&mut app), full);
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .pending_land_fades,
            0
        );

        // A corner cell that arrives again fades without moving an edge.
        let corner = IVec2::new(1, 1);
        for entity in patches.remove(&corner).unwrap() {
            app.world_mut().despawn(entity);
        }
        one_second_frame(&mut app);
        ready_cell(&mut app, corner);
        assert_eq!(one_second_frame(&mut app), full);
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .pending_land_fades,
            1
        );

        // The east probe cell that arrives again moves the east edge in.
        let east = IVec2::X;
        for entity in patches.remove(&east).unwrap() {
            app.world_mut().despawn(entity);
        }
        one_second_frame(&mut app);
        ready_cell(&mut app, east);
        assert_eq!(
            one_second_frame(&mut app),
            Some((IVec2::splat(-1), IVec2::new(0, 1)))
        );
        for _ in 0..11 {
            one_second_frame(&mut app);
        }
        assert_eq!(one_second_frame(&mut app), full);
    }

    /// The first case on #1193, and the land-free probe cell: neither has a qualifying land
    /// quadrant, so the probe leaves its edge in place from the first frame (RF-S9-A7-2).
    #[test]
    fn a_probe_cell_without_a_qualifying_quadrant_leaves_its_edge_in_place() {
        let mut app = fading_grid_app();
        let worldspace_id = app.world().resource::<EngineConfig>().worldspace_id;
        let (hidden, land_free) = (IVec2::X, IVec2::NEG_X);
        for cell in grid_cells().filter(|cell| ![hidden, land_free].contains(cell)) {
            ready_cell(&mut app, cell);
        }
        // XCLC mask 0x0F: no near mesh, every quadrant hidden by the cell record.
        app.world_mut().spawn(HiddenTerrainQuadrants {
            grid: hidden,
            mask: 0x0F,
        });
        let root = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<StreamingWorld>()
            .set_resident_for_test(
                CellKey::Exterior {
                    worldspace_id,
                    grid_x: land_free.x,
                    grid_y: land_free.y,
                },
                root,
            );
        // North and south probe cells are new, so their edges are in; east and west are not.
        assert_eq!(
            one_second_frame(&mut app),
            Some((IVec2::new(-1, 0), IVec2::new(1, 0)))
        );
    }

    /// `bEnableLandFade=0`: no value ever holds an edge in.
    #[test]
    fn without_land_fade_the_whole_drawn_grid_is_lowered_at_once() {
        let mut app = fading_grid_app();
        app.world_mut()
            .resource_mut::<EngineConfig>()
            .lod_fade
            .land_fade_enabled = false;
        for cell in grid_cells() {
            ready_cell(&mut app, cell);
        }
        assert_eq!(
            one_second_frame(&mut app),
            Some((IVec2::splat(-1), IVec2::splat(1)))
        );
        assert_eq!(
            app.world()
                .resource::<StreamingMetrics>()
                .pending_land_fades,
            0
        );
    }

    fn instant_land() -> LodFadeSettings {
        LodFadeSettings {
            land_fade_enabled: false,
            ..default()
        }
    }
}

#[cfg(test)]
mod shadow_policy_tests {
    use super::*;
    use bevy::ecs::system::RunSystemOnce;

    /// Runs the loader's marking for `node` in a world.
    fn unshadow(world: &mut World, node: Entity) {
        world
            .run_system_once(
                move |children: Query<&Children>,
                      mesh_handles: Query<&Mesh3d>,
                      mut commands: Commands| {
                    unshadow_lod_primitives(node, &children, &mesh_handles, &mut commands);
                },
            )
            .unwrap();
    }

    fn unshadowed(world: &World, entity: Entity) -> bool {
        let entity = world.entity(entity);
        entity.contains::<NotShadowCaster>() && entity.contains::<NotShadowReceiver>()
    }

    /// `RF-SHADER-013` and `RF-SHADER-014`, in the real layout: a quadrant node with a coverage
    /// and a primitive child with the mesh. The child loses both shadows; the node and anything
    /// that is not a mesh child are not touched.
    #[test]
    fn the_lod_primitive_child_neither_receives_nor_casts() {
        let mut world = World::new();
        let node = world
            .spawn(TerrainCoverage {
                grid: IVec2::ZERO,
                quadrant: 0,
                tier: Some(LodTier::Tier8),
            })
            .id();
        let primitive = world.spawn((Mesh3d(Handle::default()), ChildOf(node))).id();
        let other_child = world.spawn(ChildOf(node)).id();
        // A mesh under a different node (a building, or near terrain) is not touched.
        let other_node = world.spawn_empty().id();
        let elsewhere = world
            .spawn((Mesh3d(Handle::default()), ChildOf(other_node)))
            .id();
        unshadow(&mut world, node);
        assert!(unshadowed(&world, primitive));
        assert!(!world.entity(other_child).contains::<NotShadowCaster>());
        assert!(!world.entity(node).contains::<NotShadowCaster>());
        assert!(!world.entity(elsewhere).contains::<NotShadowCaster>());
        assert!(!world.entity(elsewhere).contains::<NotShadowReceiver>());
    }

    /// A node without children is fine.
    #[test]
    fn a_node_without_children_is_a_no_op() {
        let mut world = World::new();
        let node = world.spawn_empty().id();
        unshadow(&mut world, node);
        assert!(!world.entity(node).contains::<NotShadowCaster>());
    }

    #[test]
    fn lod_water_visibility_respects_ini_flag_segment_filter_and_ignores_large_ref_grid() {
        let config = EngineConfig {
            stream_radius: 2,         // uGridsToLoad = 5 (offsets -2..=2 around camera)
            large_ref_grid_size: 101, // Rule 11: must have no effect on water segments
            ..Default::default()
        };
        let distances = config.lod_distances();
        let camera_pos = DVec2::new(2048.0, 2048.0); // cell (0, 0)
        let origin = IVec2::ZERO;

        // Pick a cell inside uGridsToLoad where tier 4 is active: (1, 0) is inside stream_radius 2
        // and inside the tier-4 block at (0, 0).
        let near_cell = IVec2::new(1, 0);
        assert_eq!(
            distances.terrain_tier(camera_pos, near_cell, origin),
            Some(LodTier::Tier4)
        );
        let seg_near = LodWaterSurface {
            tier: LodTier::Tier4,
            block_origin: IVec2::ZERO,
            segment_cell: Some(near_cell),
        };
        let mut attached = HashSet::new();
        let empty_held = HashSet::new();
        // Attached full-detail water inside uGridsToLoad hides that segment (RF-S9-A4-12).
        attached.insert(near_cell);
        assert!(!lod_water_visible(
            seg_near,
            true,
            &distances,
            camera_pos,
            origin,
            config.stream_radius,
            &attached,
            &empty_held,
        ));
        // Missing full-detail water keeps that segment visible (RF-S9-A4-12).
        attached.clear();
        assert!(lod_water_visible(
            seg_near,
            true,
            &distances,
            camera_pos,
            origin,
            config.stream_radius,
            &attached,
            &empty_held,
        ));
        // bUseWater=0 disables all LOD water (RF-S9-A4-4).
        assert!(!lod_water_visible(
            seg_near,
            false,
            &distances,
            camera_pos,
            origin,
            config.stream_radius,
            &attached,
            &empty_held,
        ));

        // Width-4 cell outside uGridsToLoad (e.g., (3, 0) where stream_radius is 2) stays visible
        // even if attached_water_cells contains it (and large_ref_grid_size = 101 is ignored).
        let outer_cell = IVec2::new(3, 0);
        attached.insert(outer_cell);
        let seg_outer = LodWaterSurface {
            tier: LodTier::Tier4,
            block_origin: IVec2::ZERO,
            segment_cell: Some(outer_cell),
        };
        assert!(lod_water_visible(
            seg_outer,
            true,
            &distances,
            camera_pos,
            origin,
            config.stream_radius,
            &attached,
            &empty_held,
        ));

        // Wider-tier (Tier8) whole-block water is culled only as a whole shape (RF-S9-A4-13):
        // find a Tier8 block that is currently active (not split).
        let tier8_origin = IVec2::new(16, 0);
        assert_eq!(
            distances.terrain_tier(camera_pos, tier8_origin, origin),
            Some(LodTier::Tier8)
        );
        attached.insert(tier8_origin);
        let whole_t8 = LodWaterSurface {
            tier: LodTier::Tier8,
            block_origin: tier8_origin,
            segment_cell: None,
        };
        assert!(lod_water_visible(
            whole_t8,
            true,
            &distances,
            camera_pos,
            origin,
            config.stream_radius,
            &attached,
            &empty_held,
        ));
        // A Tier8 block whose tier is split to Tier4 (e.g. (0, 0)) stays hidden as a whole shape.
        let split_t8 = LodWaterSurface {
            tier: LodTier::Tier8,
            block_origin: IVec2::ZERO,
            segment_cell: None,
        };
        assert!(!lod_water_visible(
            split_t8,
            true,
            &distances,
            camera_pos,
            origin,
            config.stream_radius,
            &attached,
            &empty_held,
        ));
    }

    #[test]
    fn collect_lod_water_nodes_discovers_segments_and_whole_blocks_and_reparents() {
        let mut world = World::new();
        world.init_resource::<EngineConfig>();
        world.init_resource::<Assets<WaterMaterial>>();
        world.init_resource::<LodStreaming>();

        let key = ChunkKey::new(60, LodTier::Tier4, shared::lod::ChunkAnchor::new(0, 0));
        let root = world.spawn(Transform::default()).id();
        let chunk_rot =
            Transform::from_rotation(Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2));
        let chunk_node = world
            .spawn((Name::new("chunk_4_0_0"), chunk_rot, ChildOf(root)))
            .id();
        let water_seg = world
            .spawn((
                Name::new("water_cell_1_2"),
                Transform::default(),
                ChildOf(chunk_node),
            ))
            .id();
        let water_prim = world
            .spawn((
                Mesh3d(Handle::default()),
                MeshMaterial3d::<StandardMaterial>(Handle::default()),
                ChildOf(water_seg),
            ))
            .id();
        let water_whole = world
            .spawn((
                Name::new("water_block"),
                Transform::default(),
                ChildOf(chunk_node),
            ))
            .id();

        world
            .run_system_once(
                move |children: Query<&Children>,
                      names: Query<&Name>,
                      mesh_handles: Query<&Mesh3d>,
                      mut water: LodWaterMaterials,
                      mut streaming: ResMut<LodStreaming>,
                      mut commands: Commands| {
                    collect_lod_water_nodes(
                        root,
                        key,
                        &children,
                        &names,
                        &mesh_handles,
                        &mut water,
                        &mut streaming,
                        &mut commands,
                    );
                },
            )
            .unwrap();

        let seg_surface = world.entity(water_seg).get::<LodWaterSurface>().unwrap();
        assert_eq!(
            *seg_surface,
            LodWaterSurface {
                tier: LodTier::Tier4,
                block_origin: IVec2::ZERO,
                segment_cell: Some(IVec2::new(1, 2)),
            }
        );
        assert_eq!(
            world.entity(water_seg).get::<ChildOf>().unwrap().parent(),
            root
        );
        assert_eq!(
            world.entity(water_seg).get::<Visibility>(),
            Some(&Visibility::Hidden)
        );
        assert!(
            world
                .entity(water_prim)
                .contains::<MeshMaterial3d<WaterMaterial>>()
        );
        assert!(
            !world
                .entity(water_prim)
                .contains::<MeshMaterial3d<StandardMaterial>>()
        );
        assert!(world.entity(water_prim).contains::<NotShadowCaster>());
        assert_eq!(
            world.entity(water_prim).get::<RenderLayers>(),
            Some(&RenderLayers::layer(WATER_LAYER))
        );
        let whole_surface = world.entity(water_whole).get::<LodWaterSurface>().unwrap();
        assert_eq!(whole_surface.segment_cell, None);
    }

    #[test]
    fn collect_lod_water_nodes_applies_nonzero_lod_origin_to_block_origin() {
        let mut world = World::new();
        world.init_resource::<EngineConfig>();
        world.init_resource::<Assets<WaterMaterial>>();
        let grid_origin = IVec2::new(-96, -96);
        let key = ChunkKey::new(60, LodTier::Tier8, shared::lod::ChunkAnchor::new(14, 12));
        let root = world.spawn(Transform::default()).id();
        let mut streaming = LodStreaming {
            grid_origin,
            ..Default::default()
        };
        streaming.chunks.insert(
            key,
            LodChunkStatus::Ready {
                root,
                origin: LodOrigin::new(-96, -96),
            },
        );
        world.insert_resource(streaming);

        let water_whole = world
            .spawn((
                Name::new("water_block"),
                Transform::default(),
                ChildOf(root),
            ))
            .id();

        world
            .run_system_once(
                move |children: Query<&Children>,
                      names: Query<&Name>,
                      mesh_handles: Query<&Mesh3d>,
                      mut water: LodWaterMaterials,
                      mut streaming: ResMut<LodStreaming>,
                      mut commands: Commands| {
                    collect_lod_water_nodes(
                        root,
                        key,
                        &children,
                        &names,
                        &mesh_handles,
                        &mut water,
                        &mut streaming,
                        &mut commands,
                    );
                },
            )
            .unwrap();

        let surface = *world.entity(water_whole).get::<LodWaterSurface>().unwrap();
        // Relative min_cell for Tier8 anchor (14, 12) is (112, 96); with origin (-96, -96),
        // world block_origin is (16, 0).
        assert_eq!(surface.block_origin, IVec2::new(16, 0));

        let config = EngineConfig::default();
        let distances = config.lod_distances();
        let camera_pos = DVec2::new(2048.0, 2048.0); // cell (0, 0)
        assert!(lod_water_visible(
            surface,
            true,
            &distances,
            camera_pos,
            grid_origin,
            config.stream_radius,
            &HashSet::new(),
            &HashSet::new(),
        ));
    }

    #[test]
    fn update_lod_water_visibility_caps_to_tier16_when_level32_absent() {
        let mut app = App::new();
        app.insert_resource(EngineConfig::default())
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(LodStreaming {
                level32_present: false,
                ..default()
            })
            .add_systems(Update, update_lod_water_visibility);
        let world = app.world_mut();
        world.spawn((StreamingCamera, Transform::from_xyz(2048.0, 0.0, -2048.0)));
        let water_t16 = world
            .spawn((
                LodWaterSurface {
                    tier: LodTier::Tier16,
                    block_origin: IVec2::new(80, 0),
                    segment_cell: None,
                },
                Visibility::Hidden,
            ))
            .id();

        app.update();
        assert_eq!(
            app.world().get::<Visibility>(water_t16),
            Some(&Visibility::Inherited)
        );
    }

    #[test]
    fn update_lod_water_visibility_suppresses_segment_only_when_near_water_is_ready() {
        let mut app = App::new();
        app.insert_resource(EngineConfig::default())
            .insert_resource(RenderOrigin(IVec2::ZERO))
            .insert_resource(LodStreaming::default())
            .add_systems(Update, update_lod_water_visibility);

        let near_cell = IVec2::new(1, 0);
        let snapshot = crate::world::cache::TerrainSnapshot {
            cell_id: 1,
            width: 33,
            height: 33,
            heights: vec![0.0; 33 * 33],
            normals: Vec::new(),
            vertex_colors: Vec::new(),
            layers: Vec::new(),
            water_height: Some(0.0),
            water_type_form_id: None,
            land_hide_flags: 0,
        };
        let body = FlatWaterBody::from_terrain(
            CellKey::Exterior {
                worldspace_id: 60,
                grid_x: near_cell.x,
                grid_y: near_cell.y,
            },
            &snapshot,
        )
        .unwrap();

        let world = app.world_mut();
        world.spawn((StreamingCamera, Transform::from_xyz(2048.0, 0.0, -2048.0)));
        let seg = world
            .spawn((
                LodWaterSurface {
                    tier: LodTier::Tier4,
                    block_origin: IVec2::ZERO,
                    segment_cell: Some(near_cell),
                },
                Visibility::Hidden,
            ))
            .id();
        let near_water = world
            .spawn((
                WaterSurface,
                body,
                Visibility::Hidden,
                super::super::PendingWaterProfile {
                    cell_id: 1,
                    flow_normal: None,
                    flow: None,
                    flow_neighbours: [None, None, None],
                    noise: Vec::new(),
                },
            ))
            .id();

        // Pending near water keeps the LOD fallback visible.
        app.update();
        assert_eq!(
            app.world().get::<Visibility>(seg),
            Some(&Visibility::Inherited)
        );

        // Failed near water (pending removed, still Hidden) keeps the LOD fallback visible.
        app.world_mut()
            .entity_mut(near_water)
            .remove::<super::super::PendingWaterProfile>();
        app.update();
        assert_eq!(
            app.world().get::<Visibility>(seg),
            Some(&Visibility::Inherited)
        );

        // Ready near water (Visibility::Inherited, no PendingWaterProfile) suppresses the LOD segment.
        app.world_mut()
            .entity_mut(near_water)
            .insert(Visibility::Inherited);
        app.update();
        assert_eq!(
            app.world().get::<Visibility>(seg),
            Some(&Visibility::Hidden)
        );
    }
}
