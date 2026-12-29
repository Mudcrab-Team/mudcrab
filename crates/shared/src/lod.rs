//! Native LOD chunk contracts shared by the offline compiler and the runtime.
//!
//! Fixed spatial tiers past the full-detail grid (ADR-0011): 4-, 8-, 16- and
//! 32-cell blocks. Chunk payloads are GLB files; the database holds the
//! spatial index, never blobs (ADR-0010). Anchoring uses per-worldspace
//! origins with floor division toward negative infinity, so a position just
//! west of zero lands in cell -1 (GEOM-02).

pub mod object;

/// A fixed spatial LOD tier: the side length of a chunk in exterior cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum LodTier {
    /// 4x4-cell chunks, the nearest LOD ring past the full-detail grid.
    Tier4 = 4,
    /// 8x8-cell chunks.
    Tier8 = 8,
    /// 16x16-cell chunks.
    Tier16 = 16,
    /// 32x32-cell terrain blocks, the widest tier that draws (RF-S9-A3-2, unreviewed transfer).
    /// Only the retail terrain import compiles it: self-built terrain, object LOD and tree LOD
    /// stop at [`LodTier::Tier16`] or below.
    Tier32 = 32,
}

/// Full LAND sample intervals along one terrain quadrant edge.
pub const TERRAIN_QUADRANT_INTERVALS: usize = 16;
/// Unique boundary samples plus one interior center vertex.
pub const TERRAIN_QUADRANT_VERTEX_COUNT: usize = 4 * TERRAIN_QUADRANT_INTERVALS + 1;
/// Triangle fan indices joining the perimeter to the interior center.
pub const TERRAIN_QUADRANT_INDEX_COUNT: usize = 3 * (TERRAIN_QUADRANT_VERTEX_COUNT - 1);

impl LodTier {
    /// All tiers from nearest to farthest.
    pub const ALL: [LodTier; 4] = [
        LodTier::Tier4,
        LodTier::Tier8,
        LodTier::Tier16,
        LodTier::Tier32,
    ];

    /// The tiers that Mudcrab compiles itself, from LAND and from object LOD blocks.
    pub const SELF_BUILT: [LodTier; 3] = [LodTier::Tier4, LodTier::Tier8, LodTier::Tier16];

    /// Chunk side length in exterior cells.
    pub const fn side_cells(self) -> i32 {
        self as i32
    }

    /// Parses a tier from its side length. Anything else is a corrupt index
    /// row, not a tier the compiler emits.
    pub const fn from_side_cells(side: i32) -> Option<LodTier> {
        match side {
            4 => Some(LodTier::Tier4),
            8 => Some(LodTier::Tier8),
            16 => Some(LodTier::Tier16),
            32 => Some(LodTier::Tier32),
            _ => None,
        }
    }

    /// The next coarser tier, if any. Tier selection walks outward; there is
    /// nothing past [`LodTier::Tier32`].
    pub const fn coarser(self) -> Option<LodTier> {
        match self {
            LodTier::Tier4 => Some(LodTier::Tier8),
            LodTier::Tier8 => Some(LodTier::Tier16),
            LodTier::Tier16 => Some(LodTier::Tier32),
            LodTier::Tier32 => None,
        }
    }

    /// The next finer tier, if any. Tier 4 is the finest compiled tier; full
    /// cells are finer still but are not LOD chunks.
    pub const fn finer(self) -> Option<LodTier> {
        match self {
            LodTier::Tier4 => None,
            LodTier::Tier8 => Some(LodTier::Tier4),
            LodTier::Tier16 => Some(LodTier::Tier8),
            LodTier::Tier32 => Some(LodTier::Tier16),
        }
    }
}

/// A chunk's position on its tier grid: which `side_cells`-wide block of the
/// worldspace it covers. The anchor is in chunk units, not cell units; the
/// covered cells run from `anchor * side` to `anchor * side + side - 1`
/// relative to the worldspace LOD origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkAnchor {
    pub x: i32,
    pub y: i32,
}

impl ChunkAnchor {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    /// The lowest cell coordinate this chunk covers along one axis, relative
    /// to the worldspace LOD origin.
    pub const fn min_cell(self, tier: LodTier) -> (i32, i32) {
        let side = tier.side_cells();
        (self.x * side, self.y * side)
    }

    /// The highest cell coordinate this chunk covers along one axis, relative
    /// to the worldspace LOD origin.
    pub const fn max_cell(self, tier: LodTier) -> (i32, i32) {
        let side = tier.side_cells();
        (self.x * side + side - 1, self.y * side + side - 1)
    }

    /// Whether a cell (relative to the same origin) falls inside this chunk.
    pub const fn contains_cell(self, tier: LodTier, cell_x: i32, cell_y: i32) -> bool {
        let (min_x, min_y) = self.min_cell(tier);
        let side = tier.side_cells();
        cell_x >= min_x && cell_x < min_x + side && cell_y >= min_y && cell_y < min_y + side
    }
}

/// Identity of one compiled chunk: the worldspace it belongs to, its tier,
/// and its anchor on that tier's grid (ADR-0010).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkKey {
    pub worldspace_id: u32,
    pub tier: LodTier,
    pub anchor: ChunkAnchor,
}

impl ChunkKey {
    pub const fn new(worldspace_id: u32, tier: LodTier, anchor: ChunkAnchor) -> Self {
        Self {
            worldspace_id,
            tier,
            anchor,
        }
    }
}

/// Per-worldspace LOD grid origin in cell units: the cell coordinate that maps
/// to chunk anchor (0, 0) at every tier. Read from the authoritative
/// `lodsettings/<worldspace>.lod` sidecar for installed worlds, or supplied
/// explicitly for custom worlds. There is no default origin: a world without
/// a valid origin gets no LOD (GEOM-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LodOrigin {
    pub grid_x: i32,
    pub grid_y: i32,
}

impl LodOrigin {
    pub const fn new(grid_x: i32, grid_y: i32) -> Self {
        Self { grid_x, grid_y }
    }

    /// Which chunk of `tier` covers the exterior cell `(grid_x, grid_y)`.
    /// Division floors toward negative infinity, so a cell just west or south
    /// of the origin still anchors inside its own chunk (GEOM-02).
    pub fn chunk_for_cell(self, tier: LodTier, grid_x: i32, grid_y: i32) -> ChunkAnchor {
        let side = tier.side_cells();
        ChunkAnchor::new(
            floor_div(grid_x - self.grid_x, side),
            floor_div(grid_y - self.grid_y, side),
        )
    }
}

/// Integer division rounding toward negative infinity. Rust's `/` truncates
/// toward zero, which would fold cells just west/south of the origin into the
/// wrong chunk.
const fn floor_div(value: i32, divisor: i32) -> i32 {
    debug_assert!(divisor > 0);
    let quotient = value / divisor;
    let remainder = value % divisor;
    if remainder != 0 && (remainder < 0) != (divisor < 0) {
        quotient - 1
    } else {
        quotient
    }
}

/// Stable node names inside a chunk GLB, shared by the compiler that writes
/// them and the runtime that hides them. Lookup is by name, never by
/// traversal order: one file per chunk, one node per source cell, separately
/// hideable `terrain` and `objects` groups beneath it, material-compatible
/// batches under each group (GEOM-05).
pub mod nodes {
    /// Node holding one source cell's share of the chunk. `grid_x`/`grid_y`
    /// are absolute exterior cell coordinates, so the runtime derives the
    /// same name from its own cell grid without consulting the chunk.
    pub fn source_cell(grid_x: i32, grid_y: i32) -> String {
        format!("cell_{grid_x}_{grid_y}")
    }

    /// Group beneath a source-cell node holding that cell's terrain batches.
    /// Hidden only when the matching full cell's terrain (or a nearer tier's)
    /// is drawable.
    pub const fn terrain_group() -> &'static str {
        "terrain"
    }

    /// The single node of a level-32 terrain chunk. Level-32 blocks are drawn whole, so the
    /// chunk holds one mesh for the block and no source-cell or quadrant nodes (RF-S9-A3-9,
    /// unreviewed transfer).
    pub const fn terrain_block() -> &'static str {
        "terrain_block"
    }

    /// Group beneath a source-cell node holding that cell's object batches.
    /// Hidden only when the matching full cell's objects (or a nearer tier's)
    /// are drawable.
    pub const fn objects_group() -> &'static str {
        "objects"
    }

    /// Parses a [`source_cell`](source_cell) name back into its cell
    /// coordinates. Returns `None` for group names, batch names, and anything
    /// else the compiler did not emit as a source-cell node.
    pub fn parse_source_cell(name: &str) -> Option<(i32, i32)> {
        let rest = name.strip_prefix("cell_")?;
        let (x, y) = rest.split_once('_')?;
        Some((x.parse().ok()?, y.parse().ok()?))
    }

    /// Node holding one cell's segmented LOD water mesh on a width-4 retail block.
    /// Placed directly under the chunk root so cells with water and no terrain do not
    /// trigger `cell_<x>_<y>` terrain invariants.
    pub fn water_cell(grid_x: i32, grid_y: i32) -> String {
        format!("water_cell_{grid_x}_{grid_y}")
    }

    /// Parses a [`water_cell`](water_cell) name back into its cell coordinates.
    pub fn parse_water_cell(name: &str) -> Option<(i32, i32)> {
        let rest = name.strip_prefix("water_cell_")?;
        let (x, y) = rest.split_once('_')?;
        Some((x.parse().ok()?, y.parse().ok()?))
    }

    /// Node holding an unsegmented LOD water mesh for a wider block (level 8 or 16,
    /// or an unsegmented level-4 water shape).
    pub const fn water_block() -> &'static str {
        "water_block"
    }
}

/// Material name that identifies a chunk using game-supplied sRGB terrain colour.
pub const RETAIL_TERRAIN_MATERIAL_NAME: &str = "lod_terrain_retail";
/// Material name that identifies LOD water shapes imported from retail `.btr` `WATER` nodes.
pub const RETAIL_WATER_MATERIAL_NAME: &str = "lod_water_retail";

/// Canonical chunk payload path inside the published asset set, relative to
/// the assets root: `lod/<worldspace-id>/<tier>/cell_<ax>_<ay>.glb`. Lowercase hex
/// worldspace id, decimal anchors (which may be negative). Both the compiler
/// that writes the file and the runtime that loads it derive this path from
/// the same [`ChunkKey`], so a chunk is never found by directory scan.
pub fn chunk_payload_path(key: ChunkKey) -> String {
    format!(
        "lod/{:08x}/{}/cell_{}_{}.glb",
        key.worldspace_id,
        key.tier.side_cells(),
        key.anchor.x,
        key.anchor.y
    )
}

/// Payload path of an object LOD chunk: a separate file beside the terrain chunk of the same key
/// (`lod/<world>/<tier>/objects_<x>_<y>.glb`), listed in the additive `lod_object_chunks` table.
/// Terrain chunk files, rows and hashes are unaffected by object LOD.
pub fn object_chunk_payload_path(key: ChunkKey) -> String {
    format!(
        "lod/{:08x}/{}/objects_{}_{}.glb",
        key.worldspace_id,
        key.tier.side_cells(),
        key.anchor.x,
        key.anchor.y
    )
}

/// Path of a worldspace's shared object LOD atlas (KTX2) inside the published asset set:
/// `lod/<world-hex>/objects_atlas.opensky-srgb.ktx2`. The `.opensky-srgb.ktx2` suffix is the
/// converter's colour-texture alias, which the `skyrim` profile's image loader claims so the atlas
/// decodes as raw texels there (a plain `.ktx2` would decode as sRGB). One file per worldspace, listed in the additive table
/// `lod_object_atlases`, referenced by every object chunk of that worldspace.
pub fn object_atlas_path(worldspace_id: u32) -> String {
    format!("lod/{worldspace_id:08x}/objects_atlas.opensky-srgb.ktx2")
}

/// glTF vertex attributes for the model-space axes of the red and green atlas channels.
pub const OBJECT_ATLAS_RED: &str = "_OBJECT_ATLAS_RED";
pub const OBJECT_ATLAS_GREEN: &str = "_OBJECT_ATLAS_GREEN";

/// File name of the optional linear object LOD normal atlas.
pub const OBJECT_NORMAL_ATLAS_FILE: &str = "objects_normal_atlas.opensky-linear.ktx2";

/// Path of the optional linear object LOD normal atlas.
pub fn object_normal_atlas_path(worldspace_id: u32) -> String {
    format!("lod/{worldspace_id:08x}/{OBJECT_NORMAL_ATLAS_FILE}")
}

/// The image URI an object chunk GLB uses for the shared atlas. It is relative to the chunk file,
/// `lod/<world-hex>/<tier>/objects_<x>_<y>.glb`, so it resolves to [`object_atlas_path`] for every
/// tier of the worldspace.
pub const OBJECT_ATLAS_URI: &str = "../objects_atlas.opensky-srgb.ktx2";

/// Payload path of a tree LOD chunk: a binary instance list beside the terrain/object chunks of
/// the same key (`lod/<world>/<tier>/trees_<x>_<y>.bin`), listed in `lod_tree_chunks`.
pub fn tree_chunk_payload_path(key: ChunkKey) -> String {
    format!(
        "lod/{:08x}/{}/trees_{}_{}.bin",
        key.worldspace_id,
        key.tier.side_cells(),
        key.anchor.x,
        key.anchor.y
    )
}

/// Path of a worldspace's shared tree LOD atlas (KTX2) inside the published asset set:
/// `lod/<world-hex>/trees_atlas.opensky-srgb.ktx2`.
pub fn tree_atlas_path(worldspace_id: u32) -> String {
    format!("lod/{worldspace_id:08x}/trees_atlas.opensky-srgb.ktx2")
}

const TREE_BLOCK_MAGIC: [u8; 8] = *b"MCTREE01";
const TREE_BLOCK_VERSION: u32 = 1;
const TREE_BLOCK_HEADER_BYTES: usize = 16;
const TREE_INSTANCE_BYTES: usize = 48;

/// One compiled retail tree LOD billboard instance, stored in [`tree_chunk_payload_path`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompiledTreeInstance {
    /// Creation position relative to the chunk's south-west cell corner (`[cell_x * 4096, cell_y * 4096, 0]`).
    pub position: [f32; 3],
    /// Rotation about Creation +Z (radians).
    pub rotation_z: f32,
    pub scale: f32,
    /// Full billboard width and height from the `.lst` entry before multiplying by `scale`.
    pub width: f32,
    pub height: f32,
    /// Atlas texture coordinates `[u0, v0, u1, v1]` from the `.lst` entry.
    pub atlas_rect: [f32; 4],
    /// Form ID of the placed `TREE` reference (`REFR`).
    pub form_id: u32,
}

/// Failure encoding or decoding a compiled tree LOD block payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeBlockCodecError {
    TooShort { len: usize },
    BadMagic,
    UnsupportedVersion(u32),
    LengthMismatch { expected: u64, actual: usize },
    TooManyInstances(usize),
    InvalidInstance { index: usize, reason: &'static str },
}

impl std::fmt::Display for TreeBlockCodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooShort { len } => {
                write!(f, "tree chunk payload is {len} bytes, shorter than header")
            }
            Self::BadMagic => write!(f, "tree chunk payload header magic does not match MCTREE01"),
            Self::UnsupportedVersion(v) => {
                write!(f, "tree chunk payload version {v} is not supported")
            }
            Self::LengthMismatch { expected, actual } => {
                write!(
                    f,
                    "tree chunk payload is {actual} bytes, expected {expected}"
                )
            }
            Self::TooManyInstances(count) => {
                write!(f, "tree chunk instance count {count} does not fit in u32")
            }
            Self::InvalidInstance { index, reason } => {
                write!(f, "tree chunk instance {index} is invalid: {reason}")
            }
        }
    }
}

impl std::error::Error for TreeBlockCodecError {}

fn validate_tree_instance(
    index: usize,
    instance: &CompiledTreeInstance,
) -> Result<(), TreeBlockCodecError> {
    if !instance.position.into_iter().all(f32::is_finite) {
        return Err(TreeBlockCodecError::InvalidInstance {
            index,
            reason: "non-finite position",
        });
    }
    if !instance.rotation_z.is_finite() {
        return Err(TreeBlockCodecError::InvalidInstance {
            index,
            reason: "non-finite rotation_z",
        });
    }
    if !instance.scale.is_finite() || instance.scale <= 0.0 {
        return Err(TreeBlockCodecError::InvalidInstance {
            index,
            reason: "scale must be finite and positive",
        });
    }
    if !instance.width.is_finite()
        || instance.width <= 0.0
        || !instance.height.is_finite()
        || instance.height <= 0.0
    {
        return Err(TreeBlockCodecError::InvalidInstance {
            index,
            reason: "dimensions must be finite and positive",
        });
    }
    if !instance.atlas_rect.into_iter().all(f32::is_finite) {
        return Err(TreeBlockCodecError::InvalidInstance {
            index,
            reason: "non-finite atlas_rect",
        });
    }
    Ok(())
}

/// Encodes validated tree billboard instances into the canonical binary chunk payload.
pub fn encode_tree_block(
    instances: &[CompiledTreeInstance],
) -> Result<Vec<u8>, TreeBlockCodecError> {
    let count = u32::try_from(instances.len())
        .map_err(|_| TreeBlockCodecError::TooManyInstances(instances.len()))?;
    let mut out =
        Vec::with_capacity(TREE_BLOCK_HEADER_BYTES + instances.len() * TREE_INSTANCE_BYTES);
    out.extend_from_slice(&TREE_BLOCK_MAGIC);
    out.extend_from_slice(&TREE_BLOCK_VERSION.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    for (index, instance) in instances.iter().enumerate() {
        validate_tree_instance(index, instance)?;
        for value in instance.position {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&instance.rotation_z.to_le_bytes());
        out.extend_from_slice(&instance.scale.to_le_bytes());
        out.extend_from_slice(&instance.width.to_le_bytes());
        out.extend_from_slice(&instance.height.to_le_bytes());
        for value in instance.atlas_rect {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&instance.form_id.to_le_bytes());
    }
    Ok(out)
}

/// Decodes and validates a canonical binary tree chunk payload.
pub fn decode_tree_block(bytes: &[u8]) -> Result<Vec<CompiledTreeInstance>, TreeBlockCodecError> {
    if bytes.len() < TREE_BLOCK_HEADER_BYTES {
        return Err(TreeBlockCodecError::TooShort { len: bytes.len() });
    }
    if bytes[..8] != TREE_BLOCK_MAGIC {
        return Err(TreeBlockCodecError::BadMagic);
    }
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if version != TREE_BLOCK_VERSION {
        return Err(TreeBlockCodecError::UnsupportedVersion(version));
    }
    let count = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let expected = TREE_BLOCK_HEADER_BYTES as u64 + u64::from(count) * TREE_INSTANCE_BYTES as u64;
    if expected != bytes.len() as u64 {
        return Err(TreeBlockCodecError::LengthMismatch {
            expected,
            actual: bytes.len(),
        });
    }
    let f32_at = |chunk: &[u8], offset: usize| {
        f32::from_le_bytes([
            chunk[offset],
            chunk[offset + 1],
            chunk[offset + 2],
            chunk[offset + 3],
        ])
    };
    let mut instances = Vec::with_capacity(count as usize);
    for (index, chunk) in bytes[TREE_BLOCK_HEADER_BYTES..]
        .as_chunks::<TREE_INSTANCE_BYTES>()
        .0
        .iter()
        .enumerate()
    {
        let instance = CompiledTreeInstance {
            position: [f32_at(chunk, 0), f32_at(chunk, 4), f32_at(chunk, 8)],
            rotation_z: f32_at(chunk, 12),
            scale: f32_at(chunk, 16),
            width: f32_at(chunk, 20),
            height: f32_at(chunk, 24),
            atlas_rect: [
                f32_at(chunk, 28),
                f32_at(chunk, 32),
                f32_at(chunk, 36),
                f32_at(chunk, 40),
            ],
            form_id: u32::from_le_bytes([chunk[44], chunk[45], chunk[46], chunk[47]]),
        };
        validate_tree_instance(index, &instance)?;
        instances.push(instance);
    }
    Ok(instances)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_atlas_uri_resolves_to_the_atlas_path_from_every_tier_directory() {
        for tier in LodTier::ALL {
            let key = ChunkKey::new(60, tier, ChunkAnchor::new(1, 2));
            let chunk = object_chunk_payload_path(key);
            let directory = chunk.rsplit_once('/').unwrap().0;
            let resolved = format!("{directory}/{OBJECT_ATLAS_URI}")
                .replace(&format!("/{}/../", tier.side_cells()), "/");
            assert_eq!(resolved, object_atlas_path(60));
        }
    }

    #[test]
    fn tiers_order_nearest_to_farthest() {
        assert_eq!(LodTier::ALL.map(LodTier::side_cells), [4, 8, 16, 32]);
        assert_eq!(LodTier::SELF_BUILT.map(LodTier::side_cells), [4, 8, 16]);
        assert_eq!(LodTier::Tier4.coarser(), Some(LodTier::Tier8));
        assert_eq!(LodTier::Tier8.coarser(), Some(LodTier::Tier16));
        assert_eq!(LodTier::Tier16.coarser(), Some(LodTier::Tier32));
        assert_eq!(LodTier::Tier32.coarser(), None);
        assert_eq!(LodTier::Tier32.finer(), Some(LodTier::Tier16));
        assert_eq!(LodTier::Tier4.finer(), None);
        assert_eq!(LodTier::Tier16.finer(), Some(LodTier::Tier8));
        assert_eq!(LodTier::from_side_cells(4), Some(LodTier::Tier4));
        assert_eq!(LodTier::from_side_cells(8), Some(LodTier::Tier8));
        assert_eq!(LodTier::from_side_cells(16), Some(LodTier::Tier16));
        assert_eq!(LodTier::from_side_cells(32), Some(LodTier::Tier32));
        assert_eq!(LodTier::from_side_cells(64), None);
        assert_eq!(LodTier::from_side_cells(0), None);
        assert_eq!(LodTier::from_side_cells(-4), None);
    }

    #[test]
    fn anchors_cover_exactly_their_cells() {
        let anchor = ChunkAnchor::new(2, -1);
        assert_eq!(anchor.min_cell(LodTier::Tier4), (8, -4));
        assert_eq!(anchor.max_cell(LodTier::Tier4), (11, -1));
        assert!(anchor.contains_cell(LodTier::Tier4, 8, -4));
        assert!(anchor.contains_cell(LodTier::Tier4, 11, -1));
        assert!(!anchor.contains_cell(LodTier::Tier4, 12, -1));
        assert!(!anchor.contains_cell(LodTier::Tier4, 8, -5));
    }

    #[test]
    fn chunk_lookup_floors_toward_negative_infinity() {
        let origin = LodOrigin::new(0, 0);
        assert_eq!(
            origin.chunk_for_cell(LodTier::Tier4, 0, 0),
            ChunkAnchor::new(0, 0)
        );
        assert_eq!(
            origin.chunk_for_cell(LodTier::Tier4, 3, 3),
            ChunkAnchor::new(0, 0)
        );
        assert_eq!(
            origin.chunk_for_cell(LodTier::Tier4, 4, 4),
            ChunkAnchor::new(1, 1)
        );
        // A cell just west/south of the origin lands in chunk -1, not 0:
        // truncation toward zero would put it in the wrong chunk (GEOM-02).
        assert_eq!(
            origin.chunk_for_cell(LodTier::Tier4, -1, -1),
            ChunkAnchor::new(-1, -1)
        );
        assert_eq!(
            origin.chunk_for_cell(LodTier::Tier4, -4, -4),
            ChunkAnchor::new(-1, -1)
        );
        assert_eq!(
            origin.chunk_for_cell(LodTier::Tier4, -5, 0),
            ChunkAnchor::new(-2, 0)
        );
    }

    #[test]
    fn chunk_lookup_respects_a_nonzero_origin() {
        let origin = LodOrigin::new(2, -6);
        assert_eq!(
            origin.chunk_for_cell(LodTier::Tier4, 2, -6),
            ChunkAnchor::new(0, 0)
        );
        assert_eq!(
            origin.chunk_for_cell(LodTier::Tier4, 1, -6),
            ChunkAnchor::new(-1, 0)
        );
        assert_eq!(
            origin.chunk_for_cell(LodTier::Tier8, 10, -6),
            ChunkAnchor::new(1, 0)
        );
    }

    #[test]
    fn chunk_anchors_are_stable_across_tier_boundaries() {
        // Adjacent cells on either side of a chunk edge anchor to adjacent
        // chunks, with no gap and no overlap.
        let origin = LodOrigin::new(0, 0);
        for tier in LodTier::ALL {
            let side = tier.side_cells();
            let west = origin.chunk_for_cell(tier, -1, 0);
            let east = origin.chunk_for_cell(tier, 0, 0);
            assert_eq!((west.x + 1, west.y), (east.x, east.y));
            assert!(west.contains_cell(tier, -1, 0));
            assert!(!west.contains_cell(tier, 0, 0));
            assert!(east.contains_cell(tier, 0, 0));
            assert!(!east.contains_cell(tier, -1, 0));
            assert_eq!(east.min_cell(tier).0 - west.max_cell(tier).0, 1);
            assert_eq!(side, east.max_cell(tier).0 - east.min_cell(tier).0 + 1);
        }
    }

    #[test]
    fn source_cell_names_round_trip_including_negatives() {
        for (x, y) in [(0, 0), (7, -3), (-1, -1), (-128, 64)] {
            let name = nodes::source_cell(x, y);
            assert_eq!(nodes::parse_source_cell(&name), Some((x, y)));
        }
        assert_eq!(nodes::parse_source_cell("terrain"), None);
        assert_eq!(nodes::parse_source_cell("objects"), None);
        assert_eq!(nodes::parse_source_cell("cell_1"), None);
        assert_eq!(nodes::parse_source_cell("cell_a_b"), None);
        assert_eq!(nodes::parse_source_cell("other_1_2"), None);
        assert_eq!(nodes::terrain_group(), "terrain");
        assert_eq!(nodes::objects_group(), "objects");
    }

    #[test]
    fn chunk_payload_paths_are_stable_and_unique() {
        let key = ChunkKey::new(0x3c, LodTier::Tier4, ChunkAnchor::new(2, -1));
        assert_eq!(chunk_payload_path(key), "lod/0000003c/4/cell_2_-1.glb");
        let other = ChunkKey::new(0x3c, LodTier::Tier8, ChunkAnchor::new(2, -1));
        assert_eq!(chunk_payload_path(other), "lod/0000003c/8/cell_2_-1.glb");
        assert_ne!(chunk_payload_path(key), chunk_payload_path(other));
    }

    #[test]
    fn object_chunk_payload_paths_never_collide_with_terrain_paths() {
        let key = ChunkKey::new(0x3c, LodTier::Tier16, ChunkAnchor::new(2, -1));
        assert_eq!(
            object_chunk_payload_path(key),
            "lod/0000003c/16/objects_2_-1.glb"
        );
        assert_ne!(object_chunk_payload_path(key), chunk_payload_path(key));
    }

    #[test]
    fn tree_chunk_payload_paths_and_codec_round_trip_and_reject_bad_payloads() {
        let key = ChunkKey::new(0x3c, LodTier::Tier4, ChunkAnchor::new(2, -1));
        assert_eq!(
            tree_chunk_payload_path(key),
            "lod/0000003c/4/trees_2_-1.bin"
        );
        assert_eq!(
            tree_atlas_path(0x3c),
            "lod/0000003c/trees_atlas.opensky-srgb.ktx2"
        );
        let instances = vec![CompiledTreeInstance {
            position: [128.0, 256.0, -32.0],
            rotation_z: 1.5,
            scale: 1.25,
            width: 560.0,
            height: 1520.0,
            atlas_rect: [0.1, 0.2, 0.3, 0.4],
            form_id: 0x000C_27AB,
        }];
        let encoded = encode_tree_block(&instances).unwrap();
        assert_eq!(decode_tree_block(&encoded).unwrap(), instances);
        assert_eq!(
            decode_tree_block(&encoded[..8]),
            Err(TreeBlockCodecError::TooShort { len: 8 })
        );
        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            decode_tree_block(&bad_magic),
            Err(TreeBlockCodecError::BadMagic)
        );
        assert!(matches!(
            decode_tree_block(&encoded[..encoded.len() - 4]),
            Err(TreeBlockCodecError::LengthMismatch { .. })
        ));
    }

    #[test]
    fn water_cell_node_names_round_trip_and_reject_malformed() {
        assert_eq!(nodes::water_cell(4, -7), "water_cell_4_-7");
        assert_eq!(nodes::parse_water_cell("water_cell_4_-7"), Some((4, -7)));
        assert_eq!(nodes::parse_water_cell("water_cell_0_0"), Some((0, 0)));
        assert_eq!(nodes::parse_water_cell("cell_4_-7"), None);
        assert_eq!(nodes::parse_water_cell("water_block"), None);
        assert_eq!(nodes::parse_water_cell("water_cell_4"), None);
        assert_eq!(nodes::parse_water_cell("water_cell_4_abc"), None);
        assert_eq!(nodes::water_block(), "water_block");
    }
}
