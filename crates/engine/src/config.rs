use crate::{
    color_pipeline::{SCENE_GRADE_VALUES, SceneGradeMode, SceneVisualPreset},
    skyrim_ini::SkyrimIni,
    tone_mapping::SceneToneMapMode,
    visual_profile::{VISUAL_PROFILE_VALUES, VisualProfile},
    world::components::CELL_SIZE,
    world::imagespace::{ImageSpaceSelection, ImageSpaceSlot},
};
use bevy::{
    math::{DVec2, Vec3},
    prelude::{IVec2, Msaa, Resource},
};
use shared::lod::LodTier;
use std::{fmt, path::PathBuf, sync::Arc};

/// Most IO threads `--io-threads` accepts; `0` still asks for the automatic size. Each thread
/// reserves 128 MiB of address space (`app::IO_TASK_STACK_BYTES`), so an unbounded count could
/// exhaust it and make Bevy panic spawning threads. 64 is well past the 4 the automatic size
/// uses and the 8 that were measured.
pub(crate) const MAX_IO_THREADS: usize = 64;

/// What `--io-threads` takes, with [`MAX_IO_THREADS`] spelled out; a test holds the two equal.
const IO_THREADS_EXPECTED: &str = "a thread count from 0 to 64";

/// Skyrim's `[TerrainManager]` LOD distances, in Creation units.
///
/// Retail uses two rules (RF-LOD-003, RF-LOD-004). Terrain (`.btr`) hands a block over to its four
/// children when the block's box distance is under `fSplitDistanceMult` x level x 2,048 x sqrt(2)
/// ([`Self::terrain_split_distance`]). Objects (`.bto`) use `fBlockLevel0Distance` and
/// `fBlockLevel1Distance`, scaled by the worldspace NAMA value, and drop beyond
/// `fBlockMaximumDistance`.
///
/// What each key does today: `fSplitDistanceMult` and `fBlockMaximumDistance` drive terrain (the
/// split rule, and the view reach as an engineering guard, see
/// [`Self::terrain_within_view_reach`]). `fBlockLevel0Distance` and `fBlockLevel1Distance` drive
/// the object LOD rule ([`Self::object_tier`]). `fTreeLoadDistance` is parsed and kept until tree LOD draws
/// (#736, #901).
///
/// The defaults are the Ultra preset (#949). `--ini` reads these from a `SkyrimPrefs.ini`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TerrainLodDistances {
    /// `fBlockLevel0Distance`: object LOD, level 8 hands over to level 4.
    pub block_level0_distance: f32,
    /// `fBlockLevel1Distance`: object LOD, level 16 hands over to level 8.
    pub block_level1_distance: f32,
    /// `fBlockMaximumDistance`: object LOD drops beyond it (RF-LOD-004). Retail terrain selection
    /// has no such cut (RF-S9-A3-8, unreviewed transfer). Mudcrab keeps it, times
    /// `fSplitDistanceMult`, as the terrain view reach (engineering guard, see
    /// [`Self::terrain_within_view_reach`]).
    pub block_maximum_distance: f32,
    /// `fSplitDistanceMult`: the terrain split multiplier (RF-LOD-003).
    pub split_distance_mult: f32,
    /// `fTreeLoadDistance`: tree LOD (`.btt`) loads within this distance. No consumer until tree
    /// LOD draws (#736, #901).
    pub tree_load_distance: f32,
    /// The widest terrain tier the walk may draw. Not an INI key: it is
    /// [`LodTier::Tier32`], or [`LodTier::Tier16`] while no level-32 block of the pack is known
    /// ([`Self::without_level32`]).
    pub widest_terrain_tier: LodTier,
    /// Not an INI key of its own: the radius of the `uGridsToLoad` square in cells around the
    /// camera's cell, which forces the terrain split. `None` without full-detail streaming.
    pub near_grid_radius: Option<i32>,
}

impl TerrainLodDistances {
    /// `[TerrainManager] fBlockLevel0Distance` in `Ultra.ini` line 39 (#949).
    pub const ULTRA_BLOCK_LEVEL0_DISTANCE: f32 = 60_000.0;
    /// `[TerrainManager] fBlockLevel1Distance` in `Ultra.ini` line 40 (#949).
    pub const ULTRA_BLOCK_LEVEL1_DISTANCE: f32 = 90_000.0;
    /// `[TerrainManager] fBlockMaximumDistance` in `Ultra.ini` line 41 (#949).
    pub const ULTRA_BLOCK_MAXIMUM_DISTANCE: f32 = 250_000.0;
    /// `[TerrainManager] fSplitDistanceMult` in `Ultra.ini` line 42 (#949).
    pub const ULTRA_SPLIT_DISTANCE_MULT: f32 = 1.5;
    /// `[TerrainManager] fTreeLoadDistance` in `Ultra.ini` line 38 (#949).
    pub const ULTRA_TREE_LOAD_DISTANCE: f32 = 75_000.0;
}

#[cfg(test)]
impl TerrainLodDistances {
    /// The High preset's `[TerrainManager]` values, the default before #949. Tests that pin the
    /// rule at 35,000 / 70,000 / 250,000 use it so they do not move with the default preset.
    pub(crate) fn high_preset() -> Self {
        Self {
            block_level0_distance: 35_000.0,
            block_level1_distance: 70_000.0,
            block_maximum_distance: 250_000.0,
            split_distance_mult: 1.5,
            tree_load_distance: 75_000.0,
            widest_terrain_tier: LodTier::Tier32,
            near_grid_radius: None,
        }
    }
}

impl Default for TerrainLodDistances {
    /// The Ultra preset's `[TerrainManager]` values, from `Ultra.ini` (#949). The High preset
    /// (35,000 / 70,000 / 250,000 / 1.5 / 75,000) was the previous default (RF-LOD-002).
    fn default() -> Self {
        Self {
            block_level0_distance: Self::ULTRA_BLOCK_LEVEL0_DISTANCE,
            block_level1_distance: Self::ULTRA_BLOCK_LEVEL1_DISTANCE,
            block_maximum_distance: Self::ULTRA_BLOCK_MAXIMUM_DISTANCE,
            split_distance_mult: Self::ULTRA_SPLIT_DISTANCE_MULT,
            tree_load_distance: Self::ULTRA_TREE_LOAD_DISTANCE,
            widest_terrain_tier: LodTier::Tier32,
            near_grid_radius: None,
        }
    }
}

/// Skyrim's LOD fade settings that have no consumer yet: object, actor and item fade-out
/// multipliers (`[LOD]`) and the mesh LOD fade distances (`[Display]`).
///
/// The object, actor, item and mesh defaults are the Ultra preset (#949), read from `Ultra.ini`.
/// Nothing reads those values until object LOD fade (#716) and mesh LOD (no issue yet) exist; the
/// engine parses and keeps them so `--ini` can override them and so a later change starts from the
/// cited default. The two land fade values drive the LOD land lowering rectangle (RF-S9-A7-3).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LodFadeSettings {
    /// `[Display] bEnableLandFade`.
    pub land_fade_enabled: bool,
    /// `[LOD] fFadeInTime`, in seconds.
    pub land_fade_in_time: f32,
    /// `[LOD] fLODFadeOutMultObjects`.
    pub fade_out_mult_objects: f32,
    /// `[LOD] fLODFadeOutMultActors`.
    pub fade_out_mult_actors: f32,
    /// `[LOD] fLODFadeOutMultItems`.
    pub fade_out_mult_items: f32,
    /// `[Display] fMeshLODLevel1FadeDist`.
    pub mesh_lod_level1_fade_distance: f32,
    /// `[Display] fMeshLODLevel2FadeDist`.
    pub mesh_lod_level2_fade_distance: f32,
}

impl LodFadeSettings {
    /// The land fade value of a cell whose near land has just arrived: 0 with the fade on
    /// (RF-S9-A7-3, unreviewed transfer). STAND-IN(#1224): the value with the fade off is not
    /// known, so such a cell starts at 1.
    pub fn land_fade_start(&self) -> f32 {
        if self.land_fade_enabled { 0.0 } else { 1.0 }
    }

    /// One step of a land fade value: it adds `min(frame time / fFadeInTime, 0.1)`, up to 1
    /// (RF-S9-A7-3, unreviewed transfer).
    pub fn advance_land_fade(&self, value: f32, frame_seconds: f32) -> f32 {
        (value + (frame_seconds / self.land_fade_in_time).min(0.1)).min(1.0)
    }

    /// Whether a cell with this fade value still holds its rectangle edge in. A cell with no value
    /// yet has just arrived.
    pub fn land_still_fading(&self, value: Option<f32>) -> bool {
        value.unwrap_or_else(|| self.land_fade_start()) < 1.0
    }
}

impl Default for LodFadeSettings {
    /// `Ultra.ini` `[LOD]` lines 32-34 and `[Display]` lines 17-18 (#949). The compiled defaults
    /// are 5 / 6 / 3 and 9999999 / 9999999 (community dump, unverified for 1.7.104).
    ///
    /// No preset sets the two land fade values, so these are the compiled ones (RF-S9-A2-11,
    /// unreviewed transfer). The value in effect in retail play is unverified; `--ini` overrides
    /// them.
    fn default() -> Self {
        Self {
            land_fade_enabled: true,
            land_fade_in_time: 1.2,
            fade_out_mult_objects: 30.0,
            fade_out_mult_actors: 15.0,
            fade_out_mult_items: 10.0,
            mesh_lod_level1_fade_distance: 999_999.0,
            mesh_lod_level2_fade_distance: 999_999.0,
        }
    }
}

/// `[General] uLargeRefLODGridSize` in `Ultra.ini` line 2 (#949): the side, in cells, of the square around
/// the camera whose large references promote to full models. The compiled default is 9 (community
/// dump, unverified for 1.7.104); the presets use 5, 7, 9 and 11.
pub const ULTRA_LARGE_REF_LOD_GRID_SIZE: i32 = 11;

/// Retail `fLODLandDropAmount:LOD` (`230.0`): base model-space Z drop subtracted in the LOD land
/// vertex shader before the model-to-world transform (static retail findings:
/// `terrain-lod-shading-retail-facts.md` G07, `terrain-block-edges-retail-facts.md` G01/G03).
/// Retail `.btr` land shapes carry local `scale = width` (4, 8, or 16 cells), whereas Mudcrab's
/// converter pre-scales chunk meshes to world units with runtime `Transform` scale `1.0`. The
/// engine passes this value and the tier width (`tier.side_cells()`) to the material as separate
/// fields (`flags.y`, `flags.z`). The vertex shader multiplies them once (`920.0`, `1840.0`,
/// `3680.0`), so a caller must not apply the width itself.
pub const LOD_LAND_DROP_AMOUNT: f32 = 230.0;

/// The block levels the terrain rule tests, coarse to fine, with the tier that draws when a block
/// of that level is not split. Wider tree nodes only organise the tree and always split, so the
/// walk starts at level 32 (RF-S9-A3-2, unreviewed transfer).
const TERRAIN_LEVELS: [(i32, LodTier); 3] = [
    (32, LodTier::Tier32),
    (16, LodTier::Tier16),
    (8, LodTier::Tier8),
];

/// One block of the terrain tree: `level` cells on a side, `index` blocks from the worldspace LOD
/// origin on each axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerrainBlock {
    level: i32,
    index: IVec2,
}

impl TerrainBlock {
    /// The block that a terrain chunk of `tier` at `anchor` covers.
    pub fn of_chunk(tier: LodTier, anchor: IVec2) -> Self {
        Self {
            level: tier.side_cells(),
            index: anchor,
        }
    }

    /// The aligned block of `level` cells that holds `cell`.
    pub fn containing(cell: IVec2, origin: IVec2, level: i32) -> Self {
        let level = level.max(1);
        // f64 holds every i32 cell coordinate exactly, so extreme cells cannot overflow.
        let index = ((cell.as_dvec2() - origin.as_dvec2()) / f64::from(level)).floor();
        Self {
            level,
            index: index.as_ivec2(),
        }
    }

    /// Blocks from the worldspace LOD origin on each axis.
    pub(crate) fn index(self) -> IVec2 {
        self.index
    }

    /// The cell side of the block.
    pub(crate) fn level(self) -> i32 {
        self.level
    }

    /// The block of the next wider tier that holds this block, or `None` for the widest block.
    pub(crate) fn parent(self) -> Option<Self> {
        let tier = LodTier::from_side_cells(self.level)?.coarser()?;
        Some(Self::of_chunk(tier, self.index.div_euclid(IVec2::splat(2))))
    }

    /// The lowest cell of the block, for a LOD grid that starts at `origin`.
    pub(crate) fn min_cell(self, origin: IVec2) -> IVec2 {
        origin + self.index * self.level
    }

    /// The planar distance in Creation units from `camera` to this block's box; zero inside it.
    fn distance(self, camera: DVec2, origin: IVec2) -> f32 {
        let cell_size = f64::from(CELL_SIZE);
        let level = f64::from(self.level);
        let min = (origin.as_dvec2() + self.index.as_dvec2() * level) * cell_size;
        let max = min + DVec2::splat(level * cell_size);
        (min - camera).max(camera - max).max(DVec2::ZERO).length() as f32
    }
}

impl TerrainLodDistances {
    /// RF-LOD-003: a terrain block of `level` cells is replaced by its four children while the
    /// distance to its box is under `fSplitDistanceMult` x level x 2,048 x sqrt(2) units. That
    /// is the multiplier times the block's own half-diagonal: a block of `level` cells has a side
    /// of `level` x 4,096 units, so its half-diagonal is `level` x 2,048 x sqrt(2).
    pub fn terrain_split_distance(&self, level: i32) -> f32 {
        (f64::from(self.split_distance_mult)
            * f64::from(level)
            * f64::from(CELL_SIZE / 2.0)
            * std::f64::consts::SQRT_2) as f32
    }

    /// RF-LOD-001: the planar distance (Z ignored) from the continuous camera position in Creation
    /// world XY units to the box of the aligned `level`-cell block that holds `cell`; zero inside
    /// the box. Blocks start at the worldspace LOD origin (RF-LOD-001, block coordinate formula).
    pub fn terrain_block_distance(camera: DVec2, cell: IVec2, origin: IVec2, level: i32) -> f32 {
        TerrainBlock::containing(cell, origin, level).distance(camera, origin)
    }

    /// These distances for a pack in which no level-32 block is known: tier 16 is the widest.
    pub fn without_level32(self) -> Self {
        Self {
            widest_terrain_tier: LodTier::Tier16,
            ..self
        }
    }

    /// The ordered terrain split test of a block wider than the minimum width (RF-S9-A3-3,
    /// unreviewed transfer): a block that touches the `uGridsToLoad` square splits, and any other
    /// block splits while its box distance is strictly under its split distance. The map-mode
    /// override of the same row is not drawn by Mudcrab.
    pub fn terrain_block_splits(&self, camera: DVec2, origin: IVec2, block: TerrainBlock) -> bool {
        self.touches_near_grid(camera, origin, block)
            || block.distance(camera, origin) < self.terrain_split_distance(block.level)
    }

    /// Whether the block's rectangle overlaps or touches the whole `uGridsToLoad` square around
    /// the camera's cell (RF-S9-A3-5, unreviewed transfer).
    fn touches_near_grid(&self, camera: DVec2, origin: IVec2, block: TerrainBlock) -> bool {
        let Some(radius) = self.near_grid_radius else {
            return false;
        };
        let camera_cell = (camera / f64::from(CELL_SIZE)).floor();
        let grid_min = camera_cell - DVec2::splat(f64::from(radius));
        let grid_max = camera_cell + DVec2::splat(f64::from(radius) + 1.0);
        let level = f64::from(block.level);
        let min = origin.as_dvec2() + block.index.as_dvec2() * level;
        let max = min + DVec2::splat(level);
        min.x <= grid_max.x && max.x >= grid_min.x && min.y <= grid_max.y && max.y >= grid_min.y
    }

    /// Whether terrain LOD draws `cell` at all: its box is nearer than `fBlockMaximumDistance` x
    /// `fSplitDistanceMult` from the centre of the camera's cell. The answer changes only when the
    /// camera enters another cell.
    ///
    /// STAND-IN(#1232): Mudcrab bounds the visible reach with this distance. Retail terrain
    /// selection reads no maximum distance (RF-S9-A3-8, unreviewed transfer) and its projection
    /// limits the view, which Mudcrab does not apply yet.
    pub fn terrain_within_view_reach(&self, camera: DVec2, cell: IVec2) -> bool {
        let cell_size = f64::from(CELL_SIZE);
        let centre = ((camera / cell_size).floor() + DVec2::splat(0.5)) * cell_size;
        let outer = f64::from(self.block_maximum_distance) * f64::from(self.split_distance_mult);
        f64::from(Self::terrain_block_distance(centre, cell, IVec2::ZERO, 1)) < outer
    }

    /// The tier retail's terrain rule draws for `cell`, or `None` beyond the view reach
    /// ([`Self::terrain_within_view_reach`]).
    ///
    /// Retail walks the block tree from level 32 down (RF-LOD-003, RF-LOD-011): a block draws its
    /// own mesh unless its box distance is under its split distance, then its four children are
    /// tested. A block of level 16 that is not split draws tier 16. A block of level 8 that is
    /// not split draws tier 8. Otherwise tier 4 draws. The edges are block-aligned steps, not
    /// circles, so where a tier ends depends on where the camera sits in its block.
    ///
    /// STAND-IN(#1231): the cell visibility bitset of retail (RF-S9-A3-6, unreviewed transfer)
    /// is not read, so every block is permitted.
    pub fn terrain_tier(&self, camera: DVec2, cell: IVec2, origin: IVec2) -> Option<LodTier> {
        self.terrain_within_view_reach(camera, cell).then(|| {
            self.terrain_tier_walk(cell, origin, |block| {
                self.terrain_block_splits(camera, origin, block)
            })
        })
    }

    /// Walks the block tree for `cell`. `splits` answers each split test that the walk reaches.
    pub fn terrain_tier_walk(
        &self,
        cell: IVec2,
        origin: IVec2,
        mut splits: impl FnMut(TerrainBlock) -> bool,
    ) -> LodTier {
        let levels = TERRAIN_LEVELS
            .into_iter()
            .filter(|(_, tier)| *tier <= self.widest_terrain_tier);
        for (level, tier) in levels {
            if !splits(TerrainBlock::containing(cell, origin, level)) {
                return tier;
            }
        }
        LodTier::Tier4
    }

    /// The object LOD (`.bto`) tier retail draws for `cell`, or `None` when the block is dropped
    /// (RF-LOD-004, RF-LOD-005 in `registry.md`; the verified REA report).
    ///
    /// Retail walks the block tree from level 32, and at every node it visits it first applies the
    /// outer gate: a node whose box distance is at or beyond `fBlockMaximumDistance` releases its
    /// data, and `nama` does not scale that gate. A node that passes then splits into its four
    /// children while its box distance is under its split distance: level 32 always splits (it
    /// holds no object mesh), level 16 under `fBlockLevel1Distance` x sqrt(`nama`) and level 8
    /// under `fBlockLevel0Distance` x sqrt(`nama`) (retail compares the squared distance with the
    /// squared setting times `nama`). Level 4 never splits. A child is checked only after its
    /// parent splits, so the gate is applied to the level-16 block, to its level-8 child and to the
    /// level-4 block in turn. `nama` is the worldspace multiplier: 1.0 for Tamriel, 0.25 for
    /// Whiterun, Markarth, Windhelm and Alftand. With a large `nama` a split distance can exceed
    /// the outer gate, which is why the gate must be checked for each visited block.
    ///
    /// Terrain uses a different rule ([`Self::terrain_tier`]); the two share only the block box.
    /// `camera` is the continuous position in Creation world XY units. When `large_ref_grid_size`
    /// is `Some(n)` (`n > 0`), retail flag `0x8000` (RF-LOD-006) forces any visited level-16 or
    /// level-8 block whose closed cell-edge rectangle `[min, min + level]` overlaps
    /// `[camera_cell - floor(n / 2), + n]` on both axes (including boundary contact) to split
    /// toward level 4 whenever it passes the `fBlockMaximumDistance` gate; `None` disables the
    /// override (when exterior streaming is off or `uLargeRefLODGridSize <= 0`).
    pub fn object_tier(
        &self,
        camera: DVec2,
        cell: DVec2,
        origin: IVec2,
        nama: f32,
        large_ref_grid_size: Option<i32>,
    ) -> Option<LodTier> {
        let scale = f64::from(nama.max(0.0));
        let split_squared = |distance: f32| f64::from(distance).powi(2) * scale;
        let maximum_squared = f64::from(self.block_maximum_distance).powi(2);
        let grid_origin = origin.as_dvec2();
        let cell_size = f64::from(CELL_SIZE);
        let camera_cell = (camera / cell_size).floor();
        let large_ref_bounds =
            large_ref_grid_size
                .filter(|grid_size| *grid_size > 0)
                .map(|grid_size| {
                    let half = f64::from(grid_size.div_euclid(2));
                    let width = f64::from(grid_size);
                    let sq_min = camera_cell - DVec2::splat(half);
                    (sq_min, sq_min + DVec2::splat(width))
                });
        let block_min_cell =
            |level: f64| grid_origin + ((cell - grid_origin) / level).floor() * level;
        let touches_large_ref = |min_cell: DVec2, level: f64| {
            let Some((sq_min, sq_max)) = large_ref_bounds else {
                return false;
            };
            let max_cell = min_cell + DVec2::splat(level);
            min_cell.x <= sq_max.x
                && max_cell.x >= sq_min.x
                && min_cell.y <= sq_max.y
                && max_cell.y >= sq_min.y
        };
        let distance_squared = |min_cell: DVec2, level: f64| {
            let min = min_cell * cell_size;
            let max = min + DVec2::splat(level * cell_size);
            (min - camera)
                .max(camera - max)
                .max(DVec2::ZERO)
                .length_squared()
        };
        for (level, tier, split) in [
            (16, LodTier::Tier16, self.block_level1_distance),
            (8, LodTier::Tier8, self.block_level0_distance),
        ] {
            let level = f64::from(level);
            let min_cell = block_min_cell(level);
            let distance = distance_squared(min_cell, level);
            if distance >= maximum_squared {
                return None;
            }
            if distance >= split_squared(split) && !touches_large_ref(min_cell, level) {
                return Some(tier);
            }
        }
        (distance_squared(block_min_cell(4.0), 4.0) < maximum_squared).then_some(LodTier::Tier4)
    }

    /// Squared planar distance in Creation units between `camera` and the `level`-cell block
    /// containing `cell` anchored at `origin`.
    pub fn block_distance_squared(camera: DVec2, cell: DVec2, origin: IVec2, level: i32) -> f64 {
        let grid_origin = origin.as_dvec2();
        let cell_size = f64::from(CELL_SIZE);
        let level = f64::from(level);
        let min = (grid_origin + ((cell - grid_origin) / level).floor() * level) * cell_size;
        let max = min + DVec2::splat(level * cell_size);
        (min - camera)
            .max(camera - max)
            .max(DVec2::ZERO)
            .length_squared()
    }

    pub fn tree_load_distance(&self) -> f32 {
        self.tree_load_distance
    }

    /// Whether the 4-cell DistantTree block covering `cell` is inside `fTreeLoadDistance`
    /// (strict `dist_sq < tree_load_distance^2`).
    pub fn tree_chunk_wanted(&self, camera: DVec2, cell: DVec2, origin: IVec2) -> bool {
        if !self.tree_load_distance.is_finite() || self.tree_load_distance <= 0.0 {
            return false;
        }
        let max_sq = f64::from(self.tree_load_distance).powi(2);
        Self::block_distance_squared(camera, cell, origin, LodTier::Tier4.side_cells()) < max_sq
    }

    /// The Chebyshev cell radius around the camera's cell within which `tier` chunks can be
    /// drawn, used to query, keep and drop chunks. A tier draws where its parent block splits, so
    /// it reaches the parent split distance plus the parent's cells, and further where the
    /// `uGridsToLoad` square forces that split. The widest tier reaches the view reach of
    /// [`Self::terrain_within_view_reach`], and so does a tier whose parent tier is not drawn.
    pub fn reach_cells(&self, tier: LodTier) -> i32 {
        let cells = |units: f64| (units / f64::from(CELL_SIZE)).ceil() as i32;
        // A cell `n` cells away has its box `n - 0.5` cells from the camera cell's centre, so it
        // is inside the view reach while `n < outer / cell + 0.5`.
        let view = ((f64::from(self.block_maximum_distance) * f64::from(self.split_distance_mult)
            / f64::from(CELL_SIZE)
            + 0.5)
            .ceil()
            - 1.0) as i32;
        let below = |parent: i32| {
            let split =
                cells(f64::from(self.terrain_split_distance(parent))).saturating_add(parent);
            let forced = self
                .near_grid_radius
                .map_or(0, |radius| radius.saturating_add(1).saturating_add(parent));
            split.max(forced)
        };
        match tier {
            LodTier::Tier4 => below(8),
            LodTier::Tier8 => below(16),
            // Level 16 reaches the view even where level 32 is the widest tier. A cell whose
            // level-32 block cannot draw (missing, failed or not ready) has no other surface, so
            // its level-16 chunk must be queried and kept there. That also keeps the reach of main.
            LodTier::Tier16 | LodTier::Tier32 => view,
        }
    }

    /// The farthest reach of any tier.
    pub fn max_reach_cells(&self) -> i32 {
        LodTier::ALL
            .map(|tier| self.reach_cells(tier))
            .into_iter()
            .max()
            .unwrap_or(0)
    }
}

mod grass_ini;

#[cfg(test)]
mod skyrim_ini_grass_tests;

/// Where the water surface reads the depth of the bed behind it (`--water-depth`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WaterDepthSource {
    /// Snapshot the main opaque pass depth before the transparent pass draws water.
    #[default]
    Snapshot,
    /// Draw water as its deep colour at its ANAM opacity, as if no depth were available.
    Constant,
}

/// Default exterior worldspace form id (Tamriel).
pub const DEFAULT_WORLDSPACE_ID: u32 = 0x3c;

#[derive(Debug, Clone, Resource)]
pub struct EngineConfig {
    /// Optional local appearance settings; CLI overrides MUDCRAB_GRASS_TUNING.
    pub grass_tuning: Option<PathBuf>,
    /// Print effective grass settings as JSON and exit before creating the app.
    pub grass_tuning_info: bool,
    /// Launch setting ownership, including accepted INI values and automatic grass coverage.
    pub settings_overrides: Vec<String>,
    pub assets_dir: PathBuf,
    /// Explicit local report destination. `None` uses the per-user application-data directory.
    pub bug_report_dir: Option<PathBuf>,
    pub worldspace_id: u32,
    pub start_grid: (i32, i32),
    pub stream_radius: i32,
    pub unload_radius: i32,
    /// Terrain radii before optional grass coverage, restored if its startup cache is unavailable.
    pub grass_terrain_radii: Option<(i32, i32)>,
    /// Upper bound for sun-shadow cascades from `[Display] fShadowDistance`, in Creation units.
    /// The default is [`ULTRA_SUN_SHADOW_DISTANCE`]. `None` (code only) fits the range to the
    /// drawn grid.
    pub sun_shadow_distance_limit: Option<f32>,
    /// Sun shadow map edge in texels from `[Display] iShadowMapResolution`. The default is
    /// [`ULTRA_SUN_SHADOW_MAP_SIZE`]. It must be one of [`crate::settings::SHADOW_SIZES`].
    pub sun_shadow_map_size: usize,
    /// Sun shadow cascade count from `[Display] iNumSplits`, 1 to 4. The default is
    /// [`RETAIL_SUN_SHADOW_CASCADES`].
    pub sun_shadow_cascades: usize,
    /// `[Display] fFirstSliceDistance`, in Creation units. The default is
    /// [`RETAIL_FIRST_SLICE_DISTANCE`]. It is an input to the cascade split, not the first cascade's
    /// end: see `app::retail_cascade_bounds` (skyrim_decomp PR 806, section 2).
    pub sun_first_slice_distance: f32,
    /// Whether terrain casts sun shadows: `[Display] bDrawLandShadows`. The default is retail's
    /// [`RETAIL_DRAW_LAND_SHADOWS`] (off). Terrain receives shadows either way. In retail the
    /// setting affects near land only; until a later change limits it, it also affects LOD land here.
    /// See <https://github.com/Mudcrab-Team/skyrim_decomp/blob/main/findings/sun-shadows-retail-facts.md#4-object-and-terrain-lod>.
    pub land_shadows: bool,
    /// Optional sun bearing clockwise from north and elevation above the horizon, in degrees.
    pub sun_position: Option<(f32, f32)>,
    /// Initial game hour; deterministic captures freeze at this hour. The default is the retail
    /// `GameHour` global (8.0 in the pack data). A capture that needs another hour, such as noon
    /// for the native Riverwood comparison, passes `--game-hour` explicitly.
    pub game_hour: f64,
    /// `--weather <EditorID or hex FormID>`: force one `WTHR` record for the exterior sky, fog,
    /// near and terrain lighting, image space, and object/tree LOD lighting. `None` uses the
    /// default exterior weather (`SkyrimClear`).
    pub weather: Option<String>,
    /// Game seconds per real second during ordinary play; zero freezes the clock. The default 20
    /// is the retail `TimeScale` (GLOB record, form id 0x3A, editor id `TimeScale`): 20.0 in the pack.
    pub timescale: f64,
    /// Explicit `[Sky]` overrides in `sun::SUN_KEYS` order; absent keys retain winning GMST values.
    pub sun_settings_overrides: [Option<f32>; 5],
    pub terrain_lod: TerrainLodDistances,
    /// Object, actor and item LOD fade-out multipliers and the mesh LOD fade distances (#949).
    pub lod_fade: LodFadeSettings,
    /// `[General] uLargeRefLODGridSize`: an odd side in cells (#949).
    pub large_ref_grid_size: i32,
    pub max_cell_commits_per_frame: usize,
    pub max_commit_micros_per_frame: u64,
    /// Cells outside the unload radius a frame may despawn. `0` despawns every one at once, which
    /// is the unbudgeted behaviour unloading used to have.
    pub max_cell_unloads_per_frame: usize,
    /// Converted models a frame may hand to Bevy's scene spawner. `0` arms every model whose asset
    /// is loaded, which is the unbudgeted behaviour a single spawn batch used to have.
    pub max_model_spawns_per_frame: usize,
    /// Camera and bounds based queue ordering. Off preserves fixed FIFO activation.
    pub prioritize_streaming: bool,
    /// Outstanding unique Scene(0) jobs, including recursive CPU dependencies.
    /// Zero retains unlimited admission; this count does not bound memory bytes.
    pub max_scene_loads: usize,
    /// Opt-in startup, walking and recovery budgets. Also enables spatial priority.
    pub adaptive_streaming: bool,
    /// Downstream queue high watermark; zero disables it outside adaptive mode.
    pub max_streaming_backlog: usize,
    /// Estimated streaming allocation allowance. Zero disables memory admission
    /// outside adaptive mode, which otherwise uses a finite automatic allowance.
    pub streaming_memory_mib: usize,
    /// Override for converter-generated streaming cost metadata.
    pub streaming_costs: Option<PathBuf>,
    /// Free system memory reserved for the rest of the process and other apps.
    pub streaming_headroom_mib: usize,
    /// Controller frame target. Benchmark acceptance keeps its separate thresholds.
    pub streaming_frame_ms: f64,
    /// Threads in the asset IO pool. `0` sizes it to the machine: two-thirds of the hardware
    /// threads while leaving at least two cores for main and render, clamped to `1..=16`. A
    /// nonzero count must be at most `MAX_IO_THREADS`; a larger one is refused like a malformed
    /// number.
    pub io_threads: usize,
    /// MiB of newly loaded render assets (meshes, textures) the renderer may
    /// prepare per frame. `0` prepares every asset the frame extracted.
    pub max_upload_mib_per_frame: usize,
    /// Requested grass defaults on; startup requires a valid pack cache before rendering.
    /// Automated baselines should explicitly pin their grass state.
    pub grass: bool,
    /// Retain the requested preference when an explicit terrain limit disables this session.
    pub grass_disabled_by_terrain: bool,
    /// Radius in exterior cells, clamped below the terrain stream radius.
    pub grass_radius: i32,
    /// Species batches admitted to the renderer each frame. Zero is unlimited.
    pub grass_uploads_per_frame: usize,
    pub grass_density_multiplier: f32,
    /// Creation units between candidate slots (Skyrim's iMinGrassSize analogue).
    pub grass_min_spacing: f32,
    /// Creation units at which prefix density thinning starts and reaches zero.
    pub grass_fade_start: f32,
    pub grass_fade_end: f32,
    /// Generated CPU instance pool budget, including resident and recently used cells.
    pub grass_cache_mib: usize,
    /// Maximum resolved species admitted per texture in authored GNAM order.
    pub grass_max_types_per_texture: usize,
    /// Minimum painted texture contribution, in 0..=1.
    pub grass_texture_threshold: f32,
    pub grass_enable_fade: bool,
    /// Imported INI values and provenance, before explicit numeric CLI overrides.
    pub grass_settings_report: Option<Arc<shared::grass_settings::Report>>,
    /// Runtime support and streaming clamp diagnostics for imported grass settings.
    pub grass_settings_diagnostics: Vec<String>,
    /// Deferred argument/import error; public to preserve library struct update syntax.
    #[doc(hidden)]
    pub grass_settings_error: Option<String>,
    pub headless: bool,
    /// Keep a renderable window hidden for automated screenshot capture.
    pub hidden_window: bool,
    /// Open the window below other windows and leave focus where it was.
    pub background_window: bool,
    /// Whole color pipeline; fixed for the run because stages never mix across profiles.
    pub visual_profile: VisualProfile,
    /// Select the cinematic A/B experiment without changing scene lighting.
    pub color_grade: SceneGradeMode,
    /// Named sky, fog and grading look; Vivid preserves the approved configuration.
    pub visual_preset: SceneVisualPreset,
    /// Optional approved-look JSON override; authored records are retained separately.
    pub grade_preset: Option<PathBuf>,
    /// Display transform selection; native-curve experiments require explicit parameters.
    pub tone_map: SceneToneMapMode,
    pub tone_map_params: Option<PathBuf>,
    pub image_space: Option<u32>,
    pub image_space_weather: Option<u32>,
    pub image_space_slot: Option<ImageSpaceSlot>,
    /// Seed a live world camera from a validated one-pose shots file.
    pub start_shot: Option<PathBuf>,
    /// Accept developer console commands on this process's stdin.
    pub stdin_console: bool,
    /// Continue world simulation out of focus (Skyrim General.bAlwaysActive).
    pub always_active: bool,
    /// Disable Bevy's GPU timing and pipeline-statistics query collection.
    pub no_render_diagnostics: bool,
    /// Draw no object LOD, although the pack has it (`--no-object-lod`): nothing is read, hashed
    /// or drawn for it, so a run with and a run without it use the same pack.
    pub no_object_lod: bool,
    /// Draw no tree LOD, although the pack has it (`--no-tree-lod`): nothing is read, hashed,
    /// loaded, or drawn for it, so a run with and a run without it use the same pack.
    pub no_tree_lod: bool,
    pub benchmark_only: bool,
    pub benchmark_frames: Option<u32>,
    pub benchmark_duration_secs: Option<f64>,
    pub benchmark_warmup_frames: u32,
    /// Keep the interactive app's presentation mode for an opt-in benchmark.
    pub benchmark_vsync: bool,
    /// Dedicated post-settlement camera route; Some(0) measures its stationary tail.
    pub streaming_benchmark_route_speed: Option<f64>,
    pub streaming_benchmark_route_secs: f64,
    pub streaming_benchmark_tail_secs: f64,
    pub streaming_benchmark_settle_secs: f64,
    pub streaming_benchmark_expected_models: Option<u64>,
    pub streaming_benchmark_expected_lod_chunks: Option<usize>,
    pub streaming_benchmark_expected_terrain: Option<u64>,
    pub streaming_benchmark_expected_water: Option<u64>,
    /// `--benchmark-jump <grid-x>,<grid-y>`: once the world around the camera is first fully
    /// loaded, move the camera to the centre of that cell of the same worldspace and measure how
    /// long the world takes to become fully loaded again (`time_to_world_ready_after_jump_ms`).
    /// Coordinates must be within [`JUMP_GRID_LIMIT`]; anything further out is ignored with a
    /// warning, since the position maths would not survive it.
    pub benchmark_jump: Option<(i32, i32)>,
    pub benchmark_output: PathBuf,
    /// Where to write every measured frame time, in order, as CSV (`--benchmark-frame-times`).
    /// Off by default: the report's summary is what acceptance reads; the series is for choosing
    /// run lengths and spotting drift within a run.
    pub benchmark_frame_times: Option<PathBuf>,
    /// `--walk-camera-trace <file>`: write one CSV row per rendered frame with the frame time,
    /// the physics ticks run, the body, the blended spring input and the WALK camera position.
    /// Off by default. A diagnostic for stair-climb jitter (#511, #619).
    pub walk_camera_trace: Option<PathBuf>,
    /// `--run-label <text>`: names an automated run in its window title, e.g. a benchmark's
    /// variant and round ([`EngineConfig::window_title`]).
    pub run_label: Option<String>,
    pub accept_min_fps: f64,
    pub accept_p95_ms: f64,
    pub accept_max_memory_growth_gib: f64,
    /// `--accept-frame-pass-bar`: fail a benchmark run whose frame-budget window misses the pass
    /// bar (at least 99.9% of frames within `--frame-budget-ms`, none over twice it). Off by
    /// default: the bar was reported before it could fail a run.
    pub accept_frame_pass_bar: bool,
    pub auto_fly_speed: f32,
    /// `--route <file>`: the camera follows a route file's waypoints at its speed (see
    /// [`crate::route`]). It owns the camera, like `--auto-fly-speed`.
    pub route: Option<PathBuf>,
    /// `--frame-budget-ms <ms>`: the frame time the report counts frames over (see
    /// [`crate::frame_budget`]). The default is 6.25, 160 frames per second.
    pub frame_budget_ms: f64,
    pub allow_incomplete_assets: bool,
    pub synthetic_instances: usize,
    pub profile_output_dir: Option<PathBuf>,
    pub profile_gpu_inventory: bool,
    pub profile_scenario: String,
    pub profile_run_id: String,
    pub profile_commit: String,
    pub profile_dirty_worktree: bool,
    pub profile_hardware: String,
    pub acceptance_screenshot: Option<PathBuf>,
    pub screenshot_camera_offset: Option<(f32, f32, f32)>,
    /// `--water-time <seconds>`: pins the water's wave phase at this time, so two capture runs at
    /// the same pose draw the same waves. `None` lets the waves run on the clock, or on the
    /// terrain/water fixture's fixed phase.
    pub water_time: Option<f32>,
    /// `--water-depth <snapshot|constant>`: how water learns the depth of the bed behind it.
    /// `constant` exists to measure and diagnose the fallback, which a snapshot-less run would
    /// otherwise reach silently.
    pub water_depth: WaterDepthSource,
    /// `--shots <file>`: render the camera poses in a shots file, one PNG each, and exit instead of
    /// running interactively. See [`crate::shots`].
    pub shots: Option<PathBuf>,
    /// Exact, fixed-step profiling traversal. Mutually exclusive with other camera drivers.
    pub matched_route: Option<PathBuf>,
    /// `--shots-out <dir>`: where the PNGs and `shots.log` go. `None` is
    /// [`crate::shots::default_output_dir`], a `<file stem>-shots/` folder beside the shots file.
    pub shots_out: Option<PathBuf>,
    /// Maximum settling time per shot, in seconds.
    pub shots_settle_timeout: f32,
    /// Capture the ordinary main-camera mesh list as the control for room-culling comparisons.
    pub shots_no_room_culling: bool,
    pub diagnostic_asset_fallbacks: bool,
    pub material_fixture: bool,
    pub terrain_water_fixture: bool,
    /// The sample count the terrain/water fixture camera draws with
    /// (`--terrain-water-fixture-msaa`). Off by default, so the fixture renders as it always has.
    pub terrain_water_fixture_msaa: Msaa,
    pub transform_bounds_fixture: bool,
    pub renderer_fixture: bool,
    pub streaming_fixture: bool,
    /// Whether a streamed `LIGH` reference places a point light. On by default: retail lights every
    /// placed `LIGH` reference and no INI key turns them off (#955, `RF-LIGHT-GPU-007`).
    /// `--no-lights` turns them off, for example for profiling; `--lights` is the explicit default.
    pub lights: bool,
    /// The horizontal field of view of every camera that is not the first-person camera, in
    /// degrees: `[Display] fDefaultWorldFOV` (#904, #949). Retail default
    /// [`RETAIL_DEFAULT_WORLD_FOV_DEGREES`]; source:
    /// [q7a-camera-states.md](../../../docs/research/retail/q7a-camera-states.md).
    pub world_fov_degrees: f32,
    /// The horizontal field of view of the first-person (walking) camera, in degrees:
    /// `[Display] fDefault1stPersonFOV` (#904, #949). Retail default
    /// [`RETAIL_DEFAULT_FIRST_PERSON_FOV_DEGREES`]; source:
    /// [q7a-camera-states.md](../../../docs/research/retail/q7a-camera-states.md).
    pub first_person_fov_degrees: f32,
    /// The distance of the camera's near plane, in Creation units: `[Display] fNearDistance`
    /// (#949). Retail default [`RETAIL_NEAR_DISTANCE`]; source:
    /// [skyrim-culling-rea-parity.md](../../../docs/research/skyrim-culling-rea-parity.md).
    pub near_distance: f32,
    /// `[Display] fLightLODStartFade`: the distance, in Creation units, at which a placed light's
    /// distance fade begins (#955). Default [`RETAIL_LIGHT_LOD_START_FADE`].
    pub light_lod_start_fade: f32,
    /// `[Display] fLightLODRange`: the fade length added to the start fade for the end distance
    /// (#955). Default [`RETAIL_LIGHT_LOD_RANGE`].
    pub light_lod_range: f32,
    /// `[General] fFlickeringLightDistance`: lights farther than this from the player keep their
    /// last flicker or pulse fade (#955). Default [`RETAIL_FLICKERING_LIGHT_DISTANCE`].
    pub flickering_light_distance: f32,
    /// The `[Display]` keys of retail's HDR tonemap chain under the `skyrim` profile (#796, #361):
    /// `bUseFilmicCurve`, the white scales, the eye adaptation scales, `fGamma` and the global
    /// boosts. Every default is the compiled retail value (`retail_hdr.rs`).
    pub retail_hdr: crate::retail_hdr::RetailHdrConfig,
    /// Whether converted Papyrus scripts run (`--papyrus-scripts`): the first slice attaches a
    /// small vetted set to the references that carry them. Off by default.
    pub papyrus_scripts: bool,
    pub physics_fixture: bool,
}

/// Retail's default for `[Display] fLightLODStartFade`: 3500 Creation units (#955, #949).
///
/// Source tier: shipped INI. `Skyrim_Default.ini` sets `[Display] fLightLODStartFade=3500.0`;
/// `Ultra.ini` does not set it. The distance dimmer reads it as the begin distance when no room
/// template, cell or exterior override supplies one
/// ([NEEDS 20 answer](https://github.com/Mudcrab-Team/skyrim_decomp/pull/1073), static, unverified at run time).
pub const RETAIL_LIGHT_LOD_START_FADE: f32 = 3500.0;

/// Retail's default for `[Display] fLightLODRange`: 500 Creation units (#955, #949).
///
/// Source tier: compiled executable default. No shipped INI default file sets it (the player's
/// `Skyrim.ini` holds 4096, which is a tuned value, not a default). The end distance is
/// `fLightLODStartFade + fLightLODRange`
/// ([NEEDS 20 answer](https://github.com/Mudcrab-Team/skyrim_decomp/pull/1073)).
pub const RETAIL_LIGHT_LOD_RANGE: f32 = 500.0;

/// Retail's default for `[General] fFlickeringLightDistance`: 1024 Creation units (#955, #949).
///
/// Source tier: compiled executable default; no shipped default INI sets it
/// ([NEEDS 20 answer](https://github.com/Mudcrab-Team/skyrim_decomp/pull/1073)).
pub const RETAIL_FLICKERING_LIGHT_DISTANCE: f32 = 1024.0;

/// Retail's default for `[Display] bDrawLandShadows` is off. See Mudcrab #949.
pub const RETAIL_DRAW_LAND_SHADOWS: bool = false;

/// `[Display] iShadowMapResolution=4096`, from the shipped `Ultra.ini` (line 4). Mudcrab defaults
/// to the Ultra preset (#949). The compiled default is 2048, and Low / Medium / High set
/// 1024 / 2048 / 2048.
pub const ULTRA_SUN_SHADOW_MAP_SIZE: usize = 4096;

/// `[Display] fShadowDistance=10000`, from the shipped `Ultra.ini` (line 6). Mudcrab defaults to
/// the Ultra preset (#949). The compiled default is 8000, and Low / Medium / High set
/// 3000 / 3000 / 8000.
pub const ULTRA_SUN_SHADOW_DISTANCE: f32 = 10_000.0;

/// The sun-shadow distance `--acceptance-screenshot` pins: `None`, the range fitted to the drawn
/// grid and the camera height (`sun::sun_shadow_cascades`). With default command-line settings,
/// where default grass widens the stream radius, the last cascade of the default acceptance camera
/// ends at about 35,200 units. The fit changes with the radius and the camera offset.
///
/// The Ultra default ([`ULTRA_SUN_SHADOW_DISTANCE`]) is measured from the camera, and this
/// scenario's camera is 20,000 units above the ground (`EngineConfig::camera_offset`), so 10,000
/// would put the whole ground outside every cascade and the capture would show no sun shadows.
/// Pinning `None` keeps overhead acceptance captures shadowed. The pin applies to every run that
/// passes the flag, whatever its camera offset. It is applied before `--ini` files, so an explicit
/// `[Display] fShadowDistance` still replaces it.
pub const ACCEPTANCE_SCREENSHOT_SUN_SHADOW_DISTANCE: Option<f32> = None;

/// `[Display] iNumSplits=2`. No shipped INI sets it, so this is the compiled default (the
/// skyrim_decomp sun-shadow finding, PR 806, verified; the community dump agrees, unverified).
pub const RETAIL_SUN_SHADOW_CASCADES: usize = 2;

/// `[Display] fFirstSliceDistance=2000`, from the shipped `Skyrim_Default.ini` (line 17). It wins
/// over the compiled 1250 because a shipped template outranks a compiled default (#949).
pub const RETAIL_FIRST_SLICE_DISTANCE: f32 = 2_000.0;

/// Retail's default for `[Display] fDefaultWorldFOV`: 80 degrees, **horizontal** (#904, #949).
///
/// Source tier: compiled executable default. No shipped INI (`Ultra.ini`, `Skyrim_Default.ini`)
/// sets the key. `PlayerCamera` reads it at construction (SkyrimSE 1.7.104.0, `0x1408f79f0`;
/// `docs/research/retail/q7a-camera-states.md`, "FOV", confidence high). The community default
/// dump lists the same 80 (unverified for 1.7.104; a cross-check only). A retail capture at 16:9
/// confirms the value and that it is horizontal: 80 degrees horizontal, 50.534 vertical
/// ([gpu_state.md](../../../research_notes/Skyrim%20native%20tone%20mapping/gpu_state.md)).
pub const RETAIL_DEFAULT_WORLD_FOV_DEGREES: f32 = 80.0;

/// Retail's default for `[Display] fDefault1stPersonFOV`: 80 degrees, **horizontal** (#904, #949).
/// Same source and tier as [`RETAIL_DEFAULT_WORLD_FOV_DEGREES`]
/// ([q7a-camera-states.md](../../../docs/research/retail/q7a-camera-states.md)). Retail uses it
/// only while the camera is in the first-person state (`0x1408fb1e0`).
pub const RETAIL_DEFAULT_FIRST_PERSON_FOV_DEGREES: f32 = 80.0;

/// Retail's default for `[Display] fNearDistance`: 15 Creation units (#949).
///
/// Source tier: observed retail value. A read-only capture of the main camera on SkyrimSE
/// 1.7.104.0 holds the frustum near distance 15 (`docs/research/skyrim-culling-rea-parity.md`,
/// "Gallows Rock west doorway"; `crates/engine/tests/fixtures/gallows-rock-seam.json`). Only the
/// value 15 is observed. The key name `fNearDistance` and its link to this value come from the
/// community default dump (unverified for 1.7.104, which also lists 15). Nothing traces that the
/// executable reads the camera's near distance from this key. No shipped INI sets it.
///
/// Room culling uses the same distance to find the player's starting room
/// ([`crate::room_culling::RoomCullingNear`]), so the render near plane and the room lookup cannot
/// differ.
pub const RETAIL_NEAR_DISTANCE: f32 = 15.0;

/// The smallest and largest horizontal field of view the engine accepts, in degrees. They bound
/// the settings slider and the two `[Display]` INI keys. **A Mudcrab-only bound**, set to keep
/// the slider usable and the projection valid. The slider used to span 30 to 110 vertical degrees
/// (about 51 to 133 horizontal at 16:9), and this range keeps a similar reach for a horizontal
/// angle.
pub const FOV_RANGE_DEGREES: (f32, f32) = (30.0, 140.0);

/// The largest `fNearDistance` the engine accepts, in Creation units. **A Mudcrab-only sanity bound**, set
/// to keep an INI value from inverting the frustum: it is far below the smallest far plane the
/// camera starts with (24,576 units at a stream radius of 1).
pub const MAX_NEAR_DISTANCE: f32 = 1000.0;

impl Default for EngineConfig {
    /// Start with the standard engine settings and optional profiling diagnostics disabled.
    fn default() -> Self {
        let grass = shared::grass_settings::GrassSettings::default();
        Self {
            grass_tuning: None,
            grass_tuning_info: false,
            settings_overrides: Vec::new(),
            assets_dir: PathBuf::from("modern_assets"),
            bug_report_dir: None,
            worldspace_id: DEFAULT_WORLDSPACE_ID,
            start_grid: (0, 0),
            // Skyrim's default `uGridsToLoad=5`.
            stream_radius: 2,
            unload_radius: 3,
            grass_terrain_radii: None,
            sun_shadow_distance_limit: Some(ULTRA_SUN_SHADOW_DISTANCE),
            sun_shadow_map_size: ULTRA_SUN_SHADOW_MAP_SIZE,
            sun_shadow_cascades: RETAIL_SUN_SHADOW_CASCADES,
            sun_first_slice_distance: RETAIL_FIRST_SLICE_DISTANCE,
            land_shadows: RETAIL_DRAW_LAND_SHADOWS,
            sun_position: None,
            weather: None,
            game_hour: crate::sun::RETAIL_GAME_HOUR, // GLOB 0x38 `GameHour` = 8.0 in the pack
            timescale: 20.0,
            sun_settings_overrides: [None; 5],
            terrain_lod: TerrainLodDistances::default(),
            lod_fade: LodFadeSettings::default(),
            large_ref_grid_size: ULTRA_LARGE_REF_LOD_GRID_SIZE,
            max_cell_commits_per_frame: 1,
            max_commit_micros_per_frame: 16_670,
            max_cell_unloads_per_frame: 2,
            // After a jump, the models of several cells are already loaded and reach the scene
            // spawner together: on the stress scenario the backlog runs to about 2,000 models. At 4
            // a frame that backlog took ~500 frames to clear; at 32 the world is ready 2.5x sooner
            // with the same worst frame, because a frame hands over more of the queue without
            // instantiating so many models at once that the frame blows past 60 fps. The limit
            // still spreads a burst over frames; `0` arms the whole batch at once, the behaviour
            // before this budget existed (docs/roadmap/02-profiling.md, "Load speed defaults").
            max_model_spawns_per_frame: 32,
            prioritize_streaming: false,
            max_scene_loads: 0,
            adaptive_streaming: false,
            max_streaming_backlog: 0,
            streaming_memory_mib: 0,
            streaming_costs: None,
            streaming_headroom_mib: 2_048,
            streaming_frame_ms: 16.67,
            // Scaled to hardware threads, chosen at startup (see `app::io_pool_threads`).
            io_threads: 0,
            // Three 2K BC7/UASTC textures with a full mip chain (~5.3 MiB each):
            // a cell's new textures spread over a few frames instead of landing
            // in one 13 ms upload burst, and at 60 fps the budget still admits
            // far more new assets than the streaming radius can produce.
            max_upload_mib_per_frame: 16,
            grass: true,
            grass_disabled_by_terrain: false,
            grass_radius: grass.cell_radius,
            grass_uploads_per_frame: 2,
            grass_density_multiplier: 1.0,
            grass_min_spacing: grass.min_grass_size as f32,
            grass_fade_start: grass.start_fade_distance as f32,
            grass_fade_end: (grass.start_fade_distance + grass.fade_range) as f32,
            grass_cache_mib: 64,
            grass_max_types_per_texture: grass.max_grass_types_per_texture as usize,
            grass_texture_threshold: grass.texture_pct_threshold as f32,
            grass_enable_fade: grass.enable_grass_fade,
            grass_settings_report: None,
            grass_settings_diagnostics: Vec::new(),
            grass_settings_error: None,
            headless: false,
            hidden_window: false,
            background_window: false,
            visual_profile: VisualProfile::Mudcrab,
            color_grade: SceneGradeMode::SnapshotSrgb,
            visual_preset: SceneVisualPreset::CoolGray,
            grade_preset: None,
            tone_map: SceneToneMapMode::Tony,
            tone_map_params: None,
            image_space: None,
            image_space_weather: None,
            image_space_slot: None,
            start_shot: None,
            stdin_console: false,
            always_active: false,
            no_render_diagnostics: false,
            no_object_lod: false,
            no_tree_lod: false,
            benchmark_only: false,
            benchmark_frames: None,
            benchmark_duration_secs: None,
            benchmark_warmup_frames: 60,
            benchmark_vsync: false,
            streaming_benchmark_route_speed: None,
            streaming_benchmark_route_secs: 45.0,
            streaming_benchmark_tail_secs: 10.0,
            streaming_benchmark_settle_secs: 5.0,
            streaming_benchmark_expected_models: None,
            streaming_benchmark_expected_lod_chunks: None,
            streaming_benchmark_expected_terrain: None,
            streaming_benchmark_expected_water: None,
            benchmark_jump: None,
            benchmark_output: PathBuf::from("benchmark-report.json"),
            benchmark_frame_times: None,
            walk_camera_trace: None,
            run_label: None,
            accept_min_fps: 60.0,
            accept_p95_ms: 16.67,
            accept_max_memory_growth_gib: 0.5,
            accept_frame_pass_bar: false,
            auto_fly_speed: 0.0,
            route: None,
            frame_budget_ms: crate::frame_budget::DEFAULT_FRAME_BUDGET_MS,
            allow_incomplete_assets: false,
            synthetic_instances: 250_000,
            profile_output_dir: None,
            profile_gpu_inventory: false,
            profile_scenario: "adhoc".into(),
            profile_run_id: "run-1".into(),
            profile_commit: "unknown".into(),
            profile_dirty_worktree: false,
            profile_hardware: "unspecified".into(),
            acceptance_screenshot: None,
            screenshot_camera_offset: None,
            water_time: None,
            water_depth: WaterDepthSource::Snapshot,
            shots: None,
            matched_route: None,
            shots_out: None,
            shots_settle_timeout: crate::shots::SETTLE_TIMEOUT_SECONDS,
            shots_no_room_culling: false,
            diagnostic_asset_fallbacks: false,
            material_fixture: false,
            terrain_water_fixture: false,
            terrain_water_fixture_msaa: Msaa::Off,
            transform_bounds_fixture: false,
            renderer_fixture: false,
            streaming_fixture: false,
            lights: true,
            world_fov_degrees: RETAIL_DEFAULT_WORLD_FOV_DEGREES,
            first_person_fov_degrees: RETAIL_DEFAULT_FIRST_PERSON_FOV_DEGREES,
            near_distance: RETAIL_NEAR_DISTANCE,
            light_lod_start_fade: RETAIL_LIGHT_LOD_START_FADE,
            light_lod_range: RETAIL_LIGHT_LOD_RANGE,
            flickering_light_distance: RETAIL_FLICKERING_LIGHT_DISTANCE,
            retail_hdr: crate::retail_hdr::RetailHdrConfig::default(),
            papyrus_scripts: false,
            physics_fixture: false,
        }
    }
}

/// The text `--help` prints, and the list of options the engine accepts.
///
/// This and the `match` in [`EngineConfig::from_args`] are the two places an
/// option is named; the tests read the match arms back out of this file and
/// check the two agree, so neither can drift from the other.
pub const HELP_TEXT: &str = "\
Mudcrab engine

Usage: engine [options]

Streams converted cells from a world database. With no options it reads
\"modern_assets\" and starts in worldspace 0x3c at cell (0, 0).

Assets and start position:
  --assets <dir>                        converted asset directory to stream (default: modern_assets)
  --worldspace <id>                     worldspace form id, decimal or 0x-hex (default: 0x3c)
  --grid-x <cell>                       starting cell x (default: 0)
  --grid-y <cell>                       starting cell y (default: 0)
  --start-shot <file>                  start the live camera at one exterior shot pose
  --always-active                     keep simulating when the primary window loses focus
  --stdin-console                     accept developer console commands on stdin
  --no-render-diagnostics             disable GPU timing and pipeline-statistics queries
  --no-object-lod                     draw no object LOD although the pack has it (terrain LOD is unchanged)
  --no-tree-lod                       draw no tree LOD although the pack has it (terrain LOD is unchanged)
  --allow-incomplete-assets             run despite a failed manifest or integration-report gate
  --headless                            run without opening a window
  --hidden-window                       render screenshots without showing a window
  --background-window                   open the window behind other windows without taking focus
  --lights                              place a point light for each streamed LIGH reference (the default)
  --no-lights                           place no point lights, for example for profiling
  --papyrus-scripts                     run the first slice of converted Papyrus scripts

Streaming:
  --ini <file>                        layer Skyrim INI settings; CLI options override files
  --stream-radius <cells>               cells streamed around the camera (default: 2)
  --max-commit-ms <ms>                  cell commit time allowed per frame (default: 16.67)
  --max-unloads-per-frame <count>       cells despawned per frame; 0 despawns all at once (default: 2)
  --max-model-spawns-per-frame <count>  models spawned per frame; 0 spawns all at once (default: 32)
  --prioritize-streaming               prioritize nearby collision and view-facing bounds
  --max-scene-loads <count>             outstanding unique scene jobs; 0 is unlimited (default: 0)
  --adaptive-streaming                 adapt startup/walking budgets; enables spatial priority
  --max-streaming-backlog <count>      downstream queue limit; 0 disables it, adaptive uses 256
  --streaming-memory-mib <mib>         estimated allowance; 0 disables it unless adaptive
                                     adaptive: half detected RAM, at most 16 GiB (fallback: 8 GiB)
  --streaming-costs <file>             override streaming cost metadata (default: asset pack metadata)
  --streaming-headroom-mib <mib>       system memory kept free (default: 2048)
  --streaming-frame-ms <ms>            controller frame target (default: 16.67)
  --max-upload-mib-per-frame <mib>      render-asset upload budget per frame; 0 is unlimited (default: 16)
  --io-threads <count>                  asset IO threads, 0 to 64; 0 sizes the pool automatically (default: 0)
  --auto-fly-speed <units/s>            fly the camera forward at this speed; 0 holds it still
  --route <file>                        follow a route file's waypoints at its speed (a JSON file; see scripts/routes)

Grass (enabled by default with a valid cache):
  --grass                              force authored grass on for this session
  --no-grass                           force grass off for this session (last switch wins)
  --grass-tuning <path>                hot-reload appearance TOML (or MUDCRAB_GRASS_TUNING)
  --grass-tuning-info <path>           print appearance provenance JSON; no window or GPU
  --grass-radius <cells>               generated cell radius (default: 2)
  --grass-uploads-per-frame <count>     species upload budget; 0 is unlimited (default: 2)
  --grass-density <scale>              density multiplier (default: 1)
  --grass-min-spacing <units>          candidate spacing (default: 20)
  --grass-fade-start <units>           fade start distance (default: 7000)
  --grass-fade-end <units>             fade end distance (default: 8000)
  --grass-cache-mib <MiB>              generated CPU cache; 0 is unlimited (default: 64)

Benchmark and profiling:
  --benchmark-only                      run the synthetic benchmark; opens no world database
  --benchmark-frames <count>            stop after this many measured frames
  --benchmark-duration <seconds>        stop after this many measured seconds (a route run: real seconds since start)
  --benchmark-warmup-frames <count>     frames discarded before measuring (default: 60)
  --benchmark-vsync                     use the interactive app's vsync during benchmarks
  --streaming-benchmark-route-speed <units/s>  start a real-time route after CPU settlement; 0 is stationary
  --streaming-benchmark-route-secs <seconds>   moving route duration (default: 45)
  --streaming-benchmark-tail-secs <seconds>    stationary tail duration (default: 10)
  --streaming-benchmark-settle-secs <seconds>  continuous CPU-settled wait before starting (default: 5)
  --streaming-benchmark-expected-models <count>       optional initial validated model count
  --streaming-benchmark-expected-lod-chunks <count>   optional initial resident LOD chunk count
  --streaming-benchmark-expected-terrain <count>      optional initial validated terrain patch count
  --streaming-benchmark-expected-water <count>        optional initial validated water surface count
  --benchmark-jump <x,y>                after the world first loads, jump to this grid cell and time the reload
  --benchmark-output <file>             benchmark report path (default: benchmark-report.json)
  --frame-budget-ms <ms>                frame time the report counts frames over (default: 6.25, 160 fps)
  --benchmark-frame-times [<file>]      write every measured frame time to this CSV file
  --walk-camera-trace <file>            write the WALK camera, body and frame time of every frame to this CSV file
  --run-label [<text>]                  name the run in the window title
  --synthetic-instances <count>         instances in the synthetic benchmark (default: 250000)
  --accept-min-fps <fps>                fail the run below this average frame rate (default: 60)
  --accept-p95-ms <ms>                  fail the run above this p95 frame time (default: 16.67)
  --accept-max-memory-growth-gib <gib>  fail the run above this memory growth (default: 0.5)
  --accept-frame-pass-bar               fail the run when the frame-budget window misses the bar
                                     (99.9% within budget, none over twice it; default: off)
  --acceptance-screenshot <file>        write a screenshot when the run ends
  --screenshot-camera-offset <x,y,z>    camera offset for the acceptance screenshot
  --matched-route <file>                execute exact route steps with transition and settled checkpoints
  --visual-profile <mudcrab|skyrim>    color pipeline (default: mudcrab); changing it requires a restart
  --color-grade <mode>                 off|saturation|full|snapshot-srgb|snapshot-linear|record-srgb (default: snapshot-srgb)
  --grade-preset <json>                approved-look JSON override (snapshot-srgb and Cool Gray sky)
  --tone-map <tony|retail-curve>       display transform (default: tony); retail curve is experimental
  --tone-map-params <json>             explicit curve/scales and fixed luminance samples; requires selected IMGS
  --image-space <FormID>               load an authored IMGS record for record-srgb experiments
  --image-space-weather <FormID>       select an authored WTHR image-space slot, not live weather
  --image-space-slot <slot>            sunrise|day|sunset|night; requires --image-space-weather
  --visual-preset <vivid|cool-gray>      select sky and grading look (default: cool-gray)
  --game-hour <hour>                   initial hour, 0 <= hour < 24 (default 8; captures freeze)
  --weather <editor id|form id>        force one WTHR record for sky, fog, light, image space and LOD (default: SkyrimClear)
  --timescale <scale>                  game seconds per real second (default 20; 0 freezes)
  --sun-position <azimuth,elevation>     sun bearing clockwise from north and elevation above horizon, degrees
  --shots <file>                        render the camera poses in a shots file, one PNG each, then exit
  --shots-no-room-culling              capture with room filtering disabled (requires --shots)
  --shots-settle-timeout <seconds>      maximum settling time per shot (default: 30, maximum: 600)
  --shots-out <dir>                     where the shots' PNGs and shots.log go (default: beside the shots file)
  --water-time <seconds>                pin the water's wave phase so captures match
  --water-depth <snapshot|constant>     how water reads the bed depth (default: snapshot)
  --profile-output <dir>                profile bundle directory (default: no bundle)
  --profile-gpu-inventory               expensive GPU inventory diagnostic; requires --profile-output
  --profile-scenario <name>             scenario name recorded in the profile (default: adhoc)
  --profile-run-id <id>                 run id recorded in the profile (default: run-1)
  --profile-commit <hash>               commit recorded in the profile (default: unknown)
  --profile-dirty-worktree              record uncommitted worktree changes in the profile
  --profile-hardware <text>             hardware recorded in the profile (default: unspecified)

Diagnostics:
  --bug-report-dir <dir>                local bug-report directory (default: per-user application data)
  --diagnostic-asset-fallbacks          log every fallback asset substitution
  --material-fixture                    run the material fixture (no world database)
  --terrain-water-fixture               run the terrain-water fixture (no world database)
  --terrain-water-fixture-msaa <n>      terrain-water fixture MSAA samples: 1, 2, 4 or 8 (default: 1)
  --transform-bounds-fixture            run the transform-bounds fixture (no world database)
  --renderer-fixture                    run the renderer fixture (no world database)
  --physics-fixture                     run the physics fixture (no world database)
  --streaming-fixture                   stream the fixture world instead of the full asset set

Help:
  -h, --help                            print this message and exit
  -V, --version                         print the Mudcrab version and exit

Exit codes:
  0  success
  1  the run failed
  2  the command line could not be used
  3  the GPU device was lost (retry the run; repeated losses can still be an engine fault)

Example (the dummy-content fixture's worldspace is 1):
  engine --assets modern_assets --worldspace 1
";

/// What a parsed command line asks the process to do.
#[derive(Debug, Clone)]
pub enum ConfigAction {
    /// Run the engine. The configuration is boxed to keep this enum small.
    Run(Box<EngineConfig>),
    /// Print [`HELP_TEXT`] and exit successfully.
    Help,
    /// Print the Mudcrab version and exit successfully.
    Version,
}

/// A command line the engine cannot use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// An option the engine does not accept, with the known option it is
    /// closest to when one is within two edits.
    UnknownOption {
        argument: String,
        suggestion: Option<&'static str>,
    },
    /// A bare argument where the engine expects an option.
    UnexpectedArgument { argument: String },
    /// A value-taking option whose value is missing, is another option, or
    /// cannot be read.
    InvalidValue {
        option: &'static str,
        /// The value that was given, if the command line had one to give.
        value: Option<String>,
        /// What the option needs, phrased for the message.
        expected: &'static str,
    },
    /// An option that only works together with another option that was not given.
    MissingRequirement {
        option: &'static str,
        requires: &'static str,
    },
    /// An option that steers a pipeline the selected visual profile does not run.
    ForeignToProfile {
        option: &'static str,
        profile: &'static str,
        reason: &'static str,
    },
}

impl ConfigError {
    /// Classifies an argument the parser did not match, naming the nearest
    /// option when the argument looks like a mistyped one.
    fn unrecognized(argument: &str) -> Self {
        if argument.starts_with('-') {
            Self::UnknownOption {
                argument: argument.to_owned(),
                suggestion: nearest_option(argument),
            }
        } else {
            Self::UnexpectedArgument {
                argument: argument.to_owned(),
            }
        }
    }

    fn invalid_value(option: &'static str, value: Option<String>, expected: &'static str) -> Self {
        Self::InvalidValue {
            option,
            value,
            expected,
        }
    }
}

impl fmt::Display for ConfigError {
    /// Format a configuration error with the relevant option and usage guidance.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOption {
                argument,
                suggestion: Some(suggestion),
            } => write!(
                formatter,
                "unknown option '{argument}'; did you mean '{suggestion}'? \
                 Run with --help to list every option."
            ),
            Self::UnknownOption {
                argument,
                suggestion: None,
            } => write!(
                formatter,
                "unknown option '{argument}'. Run with --help to list every option."
            ),
            Self::UnexpectedArgument { argument } => write!(
                formatter,
                "unexpected argument '{argument}'. Run with --help to list every option."
            ),
            Self::ForeignToProfile {
                option,
                profile,
                reason,
            } => write!(
                formatter,
                "option '{option}' does not apply under --visual-profile {profile}: {reason}. \
                 Remove it, or select --visual-profile mudcrab."
            ),
            Self::MissingRequirement { option, requires } => write!(
                formatter,
                "option '{option}' requires '{requires}'. Run with --help to list every option."
            ),
            Self::InvalidValue {
                option,
                value: None,
                expected,
            } => write!(
                formatter,
                "option '{option}' needs a value: expected {expected}. \
                 Run with --help to list every option."
            ),
            // A value shaped like an option is almost always the next option
            // with the value of this one forgotten.
            Self::InvalidValue {
                option,
                value: Some(value),
                expected,
            } if value.starts_with("--") => write!(
                formatter,
                "option '{option}' needs a value: expected {expected}, but '{value}' is another \
                 option. Run with --help to list every option."
            ),
            Self::InvalidValue {
                option,
                value: Some(value),
                expected,
            } => write!(
                formatter,
                "option '{option}' does not accept '{value}': expected {expected}. \
                 Run with --help to list every option."
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

impl EngineConfig {
    /// The terrain and object LOD distances in force.
    pub fn lod_distances(&self) -> TerrainLodDistances {
        TerrainLodDistances {
            near_grid_radius: (self.stream_radius >= 0).then_some(self.stream_radius),
            ..self.terrain_lod
        }
    }

    pub(crate) fn assets_dir(&self) -> &std::path::Path {
        &self.assets_dir
    }

    pub(crate) fn tree_lod_disabled(&self) -> bool {
        self.no_tree_lod
    }

    pub(crate) fn stream_radius(&self) -> i32 {
        self.stream_radius
    }

    pub(crate) fn terrain_lod(&self) -> &TerrainLodDistances {
        &self.terrain_lod
    }

    pub fn visual_profile(&self) -> VisualProfile {
        self.visual_profile
    }

    pub fn worldspace_id(&self) -> u32 {
        self.worldspace_id
    }

    pub fn weather(&self) -> Option<&str> {
        self.weather.as_deref()
    }

    pub fn visual_preset(&self) -> SceneVisualPreset {
        self.visual_preset
    }

    /// Cells from the camera's cell to the edge of the large-reference grid:
    /// `uLargeRefLODGridSize` is the side, so the radius is half of it, rounded down.
    pub fn large_ref_grid_radius(&self) -> i32 {
        self.large_ref_grid_size.max(1) / 2
    }

    /// Effective width (in exterior cells around the camera's cell) of the `0x8000`
    /// large-reference block override (RF-LOD-006), or `None` when disabled.
    ///
    /// Retail evaluates block overlap against `uLargeRefLODGridSize` whenever exterior LOD is
    /// drawn (`stream_radius >= 0`) and `large_ref_grid_size > 0`, without requiring
    /// `uLargeRefLODGridSize / 2 > stream_radius` (so Low preset width 5 stays active).
    pub fn effective_large_ref_grid_size(&self) -> Option<i32> {
        (self.stream_radius >= 0 && self.large_ref_grid_size > 0)
            .then_some(self.large_ref_grid_size)
    }

    /// The horizontal field of view this run's camera starts with, in degrees. Retail uses the
    /// first-person value in the first-person state and the world value otherwise
    /// (`0x1408fb1e0`, [q7a-camera-states.md](../../../docs/research/retail/q7a-camera-states.md)).
    /// The walking camera is the first-person one; every automated run (shots, benchmarks,
    /// fixtures, auto-fly and route runs) uses a world camera. Mudcrab picks the key once at
    /// launch. Retail picks it by camera state at run time, so a switch while playing (such as
    /// toggling noclip) is not modelled.
    pub fn camera_fov_degrees(&self) -> f32 {
        if self.interactive_world_physics() {
            self.first_person_fov_degrees
        } else {
            self.world_fov_degrees
        }
    }

    /// Test the configured GNAM limit after admission (default 2 admits three).
    /// Selection order follows spud (MIT, chasmlol/spud).
    pub(crate) fn effective_grass_species_cap(&self) -> usize {
        self.grass_max_types_per_texture.saturating_add(1)
    }

    pub fn streaming_controls_enabled(&self) -> bool {
        self.adaptive_streaming || self.max_streaming_backlog != 0 || self.streaming_memory_mib != 0
    }

    pub fn streaming_backlog_limit(&self) -> usize {
        if self.max_streaming_backlog == 0 && self.adaptive_streaming {
            256
        } else {
            self.max_streaming_backlog
        }
    }

    /// A limit on estimated streaming allocations, not process RSS. Without an
    /// explicit adaptive limit this returns the 8 GiB fallback; the runtime
    /// selects half detected RAM within the 16 GiB and system-headroom limits.
    /// Available system memory is checked separately before reservations.
    pub fn memory_budget_bytes(&self) -> Option<u64> {
        let mib = if self.streaming_memory_mib != 0 {
            self.streaming_memory_mib
        } else if self.adaptive_streaming {
            8_192
        } else {
            return None;
        };
        Some(
            mib.checked_mul(1024 * 1024)
                .expect("streaming memory size must fit bytes") as u64,
        )
    }

    pub fn streaming_headroom_bytes(&self) -> u64 {
        self.streaming_headroom_mib
            .checked_mul(1024 * 1024)
            .expect("streaming headroom size must fit bytes") as u64
    }

    /// Select only explicitly authored data; this does not simulate effective weather.
    pub fn image_space_selection(&self) -> color_eyre::Result<Option<ImageSpaceSelection>> {
        use color_eyre::eyre::ensure;
        ensure!(
            self.image_space.is_none()
                || (self.image_space_weather.is_none() && self.image_space_slot.is_none()),
            "--image-space cannot be combined with --image-space-weather or --image-space-slot"
        );
        ensure!(
            self.image_space_weather.is_some() == self.image_space_slot.is_some(),
            "--image-space-weather and --image-space-slot must be supplied together"
        );
        let selection = self
            .image_space
            .map(ImageSpaceSelection::Direct)
            .or_else(|| {
                self.image_space_weather
                    .zip(self.image_space_slot)
                    .map(|(form_id, slot)| ImageSpaceSelection::Weather { form_id, slot })
            });
        ensure!(
            self.color_grade != SceneGradeMode::RecordSrgb || selection.is_some(),
            "record-srgb requires an explicit --image-space or --image-space-weather with --image-space-slot"
        );
        ensure!(
            self.tone_map != SceneToneMapMode::RetailCurve || selection.is_some(),
            "retail-curve requires an explicit --image-space or --image-space-weather with --image-space-slot"
        );
        Ok(selection)
    }

    /// Refuses launch options that steer a pipeline the selected profile does not run. Saved
    /// settings may select the profile too, so this runs again once they are applied.
    pub fn check_visual_profile(&self) -> Result<(), ConfigError> {
        match self.visual_profile.foreign_option(&self.settings_overrides) {
            Some((option, reason)) => Err(ConfigError::ForeignToProfile {
                option,
                profile: self.visual_profile.name(),
                reason,
            }),
            None => Ok(()),
        }
    }

    /// Reject malformed grass options, including programmatic configuration.
    pub fn validate_grass(&self) -> Result<(), String> {
        if let Some(error) = &self.grass_settings_error {
            return Err(error.clone());
        }
        let world_grass = self.grass && self.loads_world();
        if world_grass && (self.grass_radius == i32::MAX || self.stream_radius > MAX_STREAM_RADIUS)
        {
            return Err("grass radius exceeds the terrain streaming coordinate range".into());
        }
        if self.grass_min_spacing.is_finite() && self.grass_min_spacing < 8.0 {
            return Err(format!(
                "grass spacing/iMinGrassSize {} is below MudCrab's generator safety minimum 8; this Skyrim setting cannot be applied exactly",
                self.grass_min_spacing
            ));
        }
        if self.grass_radius < 0
            || (world_grass && (self.grass_radius == 0 || self.stream_radius < 2))
            || self.grass_uploads_per_frame == usize::MAX
            || !self.grass_density_multiplier.is_finite()
            || !(0.0..=16.0).contains(&self.grass_density_multiplier)
            || !self.grass_min_spacing.is_finite()
            || self.grass_min_spacing < 8.0
            || !self.grass_fade_start.is_finite()
            || !self.grass_fade_end.is_finite()
            || self.grass_fade_start < 0.0
            || self.grass_fade_end < self.grass_fade_start
            || (self.grass_enable_fade && self.grass_fade_end == self.grass_fade_start)
            || self.grass_cache_mib == usize::MAX
            || !self.grass_texture_threshold.is_finite()
            || !(0.0..=1.0).contains(&self.grass_texture_threshold)
        {
            return Err("invalid grass configuration: enabled grass requires radius >= 1 and terrain radius >= 2; density 0..16, spacing >= 8, texture threshold 0..1, finite fade end >= start >= 0 (strictly greater when fading is enabled), and valid upload/cache budgets are required".into());
        }
        Ok(())
    }

    /// Grass stays inside terrain's committed streaming window.
    pub fn effective_grass_radius(&self) -> i32 {
        self.grass_radius
            .min(self.stream_radius.saturating_sub(1).max(0))
    }

    /// Keep fade support inside the generated ring, scaling the ramp proportionally.
    /// A cell leaving that ring is at least `radius * cell_size` from the camera.
    pub fn effective_grass_fade(&self) -> (f32, f32) {
        if !self.grass_enable_fade {
            return (self.grass_fade_start, self.grass_fade_end);
        }
        let end = self
            .grass_fade_end
            .min(self.effective_grass_radius() as f32 * shared::grass::GRASS_CELL_SIZE);
        (self.grass_fade_start * (end / self.grass_fade_end), end)
    }

    /// The per-frame render-asset upload budget in bytes, or `None` when
    /// uploads are unlimited (`--max-upload-mib-per-frame 0`).
    pub fn max_upload_bytes_per_frame(&self) -> Option<usize> {
        (self.max_upload_mib_per_frame != 0)
            .then(|| self.max_upload_mib_per_frame.saturating_mul(1024 * 1024))
    }

    /// Interactive exterior play owns the mouse/controller; automated camera paths keep their
    /// existing movement and framing. A `--benchmark-jump` run is one of those even without a frame
    /// limit: the jump moves only the camera, and in WALK the camera follow would put it straight
    /// back at the player's body.
    pub fn interactive_world_physics(&self) -> bool {
        #[cfg(feature = "collision-measure")]
        if std::env::var_os("MUDCRAB_COLLISION_MEASURE").is_some() {
            return true;
        }
        !self.headless
            && !self.hidden_window
            && self.benchmark_jump.is_none()
            && !self.benchmark_only
            && self.benchmark_frames.is_none()
            && self.benchmark_duration_secs.is_none()
            && self.acceptance_screenshot.is_none()
            && self.shots.is_none()
            && self.matched_route.is_none()
            && self.auto_fly_speed <= 0.0
            && self.route.is_none()
            && self.streaming_benchmark_route_speed.is_none()
            && !self.material_fixture
            && !self.terrain_water_fixture
            && !self.transform_bounds_fixture
            && !self.renderer_fixture
            && !self.streaming_fixture
            && !self.physics_fixture
    }

    /// Where `setup_world` stands the camera relative to the point it looks at, the centre of
    /// the cell at the origin of the world grid: the acceptance screenshot is taken from far
    /// above it, the walk-around view from behind and above it. `sun_shadow_cascades` and
    /// `benchmark_jump_position` measure from the same height, so the offsets live here rather
    /// than in two places.
    pub(crate) fn camera_offset(&self) -> Vec3 {
        if self.streaming_benchmark_route_speed.is_some() {
            Vec3::new(0.0, 6000.0, 0.0)
        } else if self.acceptance_screenshot.is_some() {
            self.screenshot_camera_offset
                .map(Vec3::from)
                .unwrap_or(Vec3::new(0.0, 20_000.0, 1000.0))
        } else {
            Vec3::new(0.0, 1200.0, 2500.0)
        }
    }

    pub fn from_env() -> Result<ConfigAction, ConfigError> {
        let mut action = Self::from_args(std::env::args().skip(1))?;
        if let ConfigAction::Run(config) = &mut action
            && config.grass_tuning.is_none()
        {
            config.grass_tuning = std::env::var_os("MUDCRAB_GRASS_TUNING")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from);
        }
        Ok(action)
    }

    /// Whether startup loads converted world data, including the streaming fixture's world.
    pub(crate) fn loads_world(&self) -> bool {
        self.streaming_fixture || (!self.benchmark_only && self.non_streaming_fixture().is_none())
    }

    /// Whether this is a benchmark run: `--benchmark-frames` or `--benchmark-duration` was given.
    /// The same test the report uses to decide whether to write itself (`metrics::collect_and_finish`),
    /// so anything that only makes sense for a benchmark can key off it.
    pub fn is_benchmark_run(&self) -> bool {
        self.benchmark_frames.is_some()
            || self.benchmark_duration_secs.is_some()
            || self.streaming_benchmark_route_speed.is_some()
    }

    /// Whether the pacing instrumentation should run at all. It is measurement only, and only a
    /// benchmark report or the profiling campaign (itself a benchmark run) reads it, so an ordinary
    /// play session installs none of it. A jump without a frame limit or duration still installs it:
    /// the jump is documented to run without a report and warn that it has none.
    pub fn measures_pacing(&self) -> bool {
        self.is_benchmark_run() || self.benchmark_jump.is_some()
    }

    /// Whether the run moves the camera on its own: `--auto-fly-speed` or `--route`.
    pub fn flies(&self) -> bool {
        self.auto_fly_speed > 0.0 || self.route.is_some()
    }

    /// Whether the readiness scan records how far behind the flying camera each model finishes
    /// loading. Only the pacing report reads it, so a plain `--auto-fly-speed` run records nothing.
    pub fn records_fly_lag(&self) -> bool {
        self.flies() && self.measures_pacing()
    }

    /// The window's title: what kind of automated run this is and its `--run-label`, so a run on
    /// the taskbar says what it is. An interactive run is plain "Mudcrab".
    pub fn window_title(&self) -> String {
        let kind = if self.is_benchmark_run() {
            Some("benchmark")
        } else if self.streaming_fixture {
            Some("streaming fixture")
        } else if self.matched_route.is_some() {
            Some("matched-route")
        } else if self.shots.is_some() {
            Some("shots")
        } else {
            None
        };
        match (kind, self.run_label.as_deref()) {
            (Some(kind), Some(label)) => format!("Mudcrab - {kind}: {label}"),
            (Some(kind), None) => format!("Mudcrab - {kind}"),
            (None, Some(label)) => format!("Mudcrab - {label}"),
            (None, None) => "Mudcrab".to_owned(),
        }
    }

    /// Parses a command line into a [`ConfigAction`], or names the argument it
    /// does not recognise.
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Result<ConfigAction, ConfigError> {
        let args: Vec<String> = args.into_iter().collect();
        // Help wins wherever it appears, so `--typo --help` prints the options
        // rather than failing on the earlier argument.
        if args
            .iter()
            .any(|argument| argument == "-h" || argument == "--help")
        {
            return Ok(ConfigAction::Help);
        }
        // Version is checked before the option walk for the same reason as
        // help: `--version` must answer even when the rest is wrong.
        if shared::wants_version(args.iter().map(String::as_str)) {
            return Ok(ConfigAction::Version);
        }
        let mut config = Self::default();
        // The overhead acceptance camera states its own sun-shadow distance, so it does not lose
        // its ground shadows past `ULTRA_SUN_SHADOW_DISTANCE`. `--ini` is applied after it and
        // still wins.
        if args
            .iter()
            .any(|argument| argument == "--acceptance-screenshot")
        {
            config.sun_shadow_distance_limit = ACCEPTANCE_SCREENSHOT_SUN_SHADOW_DISTANCE;
        }
        let mut ini = SkyrimIni::default();
        for pair in args.windows(2) {
            if pair[0] == "--ini" {
                let path = PathBuf::from(take_raw(
                    "--ini",
                    "a Skyrim INI file path",
                    Some(pair[1].clone()),
                )?);
                if let Err(error) = ini.merge_file(&path) {
                    eprintln!("warning: ignoring --ini {}: {error}", path.display());
                }
            }
        }
        // Defer generator values until CLI grass switches resolve the imported draw state.
        // Inactive grass must not inherit unsupported INI generator values.
        config.grass = false;
        ini.apply(&mut config);
        config.settings_overrides.extend(
            args.iter()
                .filter(|argument| argument.starts_with("--"))
                .cloned(),
        );
        let mut grass_options = grass_ini::Options::default();
        let mut args = args.into_iter().peekable();
        while let Some(argument) = args.next() {
            match argument.as_str() {
                // The pre-scan above answers both spellings; these arms keep the
                // option list the help-drift tests read complete.
                "-h" => return Ok(ConfigAction::Help),
                "--help" => return Ok(ConfigAction::Help),
                "-V" => return Ok(ConfigAction::Version),
                "--version" => return Ok(ConfigAction::Version),
                // A bare `--` is the conventional end-of-options marker. The
                // engine takes no positional arguments, so it has nothing to
                // end, and main ignored it: keep ignoring it.
                "--" => {}
                "--ini" => {
                    take_raw("--ini", "a Skyrim INI file path", args.next())?;
                }
                "--assets" => {
                    config.assets_dir = take_value(
                        "--assets",
                        "a directory holding converted assets",
                        args.next(),
                    )?;
                }
                "--bug-report-dir" => {
                    let path = take_raw(
                        "--bug-report-dir",
                        "a nonempty local report directory path",
                        args.next(),
                    )?;
                    if path.trim().is_empty() {
                        return Err(ConfigError::invalid_value(
                            "--bug-report-dir",
                            Some(path),
                            "a nonempty local report directory path",
                        ));
                    }
                    config.bug_report_dir = Some(PathBuf::from(path));
                }
                "--worldspace" => {
                    let value = take_raw(
                        "--worldspace",
                        "a worldspace form id, decimal or 0x-hex",
                        args.next(),
                    )?;
                    config.worldspace_id = parse_u32(&value).ok_or_else(|| {
                        ConfigError::invalid_value(
                            "--worldspace",
                            Some(value),
                            "a worldspace form id, decimal or 0x-hex",
                        )
                    })?;
                }
                "--grid-x" => {
                    config.start_grid.0 = take_value("--grid-x", "a cell coordinate", args.next())?;
                }
                "--grid-y" => {
                    config.start_grid.1 = take_value("--grid-y", "a cell coordinate", args.next())?;
                }
                "--stream-radius" => {
                    grass_options.explicit_stream_radius = true;
                    let raw = take_raw("--stream-radius", STREAM_RADIUS_EXPECTED, args.next())?;
                    let value = raw
                        .parse::<i32>()
                        .ok()
                        .filter(|value| (0..=MAX_STREAM_RADIUS).contains(value))
                        .ok_or_else(|| {
                            ConfigError::invalid_value(
                                "--stream-radius",
                                Some(raw),
                                STREAM_RADIUS_EXPECTED,
                            )
                        })?;
                    config.stream_radius = value;
                    config.unload_radius = value + 1;
                }
                "--headless" => config.headless = true,
                "--hidden-window" => config.hidden_window = true,
                "--grass" => grass_options.requested = Some(true),
                "--no-grass" => grass_options.requested = Some(false),
                "--grass-tuning" => {
                    config.grass_tuning = Some(PathBuf::from(take_raw(
                        "--grass-tuning",
                        "a grass appearance TOML path",
                        args.next(),
                    )?));
                }
                "--grass-tuning-info" => {
                    config.grass_tuning = Some(PathBuf::from(take_raw(
                        "--grass-tuning-info",
                        "a grass appearance TOML path",
                        args.next(),
                    )?));
                    config.grass_tuning_info = true;
                }
                "--grass-radius"
                | "--grass-uploads-per-frame"
                | "--grass-density"
                | "--grass-min-spacing"
                | "--grass-fade-start"
                | "--grass-fade-end"
                | "--grass-cache-mib" => {
                    // Missing values must not consume another option. Validation also runs
                    // for configurations constructed directly by library callers.
                    let value = args.next_if(|value| !value.starts_with("--"));
                    grass_options.add_numeric(argument, value);
                }
                "--background-window" => config.background_window = true,
                "--max-unloads-per-frame" => {
                    config.max_cell_unloads_per_frame = take_value(
                        "--max-unloads-per-frame",
                        "a cell count, 0 for unlimited",
                        args.next(),
                    )?;
                }
                "--max-model-spawns-per-frame" => {
                    config.max_model_spawns_per_frame = take_value(
                        "--max-model-spawns-per-frame",
                        "a model count, 0 for unlimited",
                        args.next(),
                    )?;
                }
                "--prioritize-streaming" => config.prioritize_streaming = true,
                "--max-scene-loads" => {
                    config.max_scene_loads = take_value(
                        "--max-scene-loads",
                        "a scene job count, 0 for unlimited",
                        args.next(),
                    )?;
                }
                "--adaptive-streaming" => {
                    config.adaptive_streaming = true;
                    config.prioritize_streaming = true;
                }
                "--max-streaming-backlog" => {
                    config.max_streaming_backlog = take_value(
                        "--max-streaming-backlog",
                        "a downstream queue count, 0 to disable",
                        args.next(),
                    )?;
                }
                "--streaming-memory-mib" => {
                    config.streaming_memory_mib = take_mib(
                        "--streaming-memory-mib",
                        "a MiB size that fits bytes, 0 to disable",
                        args.next(),
                    )?;
                }
                "--walk-camera-trace" => {
                    config.walk_camera_trace = Some(take_value(
                        "--walk-camera-trace",
                        "a file path for the per-frame WALK camera trace",
                        args.next(),
                    )?);
                }
                "--streaming-costs" => {
                    config.streaming_costs = Some(take_value(
                        "--streaming-costs",
                        "a file path for streaming cost metadata",
                        args.next(),
                    )?);
                }
                "--streaming-headroom-mib" => {
                    config.streaming_headroom_mib = take_mib(
                        "--streaming-headroom-mib",
                        "a MiB size that fits bytes, 0 to reserve no headroom",
                        args.next(),
                    )?;
                }
                "--streaming-frame-ms" => {
                    config.streaming_frame_ms = take_number(
                        "--streaming-frame-ms",
                        "a positive number of milliseconds",
                        Bound::Positive,
                        args.next(),
                    )?;
                }
                // 0 keeps the automatic size; a count past the cap is refused like a value that
                // fails to parse.
                "--io-threads" => {
                    let raw = take_raw("--io-threads", IO_THREADS_EXPECTED, args.next())?;
                    config.io_threads = raw
                        .parse::<usize>()
                        .ok()
                        .filter(|value| *value <= MAX_IO_THREADS)
                        .ok_or_else(|| {
                            ConfigError::invalid_value(
                                "--io-threads",
                                Some(raw),
                                IO_THREADS_EXPECTED,
                            )
                        })?;
                }
                "--max-upload-mib-per-frame" => {
                    config.max_upload_mib_per_frame = take_value(
                        "--max-upload-mib-per-frame",
                        "a size in MiB, 0 for unlimited",
                        args.next(),
                    )?;
                }
                "--max-commit-ms" => {
                    let millis: f64 = take_number(
                        "--max-commit-ms",
                        "a positive number of milliseconds",
                        Bound::Positive,
                        args.next(),
                    )?;
                    config.max_commit_micros_per_frame =
                        (millis * 1_000.0).round().clamp(1.0, u64::MAX as f64) as u64;
                }
                "--benchmark-only" => config.benchmark_only = true,
                "--benchmark-frames" => {
                    config.benchmark_frames = Some(take_value(
                        "--benchmark-frames",
                        "a frame count",
                        args.next(),
                    )?);
                }
                "--benchmark-duration" => {
                    config.benchmark_duration_secs = Some(take_number(
                        "--benchmark-duration",
                        "a positive number of seconds",
                        Bound::Positive,
                        args.next(),
                    )?);
                }
                "--benchmark-warmup-frames" => {
                    config.benchmark_warmup_frames =
                        take_value("--benchmark-warmup-frames", "a frame count", args.next())?;
                }
                "--benchmark-vsync" => config.benchmark_vsync = true,
                "--streaming-benchmark-route-speed" => {
                    config.streaming_benchmark_route_speed = Some(take_number(
                        "--streaming-benchmark-route-speed",
                        "a finite speed in units per second, 0 or more",
                        Bound::NonNegative,
                        args.next(),
                    )?);
                }
                "--streaming-benchmark-route-secs" => {
                    config.streaming_benchmark_route_secs = take_number(
                        "--streaming-benchmark-route-secs",
                        "a positive finite number of seconds",
                        Bound::Positive,
                        args.next(),
                    )?;
                }
                "--streaming-benchmark-tail-secs" => {
                    config.streaming_benchmark_tail_secs = take_number(
                        "--streaming-benchmark-tail-secs",
                        "a finite number of seconds, 0 or more",
                        Bound::NonNegative,
                        args.next(),
                    )?;
                }
                "--streaming-benchmark-settle-secs" => {
                    config.streaming_benchmark_settle_secs = take_number(
                        "--streaming-benchmark-settle-secs",
                        "a finite number of seconds, 0 or more",
                        Bound::NonNegative,
                        args.next(),
                    )?;
                }
                "--streaming-benchmark-expected-models" => {
                    config.streaming_benchmark_expected_models = Some(take_value(
                        "--streaming-benchmark-expected-models",
                        "a model count",
                        args.next(),
                    )?);
                }
                "--streaming-benchmark-expected-lod-chunks" => {
                    config.streaming_benchmark_expected_lod_chunks = Some(take_value(
                        "--streaming-benchmark-expected-lod-chunks",
                        "a LOD chunk count",
                        args.next(),
                    )?);
                }
                "--streaming-benchmark-expected-terrain" => {
                    config.streaming_benchmark_expected_terrain = Some(take_value(
                        "--streaming-benchmark-expected-terrain",
                        "a terrain patch count",
                        args.next(),
                    )?);
                }
                "--streaming-benchmark-expected-water" => {
                    config.streaming_benchmark_expected_water = Some(take_value(
                        "--streaming-benchmark-expected-water",
                        "a water surface count",
                        args.next(),
                    )?);
                }
                // Unlike its neighbours, a bad jump only warns: the jump is an add-on to a
                // benchmark run, which still measures and writes its report without it.
                "--benchmark-jump" => match args.next_if(|value| !value.starts_with("--")) {
                    Some(raw) => match parse_grid(&raw) {
                        Some(value) if in_jump_grid_range(value) => {
                            config.benchmark_jump = Some(value)
                        }
                        Some((x, y)) => eprintln!(
                            "warning: ignoring --benchmark-jump {x},{y}: grid coordinates must be within {}..={JUMP_GRID_LIMIT}",
                            -JUMP_GRID_LIMIT
                        ),
                        None => eprintln!(
                            "warning: ignoring malformed --benchmark-jump {raw:?}; expected \"<grid-x>,<grid-y>\" integers"
                        ),
                    },
                    None => eprintln!(
                        "warning: missing value for --benchmark-jump; expected \"<grid-x>,<grid-y>\" integers"
                    ),
                },
                "--benchmark-output" => {
                    config.benchmark_output = take_value(
                        "--benchmark-output",
                        "a file path for the benchmark report",
                        args.next(),
                    )?;
                }
                // The value of these two may be left out, and a value left out must not swallow
                // the next option.
                "--run-label" => {
                    config.run_label = args.next_if(|value| !value.starts_with("--"));
                }
                "--benchmark-frame-times" => {
                    if let Some(value) = args.next_if(|value| !value.starts_with("--")) {
                        config.benchmark_frame_times = Some(value.into());
                    }
                }
                "--accept-min-fps" => {
                    config.accept_min_fps = take_number(
                        "--accept-min-fps",
                        "a frame rate, 0 or more",
                        Bound::NonNegative,
                        args.next(),
                    )?;
                }
                "--accept-p95-ms" => {
                    config.accept_p95_ms = take_number(
                        "--accept-p95-ms",
                        "a frame time in milliseconds, 0 or more",
                        Bound::NonNegative,
                        args.next(),
                    )?;
                }
                "--accept-max-memory-growth-gib" => {
                    config.accept_max_memory_growth_gib = take_number(
                        "--accept-max-memory-growth-gib",
                        "a memory size in GiB, 0 or more",
                        Bound::NonNegative,
                        args.next(),
                    )?;
                }
                "--accept-frame-pass-bar" => config.accept_frame_pass_bar = true,
                "--auto-fly-speed" => {
                    config.auto_fly_speed = take_number(
                        "--auto-fly-speed",
                        "a speed in units per second, 0 or more",
                        Bound::NonNegative,
                        args.next(),
                    )?;
                }
                "--route" => {
                    config.route = Some(take_value("--route", "a route file path", args.next())?);
                }
                "--frame-budget-ms" => {
                    config.frame_budget_ms = take_number(
                        "--frame-budget-ms",
                        "a positive number of milliseconds",
                        Bound::Positive,
                        args.next(),
                    )?;
                }
                "--allow-incomplete-assets" => config.allow_incomplete_assets = true,
                "--synthetic-instances" => {
                    config.synthetic_instances =
                        take_value("--synthetic-instances", "an instance count", args.next())?;
                }
                "--profile-output" => {
                    config.profile_output_dir = Some(take_value(
                        "--profile-output",
                        "a directory path for the profile bundle",
                        args.next(),
                    )?);
                }
                "--profile-scenario" => {
                    config.profile_scenario =
                        take_value("--profile-scenario", "a scenario name", args.next())?;
                }
                "--profile-run-id" => {
                    config.profile_run_id =
                        take_value("--profile-run-id", "a run id", args.next())?;
                }
                "--profile-commit" => {
                    config.profile_commit =
                        take_value("--profile-commit", "a commit hash", args.next())?;
                }
                "--profile-dirty-worktree" => config.profile_dirty_worktree = true,
                "--profile-gpu-inventory" => config.profile_gpu_inventory = true,
                "--profile-hardware" => {
                    config.profile_hardware = take_value(
                        "--profile-hardware",
                        "a description of the hardware",
                        args.next(),
                    )?;
                }
                "--acceptance-screenshot" => {
                    config.acceptance_screenshot = Some(take_value(
                        "--acceptance-screenshot",
                        "a file path for the screenshot",
                        args.next(),
                    )?);
                }
                "--screenshot-camera-offset" => {
                    const EXPECTED: &str = "three finite numbers \"x,y,z\"";
                    let raw = take_raw("--screenshot-camera-offset", EXPECTED, args.next())?;
                    config.screenshot_camera_offset =
                        Some(parse_offset(&raw).ok_or_else(|| {
                            ConfigError::invalid_value(
                                "--screenshot-camera-offset",
                                Some(raw),
                                EXPECTED,
                            )
                        })?);
                }
                // A path left out is an error, and must not swallow the next option: a `--shots`
                // with no path is no mode at all, and continuing would silently launch an ordinary
                // interactive run.
                "--matched-route" => {
                    config.matched_route = Some(take_value(
                        "--matched-route",
                        "a route fixture",
                        args.next(),
                    )?);
                }
                "--color-grade" => {
                    let raw = take_raw("--color-grade", SCENE_GRADE_VALUES, args.next())?;
                    config.color_grade = SceneGradeMode::parse(&raw).ok_or_else(|| {
                        ConfigError::invalid_value("--color-grade", Some(raw), SCENE_GRADE_VALUES)
                    })?;
                }
                "--grade-preset" => {
                    config.grade_preset =
                        Some(take_value("--grade-preset", "a JSON file", args.next())?);
                }
                "--tone-map" => {
                    let raw = take_raw("--tone-map", "tony or retail-curve", args.next())?;
                    config.tone_map = SceneToneMapMode::parse(&raw).ok_or_else(|| {
                        ConfigError::invalid_value("--tone-map", Some(raw), "tony or retail-curve")
                    })?;
                }
                "--tone-map-params" => {
                    config.tone_map_params =
                        Some(take_value("--tone-map-params", "a JSON file", args.next())?);
                }
                "--image-space" => {
                    let raw =
                        take_raw("--image-space", "a FormID, decimal or 0x-hex", args.next())?;
                    config.image_space = Some(parse_u32(&raw).ok_or_else(|| {
                        ConfigError::invalid_value(
                            "--image-space",
                            Some(raw),
                            "a FormID, decimal or 0x-hex",
                        )
                    })?);
                }
                "--image-space-weather" => {
                    let raw = take_raw(
                        "--image-space-weather",
                        "a FormID, decimal or 0x-hex",
                        args.next(),
                    )?;
                    config.image_space_weather = Some(parse_u32(&raw).ok_or_else(|| {
                        ConfigError::invalid_value(
                            "--image-space-weather",
                            Some(raw),
                            "a FormID, decimal or 0x-hex",
                        )
                    })?);
                }
                "--image-space-slot" => {
                    let raw = take_raw(
                        "--image-space-slot",
                        "sunrise, day, sunset or night",
                        args.next(),
                    )?;
                    config.image_space_slot =
                        Some(ImageSpaceSlot::parse(&raw).ok_or_else(|| {
                            ConfigError::invalid_value(
                                "--image-space-slot",
                                Some(raw),
                                "sunrise, day, sunset or night",
                            )
                        })?);
                }
                "--visual-profile" => {
                    let raw = take_raw("--visual-profile", VISUAL_PROFILE_VALUES, args.next())?;
                    config.visual_profile = VisualProfile::parse(&raw).ok_or_else(|| {
                        ConfigError::invalid_value(
                            "--visual-profile",
                            Some(raw),
                            VISUAL_PROFILE_VALUES,
                        )
                    })?;
                }
                "--visual-preset" => {
                    let raw = take_raw("--visual-preset", "vivid or cool-gray", args.next())?;
                    config.visual_preset = SceneVisualPreset::parse(&raw).ok_or_else(|| {
                        ConfigError::invalid_value(
                            "--visual-preset",
                            Some(raw),
                            "vivid or cool-gray",
                        )
                    })?;
                }
                "--weather" => {
                    const EXPECTED: &str = "a weather editor id or hex form id";
                    let raw = take_raw("--weather", EXPECTED, args.next())?;
                    if raw.trim().is_empty() {
                        return Err(ConfigError::invalid_value("--weather", Some(raw), EXPECTED));
                    }
                    config.weather = Some(raw);
                }
                "--game-hour" => {
                    config.game_hour = take_clock_value("--game-hour", args.next())?;
                }
                "--timescale" => {
                    config.timescale = take_clock_value("--timescale", args.next())?;
                }
                "--sun-position" => {
                    let raw = take_raw("--sun-position", SUN_POSITION_EXPECTED, args.next())?;
                    config.sun_position = Some(parse_sun_position(&raw).ok_or_else(|| {
                        ConfigError::invalid_value(
                            "--sun-position",
                            Some(raw),
                            SUN_POSITION_EXPECTED,
                        )
                    })?);
                }
                "--shots" => {
                    config.shots = Some(take_value("--shots", "a shots file path", args.next())?);
                }
                "--start-shot" => {
                    config.start_shot = Some(take_value(
                        "--start-shot",
                        "a one-pose shots file",
                        args.next(),
                    )?);
                }
                "--always-active" => config.always_active = true,
                "--stdin-console" => config.stdin_console = true,
                "--no-render-diagnostics" => config.no_render_diagnostics = true,
                "--no-object-lod" => config.no_object_lod = true,
                "--no-tree-lod" => config.no_tree_lod = true,
                "--shots-no-room-culling" => config.shots_no_room_culling = true,
                "--shots-settle-timeout" => {
                    const EXPECTED: &str = "a positive number of seconds up to 600";
                    let raw = take_raw("--shots-settle-timeout", EXPECTED, args.next())?;
                    config.shots_settle_timeout = raw
                        .parse::<f32>()
                        .ok()
                        .filter(|value| value.is_finite() && *value > 0.0 && *value <= 600.0)
                        .ok_or_else(|| {
                            ConfigError::invalid_value(
                                "--shots-settle-timeout",
                                Some(raw),
                                EXPECTED,
                            )
                        })?;
                }
                "--shots-out" => {
                    config.shots_out = Some(take_value(
                        "--shots-out",
                        "a directory for the shots' images and log",
                        args.next(),
                    )?);
                }
                "--water-time" => {
                    config.water_time = Some(take_number(
                        "--water-time",
                        "a finite number of seconds, 0 or more",
                        Bound::NonNegative,
                        args.next(),
                    )?);
                }
                "--water-depth" => {
                    const EXPECTED: &str = "\"snapshot\" or \"constant\"";
                    let raw = take_raw("--water-depth", EXPECTED, args.next())?;
                    config.water_depth = if raw == "snapshot" {
                        WaterDepthSource::Snapshot
                    } else if raw == "constant" {
                        WaterDepthSource::Constant
                    } else {
                        return Err(ConfigError::invalid_value(
                            "--water-depth",
                            Some(raw),
                            EXPECTED,
                        ));
                    };
                }
                "--diagnostic-asset-fallbacks" => config.diagnostic_asset_fallbacks = true,
                "--material-fixture" => config.material_fixture = true,
                "--terrain-water-fixture" => config.terrain_water_fixture = true,
                "--terrain-water-fixture-msaa" => {
                    config.terrain_water_fixture_msaa =
                        parse_msaa("--terrain-water-fixture-msaa", args.next())?
                }
                "--transform-bounds-fixture" => config.transform_bounds_fixture = true,
                "--renderer-fixture" => config.renderer_fixture = true,
                "--streaming-fixture" => config.streaming_fixture = true,
                "--lights" => config.lights = true,
                "--no-lights" => config.lights = false,
                "--papyrus-scripts" => config.papyrus_scripts = true,
                "--physics-fixture" => config.physics_fixture = true,
                unknown => return Err(ConfigError::unrecognized(unknown)),
            }
        }
        ini.claim_active_fov(&mut config);
        if config.terrain_water_fixture_msaa != Msaa::Off && !config.terrain_water_fixture {
            return Err(ConfigError::MissingRequirement {
                option: "--terrain-water-fixture-msaa",
                requires: "--terrain-water-fixture",
            });
        }
        if config.streaming_benchmark_route_speed.is_some()
            && (config.benchmark_only
                || config.acceptance_screenshot.is_some()
                || config.shots.is_some()
                || config.matched_route.is_some()
                || config.route.is_some()
                || config.auto_fly_speed > 0.0
                || config.material_fixture
                || config.terrain_water_fixture
                || config.transform_bounds_fixture
                || config.renderer_fixture
                || config.streaming_fixture
                || config.physics_fixture)
        {
            return Err(ConfigError::invalid_value(
                "--streaming-benchmark-route-speed",
                config
                    .streaming_benchmark_route_speed
                    .map(|speed| speed.to_string()),
                "a world camera route without screenshots, shots, a route file, synthetic mode or fixtures",
            ));
        }
        // A route waits for CPU settlement with no other bound, so it needs the real-time deadline.
        if config.streaming_benchmark_route_speed.is_some()
            && config.benchmark_duration_secs.is_none()
        {
            return Err(ConfigError::MissingRequirement {
                option: "--streaming-benchmark-route-speed",
                requires: "--benchmark-duration",
            });
        }
        if let Some(speed) = config.streaming_benchmark_route_speed
            && (!(speed * config.streaming_benchmark_route_secs).is_finite()
                || !(config.streaming_benchmark_route_secs + config.streaming_benchmark_tail_secs)
                    .is_finite())
        {
            return Err(ConfigError::invalid_value(
                "--streaming-benchmark-route-secs",
                Some(config.streaming_benchmark_route_secs.to_string()),
                "a duration whose route distance and total duration remain finite",
            ));
        }
        // The inventory is written into the profile bundle; without one it would do nothing.
        if config.profile_gpu_inventory && config.profile_output_dir.is_none() {
            return Err(ConfigError::MissingRequirement {
                option: "--profile-gpu-inventory",
                requires: "--profile-output",
            });
        }
        if config.shots_no_room_culling && config.shots.is_none() {
            return Err(ConfigError::MissingRequirement {
                option: "--shots-no-room-culling",
                requires: "--shots",
            });
        }
        // The profile owns the grade default. `--color-grade` is refused under `skyrim`, so the
        // default only applies when the flag is absent.
        if !config
            .settings_overrides
            .iter()
            .any(|flag| flag == "--color-grade")
        {
            config.color_grade = config.visual_profile.default_color_grade();
        }
        config.check_visual_profile()?;
        grass_options.apply(&mut config);
        config.drop_jump_the_run_would_overwrite();
        Ok(ConfigAction::Run(Box::new(config)))
    }

    /// The reason text for a fixture run that builds no streaming runtime (see `app.rs`), or
    /// `None` when none of those fixtures is selected.
    fn non_streaming_fixture(&self) -> Option<&'static str> {
        if self.material_fixture {
            Some("--material-fixture creates no streaming runtime to jump in")
        } else if self.terrain_water_fixture {
            Some("--terrain-water-fixture creates no streaming runtime to jump in")
        } else if self.transform_bounds_fixture {
            Some("--transform-bounds-fixture creates no streaming runtime to jump in")
        } else if self.renderer_fixture {
            Some("--renderer-fixture creates no streaming runtime to jump in")
        } else if self.physics_fixture {
            Some("--physics-fixture creates no streaming runtime to jump in")
        } else {
            None
        }
    }

    /// `--benchmark-jump` moves the camera once, so a run that keeps driving it would undo the
    /// jump: auto-fly keeps moving it, the streaming fixture moves it every frame, a shots run poses
    /// it for each shot, and a screenshot run anchors streaming on the start cell. A synthetic
    /// `--benchmark-only` run loads no world, so nothing would carry the jump out.
    fn drop_jump_the_run_would_overwrite(&mut self) {
        let reason = if self.benchmark_only {
            Some("--benchmark-only loads no world to jump in")
        } else if let Some(fixture) = self.non_streaming_fixture() {
            Some(fixture)
        } else if self.auto_fly_speed > 0.0 {
            Some("--auto-fly-speed keeps driving the camera")
        } else if self.route.is_some() {
            Some("--route keeps driving the camera")
        } else if self.acceptance_screenshot.is_some() {
            Some("--acceptance-screenshot anchors streaming on the start cell")
        } else if self.streaming_fixture {
            Some("--streaming-fixture moves the camera every frame")
        } else if self.shots.is_some() {
            Some("--shots sets the camera pose for each shot")
        } else if self.streaming_benchmark_route_speed.is_some() {
            Some("--streaming-benchmark-route-speed owns the camera")
        } else if self.matched_route.is_some() {
            Some("--matched-route sets the camera pose for each route step")
        } else {
            None
        };
        let Some(reason) = reason else {
            // The jump still runs, but with no frame limit or duration no benchmark report (which
            // carries the pacing fields) is written, so there is nothing to read the jump out of.
            if let Some((x, y)) = self.benchmark_jump
                && !self.is_benchmark_run()
            {
                eprintln!(
                    "warning: --benchmark-jump {x},{y} has no report to appear in without --benchmark-frames or --benchmark-duration"
                );
            }
            return;
        };
        if let Some((x, y)) = self.benchmark_jump.take() {
            eprintln!("warning: ignoring --benchmark-jump {x},{y}: {reason}");
        }
    }
}

/// The widest `--stream-radius` the engine takes: the unload ring is one cell wider, and the
/// streamer measures that ring as `2 * unload_radius + 1` cells across in an `i32`, which this
/// keeps from overflowing.
pub const MAX_STREAM_RADIUS: i32 = (i32::MAX - 3) / 2;

/// What `--stream-radius` takes, with [`MAX_STREAM_RADIUS`] spelled out; a test holds the two
/// equal.
const STREAM_RADIUS_EXPECTED: &str = "a cell count from 0 to 1073741822";

/// What `--sun-position` takes: azimuth clockwise from north, then elevation above the horizon.
const SUN_POSITION_EXPECTED: &str =
    "two finite angles in degrees: azimuth,elevation (elevation 0 to 90)";

/// Test shorthand for a command line that must ask for a run.
#[cfg(test)]
impl EngineConfig {
    pub(crate) fn run_from_args(args: impl IntoIterator<Item = String>) -> Self {
        match Self::from_args(args) {
            Ok(ConfigAction::Run(config)) => *config,
            other => panic!("expected a run configuration, got {other:?}"),
        }
    }
}

fn parse_offset(value: &str) -> Option<(f32, f32, f32)> {
    let mut parts = value.split(',');
    let x: f32 = parts.next()?.trim().parse().ok()?;
    let y: f32 = parts.next()?.trim().parse().ok()?;
    let z: f32 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() || !x.is_finite() || !y.is_finite() || !z.is_finite() {
        return None;
    }
    Some((x, y, z))
}

/// The furthest grid coordinate `--benchmark-jump` accepts. The jump position maths subtracts the
/// render origin and scales by the cell size, so an extreme `i32` would overflow; half the distance
/// to `i32::MAX` in cells is far past any converted world.
const JUMP_GRID_LIMIT: i32 = 512;

fn in_jump_grid_range((x, y): (i32, i32)) -> bool {
    (-JUMP_GRID_LIMIT..=JUMP_GRID_LIMIT).contains(&x)
        && (-JUMP_GRID_LIMIT..=JUMP_GRID_LIMIT).contains(&y)
}

fn parse_grid(value: &str) -> Option<(i32, i32)> {
    let mut parts = value.split(',');
    let x: i32 = parts.next()?.trim().parse().ok()?;
    let y: i32 = parts.next()?.trim().parse().ok()?;
    parts.next().is_none().then_some((x, y))
}

fn parse_sun_position(value: &str) -> Option<(f32, f32)> {
    let mut parts = value.split(',');
    let azimuth: f32 = parts.next()?.trim().parse().ok()?;
    let elevation: f32 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some()
        || !azimuth.is_finite()
        || !elevation.is_finite()
        || !(0.0..=90.0).contains(&elevation)
    {
        return None;
    }
    Some((azimuth.rem_euclid(360.0), elevation))
}

fn parse_u32(value: &str) -> Option<u32> {
    value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .map_or_else(
            || value.parse().ok(),
            |hex| u32::from_str_radix(hex, 16).ok(),
        )
}

/// The value of a value-taking option, as written.
///
/// A missing value, or one that is another option, is an error rather than
/// something to ignore: `--profile-hardware --worldspace` would otherwise
/// swallow the second option, leaving the run in a state neither spelling
/// asked for.
fn take_raw(
    option: &'static str,
    expected: &'static str,
    value: Option<String>,
) -> Result<String, ConfigError> {
    match value {
        Some(value) if !value.starts_with("--") => Ok(value),
        // Only `--` marks an option: a path or a negative number may start
        // with a single dash.
        other => Err(ConfigError::invalid_value(option, other, expected)),
    }
}

/// As [`take_raw`], parsed into the type the option feeds.
fn take_value<T: std::str::FromStr>(
    option: &'static str,
    expected: &'static str,
    value: Option<String>,
) -> Result<T, ConfigError> {
    let value = take_raw(option, expected, value)?;
    value
        .parse::<T>()
        .map_err(|_| ConfigError::invalid_value(option, Some(value), expected))
}

fn parse_msaa(option: &'static str, value: Option<String>) -> Result<Msaa, ConfigError> {
    const EXPECTED: &str = "1, 2, 4 or 8";
    let raw = take_raw(option, EXPECTED, value)?;
    match raw.as_str() {
        "1" | "off" => Ok(Msaa::Off),
        "2" => Ok(Msaa::Sample2),
        "4" => Ok(Msaa::Sample4),
        "8" => Ok(Msaa::Sample8),
        _ => Err(ConfigError::invalid_value(option, Some(raw), EXPECTED)),
    }
}

fn take_mib(
    option: &'static str,
    expected: &'static str,
    value: Option<String>,
) -> Result<usize, ConfigError> {
    let raw = take_raw(option, expected, value)?;
    raw.parse::<usize>()
        .ok()
        .filter(|mib| mib.checked_mul(1024 * 1024).is_some())
        .ok_or_else(|| ConfigError::invalid_value(option, Some(raw), expected))
}

/// The range a numeric option's value must fall in. Neither admits NaN or an infinity.
#[derive(Debug, Clone, Copy)]
enum Bound {
    /// Greater than zero.
    Positive,
    /// Zero or greater.
    NonNegative,
}

/// As [`take_value`] for a floating-point option: the value must also be finite and within
/// `bound`, or it is refused as written.
fn take_number<T>(
    option: &'static str,
    expected: &'static str,
    bound: Bound,
    value: Option<String>,
) -> Result<T, ConfigError>
where
    T: std::str::FromStr + Copy + Into<f64>,
{
    let raw = take_raw(option, expected, value)?;
    let accepted = raw.parse::<T>().ok().filter(|value| {
        let value: f64 = (*value).into();
        value.is_finite()
            && match bound {
                Bound::Positive => value > 0.0,
                Bound::NonNegative => value >= 0.0,
            }
    });
    accepted.ok_or_else(|| ConfigError::invalid_value(option, Some(raw), expected))
}

/// Parse the two clock controls with finite ranges while keeping each CLI match arm discoverable.
fn take_clock_value(option: &'static str, value: Option<String>) -> Result<f64, ConfigError> {
    let raw = take_raw(option, "a finite nonnegative number", value)?;
    raw.parse::<f64>()
        .ok()
        .filter(|v| {
            v.is_finite()
                && *v >= 0.0
                && if option == "--game-hour" {
                    *v < 24.0
                } else {
                    *v <= 1_000_000.0
                }
        })
        .ok_or_else(|| {
            ConfigError::invalid_value(
                option,
                Some(raw),
                "hour in [0,24), or timescale in [0,1000000]",
            )
        })
}

/// The option `argument` most likely meant, if it is within two edits of one.
/// Ties go to the first option the help text lists.
///
/// The candidates are [`HELP_TEXT`]'s option tokens, which the tests hold equal
/// to the parser's match arms.
fn nearest_option(argument: &str) -> Option<&'static str> {
    let mut nearest: Option<(usize, &'static str)> = None;
    for option in option_tokens(HELP_TEXT) {
        let distance = edit_distance(argument, option);
        if distance <= 2 && nearest.is_none_or(|(best, _)| distance < best) {
            nearest = Some((distance, option));
        }
    }
    nearest.map(|(_, option)| option)
}

/// Every `--option` token in `text`, so the help text and the parser arms can be
/// compared without a third list of option names to keep in step.
///
/// A token counts only where it starts a word (see [`starts_a_word`]), so
/// `word--word` and `0--10` inside a string are not read as options.
fn option_tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("--") {
        let after = &rest[start + 2..];
        let length = if after.starts_with(|character: char| character.is_ascii_alphanumeric()) {
            after
                .find(|character: char| !is_option_character(character))
                .unwrap_or(after.len())
        } else {
            // A bare `--` separator, or a rule of dashes, is not an option.
            0
        };
        if length > 0 && starts_a_word(rest, start) {
            tokens.push(&rest[start..start + 2 + length]);
        }
        // Advance past the token, or past one dash of a separator so a rule of
        // dashes cannot loop. A `--` at the very end of the text ends the scan.
        rest = after.get(length.max(1)..).unwrap_or_default();
    }
    tokens
}

/// True when `index` in `text` starts a word: the text's start, a whitespace
/// boundary, the far side of a quote (how the PowerShell scripts spell an
/// option), or shell punctuation such as `(`, `=` or `;`.
fn starts_a_word(text: &str, index: usize) -> bool {
    text[..index].chars().next_back().is_none_or(|previous| {
        previous.is_whitespace()
            || matches!(previous, '"' | '\'' | '(' | '=' | ';' | '|' | '&' | ',')
    })
}

/// Options are spelled with ASCII lower case letters, digits and inner dashes.
fn is_option_character(character: char) -> bool {
    character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
}

/// Levenshtein distance, used only to propose a correction for a mistyped
/// option.
fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];
    for (index, left_character) in left.chars().enumerate() {
        current[0] = index + 1;
        for (offset, right_character) in right.iter().enumerate() {
            let substitution = previous[offset] + usize::from(left_character != *right_character);
            current[offset + 1] = substitution
                .min(previous[offset + 1] + 1)
                .min(current[offset] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This file, so the tests can read the parser's own match arms back out of
    /// it instead of keeping a second list of option names in step by hand.
    const CONFIG_SOURCE: &str = include_str!("config.rs");

    /// Options the perf harness passes to the programs it drives (git, cargo and
    /// samply). Scoped to its directory so an engine launcher passing one still
    /// fails the audit.
    const PERF_HARNESS_TOOL_FLAGS: &[&str] = &[
        "--detach",                  // git worktree add
        "--force",                   // git worktree remove
        "--show-toplevel",           // git rev-parse
        "--verify",                  // git rev-parse
        "--git-common-dir",          // git rev-parse
        "--repo",                    // workspace.py
        "--isolated",                // workspace.py cargo
        "--needed-gib",              // workspace.py cargo
        "--rate",                    // samply record
        "--save-only",               // samply record
        "--unstable-presymbolicate", // samply record
    ];

    /// Flags owned by one release script: (file name, flag). Scoped like the
    /// observation tool's `--verify`, so any other script passing one of them
    /// to the engine still fails the audit.
    const SCRIPT_SCOPED_FLAGS: &[(&str, &str)] = &[
        ("install.sh", "--progress-bar"), // curl
        ("stage-release.sh", "--dest"),
        ("stage-release.sh", "--target"),
        // footprint_guard.py owns its own CLI and its test drives that CLI. The
        // guard watches a process the caller started and is not an engine
        // launcher. `--pid` is already in NON_ENGINE_FLAGS.
        ("footprint_guard.py", "--limit-gib"),
        ("footprint_guard.py", "--interval-ms"),
        ("footprint_guard.py", "--deadline-s"),
        ("footprint_guard.py", "--no-children"),
        ("footprint_guard.py", "--log"),
        ("test_footprint_guard.py", "--limit-gib"),
        ("test_footprint_guard.py", "--log"),
        // pr_size.py is the advisory GitHub pull request size labeler. It reads
        // an API file list and never launches the engine, so both options belong
        // to its own CLI. Any other script passing them still fails the audit.
        ("pr_size.py", "--files"),
        ("pr_size.py", "--github-output"),
        // assign_milestones.py is the GitHub issue and pull request milestone
        // helper. It never launches the engine: it reads and writes the tracker
        // through `gh api`, so its own CLI and the gh flags belong to it alone.
        ("assign_milestones.py", "--repository"),
        ("assign_milestones.py", "--default-branch"),
        ("assign_milestones.py", "--dry-run"),
        ("assign_milestones.py", "--item"),
        ("assign_milestones.py", "--paginate"),
        ("assign_milestones.py", "--slurp"),
        ("assign_milestones.py", "--method"),
        // workspace.py owns its storage CLI and forwards Cargo and Git options. It
        // never launches the engine, so its flags are not engine options.
        ("workspace.py", "--apply"),
        ("workspace.py", "--artifact-dir"),
        ("workspace.py", "--cached"),
        ("workspace.py", "--exclude-standard"),
        ("workspace.py", "--others"),
        ("workspace.py", "--get"),
        ("workspace.py", "--git-common-dir"),
        ("workspace.py", "--git-hook"),
        ("workspace.py", "--isolated"),
        ("workspace.py", "--needed-gib"),
        ("workspace.py", "--older-than-days"),
        ("workspace.py", "--out-dir"),
        ("workspace.py", "--path-format"),
        ("workspace.py", "--repo"),
        ("workspace.py", "--root"),
        ("workspace.py", "--show-toplevel"),
        ("workspace.py", "--target-dir"),
        ("workspace.py", "--build-plan"),
        ("workspace.py", "--keep"),
        ("workspace.py", "--keep-days"),
        ("workspace.py", "--normal-priority"),
        // sccache options: workspace.py asks the sccache server where it caches.
        ("workspace.py", "--show-stats"),
        ("workspace.py", "--stats-format"),
        ("workspace.py", "--isolated-ttl-hours"),
        ("workspace.py", "--message-format"),
        ("workspace.py", "--no-run"),
        ("workspace.py", "--open"),
        ("workspace.py", "--timings"),
        // The retail-claim checker owns its diff range, repository path and the
        // stand-in audit modes. It never launches the engine.
        ("check_retail_claims.py", "--base"),
        ("check_retail_claims.py", "--head"),
        ("check_retail_claims.py", "--repo"),
        ("check_retail_claims.py", "--audit"),
        ("check_retail_claims.py", "--baseline"),
        ("check_retail_claims.py", "--write-baseline"),
        ("check_retail_claims.py", "--check-issues"),
        // sync_branch.py merges origin/main and drives git and the inventory tool. It never
        // launches the engine, so these options belong to its own CLI and its Git commands.
        ("sync_branch.py", "--base"),
        ("sync_branch.py", "--base-root"),
        ("sync_branch.py", "--detach"),
        ("sync_branch.py", "--diff-filter"),
        ("sync_branch.py", "--dry-run"),
        ("sync_branch.py", "--extraction"),
        ("sync_branch.py", "--force"),
        ("sync_branch.py", "--head"),
        ("sync_branch.py", "--ignore-unmatch"),
        ("sync_branch.py", "--inventory-command"),
        ("sync_branch.py", "--is-ancestor"),
        ("sync_branch.py", "--name-only"),
        ("sync_branch.py", "--no-edit"),
        ("sync_branch.py", "--no-fetch"),
        ("sync_branch.py", "--no-ff"),
        ("sync_branch.py", "--no-messages"),
        ("sync_branch.py", "--repo"),
        ("sync_branch.py", "--review-sources"),
        ("sync_branch.py", "--show-toplevel"),
        ("sync_branch.py", "--theirs"),
        ("sync_branch.py", "--verify"),
        ("sync_branch.py", "--write-tree"),
    ];

    /// Flags consumed by Cargo, Git, `world-inspect`, the dynamic loader,
    /// audit tools and launch wrappers. Wrappers also contain engine invocations,
    /// so every other scanned `--flag` must be accepted by the engine parser.
    const NON_ENGINE_FLAGS: &[&str] = &[
        "--all",                 // cargo fmt
        "--all-targets",         // cargo test, cargo clippy
        "--bin",                 // cargo test
        "--bins",                // cargo build
        "--check",               // cargo fmt
        "--release",             // cargo build
        "--workspace",           // cargo build, cargo test, cargo clippy
        "--ignore-submodules",   // git diff
        "--quiet",               // git diff
        "--short",               // git rev-parse
        "--output", // world-inspect, profiling, startup runner, repeat-terrain-startup.py
        "--pairs-output", // correlate_drawables.py
        "--cell",   // world-inspect
        "--radius", // world-inspect
        "--library-path", // ld-linux
        "--meshes", // audit-collision.py
        "--min-x",  // audit-collision.py
        "--max-x",  // audit-collision.py
        "--min-y",  // audit-collision.py
        "--max-y",  // audit-collision.py
        "--out",    // audit-collision.py
        "--expect-solid", // audit-collision.py
        "--expect-passable", // audit-collision.py
        "--original", // audit_asset_sizes.py
        "--json",   // audit_asset_sizes.py
        "--candidate-inventory", // audit-riverwood-reuse.py
        "--reference-inventory", // audit-riverwood-reuse.py
        "--manifest", // audit-riverwood-reuse.py
        "--include", // audit-z-fighting.py
        "--materials-only", // audit-z-fighting.py
        "--no-placements", // audit-z-fighting.py
        "--plane-tolerance", // audit-z-fighting.py
        "--min-overlap-area", // audit-z-fighting.py
        "--max-triangles", // audit-z-fighting.py
        "--max-comparisons", // audit-z-fighting.py
        "--max-examples", // audit-z-fighting.py
        "--progress", // audit-z-fighting.py
        "--jobs",   // audit-z-fighting.py
        "--locked", // cargo run
        "--manifest-path", // cargo run
        "--cpu-jobs", // converter
        "--io-jobs", // converter
        "--binary", // git diff
        "--porcelain", // git status
        "--engine", // repeat-terrain-startup.py
        "--repeats", // repeat-terrain-startup.py
        "--upload-budgets", // repeat-terrain-startup.py
        "--warmup", // repeat-terrain-startup.py
        "--duration", // repeat-terrain-startup.py
        "--timeout", // repeat-terrain-startup.py
        "--launch-prefix", // repeat-terrain-startup.py
        "--commit", // repeat-terrain-startup.py
        "--costs",  // compare-streaming-modes.py
        "--thermal-probe", // compare-streaming-modes.py
        "--ablation-repeats", // compare-streaming-modes.py
        "--resume", // compare-streaming-modes.py
        "--seed",   // streaming comparison scripts
        "--smoke",  // compare-streaming-modes.py
        "--experiment", // analyze-streaming-comparison.py
        "--output-dir", // analyze-streaming-comparison.py
        "--bootstrap-samples", // analyze-streaming-comparison.py
        "--comparison", // analyze-streaming-comparison.py
        "--output", // world inspection, profiling, startup runner
        "--pairs-output", // correlate_drawables.py
        "--native-preset", // prepare_skyrim_comparison.py
        "--calibration", // prepare_skyrim_comparison.py
        "--timeout", // run_skyrim_comparison.py
        "--user",   // systemctl
        "--property", // systemctl
        "--value",  // systemctl
        "--onlyvisible", // xdotool
        "--name",   // xdotool
        "--sync",   // xdotool
        "--psm",    // tesseract
        "--cell",   // world-inspect
        "--radius", // world-inspect
        "--library-path", // ld-linux
        "--meshes", // audit-collision.py
        "--min-x",  // audit-collision.py
        "--max-x",  // audit-collision.py
        "--min-y",  // audit-collision.py
        "--max-y",  // audit-collision.py
        "--out",    // audit-collision.py
        "--expect-solid", // audit-collision.py
        "--expect-passable", // audit-collision.py
        "--original", // audit_asset_sizes.py
        "--json",   // audit_asset_sizes.py
        "--candidate-inventory", // audit-riverwood-reuse.py
        "--reference-inventory", // audit-riverwood-reuse.py
        "--manifest", // audit-riverwood-reuse.py
        "--include", // audit-z-fighting.py
        "--materials-only", // audit-z-fighting.py
        "--no-placements", // audit-z-fighting.py
        "--plane-tolerance", // audit-z-fighting.py
        "--min-overlap-area", // audit-z-fighting.py
        "--max-triangles", // audit-z-fighting.py
        "--max-comparisons", // audit-z-fighting.py
        "--max-examples", // audit-z-fighting.py
        "--progress", // audit-z-fighting.py
        "--jobs",   // audit-z-fighting.py
        "--locked", // cargo run
        "--manifest-path", // cargo run
        "--cpu-jobs", // converter
        "--io-jobs", // converter
        "--binary", // git diff
        "--porcelain", // git status
        "--engine", // repeat-terrain-startup.py
        "--repeats", // repeat-terrain-startup.py
        "--upload-budgets", // repeat-terrain-startup.py
        "--warmup", // repeat-terrain-startup.py
        "--duration", // repeat-terrain-startup.py
        "--timeout", // repeat-terrain-startup.py
        "--launch-prefix", // repeat-terrain-startup.py
        "--commit", // repeat-terrain-startup.py
        "--config", // capture_tonemap_tuning.py
        "--validate-only", // capture_tonemap_tuning.py
        "--clearmodifiers", // xdotool
        "--delay",  // xdotool
        "--console-open", // capture_skyrim_tonemap_state.py
        "--event",  // inspect_skyrim_gpu_capture.py, sample_skyrim_tonemap_gpu.py
        "--max-actions", // inspect_skyrim_gpu_capture.py
        "--max-resource-mib", // inspect_skyrim_gpu_capture.py
        "--max-resources", // inspect_skyrim_gpu_capture.py
        "--max-total-mib", // inspect_skyrim_gpu_capture.py
        "--previews", // inspect_skyrim_gpu_capture.py
        "--tail",   // inspect_skyrim_gpu_capture.py
        "--exe",    // inspect_skyrim_tonemap_memory.py
        "--pid",    // inspect_skyrim_tonemap_memory.py
        "--atol",   // replay_skyrim_tonemap.py
        "--dot-mode", // replay_skyrim_tonemap.py
        "--input",  // replay_skyrim_tonemap.py
        "--mad-mode", // replay_skyrim_tonemap.py
        "--rtol",   // replay_skyrim_tonemap.py
        "--capture-sha256", // sample_skyrim_tonemap_gpu.py
        "--output-id", // sample_skyrim_tonemap_gpu.py
        "--pixel",  // sample_skyrim_tonemap_gpu.py
        "--shader-id", // sample_skyrim_tonemap_gpu.py
        "--source-shader", // sample_skyrim_tonemap_gpu.py
        "--stage3-relative", // compare_stage_receipts.py
        "--stage3-absolute", // compare_stage_receipts.py
        "--stage4-bytes", // compare_stage_receipts.py
    ];

    fn run_config(arguments: &[&str]) -> EngineConfig {
        EngineConfig::run_from_args(arguments.iter().map(|argument| (*argument).to_owned()))
    }

    fn parse_error(arguments: &[&str]) -> ConfigError {
        match EngineConfig::from_args(arguments.iter().map(|argument| (*argument).to_owned())) {
            Err(error) => error,
            Ok(action) => panic!("expected an error, got {action:?}"),
        }
    }

    #[test]
    /// Appearance files are opt-in and both CLI modes require a path without consuming flags.
    fn grass_tuning_cli_selection_and_missing_paths() {
        let defaults = run_config(&[]);
        assert!(defaults.grass_tuning.is_none());
        assert!(!defaults.grass_tuning_info);
        let selected = run_config(&["--grass-tuning", "settings.toml"]);
        assert_eq!(selected.grass_tuning, Some(PathBuf::from("settings.toml")));
        assert!(!selected.grass_tuning_info);
        let info = run_config(&["--grass-tuning-info", "receipt.toml"]);
        assert_eq!(info.grass_tuning, Some(PathBuf::from("receipt.toml")));
        assert!(info.grass_tuning_info);
        for option in ["--grass-tuning", "--grass-tuning-info"] {
            for args in [vec![option], vec![option, "--grass"]] {
                assert!(matches!(
                    parse_error(&args),
                    ConfigError::InvalidValue { .. }
                ));
            }
        }
    }

    /// The option literals in single and grouped argument match arms, in source order.
    fn parser_options() -> Vec<&'static str> {
        CONFIG_SOURCE
            .lines()
            .skip_while(|line| *line != "            match argument.as_str() {")
            .skip(1)
            .take_while(|line| *line != "            }")
            .filter_map(|line| {
                let line = line.trim_start();
                let (option, rest) = leading_quoted(line.strip_prefix('|').unwrap_or(line))?;
                // The bare `--` arm is a no-op marker, not an option to document.
                ((matches!(option, "-h" | "-V") || option.starts_with("--"))
                    && !option.contains(char::is_whitespace)
                    && (rest.trim().is_empty() || rest.trim_start().starts_with("=>"))
                    && option != "--")
                    .then_some(option)
            })
            .collect()
    }

    /// The quoted literal `line` begins with, and the rest of the line.
    fn leading_quoted(line: &str) -> Option<(&str, &str)> {
        let (option, rest) = line.trim().strip_prefix('"')?.split_once('"')?;
        Some((option, rest))
    }

    /// Clock options validate finite ranges rather than admitting nonfinite runtime state.
    #[test]
    fn sun_clock_options_validate_hour_and_timescale() {
        // The default start hour is the retail `GameHour` record (GLOB 0x38); noon must be requested.
        assert_eq!(run_config(&[]).game_hour, 8.0);
        assert_eq!(run_config(&["--game-hour", "12"]).game_hour, 12.0);
        let config = run_config(&["--game-hour", "9.25", "--timescale", "0"]);
        assert_eq!((config.game_hour, config.timescale), (9.25, 0.0));
        for (key, value) in [
            ("--game-hour", "24"),
            ("--game-hour", "-1"),
            ("--game-hour", "NaN"),
            ("--timescale", "inf"),
            ("--timescale", "-1"),
        ] {
            assert!(EngineConfig::from_args([key.to_string(), value.to_string()]).is_err());
        }
    }

    /// `--weather` is off by default, keeps the text as written, and refuses a missing value.
    #[test]
    fn weather_override_is_off_by_default_and_takes_a_name_or_form_id() {
        assert_eq!(run_config(&[]).weather, None);
        assert_eq!(
            run_config(&["--weather", "SkyrimClear"]).weather.as_deref(),
            Some("SkyrimClear")
        );
        assert_eq!(
            run_config(&["--weather", "0x81A"]).weather.as_deref(),
            Some("0x81A")
        );
        for args in [
            &["--weather"][..],
            &["--weather", "--game-hour", "8"][..],
            &["--weather", " "][..],
        ] {
            assert!(parse_error(args).to_string().contains("--weather"));
        }
    }

    #[test]
    /// Verify grass defaults on and numeric options are finite without consuming next flags.
    fn grass_options_default_on_finite_and_do_not_consume_next_flags() {
        assert!(EngineConfig::default().grass);
        let config = EngineConfig::run_from_args(
            [
                "--grass",
                "--grass-density",
                "1.75",
                "--grass-min-spacing",
                "48",
                "--grass-radius",
                "4",
                "--grass-uploads-per-frame",
                "0",
            ]
            .map(str::to_owned),
        );
        assert!(config.grass);
        assert_eq!(config.grass_density_multiplier, 1.75);
        assert_eq!(config.grass_min_spacing, 48.0);
        assert_eq!(config.grass_uploads_per_frame, 0);
        assert_eq!(config.effective_grass_radius(), 4);
        assert_eq!(config.stream_radius, 5);
        assert!(config.validate_grass().is_ok());
        let invalid =
            EngineConfig::run_from_args(["--grass-density", "--headless"].map(str::to_owned));
        assert!(invalid.headless);
        assert!(invalid.validate_grass().is_err());
        for value in ["NaN", "inf", "oops"] {
            let invalid =
                EngineConfig::run_from_args(["--grass-density", value].map(str::to_owned));
            assert!(invalid.validate_grass().is_err());
        }
        assert!(
            EngineConfig {
                grass_min_spacing: f32::INFINITY,
                ..EngineConfig::default()
            }
            .validate_grass()
            .is_err()
        );
    }

    /// No-world modes retain their requested terrain radii when grass cannot render.
    #[test]
    fn g3_inactive_grass_preserves_no_world_streaming_settings() {
        for mode in [
            "--benchmark-only",
            "--material-fixture",
            "--terrain-water-fixture",
            "--transform-bounds-fixture",
            "--renderer-fixture",
            "--physics-fixture",
        ] {
            for grass_first in [false, true] {
                let mut args = vec![mode, "--grass-radius", "7"];
                args.insert(if grass_first { 0 } else { args.len() }, "--grass");
                let config = EngineConfig::run_from_args(args.into_iter().map(str::to_owned));
                assert_eq!(
                    (config.stream_radius, config.unload_radius),
                    (2, 3),
                    "{mode}, grass first: {grass_first}"
                );
                let explicit = EngineConfig::run_from_args(
                    [
                        mode,
                        "--grass",
                        "--grass-radius",
                        "7",
                        "--stream-radius",
                        "1",
                    ]
                    .map(str::to_owned),
                );
                assert_eq!((explicit.stream_radius, explicit.unload_radius), (1, 2));
                assert!(explicit.validate_grass().is_ok(), "{mode}");
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("radius.ini");
        std::fs::write(&path, "[General]\nuGridsToLoad=9\n").unwrap();
        let imported = EngineConfig::run_from_args([
            "--benchmark-only".to_owned(),
            "--grass".to_owned(),
            "--grass-radius".to_owned(),
            "7".to_owned(),
            "--ini".to_owned(),
            path.to_string_lossy().into_owned(),
        ]);
        assert_eq!((imported.stream_radius, imported.unload_radius), (4, 5));
    }

    /// Converted-world and streaming-fixture grass still expand the terrain ring.
    #[test]
    fn g3_active_world_grass_still_expands_streaming_settings() {
        for mode in [None, Some("--streaming-fixture")] {
            let mut args = vec!["--grass", "--grass-radius", "7"];
            args.extend(mode);
            let config = EngineConfig::run_from_args(args.into_iter().map(str::to_owned));
            assert!(config.grass);
            assert!(config.validate_grass().is_ok());
            assert_eq!((config.stream_radius, config.unload_radius), (8, 9));
            assert_eq!(config.effective_grass_radius(), 7);
        }
    }

    #[test]
    /// Verify grass fade reaches zero before a cell can leave its generated ring.
    fn grass_fade_reaches_zero_before_a_cell_can_leave_its_generated_ring() {
        for radius in 1..5 {
            let config = EngineConfig {
                grass: true,
                grass_radius: radius,
                stream_radius: radius + 1,
                grass_fade_start: 4000.0,
                grass_fade_end: 16000.0,
                ..EngineConfig::default()
            };
            assert!(config.validate_grass().is_ok());
            let (start, end) = config.effective_grass_fade();
            // After crossing into cell0, cell at -(radius+1) is retired. Its closest
            // edge is -radius*4096, reached as camera approaches the shared boundary.
            let retirement_distance = radius as f32 * shared::grass::GRASS_CELL_SIZE;
            assert!(end <= retirement_distance);
            assert!(start < end);
            assert!(((end - retirement_distance) / (end - start)).clamp(0.0, 1.0) == 0.0);
        }
        assert!(
            EngineConfig {
                grass: true,
                grass_radius: 0,
                ..EngineConfig::default()
            }
            .validate_grass()
            .is_err()
        );
        assert!(
            EngineConfig {
                grass: true,
                stream_radius: 1,
                ..EngineConfig::default()
            }
            .validate_grass()
            .is_err()
        );
        let (start, end) = EngineConfig::default().effective_grass_fade();
        assert!((start - 3584.0).abs() < 0.001);
        assert_eq!(end, 4096.0);
    }

    #[test]
    /// Verify grass fade clamp keeps large finite distances finite.
    fn grass_fade_clamp_keeps_large_finite_distances_finite() {
        let config = EngineConfig {
            grass: true,
            grass_fade_start: f32::MAX / 2.0,
            grass_fade_end: f32::MAX,
            ..EngineConfig::default()
        };
        assert!(config.validate_grass().is_ok());
        let (start, end) = config.effective_grass_fade();
        assert!(start.is_finite());
        assert!(end.is_finite());
        assert!((start - end / 2.0).abs() < 0.01);
    }

    #[test]
    fn defaults_to_one_cell_commit_within_a_sixty_fps_frame() {
        let config = EngineConfig::default();
        assert_eq!(config.max_cell_commits_per_frame, 1);
        assert_eq!(config.max_commit_micros_per_frame, 16_670);
        assert_eq!(config.max_cell_unloads_per_frame, 2);
        assert_eq!(config.max_model_spawns_per_frame, 32);
        assert_eq!(config.io_threads, 0);
    }

    /// The frame-budget pass bar is advisory unless the flag is given. Existing runs keep their
    /// verdicts; an acceptance caller opts in.
    #[test]
    fn the_frame_pass_bar_gate_is_off_by_default_and_parsed_as_a_switch() {
        assert!(!EngineConfig::default().accept_frame_pass_bar);
        assert!(!run_config(&[]).accept_frame_pass_bar);
        assert!(run_config(&["--accept-frame-pass-bar"]).accept_frame_pass_bar);
        // A switch takes no value, so a following option is not swallowed.
        let config = run_config(&["--accept-frame-pass-bar", "--benchmark-frames", "10"]);
        assert!(config.accept_frame_pass_bar);
        assert_eq!(config.benchmark_frames, Some(10));
    }

    /// Verify GPU inventory is opt-in and requires a profile output directory.
    #[test]
    fn gpu_inventory_is_separate_from_normal_profile_output() {
        assert!(!EngineConfig::default().profile_gpu_inventory);
        assert!(!run_config(&["--profile-output", "profiles/test"]).profile_gpu_inventory);
        let diagnostic = run_config(&[
            "--profile-gpu-inventory",
            "--profile-output",
            "profiles/test",
        ]);
        assert!(diagnostic.profile_gpu_inventory);
        assert_eq!(
            diagnostic.profile_output_dir,
            Some(PathBuf::from("profiles/test"))
        );
        // The switch alone must not silently do nothing or implicitly enable profile collection.
        let error = parse_error(&["--profile-gpu-inventory"]);
        assert!(matches!(
            error,
            ConfigError::MissingRequirement {
                option: "--profile-gpu-inventory",
                requires: "--profile-output",
            }
        ));
        assert_eq!(
            error.to_string(),
            "option '--profile-gpu-inventory' requires '--profile-output'. \
             Run with --help to list every option."
        );
    }

    #[test]
    fn demand_scheduling_is_opt_in_and_keeps_zero_unlimited() {
        let defaults = EngineConfig::default();
        assert!(!defaults.prioritize_streaming);
        assert_eq!(defaults.max_scene_loads, 0);
        let candidate = run_config(&["--prioritize-streaming", "--max-scene-loads", "32"]);
        assert!(candidate.prioritize_streaming);
        assert_eq!(candidate.max_scene_loads, 32);
        assert_eq!(run_config(&["--max-scene-loads", "0"]).max_scene_loads, 0);
        assert!(matches!(
            parse_error(&["--max-scene-loads", "-1"]),
            ConfigError::InvalidValue { .. }
        ));
    }

    #[test]
    fn pipeline_controls_default_off_and_preserve_fixed_limits() {
        let config = run_config(&[]);
        assert!(!config.adaptive_streaming);
        assert!(!config.streaming_controls_enabled());
        assert_eq!(config.streaming_backlog_limit(), 0);
        assert_eq!(config.memory_budget_bytes(), None);
        assert_eq!(config.streaming_headroom_bytes(), 2_048 * 1024 * 1024);
        assert_eq!(config.streaming_frame_ms, 16.67);
        assert!(config.streaming_costs.is_none());
        assert_eq!(config.max_scene_loads, 0);
        assert_eq!(config.max_model_spawns_per_frame, 32);
        assert_eq!(config.max_upload_bytes_per_frame(), Some(16 * 1024 * 1024));
    }

    #[test]
    fn dedicated_streaming_benchmark_route_is_opt_in_and_accepts_stationary_speed() {
        let defaults = run_config(&[]);
        assert!(!defaults.benchmark_vsync);
        assert!(defaults.streaming_benchmark_route_speed.is_none());
        assert_eq!(defaults.streaming_benchmark_settle_secs, 5.0);
        let config = run_config(&[
            "--streaming-benchmark-route-speed",
            "0",
            "--streaming-benchmark-route-secs",
            "45",
            "--streaming-benchmark-tail-secs",
            "10",
            "--streaming-benchmark-settle-secs",
            "5",
            "--streaming-benchmark-expected-models",
            "2029",
            "--streaming-benchmark-expected-lod-chunks",
            "176",
            "--streaming-benchmark-expected-terrain",
            "100",
            "--streaming-benchmark-expected-water",
            "25",
            "--benchmark-vsync",
            "--benchmark-duration",
            "210",
        ]);
        assert_eq!(config.streaming_benchmark_route_speed, Some(0.0));
        assert_eq!(config.streaming_benchmark_route_secs, 45.0);
        assert_eq!(config.streaming_benchmark_tail_secs, 10.0);
        assert_eq!(config.streaming_benchmark_expected_models, Some(2029));
        assert_eq!(config.streaming_benchmark_expected_lod_chunks, Some(176));
        assert_eq!(config.streaming_benchmark_expected_terrain, Some(100));
        assert_eq!(config.streaming_benchmark_expected_water, Some(25));
        assert!(config.benchmark_vsync);
        assert!(!config.interactive_world_physics());
        assert!(!config.streaming_controls_enabled());
    }

    #[test]
    fn benchmark_route_requires_a_real_time_deadline() {
        let error = parse_error(&["--streaming-benchmark-route-speed", "370"]);
        assert!(matches!(
            error,
            ConfigError::MissingRequirement {
                option: "--streaming-benchmark-route-speed",
                requires: "--benchmark-duration",
            }
        ));
        let config = run_config(&[
            "--streaming-benchmark-route-speed",
            "370",
            "--benchmark-duration",
            "210",
        ]);
        assert_eq!(config.benchmark_duration_secs, Some(210.0));
    }

    #[test]
    fn benchmark_route_rejects_invalid_numbers_and_anchored_camera_modes() {
        for option in [
            "--streaming-benchmark-route-speed",
            "--streaming-benchmark-tail-secs",
            "--streaming-benchmark-settle-secs",
        ] {
            for value in ["-1", "NaN", "inf"] {
                assert!(matches!(
                    parse_error(&[option, value]),
                    ConfigError::InvalidValue { .. }
                ));
            }
        }
        for value in ["0", "-1", "NaN", "inf"] {
            assert!(matches!(
                parse_error(&["--streaming-benchmark-route-secs", value]),
                ConfigError::InvalidValue { .. }
            ));
        }
        for args in [
            vec![
                "--streaming-benchmark-route-speed",
                "370",
                "--acceptance-screenshot",
                "out.png",
            ],
            vec![
                "--streaming-benchmark-route-speed",
                "370",
                "--shots",
                "poses.json",
            ],
            vec![
                "--streaming-benchmark-route-speed",
                "370",
                "--benchmark-only",
            ],
            vec![
                "--streaming-benchmark-route-speed",
                "370",
                "--physics-fixture",
            ],
            vec![
                "--streaming-benchmark-route-speed",
                "1e308",
                "--streaming-benchmark-route-secs",
                "1e308",
            ],
        ] {
            let mut args = args;
            args.extend(["--benchmark-duration", "60"]);
            assert!(matches!(
                parse_error(&args),
                ConfigError::InvalidValue { .. }
            ));
        }
    }

    #[test]
    fn adaptive_mode_enables_priority_and_finite_automatic_pipeline_limits() {
        let config = run_config(&["--adaptive-streaming"]);
        assert!(config.adaptive_streaming);
        assert!(config.prioritize_streaming);
        assert!(config.streaming_controls_enabled());
        assert_eq!(config.streaming_backlog_limit(), 256);
        assert_eq!(config.memory_budget_bytes(), Some(8_192 * 1024 * 1024));
        // Legacy fields keep their meaning; the runtime translates unlimited
        // values into finite controller ceilings only for adaptive mode.
        assert_eq!(config.max_scene_loads, 0);
        assert_eq!(config.max_model_spawns_per_frame, 32);
    }

    #[test]
    fn explicit_pipeline_limits_override_adaptive_fallbacks() {
        let config = run_config(&[
            "--adaptive-streaming",
            "--max-streaming-backlog",
            "48",
            "--streaming-memory-mib",
            "4096",
            "--streaming-headroom-mib",
            "1024",
            "--streaming-frame-ms",
            "33.33",
            "--streaming-costs",
            "metadata/custom-costs.json",
        ]);
        assert_eq!(config.streaming_backlog_limit(), 48);
        assert_eq!(config.memory_budget_bytes(), Some(4_096 * 1024 * 1024));
        assert_eq!(config.streaming_headroom_bytes(), 1_024 * 1024 * 1024);
        assert_eq!(config.streaming_frame_ms, 33.33);
        assert_eq!(
            config.streaming_costs,
            Some(PathBuf::from("metadata/custom-costs.json"))
        );
    }

    #[test]
    fn backlog_and_memory_admission_can_be_enabled_without_adaptation() {
        for args in [
            vec!["--max-streaming-backlog", "64"],
            vec!["--streaming-memory-mib", "1024"],
        ] {
            let config = run_config(&args);
            assert!(config.streaming_controls_enabled());
            assert!(!config.adaptive_streaming);
            assert!(!config.prioritize_streaming);
        }
        for args in [
            vec!["--max-streaming-backlog", "0"],
            vec!["--streaming-memory-mib", "0"],
            vec!["--streaming-costs", "costs.json"],
            vec!["--streaming-frame-ms", "8.33"],
            vec!["--streaming-headroom-mib", "0"],
        ] {
            assert!(!run_config(&args).streaming_controls_enabled());
        }
    }

    #[test]
    fn zero_pipeline_limits_select_automatic_limits_only_in_adaptive_mode() {
        let config = run_config(&[
            "--adaptive-streaming",
            "--streaming-memory-mib",
            "0",
            "--max-streaming-backlog",
            "0",
            "--streaming-headroom-mib",
            "0",
        ]);
        assert_eq!(config.memory_budget_bytes(), Some(8_192 * 1024 * 1024));
        assert_eq!(config.streaming_backlog_limit(), 256);
        assert_eq!(config.streaming_headroom_bytes(), 0);
    }

    #[test]
    fn pipeline_mib_values_must_fit_bytes_and_negative_values_are_rejected() {
        let overflow = (usize::MAX / (1024 * 1024) + 1).to_string();
        let maximum = (usize::MAX / (1024 * 1024)).to_string();
        for option in ["--streaming-memory-mib", "--streaming-headroom-mib"] {
            for invalid in ["-1", "NaN", "inf", overflow.as_str()] {
                assert!(matches!(
                    parse_error(&[option, invalid]),
                    ConfigError::InvalidValue { .. }
                ));
            }
            let config = run_config(&[option, &maximum]);
            if option == "--streaming-memory-mib" {
                assert_eq!(
                    config.memory_budget_bytes(),
                    Some((usize::MAX / (1024 * 1024) * (1024 * 1024)) as u64)
                );
            } else {
                assert_eq!(
                    config.streaming_headroom_bytes(),
                    (usize::MAX / (1024 * 1024) * (1024 * 1024)) as u64
                );
            }
        }
        assert!(matches!(
            parse_error(&["--max-streaming-backlog", "-1"]),
            ConfigError::InvalidValue { .. }
        ));
    }

    #[test]
    fn pipeline_frame_target_is_positive_finite_and_independent_of_acceptance() {
        for value in ["0", "-1", "NaN", "inf", "-inf", "1e999"] {
            assert!(matches!(
                parse_error(&["--streaming-frame-ms", value]),
                ConfigError::InvalidValue { .. }
            ));
        }
        let config = run_config(&["--streaming-frame-ms", "33.33"]);
        assert_eq!(config.streaming_frame_ms, 33.33);
        assert_eq!(config.accept_p95_ms, 16.67);
        assert_eq!(config.accept_min_fps, 60.0);
    }

    #[test]
    fn pipeline_options_require_values_without_swallowing_following_flags() {
        for option in [
            "--max-streaming-backlog",
            "--streaming-memory-mib",
            "--streaming-costs",
            "--streaming-headroom-mib",
            "--streaming-frame-ms",
        ] {
            assert!(matches!(
                parse_error(&[option]),
                ConfigError::InvalidValue { value: None, .. }
            ));
            assert!(matches!(
                parse_error(&[option, "--headless"]),
                ConfigError::InvalidValue { value: Some(value), .. } if value == "--headless"
            ));
        }
    }

    #[test]
    fn help_shows_the_model_spawn_default_the_engine_uses() {
        let line = HELP_TEXT
            .lines()
            .find(|line| {
                line.trim_start()
                    .starts_with("--max-model-spawns-per-frame ")
            })
            .expect("--help has a --max-model-spawns-per-frame line");
        let default = EngineConfig::default().max_model_spawns_per_frame;
        assert!(line.ends_with(&format!("(default: {default})")), "{line}");
    }

    /// INI focus policy is default-off, layered, and explicitly overridable by CLI.
    #[test]
    fn pause704_always_active_setting_uses_ini_and_cli_precedence() {
        assert!(!EngineConfig::default().always_active);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("focus.ini");
        for (raw, expected) in [("1", true), ("0", false), ("oops", false), ("2", false)] {
            std::fs::write(&path, format!("[General]\nbAlwaysActive={raw}\n")).unwrap();
            let args = vec!["--ini".to_owned(), path.to_str().unwrap().to_owned()];
            assert_eq!(
                EngineConfig::run_from_args(args.clone()).always_active,
                expected
            );
            assert!(
                EngineConfig::run_from_args(args.into_iter().chain(["--always-active".into()]))
                    .always_active
            );
        }
    }

    #[test]
    fn no_object_lod_is_an_opt_out_flag() {
        assert!(!EngineConfig::default().no_object_lod);
        assert!(!run_config(&["--headless"]).no_object_lod);
        assert!(run_config(&["--no-object-lod", "--headless"]).no_object_lod);
        assert!(HELP_TEXT.contains("--no-object-lod"));
        assert!(!EngineConfig::default().no_tree_lod);
        assert!(!run_config(&["--headless"]).no_tree_lod);
        assert!(run_config(&["--no-tree-lod", "--headless"]).no_tree_lod);
        assert!(HELP_TEXT.contains("--no-tree-lod"));
    }

    #[test]
    fn parses_live_start_camera_and_opt_in_stdin_console() {
        let config = run_config(&[
            "--start-shot",
            "camera.json",
            "--stdin-console",
            "--no-render-diagnostics",
        ]);
        assert_eq!(config.start_shot, Some(PathBuf::from("camera.json")));
        assert!(config.stdin_console);
        assert!(config.no_render_diagnostics);
        assert!(config.interactive_world_physics());
        assert!(!EngineConfig::default().stdin_console);
        assert!(!EngineConfig::default().no_render_diagnostics);
        assert!(
            parse_error(&["--start-shot"])
                .to_string()
                .contains("--start-shot")
        );
    }

    #[test]
    fn parses_visual_preset_without_changing_diagnostic_grade() {
        assert_eq!(
            EngineConfig::default().visual_preset,
            SceneVisualPreset::CoolGray
        );
        for (value, expected) in [
            ("vivid", SceneVisualPreset::Vivid),
            ("COOL-GRAY", SceneVisualPreset::CoolGray),
        ] {
            let config = run_config(&["--visual-preset", value, "--color-grade", "saturation"]);
            assert_eq!(config.visual_preset, expected);
            assert_eq!(config.color_grade, SceneGradeMode::Saturation);
        }
        for args in [
            &["--visual-preset"][..],
            &["--visual-preset", "invalid"][..],
        ] {
            assert!(parse_error(args).to_string().contains("--visual-preset"));
        }
    }

    #[test]
    fn parses_explicit_image_space_sources_and_rejects_ambiguous_selections() {
        let direct = run_config(&[
            "--color-grade",
            "record-srgb",
            "--image-space",
            "0x12F88",
            "--grade-preset",
            "look.json",
        ]);
        assert_eq!(
            direct.image_space_selection().unwrap(),
            Some(ImageSpaceSelection::Direct(0x12F88))
        );
        assert_eq!(direct.grade_preset, Some(PathBuf::from("look.json")));
        let weather = run_config(&["--image-space-weather", "2074", "--image-space-slot", "DAY"]);
        assert_eq!(
            weather.image_space_selection().unwrap(),
            Some(ImageSpaceSelection::Weather {
                form_id: 0x81A,
                slot: ImageSpaceSlot::Day
            })
        );
        for args in [
            &["--color-grade", "record-srgb"][..],
            &[
                "--image-space",
                "100",
                "--image-space-weather",
                "2074",
                "--image-space-slot",
                "day",
            ][..],
            &["--image-space-weather", "2074"][..],
            &["--image-space-slot", "day"][..],
        ] {
            assert!(run_config(args).image_space_selection().is_err());
        }
        for args in [
            &["--image-space", "0xZZ"][..],
            &["--image-space-slot", "noon"][..],
            &["--grade-preset"][..],
        ] {
            assert!(EngineConfig::from_args(args.iter().map(|v| (*v).into())).is_err());
        }
    }

    #[test]
    fn visual_profile_defaults_to_mudcrab_and_parses_both_profiles() {
        assert_eq!(
            EngineConfig::default().visual_profile,
            VisualProfile::Mudcrab
        );
        for (value, expected) in [
            ("mudcrab", VisualProfile::Mudcrab),
            ("skyrim", VisualProfile::Skyrim),
            ("Skyrim", VisualProfile::Skyrim),
        ] {
            assert_eq!(
                run_config(&["--visual-profile", value]).visual_profile,
                expected
            );
        }
        for args in [
            &["--visual-profile"][..],
            &["--visual-profile", "vanilla"][..],
        ] {
            assert!(parse_error(args).to_string().contains("--visual-profile"));
        }
    }

    #[test]
    fn skyrim_profile_refuses_each_mudcrab_only_option_by_name() {
        for (option, value) in [
            ("--tone-map", "tony"),
            ("--tone-map-params", "curve.json"),
            ("--color-grade", "full"),
            ("--grade-preset", "look.json"),
            ("--visual-preset", "vivid"),
        ] {
            let error = parse_error(&["--visual-profile", "skyrim", option, value]);
            assert!(
                matches!(error, ConfigError::ForeignToProfile { option: named, profile: "skyrim", .. } if named == option),
                "{option}: {error}"
            );
            let message = error.to_string();
            assert!(
                message.contains(option) && message.contains("skyrim"),
                "{message}"
            );
            // The same option stays valid under the profile it belongs to.
            if option != "--tone-map-params" {
                run_config(&["--visual-profile", "mudcrab", option, value]);
            }
        }
        run_config(&["--visual-profile", "skyrim", "--image-space", "0x1"]);
    }

    #[test]
    fn tone_map_selection_is_explicit_and_keeps_the_approved_default() {
        let default = EngineConfig::default();
        assert_eq!(default.tone_map, SceneToneMapMode::Tony);
        assert!(default.tone_map_params.is_none());
        assert_eq!(default.color_grade, SceneGradeMode::SnapshotSrgb);
        let experiment = run_config(&[
            "--tone-map",
            "retail-curve",
            "--tone-map-params",
            "curve.json",
            "--image-space",
            "0x12F87",
        ]);
        assert_eq!(experiment.tone_map, SceneToneMapMode::RetailCurve);
        assert_eq!(
            experiment.tone_map_params,
            Some(PathBuf::from("curve.json"))
        );
        assert!(experiment.image_space_selection().unwrap().is_some());
        assert!(
            run_config(&["--tone-map", "retail-curve"])
                .image_space_selection()
                .is_err()
        );
        assert!(EngineConfig::from_args(["--tone-map".into(), "native".into()]).is_err());
    }

    #[test]
    fn parses_color_grade_and_rejects_unknown_modes() {
        for (value, wanted) in [
            ("off", SceneGradeMode::Off),
            ("saturation", SceneGradeMode::Saturation),
            ("FULL", SceneGradeMode::Full),
            ("SNAPSHOT-SRGB", SceneGradeMode::SnapshotSrgb),
            ("snapshot-linear", SceneGradeMode::SnapshotLinear),
        ] {
            assert_eq!(run_config(&["--color-grade", value]).color_grade, wanted);
        }
        assert_eq!(
            EngineConfig::default().color_grade,
            SceneGradeMode::SnapshotSrgb
        );
        assert!(
            parse_error(&["--color-grade", "bad"])
                .to_string()
                .contains(SCENE_GRADE_VALUES)
        );
        assert!(
            parse_error(&["--color-grade"])
                .to_string()
                .contains("--color-grade")
        );
    }

    /// A background capture keeps its window visible; only its stacking and focus change.
    #[test]
    fn parses_background_window_capture_mode() {
        assert!(!EngineConfig::default().background_window);
        let config = run_config(&[
            "--background-window",
            "--acceptance-screenshot",
            "capture.png",
        ]);
        assert!(config.background_window);
        assert!(!config.hidden_window);
        assert!(!config.headless);
    }

    /// Hidden capture selects rendering without enabling interactive mouse ownership.
    #[test]
    fn parses_hidden_window_capture_mode() {
        assert!(!EngineConfig::default().hidden_window);
        let config = run_config(&["--hidden-window", "--acceptance-screenshot", "capture.png"]);
        assert!(config.hidden_window);
        assert!(!config.headless);
        assert!(!config.interactive_world_physics());
        assert_eq!(
            config.acceptance_screenshot,
            Some(PathBuf::from("capture.png"))
        );
    }

    #[test]
    fn parses_the_model_spawn_budget_and_lets_zero_mean_unlimited() {
        let config = run_config(&["--max-model-spawns-per-frame", "12"]);
        assert_eq!(config.max_model_spawns_per_frame, 12);

        let unlimited = run_config(&["--max-model-spawns-per-frame", "0"]);
        assert_eq!(unlimited.max_model_spawns_per_frame, 0);
    }

    #[test]
    fn parses_the_unload_budget_and_lets_zero_mean_unlimited() {
        assert_eq!(
            run_config(&["--max-unloads-per-frame", "5"]).max_cell_unloads_per_frame,
            5
        );
        assert_eq!(
            run_config(&["--max-unloads-per-frame", "0"]).max_cell_unloads_per_frame,
            0
        );
    }

    #[test]
    fn parses_the_io_thread_count_and_refuses_one_past_the_cap() {
        assert_eq!(run_config(&["--io-threads", "6"]).io_threads, 6);
        assert_eq!(run_config(&["--io-threads", "64"]).io_threads, 64);
        // 0 still asks for the automatic size.
        assert_eq!(run_config(&["--io-threads", "0"]).io_threads, 0);
        // Past the cap is refused like a malformed number.
        assert!(matches!(
            parse_error(&["--io-threads", "65"]),
            ConfigError::InvalidValue { value: Some(ref value), .. } if value == "65"
        ));
        assert_eq!(
            IO_THREADS_EXPECTED,
            format!("a thread count from 0 to {MAX_IO_THREADS}")
        );
        // `--help` spells the cap out too, so a bump must update it.
        assert!(
            HELP_TEXT.contains(&format!("asset IO threads, 0 to {MAX_IO_THREADS};")),
            "--help states a different --io-threads cap"
        );
        // A count left out is an error naming `--io-threads`; it does not swallow the option
        // after it (`--headless` would otherwise be lost and a window opened).
        assert!(matches!(
            parse_error(&["--io-threads", "--headless"]),
            ConfigError::InvalidValue { value: Some(ref value), .. } if value == "--headless"
        ));
    }

    #[test]
    fn defaults_to_a_sixteen_mib_upload_budget_per_frame() {
        assert_eq!(
            EngineConfig::default().max_upload_bytes_per_frame(),
            Some(16 * 1024 * 1024)
        );
    }

    #[test]
    fn parses_the_upload_budget_and_lets_zero_mean_unlimited() {
        let config = run_config(&["--max-upload-mib-per-frame", "4"]);
        assert_eq!(config.max_upload_mib_per_frame, 4);
        assert_eq!(config.max_upload_bytes_per_frame(), Some(4 * 1024 * 1024));

        let unlimited = run_config(&["--max-upload-mib-per-frame", "0"]);
        assert_eq!(unlimited.max_upload_mib_per_frame, 0);
        assert_eq!(unlimited.max_upload_bytes_per_frame(), None);
    }

    #[test]
    fn parses_the_benchmark_jump_target() {
        let config = EngineConfig::run_from_args(["--benchmark-jump", "12,-7"].map(str::to_owned));
        assert_eq!(config.benchmark_jump, Some((12, -7)));
        assert_eq!(EngineConfig::default().benchmark_jump, None);
        for bad in ["12", "12,", "a,b", "1,2,3", "1.5,2", ""] {
            let config = EngineConfig::run_from_args(["--benchmark-jump", bad].map(str::to_owned));
            assert_eq!(config.benchmark_jump, None, "{bad:?}");
        }
        // A missing value sets no target and does not swallow the next option.
        let config = EngineConfig::run_from_args(["--benchmark-jump"].map(str::to_owned));
        assert_eq!(config.benchmark_jump, None);
        let config =
            EngineConfig::run_from_args(["--benchmark-jump", "--headless"].map(str::to_owned));
        assert_eq!(config.benchmark_jump, None);
        assert!(config.headless);
    }

    #[test]
    fn a_jump_grid_coordinate_is_dropped_when_out_of_range() {
        let args =
            |list: &[&str]| EngineConfig::run_from_args(list.iter().map(|v| (*v).to_owned()));
        // The ends of the accepted range are kept.
        assert_eq!(
            args(&["--benchmark-jump", "512,-512"]).benchmark_jump,
            Some((512, -512))
        );
        assert_eq!(
            args(&["--benchmark-jump", "-512,512"]).benchmark_jump,
            Some((-512, 512))
        );
        // One past either end is dropped, including the extremes that would overflow the position
        // maths, and a flag after it is still read.
        for bad in [
            "513,0",
            "0,513",
            "-513,0",
            "0,-513",
            "2147483647,0",
            "0,-2147483648",
        ] {
            let config = args(&["--benchmark-jump", bad, "--benchmark-frames", "60"]);
            assert_eq!(config.benchmark_jump, None, "{bad:?}");
            assert_eq!(
                config.benchmark_frames,
                Some(60),
                "{bad:?} ate the next flag"
            );
        }
    }

    #[test]
    fn a_negative_budget_is_refused() {
        for option in [
            "--max-unloads-per-frame",
            "--max-model-spawns-per-frame",
            "--max-upload-mib-per-frame",
        ] {
            assert!(
                matches!(
                    parse_error(&[option, "-1"]),
                    ConfigError::InvalidValue { value: Some(ref value), .. } if value == "-1"
                ),
                "{option} accepted -1"
            );
        }
    }

    #[test]
    fn pacing_is_measured_only_for_a_benchmark_or_a_jump() {
        assert!(!EngineConfig::default().measures_pacing());
        assert!(
            EngineConfig {
                benchmark_frames: Some(60),
                ..EngineConfig::default()
            }
            .measures_pacing()
        );
        assert!(
            EngineConfig {
                benchmark_duration_secs: Some(30.0),
                ..EngineConfig::default()
            }
            .measures_pacing()
        );
        // A jump without a frame limit or duration still runs, and warns that it has no report.
        assert!(
            EngineConfig {
                benchmark_jump: Some((3, 4)),
                ..EngineConfig::default()
            }
            .measures_pacing()
        );
    }

    #[test]
    fn fly_lag_is_recorded_only_while_flying_in_a_measured_run() {
        let flying = EngineConfig {
            auto_fly_speed: 900.0,
            ..EngineConfig::default()
        };
        assert!(!flying.records_fly_lag(), "flying alone measures nothing");
        assert!(
            EngineConfig {
                benchmark_frames: Some(60),
                ..flying
            }
            .records_fly_lag()
        );
        assert!(
            !EngineConfig {
                benchmark_frames: Some(60),
                ..EngineConfig::default()
            }
            .records_fly_lag(),
            "a benchmark that does not fly has no fly lag"
        );
        let routed = EngineConfig {
            route: Some("travel.json".into()),
            benchmark_duration_secs: Some(60.0),
            ..EngineConfig::default()
        };
        assert!(routed.flies());
        assert!(routed.records_fly_lag(), "a route moves the camera too");
    }

    #[test]
    fn parses_the_route_and_the_frame_budget() {
        let config = EngineConfig::run_from_args(
            [
                "--route",
                "scripts/routes/travel.json",
                "--frame-budget-ms",
                "8.33",
            ]
            .into_iter()
            .map(str::to_owned),
        );
        assert_eq!(
            config.route.as_deref(),
            Some(std::path::Path::new("scripts/routes/travel.json"))
        );
        assert_eq!(config.frame_budget_ms, 8.33);
        let defaults = EngineConfig::default();
        assert_eq!(defaults.route, None);
        assert_eq!(defaults.frame_budget_ms, 6.25);
        for bad in [
            ["--frame-budget-ms", "0"],
            ["--frame-budget-ms", "-3"],
            ["--frame-budget-ms", "fast"],
            ["--frame-budget-ms", "--headless"],
            ["--route", "--headless"],
        ] {
            assert!(
                EngineConfig::from_args(bad.map(str::to_owned)).is_err(),
                "{bad:?} should be refused"
            );
        }
        assert!(EngineConfig::from_args(["--route".to_owned()]).is_err());
    }

    /// A route owns the camera as auto-fly does: it is never an interactive play session, and a
    /// jump it would undo is dropped.
    #[test]
    fn a_route_owns_the_camera() {
        assert!(EngineConfig::default().interactive_world_physics());
        let routed = EngineConfig::run_from_args(
            [
                "--route",
                "travel.json",
                "--benchmark-jump",
                "3,4",
                "--benchmark-duration",
                "30",
            ]
            .into_iter()
            .map(str::to_owned),
        );
        assert!(!routed.interactive_world_physics());
        assert_eq!(routed.benchmark_jump, None, "the route would overwrite it");
        let without_report = EngineConfig {
            route: Some("travel.json".into()),
            ..EngineConfig::default()
        };
        assert!(!without_report.interactive_world_physics());
    }

    #[test]
    fn a_jump_is_ignored_when_the_run_drives_the_camera() {
        let args =
            |list: &[&str]| EngineConfig::run_from_args(list.iter().map(|v| (*v).to_owned()));
        // In either order of the flags.
        for list in [
            ["--benchmark-jump", "3,4", "--auto-fly-speed", "900"],
            ["--auto-fly-speed", "900", "--benchmark-jump", "3,4"],
        ] {
            let config = args(&list);
            assert_eq!(config.benchmark_jump, None, "{list:?}");
            assert_eq!(config.auto_fly_speed, 900.0);
        }
        let config = args(&[
            "--benchmark-jump",
            "3,4",
            "--acceptance-screenshot",
            "a.png",
        ]);
        assert_eq!(config.benchmark_jump, None);
        // The streaming fixture drives the camera every frame too.
        let config = args(&["--benchmark-jump", "3,4", "--streaming-fixture"]);
        assert_eq!(config.benchmark_jump, None);
        assert!(config.streaming_fixture);
        // A shots run poses the camera for each shot, and a jump would move it off a pose.
        let config = args(&[
            "--benchmark-jump",
            "3,4",
            "--benchmark-frames",
            "600",
            "--shots",
            "shots.json",
        ]);
        assert_eq!(config.benchmark_jump, None);
        assert!(config.shots.is_some());
        for list in [
            ["--benchmark-jump", "3,4", "--matched-route", "route.json"],
            ["--matched-route", "route.json", "--benchmark-jump", "3,4"],
        ] {
            let config = args(&list);
            assert_eq!(config.benchmark_jump, None, "{list:?}");
            assert_eq!(config.matched_route, Some(PathBuf::from("route.json")));
        }
        // A synthetic benchmark loads no world, so no streaming system would issue the jump.
        let config = args(&[
            "--benchmark-only",
            "--benchmark-frames",
            "120",
            "--benchmark-jump",
            "1,2",
        ]);
        assert_eq!(config.benchmark_jump, None);
        assert!(config.benchmark_only);
        // The single-scene fixtures create no streaming runtime either.
        for flag in [
            "--material-fixture",
            "--terrain-water-fixture",
            "--transform-bounds-fixture",
            "--renderer-fixture",
            "--physics-fixture",
        ] {
            let config = args(&["--benchmark-jump", "3,4", "--benchmark-frames", "600", flag]);
            assert_eq!(config.benchmark_jump, None, "{flag}");
        }
        assert_eq!(
            args(&["--benchmark-jump", "3,4"]).benchmark_jump,
            Some((3, 4))
        );
    }

    /// Without a frame limit or duration no report is written, so the jump has nowhere to appear:
    /// the run warns but keeps the target (an interactive run may still be worth watching).
    #[test]
    fn a_jump_without_a_report_keeps_the_target() {
        let config = EngineConfig::run_from_args(["--benchmark-jump", "3,4"].map(str::to_owned));
        assert_eq!(config.benchmark_jump, Some((3, 4)));
        assert!(!config.is_benchmark_run());
        // The jump is an automated camera path: no player whose WALK camera follow would undo it.
        assert!(!config.interactive_world_physics());
        let config = EngineConfig::run_from_args(
            ["--benchmark-jump", "3,4", "--benchmark-frames", "600"].map(str::to_owned),
        );
        assert_eq!(config.benchmark_jump, Some((3, 4)));
        assert!(config.is_benchmark_run());
    }

    #[test]
    fn parses_screenshot_camera_offset() {
        let config = run_config(&["--screenshot-camera-offset", "0,6000,12000"]);
        assert_eq!(
            config.screenshot_camera_offset,
            Some((0.0, 6000.0, 12000.0))
        );
        let config = run_config(&["--screenshot-camera-offset", "-10, 2.5 ,0"]);
        assert_eq!(config.screenshot_camera_offset, Some((-10.0, 2.5, 0.0)));
        assert_eq!(EngineConfig::default().screenshot_camera_offset, None);
    }

    #[test]
    fn parses_a_pinned_water_time() {
        assert_eq!(run_config(&["--water-time", "1.5"]).water_time, Some(1.5));
        assert_eq!(run_config(&["--water-time", "0"]).water_time, Some(0.0));
        assert_eq!(EngineConfig::default().water_time, None);
    }

    #[test]
    fn a_negative_or_non_finite_water_time_is_refused() {
        for value in ["-1", "NaN", "inf"] {
            assert!(
                matches!(
                    parse_error(&["--water-time", value]),
                    ConfigError::InvalidValue { .. }
                ),
                "{value} was accepted"
            );
        }
    }

    #[test]
    fn parses_the_water_depth_source() {
        assert_eq!(
            run_config(&["--water-depth", "constant"]).water_depth,
            WaterDepthSource::Constant
        );
        assert_eq!(
            run_config(&["--water-depth", "snapshot"]).water_depth,
            WaterDepthSource::Snapshot
        );
        assert_eq!(
            EngineConfig::default().water_depth,
            WaterDepthSource::Snapshot
        );
        assert!(matches!(
            parse_error(&["--water-depth", "deep"]),
            ConfigError::InvalidValue {
                option: "--water-depth",
                ..
            }
        ));
    }

    #[test]
    fn parses_the_optional_sun_bearing_and_elevation() {
        let config = run_config(&["--sun-position", "450,35"]);
        assert_eq!(config.sun_position, Some((90.0, 35.0)));

        for value in ["0", "north,35", "0,91", "0,-1", "0,35,2", "NaN,35"] {
            assert!(
                matches!(
                    parse_error(&["--sun-position", value]),
                    ConfigError::InvalidValue {
                        option: "--sun-position",
                        ..
                    }
                ),
                "{value} was accepted"
            );
        }
    }

    #[test]
    fn a_malformed_screenshot_camera_offset_is_refused() {
        assert_eq!(
            parse_error(&["--screenshot-camera-offset", "0,6000"]).to_string(),
            "option '--screenshot-camera-offset' does not accept '0,6000': expected three finite \
             numbers \"x,y,z\". Run with --help to list every option."
        );
        for invalid in ["0,0,0,0", "a,b,c", "NaN,0,0"] {
            assert!(
                matches!(
                    parse_error(&["--screenshot-camera-offset", invalid]),
                    ConfigError::InvalidValue { .. }
                ),
                "{invalid} was accepted"
            );
        }
        assert_eq!(
            parse_error(&["--screenshot-camera-offset"]),
            ConfigError::InvalidValue {
                option: "--screenshot-camera-offset",
                value: None,
                expected: "three finite numbers \"x,y,z\"",
            }
        );
    }

    #[test]
    fn rejects_non_finite_screenshot_camera_offset_components() {
        for invalid in [
            "NaN,0,0",
            "0,NaN,0",
            "0,0,NaN",
            "inf,0,0",
            "0,-inf,0",
            "0,0,Infinity",
        ] {
            assert_eq!(parse_offset(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn an_automated_run_says_what_it_is_in_its_title() {
        let args = |list: &[&str]| run_config(list);
        assert_eq!(
            args(&["--benchmark-duration", "20", "--run-label", "main rural r1"]).window_title(),
            "Mudcrab - benchmark: main rural r1"
        );
        assert_eq!(
            args(&["--benchmark-frames", "600"]).window_title(),
            "Mudcrab - benchmark"
        );
        // A label left out does not swallow the next option.
        let config = args(&["--run-label", "--benchmark-frames", "600"]);
        assert_eq!(config.run_label, None);
        assert_eq!(config.benchmark_frames, Some(600));
        let config = args(&["--benchmark-frame-times", "--benchmark-frames", "600"]);
        assert_eq!(config.benchmark_frame_times, None);
        assert_eq!(config.benchmark_frames, Some(600));
        // Either may also end the command line with its value left out.
        assert_eq!(args(&["--run-label"]).run_label, None);
        assert_eq!(
            args(&["--benchmark-frame-times"]).benchmark_frame_times,
            None
        );
        assert_eq!(
            args(&["--streaming-fixture"]).window_title(),
            "Mudcrab - streaming fixture"
        );
        assert_eq!(
            args(&["--shots", "poses.json", "--run-label", "riverwood"]).window_title(),
            "Mudcrab - shots: riverwood"
        );
        assert_eq!(args(&[]).window_title(), "Mudcrab");
    }

    /// A file route cannot share the camera with the streaming benchmark route. Refused while the
    /// arguments are parsed, before any asset or device work starts.
    #[test]
    fn a_file_route_refuses_the_streaming_benchmark_route() {
        let error = parse_error(&[
            "--route",
            "travel.json",
            "--streaming-benchmark-route-speed",
            "370",
            "--benchmark-duration",
            "30",
        ]);
        assert!(
            matches!(
                error,
                ConfigError::InvalidValue {
                    option: "--streaming-benchmark-route-speed",
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn matched_route_is_a_separate_automated_camera_mode() {
        let config = run_config(&["--matched-route", "route.json"]);
        assert_eq!(config.matched_route, Some(PathBuf::from("route.json")));
        assert!(!config.interactive_world_physics());
        assert!(
            run_config(&["--matched-route", "route.json", "--run-label", "test"])
                .window_title()
                .contains("matched-route")
        );
    }

    #[test]
    fn shots_control_requires_a_capture() {
        assert!(!run_config(&["--shots", "poses.json"]).shots_no_room_culling);
        assert!(
            run_config(&["--shots-no-room-culling", "--shots", "poses.json"]).shots_no_room_culling
        );
        assert!(matches!(
            parse_error(&["--shots-no-room-culling"]),
            ConfigError::MissingRequirement {
                option: "--shots-no-room-culling",
                requires: "--shots"
            }
        ));
    }

    #[test]
    fn shots_settle_timeout_is_finite_positive_and_bounded() {
        assert_eq!(run_config(&[]).shots_settle_timeout, 30.0);
        assert_eq!(
            run_config(&["--shots-settle-timeout", "120"]).shots_settle_timeout,
            120.0
        );
        for value in ["0", "-1", "NaN", "inf", "601"] {
            assert!(
                parse_error(&["--shots-settle-timeout", value])
                    .to_string()
                    .contains("--shots-settle-timeout")
            );
        }
    }

    /// The WALK camera trace is off by default and needs a file.
    #[test]
    fn the_walk_camera_trace_is_off_by_default_and_takes_a_file() {
        assert_eq!(run_config(&[]).walk_camera_trace, None);
        assert_eq!(
            run_config(&["--walk-camera-trace", "stairs.csv"]).walk_camera_trace,
            Some(PathBuf::from("stairs.csv"))
        );
        let error = parse_error(&["--walk-camera-trace", "--lights"]).to_string();
        assert!(error.contains("--walk-camera-trace"), "{error}");
    }

    /// A shots path left out does not swallow the next option, and it is an error rather than a
    /// silent fallback: continuing would run the engine interactively, a mode nobody asked for.
    #[test]
    fn a_valueless_shots_flag_is_an_error() {
        let error = parse_error(&["--shots", "--shots-out", "--lights"]).to_string();
        assert!(error.contains("--shots"), "{error}");
        let error = parse_error(&["--shots-out", "--lights"]).to_string();
        assert!(error.contains("--shots-out"), "{error}");
        let error = parse_error(&["--shots"]).to_string();
        assert!(error.contains("--shots"), "{error}");
    }

    #[test]
    fn parses_runtime_options() {
        let config = run_config(&[
            "--assets",
            "converted",
            "--worldspace",
            "0x3c",
            "--grid-x",
            "4",
            "--stream-radius",
            "5",
            "--headless",
            "--max-commit-ms",
            "8.5",
            "--max-unloads-per-frame",
            "3",
            "--max-model-spawns-per-frame",
            "6",
            "--max-upload-mib-per-frame",
            "8",
            "--run-label",
            "stress r2",
            "--benchmark-frame-times",
            "out/frames.csv",
            "--profile-output",
            "profiles/run-1",
            "--profile-scenario",
            "stress",
            "--profile-run-id",
            "run-3",
            "--profile-commit",
            "abc123",
            "--profile-dirty-worktree",
            "--profile-hardware",
            "test-machine",
            "--acceptance-screenshot",
            "evidence/rural.png",
            "--screenshot-camera-offset",
            "0,6000,12000",
            "--shots",
            "reference/riverwood_shots.json",
            "--shots-out",
            "evidence/riverwood",
            "--diagnostic-asset-fallbacks",
            "--material-fixture",
            "--terrain-water-fixture",
            "--terrain-water-fixture-msaa",
            "4",
            "--transform-bounds-fixture",
            "--renderer-fixture",
            "--streaming-fixture",
            "--lights",
            "--physics-fixture",
        ]);
        assert_eq!(config.assets_dir, PathBuf::from("converted"));
        assert_eq!(config.worldspace_id, 0x3c);
        assert_eq!(config.start_grid, (4, 0));
        assert_eq!((config.stream_radius, config.unload_radius), (5, 6));
        assert!(config.headless);
        assert_eq!(config.max_commit_micros_per_frame, 8_500);
        assert_eq!(config.max_cell_unloads_per_frame, 3);
        assert_eq!(config.max_model_spawns_per_frame, 6);
        assert_eq!(config.max_upload_mib_per_frame, 8);
        assert_eq!(config.run_label.as_deref(), Some("stress r2"));
        assert_eq!(
            config.benchmark_frame_times,
            Some(PathBuf::from("out/frames.csv"))
        );
        assert_eq!(
            config.profile_output_dir,
            Some(PathBuf::from("profiles/run-1"))
        );
        assert_eq!(config.profile_scenario, "stress");
        assert_eq!(config.profile_run_id, "run-3");
        assert_eq!(config.profile_commit, "abc123");
        assert!(config.profile_dirty_worktree);
        assert_eq!(config.profile_hardware, "test-machine");
        assert_eq!(
            config.acceptance_screenshot,
            Some(PathBuf::from("evidence/rural.png"))
        );
        assert_eq!(
            config.screenshot_camera_offset,
            Some((0.0, 6000.0, 12000.0))
        );
        assert_eq!(
            config.shots,
            Some(PathBuf::from("reference/riverwood_shots.json"))
        );
        assert_eq!(config.shots_out, Some(PathBuf::from("evidence/riverwood")));
        assert!(config.diagnostic_asset_fallbacks);
        assert!(config.material_fixture);
        assert!(config.terrain_water_fixture);
        assert_eq!(config.terrain_water_fixture_msaa, Msaa::Sample4);
        assert!(config.transform_bounds_fixture);
        assert!(config.renderer_fixture);
        assert!(config.streaming_fixture);
        assert!(config.lights);
        assert!(config.physics_fixture);
    }

    #[test]
    fn terrain_water_fixture_msaa_defaults_off_and_needs_the_fixture() {
        assert_eq!(run_config(&[]).terrain_water_fixture_msaa, Msaa::Off);
        for (value, expected) in [
            ("1", Msaa::Off),
            ("2", Msaa::Sample2),
            ("4", Msaa::Sample4),
            ("8", Msaa::Sample8),
        ] {
            assert_eq!(
                run_config(&[
                    "--terrain-water-fixture",
                    "--terrain-water-fixture-msaa",
                    value
                ])
                .terrain_water_fixture_msaa,
                expected,
                "{value}"
            );
        }
        assert_eq!(
            parse_error(&["--terrain-water-fixture-msaa", "4"]),
            ConfigError::MissingRequirement {
                option: "--terrain-water-fixture-msaa",
                requires: "--terrain-water-fixture",
            }
        );
        assert!(matches!(
            parse_error(&[
                "--terrain-water-fixture",
                "--terrain-water-fixture-msaa",
                "3"
            ]),
            ConfigError::InvalidValue { .. }
        ));
    }

    /// `--ini` files layer in order and every other option overrides them,
    /// wherever it appears on the command line.
    #[test]
    fn ini_files_apply_in_order_and_command_line_options_override_them() {
        let directory = tempfile::tempdir().unwrap();
        let skyrim = directory.path().join("Skyrim.ini");
        let prefs = directory.path().join("SkyrimPrefs.ini");
        std::fs::write(&skyrim, "[General]\nuGridsToLoad=7\n").unwrap();
        std::fs::write(
            &prefs,
            "[General]\nuGridsToLoad=9\n[TerrainManager]\nfSplitDistanceMult=1.5\n",
        )
        .unwrap();
        let path = |path: &std::path::Path| path.display().to_string();
        let layered = run_config(&["--ini", &path(&skyrim), "--ini", &path(&prefs)]);
        assert_eq!((layered.stream_radius, layered.unload_radius), (4, 5));
        assert_eq!(layered.terrain_lod.split_distance_mult, 1.5);

        let overridden = run_config(&["--stream-radius", "1", "--ini", &path(&prefs)]);
        assert_eq!((overridden.stream_radius, overridden.unload_radius), (1, 2));
        assert_eq!(overridden.terrain_lod.split_distance_mult, 1.5);

        let missing = run_config(&[
            "--ini",
            &path(&directory.path().join("absent.ini")),
            "--headless",
        ]);
        assert!(missing.headless, "a missing file is reported and skipped");
        assert_eq!(missing.terrain_lod, TerrainLodDistances::default());
    }

    /// Converted Papyrus scripts are opt-in: the flag is off unless it is given.
    #[test]
    fn papyrus_scripts_are_off_until_the_flag_is_given() {
        assert!(!EngineConfig::default().papyrus_scripts);
        assert!(!run_config(&["--lights"]).papyrus_scripts);
        assert!(run_config(&["--papyrus-scripts"]).papyrus_scripts);
    }

    /// Retail lights every placed `LIGH` reference and has no INI key to turn them off, so the
    /// default is on (#955). `--no-lights` is the profiling switch, `--lights` the explicit default,
    /// and the last of the two wins.
    #[test]
    fn lights_are_on_until_no_lights_is_given() {
        assert!(EngineConfig::default().lights);
        assert!(
            run_config(&["--headless"]).lights,
            "another flag does not turn lights off"
        );
        assert!(run_config(&["--lights"]).lights);
        assert!(!run_config(&["--no-lights"]).lights);
        assert!(!run_config(&["--lights", "--no-lights"]).lights);
        assert!(run_config(&["--no-lights", "--lights"]).lights);
        assert!(HELP_TEXT.contains("--no-lights"));
    }

    /// Play and the streaming route benchmark keep Ultra's 10,000; the overhead acceptance camera
    /// pins `None` (grid-fitted), and an INI `fShadowDistance` wins over the pin.
    #[test]
    fn overhead_acceptance_camera_pins_grid_fitted_sun_shadows_and_ini_overrides() {
        assert_eq!(
            run_config(&["--headless"]).sun_shadow_distance_limit,
            Some(ULTRA_SUN_SHADOW_DISTANCE),
            "play keeps the Ultra default"
        );
        assert_eq!(
            run_config(&[
                "--streaming-benchmark-route-speed",
                "100",
                "--benchmark-duration",
                "5",
            ])
            .sun_shadow_distance_limit,
            Some(ULTRA_SUN_SHADOW_DISTANCE),
            "the route benchmark draws play's shadow range"
        );
        assert_eq!(
            run_config(&["--acceptance-screenshot", "shot.png"]).sun_shadow_distance_limit,
            ACCEPTANCE_SCREENSHOT_SUN_SHADOW_DISTANCE
        );
        assert_eq!(ACCEPTANCE_SCREENSHOT_SUN_SHADOW_DISTANCE, None);

        // An explicit INI value replaces the pin, as it replaces the default.
        let directory = tempfile::tempdir().unwrap();
        let ini = directory.path().join("SkyrimPrefs.ini");
        std::fs::write(&ini, "[Display]\nfShadowDistance=9000\n").unwrap();
        let ini = ini.display().to_string();
        let config = run_config(&["--acceptance-screenshot", "shot.png", "--ini", &ini]);
        assert_eq!(config.sun_shadow_distance_limit, Some(9_000.0));
    }

    #[test]
    fn interactive_physics_preserves_automated_camera_paths() {
        assert!(EngineConfig::default().interactive_world_physics());
        for config in [
            EngineConfig {
                headless: true,
                ..EngineConfig::default()
            },
            EngineConfig {
                benchmark_frames: Some(60),
                ..EngineConfig::default()
            },
            EngineConfig {
                auto_fly_speed: 900.0,
                ..EngineConfig::default()
            },
            EngineConfig {
                acceptance_screenshot: Some("shot.png".into()),
                ..EngineConfig::default()
            },
            EngineConfig {
                streaming_fixture: true,
                ..EngineConfig::default()
            },
            EngineConfig {
                shots: Some("poses.json".into()),
                ..EngineConfig::default()
            },
            EngineConfig {
                benchmark_jump: Some((3, 4)),
                ..EngineConfig::default()
            },
            EngineConfig {
                physics_fixture: true,
                ..EngineConfig::default()
            },
        ] {
            assert!(!config.interactive_world_physics());
        }
    }

    #[test]
    fn version_is_requested_by_either_spelling() {
        for spelling in ["--version", "-V"] {
            let action = EngineConfig::from_args([spelling.to_owned()])
                .expect("the version flags are accepted options");
            assert!(
                matches!(action, ConfigAction::Version),
                "{spelling} did not ask for the version"
            );
        }
    }

    #[test]
    fn version_survives_a_wrong_command_line_and_help_still_wins() {
        let action = EngineConfig::from_args(["--typo".to_owned(), "--version".to_owned()])
            .expect("version answers before the unknown option is reported");
        assert!(matches!(action, ConfigAction::Version));
        let action = EngineConfig::from_args(["--version".to_owned(), "--help".to_owned()])
            .expect("both flags are accepted");
        assert!(matches!(action, ConfigAction::Help));
    }

    #[test]
    fn help_is_requested_by_either_spelling() {
        for spelling in ["--help", "-h"] {
            let action = EngineConfig::from_args([spelling.to_owned()])
                .expect("the help flags are accepted options");
            assert!(
                matches!(action, ConfigAction::Help),
                "{spelling} did not ask for help"
            );
        }
    }

    #[test]
    fn help_wins_over_the_rest_of_the_command_line() {
        for arguments in [
            vec!["--assets", "converted", "--help"],
            // Even an unknown option before it must not fail the run.
            vec!["--typo", "--help"],
            vec!["--typo", "-h", "riverwood"],
        ] {
            match EngineConfig::from_args(arguments.iter().map(|argument| (*argument).to_owned())) {
                Ok(ConfigAction::Help) => {}
                other => panic!("{arguments:?} did not ask for help: {other:?}"),
            }
        }
    }

    #[test]
    fn a_bare_end_of_options_marker_is_ignored() {
        // `main` ignored it, and the parser has no positional arguments for it
        // to end.
        let config = run_config(&["--", "--headless", "--", "--grid-x", "3", "--"]);
        assert!(config.headless);
        assert_eq!(config.start_grid.0, 3);
    }

    #[test]
    fn the_option_scan_ignores_a_trailing_separator_and_dashes_inside_words() {
        // The script scan reads whole files, which may end with a bare `--`.
        assert_eq!(option_tokens("--"), Vec::<&str>::new());
        assert_eq!(option_tokens("engine --assets dir --"), vec!["--assets"]);
        // `--` inside a word or a number is not an option.
        assert!(option_tokens("word--word and 0--10").is_empty());
        // A token after a separator is still found.
        assert_eq!(option_tokens("run --  --grid-x 1"), vec!["--grid-x"]);
        // So is a quoted one, which is how the PowerShell scripts spell them.
        assert_eq!(option_tokens("\"--grid-y\""), vec!["--grid-y"]);
        // And one after shell punctuation, as in a bash array or assignment.
        assert_eq!(
            option_tokens("args+=(--assets \"$d\"); x=--headless"),
            vec!["--assets", "--headless"]
        );
    }

    #[test]
    fn an_unknown_option_is_refused_and_the_nearest_option_is_named() {
        assert_eq!(
            parse_error(&["--grid-z", "3"]).to_string(),
            "unknown option '--grid-z'; did you mean '--grid-x'? \
             Run with --help to list every option."
        );
    }

    #[test]
    fn an_unknown_option_with_no_close_match_is_still_named() {
        assert_eq!(
            parse_error(&["--frobnicate"]).to_string(),
            "unknown option '--frobnicate'. Run with --help to list every option."
        );
    }

    #[test]
    fn a_positional_argument_is_refused() {
        assert_eq!(
            parse_error(&["riverwood"]).to_string(),
            "unexpected argument 'riverwood'. Run with --help to list every option."
        );
    }

    #[test]
    fn ini_v88_refuses_missing_or_option_shaped_paths() {
        for args in [&["--ini"][..], &["--ini", "--headless"]] {
            assert!(matches!(
                parse_error(args),
                ConfigError::InvalidValue {
                    option: "--ini",
                    ..
                }
            ));
        }
        assert!(matches!(
            EngineConfig::from_args(["--ini".into(), "--help".into()]),
            Ok(ConfigAction::Help)
        ));
    }

    #[test]
    fn bug_report_directory_override_preserves_relative_absolute_and_spaced_paths() {
        assert!(EngineConfig::default().bug_report_dir.is_none());
        for path in ["reports", "/tmp/Mudcrab Reports", "-reports", r"C:\Reports"] {
            assert_eq!(
                run_config(&["--bug-report-dir", path]).bug_report_dir,
                Some(PathBuf::from(path))
            );
        }
        assert_eq!(
            run_config(&["--bug-report-dir", "old", "--bug-report-dir", "new"]).bug_report_dir,
            Some(PathBuf::from("new"))
        );
    }

    #[test]
    fn bug_report_directory_override_refuses_missing_empty_and_option_shaped_values() {
        for args in [
            &["--bug-report-dir"][..],
            &["--bug-report-dir", ""],
            &["--bug-report-dir", "  "],
            &["--bug-report-dir", "--headless"],
        ] {
            assert!(matches!(
                parse_error(args),
                ConfigError::InvalidValue {
                    option: "--bug-report-dir",
                    ..
                }
            ));
        }
    }

    #[test]
    fn a_missing_value_is_refused() {
        assert_eq!(
            parse_error(&["--grid-x"]).to_string(),
            "option '--grid-x' needs a value: expected a cell coordinate. \
             Run with --help to list every option."
        );
    }

    #[test]
    fn an_option_where_a_value_belongs_is_refused() {
        // Without the check the second option would become the first one's
        // value, and neither option would do anything.
        assert_eq!(
            parse_error(&["--profile-hardware", "--wroldspace"]).to_string(),
            "option '--profile-hardware' needs a value: expected a description of the hardware, \
             but '--wroldspace' is another option. Run with --help to list every option."
        );
    }

    #[test]
    fn a_value_that_does_not_parse_is_refused() {
        assert_eq!(
            parse_error(&["--grid-x", "abc"]).to_string(),
            "option '--grid-x' does not accept 'abc': expected a cell coordinate. \
             Run with --help to list every option."
        );
        assert_eq!(
            parse_error(&["--stream-radius", "wide"]).to_string(),
            "option '--stream-radius' does not accept 'wide': expected a cell count from 0 to \
             1073741822. Run with --help to list every option."
        );
    }

    #[test]
    fn a_value_outside_the_range_the_option_allows_is_refused() {
        assert_eq!(
            parse_error(&["--max-commit-ms", "0"]).to_string(),
            "option '--max-commit-ms' does not accept '0': expected a positive number of \
             milliseconds. Run with --help to list every option."
        );
        assert_eq!(
            parse_error(&["--worldspace", "0xzz"]).to_string(),
            "option '--worldspace' does not accept '0xzz': expected a worldspace form id, \
             decimal or 0x-hex. Run with --help to list every option."
        );
    }

    #[test]
    fn the_stream_radius_bound_is_spelled_out_in_its_message() {
        assert_eq!(
            STREAM_RADIUS_EXPECTED,
            format!("a cell count from 0 to {MAX_STREAM_RADIUS}")
        );
    }

    #[test]
    fn the_stream_radius_is_bounded_so_the_unload_ring_cannot_overflow() {
        let widest = run_config(&["--stream-radius", "1073741822"]);
        assert_eq!(widest.stream_radius, MAX_STREAM_RADIUS);
        assert_eq!(widest.unload_radius, MAX_STREAM_RADIUS + 1);
        assert!(
            widest
                .unload_radius
                .checked_mul(2)
                .and_then(|across| across.checked_add(1))
                .is_some()
        );
        assert_eq!(run_config(&["--stream-radius", "0"]).unload_radius, 1);

        assert_eq!(
            parse_error(&["--stream-radius", "2147483647"]).to_string(),
            "option '--stream-radius' does not accept '2147483647': expected a cell count from 0 \
             to 1073741822. Run with --help to list every option."
        );
        for refused in ["1073741823", "-1", "-4", "99999999999"] {
            assert!(
                matches!(
                    parse_error(&["--stream-radius", refused]),
                    ConfigError::InvalidValue { value: Some(ref value), .. } if value == refused
                ),
                "--stream-radius accepted {refused}"
            );
        }
    }

    #[test]
    fn numeric_options_refuse_nan_and_infinity() {
        for option in [
            "--max-commit-ms",
            "--benchmark-duration",
            "--accept-min-fps",
            "--accept-p95-ms",
            "--accept-max-memory-growth-gib",
            "--auto-fly-speed",
        ] {
            // `1e39` is finite as an f64 but overflows the f32 `--auto-fly-speed` feeds.
            let too_large = if option == "--auto-fly-speed" {
                "1e39"
            } else {
                "1e309"
            };
            for refused in ["NaN", "nan", "inf", "-inf", "infinity", too_large] {
                assert!(
                    matches!(
                        parse_error(&[option, refused]),
                        ConfigError::InvalidValue { value: Some(ref value), .. } if value == refused
                    ),
                    "{option} accepted {refused}"
                );
            }
        }
    }

    #[test]
    fn numeric_options_refuse_values_below_their_range() {
        for (option, refused) in [
            ("--max-commit-ms", "0"),
            ("--benchmark-duration", "0"),
            ("--benchmark-duration", "-5"),
            ("--accept-min-fps", "-1"),
            ("--accept-p95-ms", "-0.5"),
            ("--accept-max-memory-growth-gib", "-1"),
            ("--auto-fly-speed", "-500"),
        ] {
            assert!(
                matches!(
                    parse_error(&[option, refused]),
                    ConfigError::InvalidValue { value: Some(ref value), .. } if value == refused
                ),
                "{option} accepted {refused}"
            );
        }
        assert_eq!(
            parse_error(&["--benchmark-duration", "0"]).to_string(),
            "option '--benchmark-duration' does not accept '0': expected a positive number of \
             seconds. Run with --help to list every option."
        );
    }

    #[test]
    fn numeric_options_keep_zero_where_it_is_valid() {
        let config = run_config(&[
            "--accept-min-fps",
            "0",
            "--accept-p95-ms",
            "0",
            "--accept-max-memory-growth-gib",
            "0",
            "--auto-fly-speed",
            "0",
            "--benchmark-duration",
            "0.5",
        ]);
        assert_eq!(config.accept_min_fps, 0.0);
        assert_eq!(config.accept_p95_ms, 0.0);
        assert_eq!(config.accept_max_memory_growth_gib, 0.0);
        assert_eq!(config.auto_fly_speed, 0.0);
        assert_eq!(config.benchmark_duration_secs, Some(0.5));
    }

    #[test]
    fn a_single_dash_still_starts_a_value() {
        // Paths and negative numbers are values; only `--` marks an option.
        let config = run_config(&["--grid-y", "-12", "--profile-output", "-design/run-1"]);
        assert_eq!(config.start_grid.1, -12);
        assert_eq!(
            config.profile_output_dir,
            Some(PathBuf::from("-design/run-1"))
        );
    }

    #[test]
    fn the_arm_scan_still_finds_the_parser_arms() {
        // A floor, not an inventory: it fails if a reformat or a move leaves the
        // scan looking at nothing, which would make the drift tests below pass
        // without checking anything.
        let options = parser_options();
        assert!(
            options.len() >= 40,
            "only {} parser arms were found in config.rs",
            options.len()
        );
        for option in [
            "--assets",
            "--help",
            "-h",
            "--max-unloads-per-frame",
            "--max-model-spawns-per-frame",
            "--max-upload-mib-per-frame",
            "--run-label",
            "--benchmark-frame-times",
            "--walk-camera-trace",
            "--screenshot-camera-offset",
            "--lights",
            "--no-lights",
            "--papyrus-scripts",
            "--physics-fixture",
        ] {
            assert!(options.contains(&option), "the scan missed {option}");
        }
    }

    #[test]
    fn help_lists_every_option_the_parser_accepts() {
        for option in parser_options() {
            assert!(help_names(option), "--help never names {option}");
        }
    }

    /// The option name on its own: a new arm called `--grid` must not be
    /// satisfied by the `--grid-x` and `--grid-y` lines.
    #[test]
    fn help_names_an_option_only_as_a_whole_option() {
        assert!(help_names("--grid-x"));
        assert!(help_names("--assets"));
        assert!(help_names("-h"));
        assert!(!help_names("--grid"));
        assert!(!help_names("--profile"));
        assert!(!help_names("--benchmark"));
        assert!(!help_names("--stream"));
    }

    /// True when the help text spells `option` as an option of its own, and not
    /// as the prefix of a longer one.
    fn help_names(option: &str) -> bool {
        HELP_TEXT.match_indices(option).any(|(start, _)| {
            let before = &HELP_TEXT[..start];
            // The comma is the separator in the `-h, --help` row.
            let after = &HELP_TEXT[start + option.len()..];
            (before.is_empty() || before.ends_with(char::is_whitespace))
                && (after.is_empty() || after.starts_with(|c: char| c.is_whitespace() || c == ','))
        })
    }

    /// The token scan sees `--` options only; the short `-h` is covered by
    /// `help_lists_every_option_the_parser_accepts`.
    #[test]
    fn help_names_no_option_the_parser_rejects() {
        let options = parser_options();
        for option in option_tokens(HELP_TEXT) {
            assert!(
                options.contains(&option),
                "--help names {option}, which the parser refuses"
            );
        }
    }

    /// The workspace `scripts/` directory, or `None` when this crate is built
    /// outside the repository: a packaged or vendored source tree has no
    /// scripts to read, and these scans are about this repository.
    fn scripts_directory() -> Option<std::path::PathBuf> {
        let scripts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
        scripts.is_dir().then_some(scripts)
    }

    /// Utility `.ps1`, `.sh` and `.py` files under `root`, subdirectories included,
    /// in a stable order. Hidden directories and `tests/` directories are excluded.
    /// Converter-only profiling tools stay in the scan; their flags are checked
    /// only on lines that invoke the engine (see `checked_script_engine_flags`).
    fn script_paths(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut paths = Vec::new();
        let mut pending = vec![root.to_owned()];
        while let Some(directory) = pending.pop() {
            let entries = std::fs::read_dir(&directory)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", directory.display()));
            for entry in entries {
                let entry = entry.expect("reading a scripts entry");
                let path = entry.path();
                // `file_type` does not follow links, so a linked folder cannot
                // loop the walk; hidden folders (`.venv`) hold no project scripts.
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    let name = entry.file_name();
                    // Tests inspect deliberately unsupported engine options.
                    if !name.to_string_lossy().starts_with('.') && name != "tests" {
                        pending.push(path);
                    }
                } else if matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("ps1" | "sh" | "py")
                ) {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        paths
    }

    fn is_perf_harness(path: &std::path::Path) -> bool {
        path.extension().is_some_and(|extension| extension == "py")
            && path
                .components()
                .any(|part| part.as_os_str().to_str() == Some("perf"))
    }

    fn before_python_comment(line: &str) -> &str {
        let mut quote = None;
        let mut chars = line.char_indices();
        while let Some((index, ch)) = chars.next() {
            match (quote, ch) {
                (None, '#') => return &line[..index],
                (None, '\'' | '"') => quote = Some(ch),
                (Some(_), '\\') => {
                    chars.next();
                }
                (Some(open), close) if open == close => quote = None,
                _ => {}
            }
        }
        line
    }

    /// Locate the command or parser declaration that owns this particular option literal.
    /// Argument lists in the native capture scripts continue on the next line after a comma.
    fn native_tool_owns_option(script: &str, flag: &str, path: &std::path::Path) -> bool {
        let offset = flag.as_ptr() as usize - script.as_ptr() as usize;
        let mut lines = script[..offset].rsplit('\n');
        let current = lines.next().unwrap_or_default();
        if before_python_comment(current).len() != current.len() {
            return true;
        }
        let mut start = current;
        for previous in lines {
            let previous = before_python_comment(previous).trim_end();
            if previous.is_empty() {
                continue;
            }
            if !previous.ends_with([',', '[', '(']) {
                break;
            }
            start = previous;
        }
        if path.ends_with("test_check_skyrim_jump_runtime.py") {
            return matches!(
                flag,
                "--prepare-only" | "--require-heldout-pass" | "--test-binary"
            ) && start.contains("patch.object(sys, 'argv', ['replay',");
        }
        [
            ".add_argument(",
            "scripts/record_skyrim_motion.py",
            "tools/skyrim-recorder/build.py",
            "['pkg-config',",
            "['systemd-run',",
            "['gamescope',",
            "['journalctl',",
            "['systemctl',",
            "[str(args.test_binary.resolve()),",
            "['cargo', 'test',",
            "['capture',",
            "['record',",
            "['report',",
            "patch('sys.argv', argv + [",
            "patch('sys.argv', ['audit',",
        ]
        .iter()
        .any(|owner| start.contains(owner) || current.contains(owner))
            || (current.contains("command += [")
                && matches!(flag, "--setenv" | "--working-directory"))
            || (current.contains("argv += [")
                && matches!(flag, "--condition" | "--split" | "--adopt-baseline"))
            || current.ends_with(".index('")
            || current.ends_with(".startswith('")
            || current.ends_with(".removeprefix('")
    }

    /// Check engine flags while allowing known offline tools to own separate CLI arguments.
    fn checked_script_engine_flags(script: &str, path: &std::path::Path) -> usize {
        let options = parser_options();
        let mut checked = 0;
        // These converter/analysis tools own offline options. Only their lines
        // naming the engine are engine invocations; the rest is not checked.
        let offline_tool = path.components().any(|part| {
            matches!(
                part.as_os_str().to_str(),
                Some("lod-performance" | "lod-experiment" | "grass-parity")
            )
        });
        // The perf harness has a command line of its own (`--window`, `--pairs`)
        // beside the engine arguments it builds. Only complete option literals
        // outside its parser declarations are engine arguments.
        let harness_tool = is_perf_harness(path);
        // This capture comparison removes enable switches before assembling engine arguments.
        // Scope its exact literal-only filter to this tool; emitted options remain audited.
        let capture_tool = path
            .file_name()
            .is_some_and(|name| name == "capture_tonemap_tuning.py");
        let engine_lines: String;
        let scanned = if harness_tool {
            engine_lines = emitted_python_options(script);
            engine_lines.as_str()
        } else if offline_tool {
            engine_lines = script
                .lines()
                .filter(|line| {
                    line.split(|c: char| !c.is_alphanumeric())
                        .any(|word| word == "engine")
                })
                .collect::<Vec<_>>()
                .join("\n");
            engine_lines.as_str()
        } else if capture_tool {
            engine_lines = script
                .lines()
                .filter(|line| line.trim() != r#"if argument not in ("--grass", "--no-grass")]"#)
                .collect::<Vec<_>>()
                .join("\n");
            engine_lines.as_str()
        } else {
            script
        };
        for flag in script_cli_options(scanned) {
            // This database-only tool owns --verify. Keep it scoped to the tool:
            // an engine launcher passing --verify must still fail the audit.
            let observation_option = path.file_name().is_some_and(|name| {
                name == "reference-enable-observations.py" && flag == "--verify"
            });
            // The receipt utility owns these argparse/Git options. Do not add them to
            // the global exclusions: engine lines, including this file's, reject them.
            let material_oracle_option = path
                .file_name()
                .is_some_and(|name| name == "object_materials_oracle.py")
                && [
                    "--packet",
                    "--cargo-log",
                    "--receipt",
                    "--native-grant",
                    "--name-only",
                    "--others",
                    "--exclude-standard",
                ]
                .contains(&flag)
                // Every line that names the flag must be an argparse declaration or a Git
                // command line. A flag on any other line, such as a continuation line of a
                // multi-line engine command, is audited like any engine option.
                && script
                    .lines()
                    .filter(|line| script_cli_options(line).contains(&flag))
                    .all(|line| {
                        line.contains("add_argument(")
                            || (line.contains("\"git\"")
                                && (line.contains("ls-files") || line.contains("\"diff\"")))
                    });
            let harness_option = harness_tool && PERF_HARNESS_TOOL_FLAGS.contains(&flag);
            // This standalone example owns these arguments; do not admit them for engine.
            let inspector_option = path.ends_with("scripts/model_inspector/runtime.py")
                && [
                    "--model",
                    "--record",
                    "--catalog",
                    "--build-only",
                    "--needed-gib",
                    "--isolated",
                    "--inside",
                    "--run-dir",
                    "--profile",
                    "--example",
                    "--message-format",
                    "--path-format",
                    "--git-common-dir",
                    "--export-",
                    "--export-frames",
                    "--export-gif",
                    "--export-video",
                    "--seconds",
                    "--fps",
                    "--size",
                    "--orbit",
                    "--background",
                    "--video-format",
                ]
                .contains(&flag);
            let portal_comparison_declaration = path
                .ends_with("scripts/research/prepare_portal_comparison.py")
                && matches!(flag, "--native" | "--model")
                && {
                    let offset = flag.as_ptr() as usize - scanned.as_ptr() as usize;
                    scanned[..offset]
                        .strip_suffix(['\'', '"'])
                        .is_some_and(|prefix| prefix.trim_end().ends_with(".add_argument("))
                };
            let release_option = path.file_name().is_some_and(|name| {
                SCRIPT_SCOPED_FLAGS
                    .iter()
                    .any(|&(script, scoped)| name == script && flag == scoped)
            });
            let publication_option = if path.ends_with("publish_skyrim_evidence.py")
                || path.ends_with("test_publish_skyrim_evidence.py")
            {
                let offset = flag.as_ptr() as usize - scanned.as_ptr() as usize;
                let command = scanned[..offset]
                    .rsplit(['\n', ';'])
                    .next()
                    .unwrap_or_default()
                    .trim_start();
                match flag {
                    "--start-address" | "--stop-address" => command.starts_with("llvm-objdump "),
                    "--sanitize" | "--root" => {
                        command.ends_with(".add_argument('")
                            || (flag == "--sanitize" && command == "Reproduce with ")
                            || command.contains("['audit',")
                            || command.contains("patch('sys.argv', argv + [")
                    }
                    _ => false,
                }
            } else {
                false
            };
            let native_jump_option =
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        matches!(
                            name,
                            "record_skyrim_motion.py"
                                | "test_record_skyrim_motion.py"
                                | "capture_skyrim_jump.py"
                                | "test_capture_skyrim_jump.py"
                                | "test_capture_skyrim_attempts.py"
                                | "capture_skyrim_jump_inputs.py"
                                | "evaluate_skyrim_jump.py"
                                | "test_evaluate_skyrim_jump.py"
                                | "test_skyrim_reference_replay.py"
                                | "analyze_skyrim_jump_inputs.py"
                                | "test_analyze_skyrim_jump_inputs.py"
                                | "check_skyrim_jump_runtime.py"
                                | "test_check_skyrim_jump_runtime.py"
                                | "verify_skyrim_jump_inputs.py"
                                | "report_skyrim_jump.py"
                        ) && matches!(
                            flag,
                            "--session"
                                | "--game"
                                | "--save"
                                | "--proton"
                                | "--profile"
                                | "--exe"
                                | "--fixture"
                                | "--frame-cap"
                                | "--ocr-prefix"
                                | "--keep-alive"
                                | "--plan"
                                | "--corpus"
                                | "--private-output"
                                | "--split"
                                | "--frozen"
                                | "--adopt-baseline"
                                | "--condition"
                                | "--results"
                                | "--prepare-only"
                                | "--require-heldout-pass"
                                | "--test-binary"
                                | "--lib"
                                | "--ignored"
                                | "--exact"
                                | "--nocapture"
                                | "--cflags"
                                | "--libs"
                                | "--backend"
                                | "--collect"
                                | "--no-pager"
                                | "--setenv"
                                | "--signal"
                                | "--unit"
                                | "--description"
                                | "--working-directory"
                        ) && native_tool_owns_option(scanned, flag, path)
                    });
            if NON_ENGINE_FLAGS.contains(&flag)
                || observation_option
                || portal_comparison_declaration
                || material_oracle_option
                || harness_option
                || inspector_option
                || release_option
                || publication_option
                || native_jump_option
            {
                continue;
            }
            assert!(
                options.contains(&flag),
                "{} passes {flag}, which the parser refuses",
                path.display()
            );
            checked += 1;
        }
        checked
    }

    /// The option literals a Python harness can pass on to another program:
    /// string literals that are exactly one `--option`, outside `add_argument(...)`
    /// declarations (the harness's own parser), comments and prose strings.
    fn emitted_python_options(script: &str) -> String {
        let bytes = script.as_bytes();
        let mut emitted = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'#' => {
                    while index < bytes.len() && bytes[index] != b'\n' {
                        index += 1;
                    }
                }
                quote @ (b'"' | b'\'') => {
                    let triple = bytes[index..].starts_with(&[quote; 3]);
                    let start = index + if triple { 3 } else { 1 };
                    let mut end = start;
                    while end < bytes.len() {
                        if bytes[end] == b'\\' {
                            end += 2;
                        } else if (triple && bytes[end..].starts_with(&[quote; 3]))
                            || (!triple && (bytes[end] == quote || bytes[end] == b'\n'))
                        {
                            break;
                        } else {
                            end += 1;
                        }
                    }
                    let end = end.min(bytes.len());
                    let literal = &script[start..end];
                    let preceded_by_prefix = start >= 2 && !triple && {
                        // An f-string or raw string is prose or a pattern, not an option.
                        matches!(bytes[start - 2], b'f' | b'r' | b'F' | b'R')
                    };
                    if !triple
                        && !preceded_by_prefix
                        && literal.starts_with("--")
                        && option_tokens(literal).first() == Some(&literal)
                    {
                        emitted.push(literal);
                    }
                    index = (end + if triple { 3 } else { 1 }).min(bytes.len());
                    continue;
                }
                b'a' if script[index..].starts_with("add_argument(") => {
                    // Skip the whole call; the parentheses inside its help text balance.
                    let mut depth = 0usize;
                    let mut quote = None;
                    while index < bytes.len() {
                        let byte = bytes[index];
                        match quote {
                            Some(_) if byte == b'\\' => index += 1,
                            Some(open) if byte == open => quote = None,
                            Some(_) => {}
                            None if byte == b'"' || byte == b'\'' => quote = Some(byte),
                            None if byte == b'(' => depth += 1,
                            None if byte == b')' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            None => {}
                        }
                        index += 1;
                    }
                }
                _ => {}
            }
            index += 1;
        }
        emitted.join(" ")
    }

    /// Capture normalization compares disabled flags locally while emitted options stay checked.
    #[test]
    fn the_capture_audit_distinguishes_removed_switches_from_emitted_options() {
        let capture = std::path::Path::new("capture_tonemap_tuning.py");
        let filter = r#"arguments = [argument for argument in arguments
            if argument not in ("--grass", "--no-grass")]
            arguments.append("--grass")"#;
        assert_eq!(checked_script_engine_flags(filter, capture), 1);
        for flag in ["--no-grass", "--unknown-engine-option"] {
            let emitted = format!("{filter}\ncommand = [engine,\n    \"{flag}\"]");
            if parser_options().contains(&flag) {
                assert_eq!(checked_script_engine_flags(&emitted, capture), 2);
            } else {
                assert!(
                    std::panic::catch_unwind(|| checked_script_engine_flags(&emitted, capture))
                        .is_err()
                );
            }
        }
        let other = std::path::Path::new("another_capture.py");
        if !parser_options().contains(&"--no-grass") {
            assert!(
                std::panic::catch_unwind(|| checked_script_engine_flags(filter, other)).is_err()
            );
        }
    }

    #[test]
    fn the_perf_harness_audit_reads_emitted_engine_options_only() {
        let harness = std::path::Path::new("perf/perf.py");
        let script = r#"
            # --not-an-option in a comment
            p.add_argument("--window", choices=W, help="auto (use --other, else visible)")
            raise Error("use --window visible")
            args = ["--headless", "--assets", str(a)]
        "#;
        assert_eq!(emitted_python_options(script), "--headless --assets");
        assert_eq!(checked_script_engine_flags(script, harness), 2);
        // The same declaration is still an engine argument anywhere else.
        assert!(
            std::panic::catch_unwind(|| {
                checked_script_engine_flags(script, std::path::Path::new("tool/other.py"))
            })
            .is_err()
        );
        // Tool options scoped to the harness stay refused in an engine launcher.
        let tool = r#"cmd = ["git", "worktree", "remove", "--force"]"#;
        assert_eq!(checked_script_engine_flags(tool, harness), 0);
        assert!(
            std::panic::catch_unwind(|| {
                checked_script_engine_flags(tool, std::path::Path::new("tool/other.py"))
            })
            .is_err()
        );
        // An unknown flag the harness passes on is refused.
        assert!(
            std::panic::catch_unwind(|| {
                checked_script_engine_flags(r#"args = ["--no-such-engine-flag"]"#, harness)
            })
            .is_err()
        );
    }

    #[test]
    fn portal_comparison_parser_options_are_rejected_in_engine_commands() {
        let path = std::path::Path::new("scripts/research/prepare_portal_comparison.py");
        for flag in ["--native", "--model"] {
            let declaration = format!("parser.add_argument(\"{flag}\", type=Path)");
            assert_eq!(checked_script_engine_flags(&declaration, path), 0);
            let command = format!("{declaration}\ncmd = [\"engine\", \"{flag}\", path]");
            assert!(
                std::panic::catch_unwind(|| checked_script_engine_flags(&command, path)).is_err()
            );
        }
    }

    #[test]
    fn the_script_audit_scopes_material_oracle_options_and_keeps_engine_checks() {
        let oracle = std::path::Path::new("object_materials_oracle.py");
        for flag in [
            "--packet",
            "--cargo-log",
            "--receipt",
            "--native-grant",
            "--name-only",
            "--others",
            "--exclude-standard",
        ] {
            let declaration = format!(
                "parser.add_argument(\"{flag}\")\ncommand([\"git\", \"ls-files\", \"{flag}\"])"
            );
            assert_eq!(checked_script_engine_flags(&declaration, oracle), 0);
            assert!(
                std::panic::catch_unwind(|| checked_script_engine_flags(flag, oracle)).is_err(),
                "{flag} on a bare line is not a declaration"
            );
            assert!(
                std::panic::catch_unwind(|| {
                    checked_script_engine_flags(&format!("engine {flag}"), oracle)
                })
                .is_err(),
                "{flag} must still fail on an engine line in the oracle"
            );
            assert!(
                std::panic::catch_unwind(|| {
                    checked_script_engine_flags(flag, std::path::Path::new("launch.sh"))
                })
                .is_err(),
                "{flag} must not become a global non-engine option"
            );
        }
        // The real declarations stay exempt.
        let declarations = "check.add_argument(\"--packet\", type=Path)\n\
            command([\"git\", \"ls-files\", \"--others\", \"--exclude-standard\"])\n\
            command([\"git\", \"diff\", \"--name-only\", \"HEAD\"])";
        assert_eq!(checked_script_engine_flags(declarations, oracle), 0);
        // A multi-line engine command puts its flags on lines without the word `engine`.
        // Those lines are neither declarations nor Git commands, so the audit must reject them.
        for flag in ["--packet", "--receipt", "--name-only"] {
            let multiline = format!("cmd = [\"engine\",\n    \"{flag}\", \"value\"]");
            assert!(
                std::panic::catch_unwind(|| checked_script_engine_flags(&multiline, oracle))
                    .is_err(),
                "a multi-line engine command with {flag} must fail the audit"
            );
        }
        assert_eq!(checked_script_engine_flags("engine --headless", oracle), 1);
        assert!(
            std::panic::catch_unwind(|| {
                checked_script_engine_flags("engine --unknown-engine-option", oracle)
            })
            .is_err()
        );
    }

    #[test]
    fn the_script_audit_scopes_observation_options_and_rejects_unknown_engine_flags() {
        let observation = std::path::Path::new("reference-enable-observations.py");
        assert_eq!(
            checked_script_engine_flags(
                "--output manifest.json --verify manifest.json",
                observation
            ),
            0
        );
        assert_eq!(
            checked_script_engine_flags("engine --headless", observation),
            1
        );
        assert!(
            std::panic::catch_unwind(|| {
                checked_script_engine_flags("engine --unknown-engine-option", observation)
            })
            .is_err()
        );
        assert!(
            std::panic::catch_unwind(|| {
                checked_script_engine_flags(
                    "engine --verify manifest.json",
                    std::path::Path::new("launch.sh"),
                )
            })
            .is_err()
        );
        for (script, flag) in SCRIPT_SCOPED_FLAGS {
            let line = format!("{flag} value");
            assert_eq!(
                checked_script_engine_flags(&line, std::path::Path::new(script)),
                0,
                "{flag} must be exempt in {script}"
            );
            assert!(
                std::panic::catch_unwind(|| {
                    checked_script_engine_flags(&line, std::path::Path::new("launch.sh"))
                })
                .is_err(),
                "{flag} must still be rejected in other scripts"
            );
        }
    }

    /// Offline checker arguments are local to that tool; actual engine invocations stay audited.
    #[test]
    fn the_script_audit_scopes_grass_checker_arguments() {
        let path = std::path::Path::new("grass-parity/run.py");
        assert_eq!(
            checked_script_engine_flags("--ours source --spud reference", path),
            0
        );
        assert_eq!(
            checked_script_engine_flags("--ours source\nengine --headless --assets pack", path),
            2
        );
        assert!(
            std::panic::catch_unwind(|| checked_script_engine_flags("engine --ours source", path))
                .is_err()
        );
    }

    #[test]
    fn publication_options_are_checked_per_occurrence() {
        let path = std::path::Path::new("publish_skyrim_evidence.py");
        let example = "llvm-objdump -d --start-address=2 --stop-address=4 binary";
        let parser = "parser.add_argument('--root')";
        assert_eq!(checked_script_engine_flags(example, path), 0);
        assert_eq!(checked_script_engine_flags(parser, path), 0);
        for flag in ["--root", "--sanitize", "--start-address", "--stop-address"] {
            let script = format!("{example}\n{parser}; engine {flag}");
            assert!(
                std::panic::catch_unwind(|| checked_script_engine_flags(&script, path)).is_err()
            );
        }
    }

    #[test]
    fn native_jump_tool_options_do_not_become_engine_options() {
        let native = std::path::Path::new("record_skyrim_motion.py");
        let replay_test = std::path::Path::new("test_check_skyrim_jump_runtime.py");
        assert_eq!(
            checked_script_engine_flags(
                "cmd = ['systemd-run',  # recorder scope\n    '--collect']",
                native
            ),
            0
        );
        assert_eq!(
            checked_script_engine_flags(
                "run.add_argument(\n    # recorder CLI\n    '--session')",
                native
            ),
            0
        );
        for (text, path) in [
            ("engine --unknown-engine-option", native),
            ("cmd = ['engine',\n    '--prepare-only']", replay_test),
            ("engine --require-heldout-pass", replay_test),
            ("engine --test-binary stale", replay_test),
            (
                "run.add_argument('--session')\nengine --session fixture",
                native,
            ),
            ("cmd = ['engine',\n    '--session', 'fixture']", native),
            (
                "cmd = ['engine',  # ['systemd-run',\n    '--collect']",
                native,
            ),
            (
                "engine --session fixture",
                std::path::Path::new("launch.sh"),
            ),
        ] {
            assert!(std::panic::catch_unwind(|| checked_script_engine_flags(text, path)).is_err());
        }
    }

    /// Standalone inspector flags must not become general engine CLI options.
    #[test]
    fn inspector_options_are_scoped_to_the_standalone_example_launcher() {
        let tool = std::path::Path::new("scripts/model_inspector/runtime.py");
        assert_eq!(
            checked_script_engine_flags("--record 1 --model meshes/a.glb --build-only", tool),
            0
        );
        for flag in [
            "--export-",
            "--export-frames",
            "--export-gif",
            "--export-video",
            "--seconds",
            "--fps",
            "--size",
            "--orbit",
            "--background",
            "--video-format",
        ] {
            assert_eq!(checked_script_engine_flags(flag, tool), 0, "{flag}");
            assert!(
                std::panic::catch_unwind(|| {
                    checked_script_engine_flags(flag, std::path::Path::new("scripts/other.py"))
                })
                .is_err(),
                "{flag} was accepted for an ordinary engine launcher"
            );
        }
        assert!(
            std::panic::catch_unwind(|| checked_script_engine_flags(
                "--record 1",
                std::path::Path::new("scripts/other.py")
            ))
            .is_err()
        );
        assert!(
            std::panic::catch_unwind(|| checked_script_engine_flags(
                "--unknown-inspector-option",
                tool
            ))
            .is_err()
        );
    }

    /// Every utility `.ps1`, `.sh` and `.py` file in `scripts/`, subdirectories
    /// included, is read from disk, so a new engine invocation cannot pass an
    /// option the parser refuses without failing this test. The scan is skipped
    /// when the repository's `scripts/` is not next to this crate.
    #[test]
    fn the_scripts_only_pass_options_the_parser_accepts() {
        let Some(scripts) = scripts_directory() else {
            return;
        };
        let mut checked = 0;
        for path in script_paths(&scripts) {
            let script = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
            checked += checked_script_engine_flags(&script, &path);
        }
        assert!(
            checked >= 20,
            "the script scan found {checked} engine flags; the scripts moved or changed shape"
        );
    }

    fn script_cli_options(script: &str) -> Vec<&str> {
        option_tokens(script)
            .into_iter()
            .filter(|flag| {
                // HTML-producing utilities use CSS custom properties. Keep an
                // identically named CLI argument visible to the parser check.
                let offset = flag.as_ptr() as usize - script.as_ptr() as usize;
                let prefix = &script[..offset];
                let suffix = &script[offset + flag.len()..];
                let declaration =
                    prefix.trim_end().ends_with(['{', ';']) && suffix.trim_start().starts_with(':');
                !(declaration
                    || prefix.trim_end().ends_with("var(")
                    || prefix.ends_with(".setProperty('")
                    || prefix.ends_with(".setProperty(\""))
            })
            .collect()
    }

    #[test]
    fn script_scan_ignores_css_references_but_keeps_identically_named_cli_arguments() {
        let script = "color:var(--foreground); x.style.setProperty('--aspect','16/9'); args=['--foreground','--assets','pack'];";
        assert_eq!(script_cli_options(script), ["--foreground", "--assets"]);
    }

    #[test]
    fn checked_script_audit_ignores_css_but_rejects_the_same_unknown_cli_option() {
        let path = std::path::Path::new("report_skyrim_jump.py");
        let script = ":root{ --foreground: white; --border: black } color:var(--foreground); x.style.setProperty('--aspect','16/9'); engine --headless --assets pack";
        assert_eq!(checked_script_engine_flags(script, path), 2);

        assert!(
            std::panic::catch_unwind(|| {
                checked_script_engine_flags(
                    ":root{ --foreground: white } engine --foreground",
                    path,
                )
            })
            .is_err()
        );
    }

    /// The numbers a script writes after an engine option still parse. Values a
    /// script computes (`$StreamRadius`, `$(...)`, a bare sh variable name),
    /// paths and names are not read, and a Python audit script's `add_argument`
    /// declarations are not a command line, so only numbers in the shell and
    /// PowerShell scripts are checked: best effort where the flag scan above is
    /// exact.
    #[test]
    fn the_scripts_literal_values_still_parse() {
        let options = parser_options();
        let Some(scripts) = scripts_directory() else {
            return;
        };
        let mut checked = 0;
        for path in script_paths(&scripts) {
            if !matches!(
                path.extension().and_then(|extension| extension.to_str()),
                Some("ps1" | "sh")
            ) {
                continue;
            }
            let script = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
            // An option and its value are paired only within one line, and
            // comment lines (usage notes such as `--max-commit-ms <ms>`) are
            // skipped.
            for line in script
                .lines()
                .filter(|line| !line.trim_start().starts_with('#'))
            {
                let tokens = script_tokens(line);
                for pair in tokens.windows(2) {
                    let (option, value) = (pair[0].as_str(), pair[1].as_str());
                    if !options.contains(&option) || !is_number_literal(value) {
                        continue;
                    }
                    match EngineConfig::from_args([option.to_owned(), value.to_owned()]) {
                        Ok(_) => checked += 1,
                        // A flag that takes no value is followed by the next word.
                        Err(ConfigError::UnexpectedArgument { .. }) => {}
                        Err(error) => panic!(
                            "{} passes {option} {value}, which the parser refuses: {error}",
                            path.display()
                        ),
                    }
                }
            }
        }
        assert!(
            checked >= 8,
            "the value scan found {checked} literal values; the scripts moved or changed shape"
        );
    }

    /// The words of one script line, split at whitespace, quotes and
    /// punctuation: a rough split, not a shell's, but enough to find a number
    /// written after an option.
    fn script_tokens(script: &str) -> Vec<String> {
        script
            .split(|character: char| {
                character.is_whitespace()
                    || matches!(
                        character,
                        '"' | '\'' | '(' | ')' | ';' | '=' | '[' | ']' | '`'
                    )
            })
            // Commas at the edges delimit PowerShell lists. Internal commas belong
            // to a CSV value such as a camera offset and must stay together.
            .map(|token| token.trim_matches(','))
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn script_v89_token_scan_preserves_csv_values_and_list_delimiters() {
        assert_eq!(
            script_tokens(r#"--screenshot-camera-offset "0,6000,8000""#),
            ["--screenshot-camera-offset", "0,6000,8000"]
        );
        assert_eq!(script_tokens("('--grid-x',5)"), ["--grid-x", "5"]);
    }

    #[test]
    fn script_v89_scan_excludes_other_tool_scopes_and_keeps_nested_utilities() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("tests")).unwrap();
        std::fs::create_dir(directory.path().join("lod-performance")).unwrap();
        std::fs::create_dir(directory.path().join("utils")).unwrap();
        std::fs::write(directory.path().join("tests/check.py"), "--log-file").unwrap();
        std::fs::write(
            directory.path().join("lod-performance/audit.py"),
            "--data-root --expected-chunks --lod-encoder",
        )
        .unwrap();
        let utility = directory.path().join("utils/capture.sh");
        std::fs::write(&utility, "--headless").unwrap();
        assert_eq!(
            script_paths(directory.path()),
            vec![directory.path().join("lod-performance/audit.py"), utility]
        );
    }

    #[test]
    fn lod_performance_flags_are_checked_only_on_engine_lines() {
        let tool = std::path::Path::new("scripts/lod-performance/run_conversion_observed.py");
        assert_eq!(
            checked_script_engine_flags("converter --data-root x --lod-encoder cpu", tool),
            0
        );
        assert_eq!(
            checked_script_engine_flags("engine --headless\nconverter --data-root x", tool),
            1
        );
        assert!(
            std::panic::catch_unwind(|| {
                checked_script_engine_flags("engine --unknown-engine-option", tool)
            })
            .is_err()
        );
    }

    #[test]
    fn lod_experiment_flags_are_checked_only_on_engine_lines() {
        let tool = std::path::Path::new("scripts/lod-experiment/build.py");
        assert_eq!(
            checked_script_engine_flags(
                "builder --meshoptimizer x --max-cluster-triangles 124 --output out",
                tool
            ),
            0
        );
        assert_eq!(
            checked_script_engine_flags("engine --headless\nbuilder --meshoptimizer x", tool),
            1
        );
        assert!(
            std::panic::catch_unwind(|| {
                checked_script_engine_flags("engine --unknown-engine-option", tool)
            })
            .is_err()
        );
    }

    #[test]
    fn unregistered_lod_experiment_utilities_stay_in_the_scan() {
        let directory = tempfile::tempdir().unwrap();
        let experiment = directory.path().join("lod-experiment");
        std::fs::create_dir(&experiment).unwrap();
        let registered = experiment.join("build.py");
        let utility = experiment.join("unregistered.py");
        std::fs::write(&registered, "--meshoptimizer x").unwrap();
        std::fs::write(&utility, "--meshoptimizer x").unwrap();
        assert_eq!(
            script_paths(directory.path()),
            vec![registered, utility.clone()]
        );
        assert_eq!(
            checked_script_engine_flags(&std::fs::read_to_string(&utility).unwrap(), &utility),
            0
        );
    }

    /// True when a script spells out a finite number.
    fn is_number_literal(value: &str) -> bool {
        value.parse::<f64>().is_ok_and(f64::is_finite)
    }

    /// RF-LOD-003 and the verified REA report: the split distances of the three retail presets
    /// that differ in `fSplitDistanceMult` (Low 0.5, Medium 1.1, High 1.5). The report rounds
    /// each value to whole units (its 69,512 is 69,511.4 and its 101,949 is 101,950.1 exactly), so the check allows two units.
    #[test]
    fn terrain_split_distance_follows_the_retail_half_diagonal_rule() {
        let with_mult = |mult: f32| TerrainLodDistances {
            split_distance_mult: mult,
            ..TerrainLodDistances::default()
        };
        let close = |actual: [f32; 3], expected: [f32; 3]| {
            for (actual, expected) in actual.into_iter().zip(expected) {
                assert!((actual - expected).abs() <= 2.0, "{actual} vs {expected}");
            }
        };
        let levels = |distances: TerrainLodDistances| {
            [8, 16, 32].map(|level| distances.terrain_split_distance(level))
        };
        close(levels(with_mult(1.5)), [34_756.0, 69_512.0, 139_023.0]);
        close(levels(with_mult(0.5)), [11_585.0, 23_170.0, 46_341.0]);
        close(levels(with_mult(1.1)), [25_487.0, 50_975.0, 101_949.0]);
    }

    #[test]
    fn terrain_block_distance_is_planar_to_the_aligned_block_box() {
        let cell = f64::from(CELL_SIZE);
        let cell_center = |gx: i32, gy: i32| {
            DVec2::new((f64::from(gx) + 0.5) * cell, (f64::from(gy) + 0.5) * cell)
        };
        // Inside the block: zero. The camera is the centre of cell (0, 0).
        assert_eq!(
            TerrainLodDistances::terrain_block_distance(
                cell_center(0, 0),
                IVec2::new(3, 2),
                IVec2::ZERO,
                8
            ),
            0.0
        );
        // The block [8, 16) starts at x = 8 cells; the camera is at x = 0.5 cells.
        let east = TerrainLodDistances::terrain_block_distance(
            cell_center(0, 0),
            IVec2::new(12, 0),
            IVec2::ZERO,
            8,
        );
        assert_eq!(f64::from(east), 7.5 * cell);
        // A block off both axes: the distance is the hypotenuse to the nearest corner.
        let corner = TerrainLodDistances::terrain_block_distance(
            cell_center(0, 0),
            IVec2::new(9, 9),
            IVec2::ZERO,
            8,
        );
        assert!((f64::from(corner) - (7.5 * cell).hypot(7.5 * cell)).abs() < 1.0);
        // West and south of the origin: floor alignment keeps cell -1 in block [-8, 0).
        let west = TerrainLodDistances::terrain_block_distance(
            cell_center(7, 0),
            IVec2::new(-1, 0),
            IVec2::ZERO,
            8,
        );
        assert_eq!(f64::from(west), 7.5 * cell);
        // Blocks start at the worldspace LOD origin, not at zero.
        let shifted = TerrainLodDistances::terrain_block_distance(
            cell_center(0, 0),
            IVec2::new(12, 0),
            IVec2::new(-3, 0),
            8,
        );
        // Origin -3: blocks start at -3, 5, 13. Cell 12 is in [5, 13).
        assert_eq!(f64::from(shifted), 4.5 * cell);
    }

    /// The tier follows the nested split rule, and a camera inside a block always sees tier 4 for
    /// the cells of its level-8 block.
    #[test]
    fn terrain_tier_walks_the_retail_block_tree() {
        let high = TerrainLodDistances::high_preset();
        let cam = DVec2::splat(f64::from(CELL_SIZE) * 0.5);
        let tier = |x: i32| high.terrain_tier(cam, IVec2::new(x, 0), IVec2::ZERO);
        // Block [0, 8) holds the camera.
        assert_eq!(tier(7), Some(LodTier::Tier4));
        // Block [8, 16) is 30,720 units away: under 34,756, split.
        assert_eq!(tier(12), Some(LodTier::Tier4));
        // Block [16, 24) is 63,488 away: level 8 is not split. Block [16, 32) is under 69,512.
        assert_eq!(tier(20), Some(LodTier::Tier8));
        // Block [32, 48) is 129,024 away: level 16 is not split.
        assert_eq!(tier(40), Some(LodTier::Tier16));
        // Block [64, 96) is 260,096 away: past 139,023, so level 32 is not split.
        assert_eq!(tier(64), Some(LodTier::Tier32));
        // Outer reach: 250,000 x 1.5 = 375,000 units from the cell's own box.
        assert_eq!(tier(92), Some(LodTier::Tier32));
        assert_eq!(tier(93), None);
        // A pack with no level-32 block draws tier 16 there.
        let narrow = high.without_level32();
        assert_eq!(
            narrow.terrain_tier(cam, IVec2::new(92, 0), IVec2::ZERO),
            Some(LodTier::Tier16)
        );
    }

    /// RF-S9-A3-5 (unreviewed transfer): every block that overlaps or touches the whole
    /// `uGridsToLoad` square splits, whatever the split distances are. Without full-detail
    /// streaming there is no square.
    #[test]
    fn terrain_blocks_that_touch_the_loaded_grid_square_always_split() {
        // Tiny split distances, with the same view reach as the defaults.
        let short = TerrainLodDistances {
            split_distance_mult: 0.001,
            block_maximum_distance: 3.75e8,
            ..TerrainLodDistances::default()
        };
        // Camera in cell (5, 0) with radius 2: the square is cells [3, 8) x [-2, 3).
        let camera = DVec2::new(5.5, 0.5) * f64::from(CELL_SIZE);
        let forced = TerrainLodDistances {
            near_grid_radius: Some(2),
            ..short
        };
        let tier = |distances: &TerrainLodDistances, x: i32, y: i32| {
            distances.terrain_tier(camera, IVec2::new(x, y), IVec2::ZERO)
        };
        // The level-8 block [8, 16) x [0, 8) only touches the square, at x = 8.
        assert_eq!(tier(&forced, 12, 0), Some(LodTier::Tier4));
        // The level-8 block [16, 24) does not touch it, but its level-16 parent [16, 32) does
        // not either: the level-32 block [0, 32) splits, and the level-16 block stays whole.
        assert_eq!(tier(&forced, 20, 0), Some(LodTier::Tier16));
        // The level-8 block [8, 16) x [8, 16) starts at y = 8, past the square, while its
        // level-16 parent [0, 16) x [0, 16) overlaps.
        assert_eq!(tier(&forced, 12, 12), Some(LodTier::Tier8));
        // Without the square the level-8 block [8, 16) x [0, 8) stays whole.
        let free = TerrainLodDistances {
            near_grid_radius: None,
            ..short
        };
        assert_eq!(tier(&free, 12, 0), Some(LodTier::Tier8));
        // The query reach covers the forced split.
        assert_eq!(forced.reach_cells(LodTier::Tier4), 2 + 1 + 8);
    }

    /// RF-LOD-004 for Tamriel (NAMA 1.0) with the High defaults: objects split at 35,000 and
    /// 70,000 units and are dropped at 250,000. Camera cell 0, origin 0, cells to the east.
    #[test]
    fn object_tier_follows_the_retail_object_distances() {
        let high = TerrainLodDistances::high_preset();
        let tier = |x: i32, nama: f32| {
            high.object_tier(
                DVec2::splat(f64::from(CELL_SIZE) / 2.0),
                IVec2::new(x, 0).as_dvec2(),
                IVec2::ZERO,
                nama,
                None,
            )
        };
        // Block [0, 8) holds the camera: level 4.
        assert_eq!(tier(7, 1.0), Some(LodTier::Tier4));
        // Block [8, 16) is 30,720 away, under 35,000: still level 4.
        assert_eq!(tier(12, 1.0), Some(LodTier::Tier4));
        // Block [16, 24) is 63,488 away: past 35,000 so level 8, under 70,000 so not level 16.
        assert_eq!(tier(20, 1.0), Some(LodTier::Tier8));
        // Block [32, 48) is 129,024 away: past 70,000, so level 16 draws.
        assert_eq!(tier(40, 1.0), Some(LodTier::Tier16));
        // The level-16 block [96, 112) is 391,168 away: dropped beyond 250,000.
        assert_eq!(tier(100, 1.0), None);
        // The last level-16 block under 250,000: [48, 64) is 194,560 away, kept; [64, 80) is
        // 260,096 away, dropped.
        assert_eq!(tier(60, 1.0), Some(LodTier::Tier16));
        assert_eq!(tier(70, 1.0), None);
        // NAMA 0.25 (Whiterun) halves the split distances to 17,500 and 35,000 and leaves the
        // outer cut alone: block [16, 24) is now past 35,000, so level 16 draws.
        assert_eq!(tier(20, 0.25), Some(LodTier::Tier16));
        assert_eq!(tier(70, 0.25), None);
    }

    /// #949: with no INI the LOD and view-distance defaults are the cited Ultra values.
    /// Sources: `Ultra.ini` `[TerrainManager]` lines 38-42, `[LOD]` lines 32-34, `[Display]`
    /// lines 17-18 and `[General]` line 2.
    #[test]
    fn lod_defaults_are_the_ultra_values_without_an_ini() {
        let config = EngineConfig::default();
        let lod = config.terrain_lod;
        assert_eq!(lod.block_level0_distance, 60_000.0, "fBlockLevel0Distance");
        assert_eq!(lod.block_level1_distance, 90_000.0, "fBlockLevel1Distance");
        assert_eq!(
            lod.block_maximum_distance, 250_000.0,
            "fBlockMaximumDistance"
        );
        assert_eq!(lod.split_distance_mult, 1.5, "fSplitDistanceMult");
        assert_eq!(lod.tree_load_distance, 75_000.0, "fTreeLoadDistance");
        let fade = config.lod_fade;
        // RF-S9-A2-11: no preset sets these two, so they are the compiled values.
        assert!(fade.land_fade_enabled, "bEnableLandFade");
        assert_eq!(fade.land_fade_in_time, 1.2, "fFadeInTime");
        assert_eq!(fade.fade_out_mult_objects, 30.0, "fLODFadeOutMultObjects");
        assert_eq!(fade.fade_out_mult_actors, 15.0, "fLODFadeOutMultActors");
        assert_eq!(fade.fade_out_mult_items, 10.0, "fLODFadeOutMultItems");
        assert_eq!(
            fade.mesh_lod_level1_fade_distance, 999_999.0,
            "fMeshLODLevel1FadeDist"
        );
        assert_eq!(
            fade.mesh_lod_level2_fade_distance, 999_999.0,
            "fMeshLODLevel2FadeDist"
        );
        assert_eq!(config.large_ref_grid_size, 11, "uLargeRefLODGridSize");
        assert_eq!(config.large_ref_grid_radius(), 5);
        assert!(config.settings_overrides.is_empty());
    }

    /// The Ultra object distances move the object LOD hand-over: the level-8 block that starts
    /// at cell 8 is 42,768 units from this camera, so it is tier 4 under Ultra (60,000) and
    /// tier 8 under High (35,000).
    #[test]
    fn ultra_object_distances_hand_over_later_than_high() {
        let camera = DVec2::new(-10_000.0, f64::from(CELL_SIZE) / 2.0);
        let cell = IVec2::new(8, 0).as_dvec2();
        let tier = |distances: &TerrainLodDistances| {
            distances.object_tier(camera, cell, IVec2::ZERO, 1.0, None)
        };
        assert_eq!(tier(&TerrainLodDistances::default()), Some(LodTier::Tier4));
        assert_eq!(
            tier(&TerrainLodDistances::high_preset()),
            Some(LodTier::Tier8)
        );
    }

    #[test]
    fn object_tier_crosses_strict_thresholds_inside_one_camera_cell() {
        let high = TerrainLodDistances::high_preset();
        for (cell, threshold, near, at) in [
            (16, 35_000.0, Some(LodTier::Tier4), Some(LodTier::Tier8)),
            (32, 70_000.0, Some(LodTier::Tier8), Some(LodTier::Tier16)),
            (64, 250_000.0, Some(LodTier::Tier16), None),
        ] {
            let x = f64::from(cell) * f64::from(CELL_SIZE) - threshold;
            let tier = |x| {
                high.object_tier(
                    DVec2::new(x, 0.0),
                    IVec2::new(cell, 0).as_dvec2(),
                    IVec2::ZERO,
                    1.0,
                    None,
                )
            };
            assert_eq!(
                (x / f64::from(CELL_SIZE)).floor(),
                ((x + 1.0) / f64::from(CELL_SIZE)).floor()
            );
            assert_eq!(tier(x + 1.0), near);
            assert_eq!(tier(x), at);
            assert_eq!(tier(x - 1.0), at);
        }
    }

    /// The same strict crossings at the Ultra defaults (#949): 60,000, 90,000 and 250,000.
    #[test]
    fn ultra_object_tier_crosses_strict_thresholds_inside_one_camera_cell() {
        let ultra = TerrainLodDistances::default();
        for (cell, threshold, near, at) in [
            (16, 60_000.0, Some(LodTier::Tier4), Some(LodTier::Tier8)),
            (32, 90_000.0, Some(LodTier::Tier8), Some(LodTier::Tier16)),
            (64, 250_000.0, Some(LodTier::Tier16), None),
        ] {
            let x = f64::from(cell) * f64::from(CELL_SIZE) - threshold;
            let tier = |x| {
                ultra.object_tier(
                    DVec2::new(x, 0.0),
                    IVec2::new(cell, 0).as_dvec2(),
                    IVec2::ZERO,
                    1.0,
                    None,
                )
            };
            assert_eq!(
                (x / f64::from(CELL_SIZE)).floor(),
                ((x + 1.0) / f64::from(CELL_SIZE)).floor()
            );
            assert_eq!(tier(x + 1.0), near);
            assert_eq!(tier(x), at);
            assert_eq!(tier(x - 1.0), at);
        }
    }

    /// RF-LOD-004: the outer gate applies to every visited block, not only the level-16 one, and
    /// `nama` never scales it.
    #[test]
    fn object_tier_applies_the_outer_cut_to_each_visited_block() {
        let high = TerrainLodDistances::high_preset();
        // NAMA 16 scales the split distances by 4: level 16 splits under 280,000 and level 8 under
        // 140,000. Cell (63, 47) from camera cell (0, 0): its level-16 block is 233,453 units away
        // (under 280,000, so it splits), its level-8 child 279,025 away (past 250,000). The child
        // is dropped; before the per-block gate it drew as tier 8.
        let far = high.object_tier(
            DVec2::splat(f64::from(CELL_SIZE) / 2.0),
            IVec2::new(63, 47).as_dvec2(),
            IVec2::ZERO,
            16.0,
            None,
        );
        assert_eq!(far, None);
        // With NAMA 1.0 the level-16 block (233,453 away, inside 250,000) does not split, so it
        // draws as tier 16: only the larger NAMA reaches the level-8 child.
        assert_eq!(
            high.object_tier(
                DVec2::splat(f64::from(CELL_SIZE) / 2.0),
                IVec2::new(63, 47).as_dvec2(),
                IVec2::ZERO,
                1.0,
                None,
            ),
            Some(LodTier::Tier16)
        );

        // The level-4 leaf is gated too. With NAMA 100 both blocks above it split (levels 16 and 8
        // split under 700,000 and 350,000). LOD origin -3 puts the level-8 block at [61, 69) and
        // the level-4 blocks at [61, 65) and [65, 69): from camera cell 0 the level-16 and level-8
        // blocks are 247,808 units away (inside 250,000) and the level-4 block holding cell 66 is
        // 264,192 away (outside).
        let origin = IVec2::new(-3, 0);
        let tier = |x: i32, distances: &TerrainLodDistances| {
            distances.object_tier(
                DVec2::splat(f64::from(CELL_SIZE) / 2.0),
                IVec2::new(x, 0).as_dvec2(),
                origin,
                100.0,
                None,
            )
        };
        assert_eq!(tier(62, &high), Some(LodTier::Tier4));
        assert_eq!(tier(66, &high), None);

        // The cut is "at or beyond": a block exactly 247,808 units away is dropped, one unit more
        // reach keeps it. NAMA does not move it.
        let at = TerrainLodDistances {
            block_maximum_distance: 247_808.0,
            ..high
        };
        assert_eq!(tier(62, &at), None);
        let past = TerrainLodDistances {
            block_maximum_distance: 247_809.0,
            ..high
        };
        assert_eq!(tier(62, &past), Some(LodTier::Tier4));
    }

    /// Tiers 4 and 8 no longer reach 1.5 times too far: the old rule gave cells 12 and 25 for the
    /// block distances times `fSplitDistanceMult`; retail splits at the block half-diagonal.
    #[test]
    fn terrain_tier_boundaries_sit_at_the_split_distances() {
        let high = TerrainLodDistances::high_preset();
        // Camera at cell (0, 0) centre; the level-8 block [8, 16) is split while 7.5 cells (30,720) < 34,756 and
        // the block [16, 24) is not (15.5 cells = 63,488 > 34,756). So, east of the camera and with the camera at the start of its block, tier 4 stops at cell 15.
        let cam = DVec2::splat(f64::from(CELL_SIZE) * 0.5);
        let tier = |x: i32| high.terrain_tier(cam, IVec2::new(x, 0), IVec2::ZERO);
        assert_eq!(tier(15), Some(LodTier::Tier4));
        assert_eq!(tier(16), Some(LodTier::Tier8));
        // Tier 8 stops where block [32, 48) (31.5 cells = 129,024) is past 69,512 but the level-16
        // block [16, 32) (15.5 cells = 63,488) is inside it: cell 31 is tier 8, cell 32 is tier 16.
        assert_eq!(tier(31), Some(LodTier::Tier8));
        assert_eq!(tier(32), Some(LodTier::Tier16));
        // The level-32 block [32, 64) (31.5 cells = 129,024) is under 139,023 and splits. The
        // block [64, 96) does not.
        assert_eq!(tier(63), Some(LodTier::Tier16));
        assert_eq!(tier(64), Some(LodTier::Tier32));
    }

    #[test]
    fn terrain_tier_crosses_split_distance_inside_one_camera_cell() {
        let high = TerrainLodDistances::high_preset();
        let split8 = f64::from(high.terrain_split_distance(8));
        // Block [16, 24) starts at x = 16 * 4096 = 65536; threshold is 65536 - split8 (~30780),
        // which sits inside cell 7 (28672..32768). Moving continuously inside cell 7 switches tier.
        let x = 16.0 * f64::from(CELL_SIZE) - split8;
        let cell_of = |pos_x: f64| (pos_x / f64::from(CELL_SIZE)).floor();
        assert_eq!(cell_of(x - 1.0), cell_of(x + 1.0));
        assert_eq!(
            high.terrain_tier(DVec2::new(x + 1.0, 0.0), IVec2::new(16, 0), IVec2::ZERO),
            Some(LodTier::Tier4)
        );
        assert_eq!(
            high.terrain_tier(DVec2::new(x - 1.0, 0.0), IVec2::new(16, 0), IVec2::ZERO),
            Some(LodTier::Tier8)
        );
    }

    /// RF-LOD-006: blocks whose closed cell-edge rectangle overlaps the large-reference square
    /// (including boundary contact) force tier 4 even at low split distances, while blocks
    /// strictly outside it and disabled overrides (`None`) stay on distance thresholds. The
    /// `fBlockMaximumDistance` outer gate still applies.
    #[test]
    fn object_tier_forces_tier_four_when_block_overlaps_active_large_ref_square() {
        let low_split = TerrainLodDistances {
            block_level0_distance: 100.0,
            block_level1_distance: 200.0,
            block_maximum_distance: 250_000.0,
            ..TerrainLodDistances::high_preset()
        };
        let tier_at = |distances: &TerrainLodDistances,
                       camera: DVec2,
                       cell: (i32, i32),
                       grid_size: Option<i32>| {
            distances.object_tier(
                camera,
                IVec2::new(cell.0, cell.1).as_dvec2(),
                IVec2::ZERO,
                1.0,
                grid_size,
            )
        };
        // Camera in cell (2, 0) with width 11 -> closed cell-edge square [-3, 8] x [-5, 6].
        let camera_c2 = DVec2::new(2.5, 0.5) * f64::from(CELL_SIZE);
        // Overlapping level-8 block [0, 8) x [0, 8) -> forced to Tier4.
        assert_eq!(
            tier_at(&low_split, camera_c2, (4, 0), Some(11)),
            Some(LodTier::Tier4)
        );
        // Positive-side boundary contact: level-8 block [8, 16) x [0, 8) has min_x = 8 == hi_x
        // -> forced to Tier4.
        assert_eq!(
            tier_at(&low_split, camera_c2, (8, 0), Some(11)),
            Some(LodTier::Tier4)
        );
        // Outside Y edge inside the same level-16 block: [8, 16) x [8, 16) has min_y = 8 > 6
        // -> stays on Tier8.
        assert_eq!(
            tier_at(&low_split, camera_c2, (8, 8), Some(11)),
            Some(LodTier::Tier8)
        );
        // Outside level-16 block [16, 32) x [0, 16) stays on Tier16.
        assert_eq!(
            tier_at(&low_split, camera_c2, (16, 0), Some(11)),
            Some(LodTier::Tier16)
        );

        // Negative-side boundary contact: camera in cell (-3, 0) with width 11 gives square
        // [-8, 3] x [-5, 6]. Level-8 block [-16, -8) x [0, 8) has max_x = -8 == lo_x -> Tier4.
        let camera_cm3 = DVec2::new(-2.5, 0.5) * f64::from(CELL_SIZE);
        assert_eq!(
            tier_at(&low_split, camera_cm3, (-16, 0), Some(11)),
            Some(LodTier::Tier4)
        );
        // Shift camera to (-2, 0) -> square [-7, 4] x [-5, 6]; [-16, -8) x [0, 8) is now strictly
        // outside (max_x = -8 < -7) while its level-16 parent [-16, 0) overlaps -> stays Tier8.
        let camera_cm2 = DVec2::new(-1.5, 0.5) * f64::from(CELL_SIZE);
        assert_eq!(
            tier_at(&low_split, camera_cm2, (-16, 0), Some(11)),
            Some(LodTier::Tier8)
        );
        // One level-8 block past the positive contact block [8, 16) also stays Tier8 when its
        // level-16 parent splits.
        let split_lvl16 = TerrainLodDistances {
            block_level1_distance: 100_000.0,
            ..low_split
        };
        assert_eq!(
            tier_at(&split_lvl16, camera_c2, (16, 0), Some(11)),
            Some(LodTier::Tier8)
        );

        // Low preset (15,000 / 25,000 / 100,000, width 5): camera in cell (5, 5) has square
        // [3, 8] x [3, 8]. Level-8 block [8, 16) x [8, 16) is ~17,378 units away (> 15,000), yet
        // touches (8, 8) -> retail forces Tier4 (without 0x8000 it falls back to Tier8).
        let low_preset = TerrainLodDistances {
            block_level0_distance: 15_000.0,
            block_level1_distance: 25_000.0,
            block_maximum_distance: 100_000.0,
            ..TerrainLodDistances::high_preset()
        };
        let camera_c5_5 = DVec2::new(5.0, 5.0) * f64::from(CELL_SIZE);
        assert_eq!(
            tier_at(&low_preset, camera_c5_5, (8, 8), Some(5)),
            Some(LodTier::Tier4)
        );
        assert_eq!(
            tier_at(&low_preset, camera_c5_5, (8, 8), None),
            Some(LodTier::Tier8)
        );

        // Outer gate fBlockMaximumDistance still drops even an overlapping block beyond reach.
        let tight_max = TerrainLodDistances {
            block_maximum_distance: 100.0,
            ..low_split
        };
        assert_eq!(tier_at(&tight_max, camera_c2, (8, 0), Some(11)), None);
    }

    /// Retail flag `0x8000` depends only on `uLargeRefLODGridSize > 0` while exterior streaming is
    /// active (`stream_radius >= 0`), so Low preset (`uLargeRefLODGridSize = 5`, `stream_radius = 2`)
    /// keeps the override active even though cell promotion is disabled.
    #[test]
    fn effective_large_ref_grid_size_tracks_exterior_lod_without_promotion_gate() {
        let mut config = EngineConfig::default();
        assert_eq!(config.stream_radius, 2);
        assert_eq!(config.large_ref_grid_size, 11);
        assert_eq!(config.effective_large_ref_grid_size(), Some(11));

        config.large_ref_grid_size = 5;
        assert_eq!(config.effective_large_ref_grid_size(), Some(5));

        config.large_ref_grid_size = 3;
        assert_eq!(config.effective_large_ref_grid_size(), Some(3));

        config.large_ref_grid_size = 0;
        assert_eq!(config.effective_large_ref_grid_size(), None);

        config.large_ref_grid_size = 5;
        config.stream_radius = 1;
        assert_eq!(config.effective_large_ref_grid_size(), Some(5));

        config.large_ref_grid_size = 11;
        config.stream_radius = -1;
        assert_eq!(config.effective_large_ref_grid_size(), None);
    }
}

#[cfg(test)]
mod grass_admission_tests {
    use super::EngineConfig;

    /// A post-add limit admits N+1 entries and cannot overflow at the API boundary.
    #[test]
    fn grass_type_limit_is_checked_after_admission() {
        for (configured, admitted) in [(2, 3), (0, 1), (1, 2), (3, 4), (usize::MAX, usize::MAX)] {
            let config = EngineConfig {
                grass_max_types_per_texture: configured,
                ..Default::default()
            };
            assert_eq!(config.effective_grass_species_cap(), admitted);
        }
    }
}
