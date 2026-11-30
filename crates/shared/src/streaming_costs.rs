//! Offline cost estimates consumed by runtime streaming admission.
//!
//! Bytes are estimates of combined CPU and GPU allocations, including copies on
//! unified-memory machines. They are not file sizes or certified memory bounds.
//! Transient bytes are additional headroom beyond the retained resident bytes.

use color_eyre::{
    Result,
    eyre::{WrapErr, ensure, eyre},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

const MAX_KTX2_DFD_BYTES: u64 = 4096;

pub const STREAMING_COST_SCHEMA_VERSION: u32 = 1;
pub const STREAMING_COST_ESTIMATOR_VERSION: u32 = 1;
pub const STREAMING_COST_FILE_NAME: &str = "streaming-costs.json";
pub const MAX_STREAMING_COST_CATALOG_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstimateQuality {
    Conservative,
    /// The format, dependency, or generated allocation cannot be estimated.
    /// The runtime must apply its configured fallback before admitting it.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteEstimate {
    pub resident_bytes: u64,
    pub peak_transient_bytes: u64,
    pub quality: EstimateQuality,
    pub notes: Vec<String>,
}

impl ByteEstimate {
    pub fn conservative(resident_bytes: u64, peak_transient_bytes: u64, note: &str) -> Self {
        Self {
            resident_bytes,
            peak_transient_bytes,
            quality: EstimateQuality::Conservative,
            notes: vec![note.to_owned()],
        }
    }

    pub fn unknown(note: &str) -> Self {
        Self {
            resident_bytes: 0,
            peak_transient_bytes: 0,
            quality: EstimateQuality::Unknown,
            notes: vec![note.to_owned()],
        }
    }

    pub fn with_fallback(&self, fallback_bytes: u64) -> Self {
        let mut resolved = self.clone();
        if resolved.quality == EstimateQuality::Unknown {
            resolved.resident_bytes = resolved.resident_bytes.max(fallback_bytes);
            resolved.peak_transient_bytes = resolved.peak_transient_bytes.max(fallback_bytes);
        }
        resolved
    }

    pub fn total_peak_bytes(&self) -> Option<u64> {
        self.resident_bytes.checked_add(self.peak_transient_bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    SceneGeometry,
    Texture,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceCost {
    pub kind: ResourceKind,
    pub resident_bytes: u64,
    pub peak_transient_bytes: u64,
    pub quality: EstimateQuality,
    pub notes: Vec<String>,
}

impl ResourceCost {
    pub fn new(kind: ResourceKind, estimate: ByteEstimate) -> Self {
        Self {
            kind,
            resident_bytes: estimate.resident_bytes,
            peak_transient_bytes: estimate.peak_transient_bytes,
            quality: estimate.quality,
            notes: estimate.notes,
        }
    }

    pub fn estimate(&self) -> ByteEstimate {
        ByteEstimate {
            resident_bytes: self.resident_bytes,
            peak_transient_bytes: self.peak_transient_bytes,
            quality: self.quality,
            notes: self.notes.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneCost {
    /// Root-relative resource keys. Repeated placements share these allocations.
    pub resource_keys: Vec<String>,
    /// Collider and body allocations are charged for each placement separately.
    pub per_placement_collision: ByteEstimate,
    pub per_placement_ecs: ByteEstimate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedCostDefaults {
    /// Four full-detail terrain quadrants, weight images and cell bookkeeping.
    /// External terrain textures still require separate resource reservations.
    pub full_cell_terrain: ByteEstimate,
    pub full_cell_collision: ByteEstimate,
    pub full_cell_water: ByteEstimate,
    pub model_placement: ByteEstimate,
    /// Grass density, particles and dynamically generated geometry vary at runtime.
    pub other_generated: ByteEstimate,
}

impl Default for GeneratedCostDefaults {
    fn default() -> Self {
        Self {
            full_cell_terrain: ByteEstimate::conservative(
                2 * 1024 * 1024,
                2 * 1024 * 1024,
                "Four 17x17 meshes and 17x17 RGBA weight images; includes CPU/GPU copies, materials and bookkeeping; excludes external textures",
            ),
            full_cell_collision: ByteEstimate::conservative(
                1024 * 1024,
                1024 * 1024,
                "33x33 terrain samples, 2048 triangles and conservative collider/BVH/build overhead",
            ),
            full_cell_water: ByteEstimate::conservative(
                256 * 1024,
                256 * 1024,
                "Cell water mesh and material bookkeeping; shared water textures and reflection targets are excluded",
            ),
            model_placement: ByteEstimate::conservative(
                16 * 1024,
                16 * 1024,
                "Generic scene root, hierarchy, transforms, instance data and scheduling bookkeeping",
            ),
            other_generated: ByteEstimate::unknown(
                "Grass, particles, procedural models and reflection targets require runtime-specific reservations",
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamingCostCatalog {
    pub schema_version: u32,
    pub estimator_version: u32,
    /// SHA-256 of the exact conversion-manifest.json bytes for this immutable pack.
    pub pack_fingerprint_sha256: String,
    pub resources: BTreeMap<String, ResourceCost>,
    pub scenes: BTreeMap<String, SceneCost>,
    pub generated: GeneratedCostDefaults,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSceneCost {
    pub resources: BTreeMap<String, ResourceCost>,
    pub per_placement_collision: ByteEstimate,
    pub per_placement_ecs: ByteEstimate,
    pub used_unknown_fallback: bool,
}

impl StreamingCostCatalog {
    pub fn empty(pack_fingerprint_sha256: String) -> Self {
        Self { schema_version: STREAMING_COST_SCHEMA_VERSION,
            estimator_version: STREAMING_COST_ESTIMATOR_VERSION,
            pack_fingerprint_sha256, resources: BTreeMap::new(), scenes: BTreeMap::new(),
            generated: GeneratedCostDefaults::default(), notes: vec![
                "Estimates include CPU and GPU copies; allocator, driver and platform variation require runtime pressure feedback".to_owned(),
                "Manifest fingerprint assumes immutable converted assets; editing a file without updating its manifest invalidates this contract".to_owned(),
            ] }
    }

    /// Reads one bounded metadata file. Does not open or inspect asset payloads.
    pub fn load(path: &Path, expected_sha256: &str) -> Result<Self> {
        let file = std::fs::File::open(path)?;
        ensure!(
            file.metadata()?.len() <= MAX_STREAMING_COST_CATALOG_BYTES,
            "streaming cost catalog exceeds metadata size limit"
        );
        let mut bytes = Vec::new();
        file.take(MAX_STREAMING_COST_CATALOG_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_STREAMING_COST_CATALOG_BYTES,
            "streaming cost catalog grew beyond metadata size limit"
        );
        let catalog: Self =
            serde_json::from_slice(&bytes).wrap_err("invalid streaming cost catalog")?;
        catalog.validate(expected_sha256)?;
        Ok(catalog)
    }

    pub fn validate(&self, expected_sha256: &str) -> Result<()> {
        ensure!(
            self.schema_version == STREAMING_COST_SCHEMA_VERSION,
            "unsupported streaming cost catalog schema {}",
            self.schema_version
        );
        ensure!(
            self.estimator_version == STREAMING_COST_ESTIMATOR_VERSION,
            "unsupported streaming cost estimator {}",
            self.estimator_version
        );
        ensure!(
            is_sha256(expected_sha256) && is_sha256(&self.pack_fingerprint_sha256),
            "streaming cost pack fingerprint is not a canonical SHA-256"
        );
        ensure!(
            self.pack_fingerprint_sha256 == expected_sha256,
            "streaming cost catalog belongs to a different converted pack"
        );
        for (key, cost) in &self.resources {
            ensure!(
                canonical_resource_key(key)? == *key,
                "noncanonical resource key {key}"
            );
            ensure!(
                match cost.kind {
                    ResourceKind::SceneGeometry => key.ends_with(".glb"),
                    ResourceKind::Texture => key.ends_with(".ktx2"),
                },
                "resource type does not match key {key}"
            );
            validate_estimate(&cost.estimate())?;
        }
        for (key, scene) in &self.scenes {
            ensure!(
                canonical_resource_key(key)? == *key && key.ends_with(".glb"),
                "noncanonical scene key {key}"
            );
            let mut seen = BTreeSet::new();
            for resource in &scene.resource_keys {
                ensure!(
                    canonical_resource_key(resource)? == *resource,
                    "noncanonical dependency key {resource}"
                );
                ensure!(
                    seen.insert(resource),
                    "duplicate dependency {resource} in {key}"
                );
                ensure!(
                    self.resources.contains_key(resource),
                    "missing resource metadata {resource} in {key}"
                );
            }
            ensure!(
                scene.resource_keys.contains(key),
                "scene {key} has no geometry resource"
            );
            ensure!(
                self.resources[key].kind == ResourceKind::SceneGeometry,
                "scene {key} names a nongeometry root resource"
            );
            validate_estimate(&scene.per_placement_collision)?;
            validate_estimate(&scene.per_placement_ecs)?;
        }
        for estimate in [
            &self.generated.full_cell_terrain,
            &self.generated.full_cell_collision,
            &self.generated.full_cell_water,
            &self.generated.model_placement,
            &self.generated.other_generated,
        ] {
            validate_estimate(estimate)?;
        }
        Ok(())
    }

    /// Resolves metadata only. Unknown estimates remain labelled unknown after
    /// their configured conservative fallback reservation has been applied.
    pub fn resolve_scene(&self, path: &str, fallback_bytes: u64) -> Result<ResolvedSceneCost> {
        ensure!(
            fallback_bytes > 0,
            "unknown resource fallback must be nonzero"
        );
        let key = canonical_resource_key(path)?;
        ensure!(
            key.ends_with(".glb"),
            "scene resource must name a converted GLB"
        );
        let missing_scene;
        let scene = match self.scenes.get(&key) {
            Some(scene) => scene,
            None => {
                missing_scene = SceneCost {
                    resource_keys: vec![key.clone()],
                    per_placement_collision: ByteEstimate::unknown(
                        "Scene collision metadata is absent",
                    ),
                    per_placement_ecs: self.generated.model_placement.clone(),
                };
                &missing_scene
            }
        };
        let mut resources = BTreeMap::new();
        let mut used_unknown_fallback = false;
        for resource_key in &scene.resource_keys {
            let original = self
                .resources
                .get(resource_key)
                .cloned()
                .unwrap_or_else(|| {
                    ResourceCost::new(
                        ResourceKind::SceneGeometry,
                        ByteEstimate::unknown("Scene resource metadata is absent"),
                    )
                });
            used_unknown_fallback |= original.quality == EstimateQuality::Unknown;
            let resolved = ResourceCost::new(
                original.kind,
                original.estimate().with_fallback(fallback_bytes),
            );
            ensure!(
                resolved
                    .resident_bytes
                    .checked_add(resolved.peak_transient_bytes)
                    .is_some(),
                "resolved resource cost overflows for {resource_key}"
            );
            resources.insert(resource_key.clone(), resolved);
        }
        used_unknown_fallback |= scene.per_placement_collision.quality == EstimateQuality::Unknown
            || scene.per_placement_ecs.quality == EstimateQuality::Unknown;
        let collision = scene.per_placement_collision.with_fallback(fallback_bytes);
        let ecs = scene.per_placement_ecs.with_fallback(fallback_bytes);
        validate_estimate(&collision)?;
        validate_estimate(&ecs)?;
        Ok(ResolvedSceneCost {
            resources,
            per_placement_collision: collision,
            per_placement_ecs: ecs,
            used_unknown_fallback,
        })
    }
}

fn validate_estimate(estimate: &ByteEstimate) -> Result<()> {
    ensure!(
        estimate.total_peak_bytes().is_some(),
        "streaming byte estimate overflows"
    );
    ensure!(
        !estimate.notes.is_empty(),
        "streaming estimate has no assumptions"
    );
    Ok(())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Converts runtime asset paths to lowercase root-relative resource identities.
/// URI decoding belongs to the offline analyzer; catalog keys are filesystem paths.
pub fn canonical_resource_key(input: &str) -> Result<String> {
    ensure!(
        !input.is_empty() && !input.chars().any(char::is_control),
        "invalid resource key"
    );
    let normalized = input.replace('\\', "/");
    ensure!(
        !normalized.starts_with('/') && !normalized.contains([':', '?', '#', '%']),
        "resource key is absolute or contains URI syntax: {input}"
    );
    let components: Vec<_> = normalized
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    ensure!(
        !components.is_empty() && !components.contains(&".."),
        "resource key escapes asset root: {input}"
    );
    Ok(components.join("/").to_ascii_lowercase())
}

/// Block-compressed KTX2 inspection output alongside the previous uncompressed RGBA-tier bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ktx2Inspection {
    pub estimate: ByteEstimate,
    pub expanded_rgba_resident_bytes: u64,
    pub expanded_rgba_peak_transient_bytes: u64,
}

#[derive(Clone, Copy)]
struct TexelLayout {
    block_width: u32,
    block_height: u32,
    block_bytes: u64,
    expanded_rgba_texel_bytes: u64,
    known_format: bool,
}

/// Inspect a KTX2 header and mip/DFD tables starting at `file`'s current offset over `region_bytes`.
///
/// Validates header geometry, mip range bounds/overlaps, metadata ranges, supercompression scheme,
/// and DFD metadata. Returns block-compressed CPU+GPU costs when known or explicit `Unknown`
/// costs at 32 B/texel for unsupported formats.
pub fn inspect_ktx2_region(file: &mut File, region_bytes: u64) -> Result<Ktx2Inspection> {
    let region_offset = file.stream_position()?;
    ensure!(
        region_bytes >= ktx2::Header::LENGTH as u64,
        "truncated KTX2 header region"
    );
    let mut bytes = [0; ktx2::Header::LENGTH];
    file.read_exact(&mut bytes)
        .wrap_err("truncated KTX2 header")?;
    let header = ktx2::Header::from_bytes(&bytes)
        .map_err(|error| eyre!("invalid KTX2 header: {error:?}"))?;
    ensure!(
        matches!(header.face_count, 1 | 6) && header.type_size > 0 && header.pixel_width > 0,
        "invalid KTX2 face count, pixel width, or type size"
    );
    ensure!(
        header.pixel_depth == 0 || header.pixel_height > 0,
        "invalid KTX2 dimensions"
    );
    ensure!(
        header.face_count != 6
            || (header.pixel_height == header.pixel_width && header.pixel_depth == 0),
        "invalid KTX2 cubemap dimensions"
    );
    let max_dimension = header
        .pixel_width
        .max(header.pixel_height)
        .max(header.pixel_depth);
    let complete_levels = (u32::BITS - max_dimension.leading_zeros()).max(1);
    ensure!(
        header.level_count <= complete_levels,
        "KTX2 has more mip levels than its dimensions permit"
    );
    let stored_levels = header.level_count.max(1);
    let index_len = u64::from(stored_levels)
        .checked_mul(ktx2::LevelIndex::LENGTH as u64)
        .ok_or_else(|| eyre!("KTX2 mip index length overflows u64"))?;
    let index_end = (ktx2::Header::LENGTH as u64)
        .checked_add(index_len)
        .ok_or_else(|| eyre!("KTX2 mip index end overflows u64"))?;
    ensure!(index_end <= region_bytes, "truncated KTX2 mip index");

    let mut max_decompressed_level = 0_u64;
    let mut ranges = Vec::with_capacity(usize::try_from(stored_levels)?);
    for _ in 0..stored_levels {
        let mut level_bytes = [0; ktx2::LevelIndex::LENGTH];
        file.read_exact(&mut level_bytes)?;
        let level = ktx2::LevelIndex::from_bytes(&level_bytes);
        let end = level
            .byte_offset
            .checked_add(level.byte_length)
            .ok_or_else(|| eyre!("KTX2 mip level range overflows u64"))?;
        ensure!(
            level.byte_length > 0 && level.byte_offset >= index_end && end <= region_bytes,
            "KTX2 mip data range is invalid"
        );
        ranges.push((level.byte_offset, end));
        max_decompressed_level = max_decompressed_level.max(level.uncompressed_byte_length);
    }
    ranges.sort_unstable();
    ensure!(
        ranges.windows(2).all(|pair| pair[0].1 <= pair[1].0),
        "KTX2 mip data ranges overlap"
    );
    for (offset, length) in [
        (
            u64::from(header.index.dfd_byte_offset),
            u64::from(header.index.dfd_byte_length),
        ),
        (
            u64::from(header.index.kvd_byte_offset),
            u64::from(header.index.kvd_byte_length),
        ),
        (header.index.sgd_byte_offset, header.index.sgd_byte_length),
    ] {
        let end = offset
            .checked_add(length)
            .ok_or_else(|| eyre!("KTX2 metadata range overflows u64"))?;
        ensure!(
            length == 0 || (offset >= index_end && end <= region_bytes),
            "KTX2 metadata range is invalid"
        );
    }

    let raw_format = header.format.map_or(0, |format| format.value());
    let layout = if raw_format == 0 {
        universal_texture_layout(file, &header, region_offset)?
    } else {
        vulkan_texture_layout(raw_format)
    };

    let cost_levels = if header.level_count == 0 {
        complete_levels
    } else {
        header.level_count
    };
    let arrays_and_faces = u64::from(header.layer_count.max(1))
        .checked_mul(u64::from(header.face_count))
        .ok_or_else(|| eyre!("KTX2 layer/face count overflows u64"))?;

    let mut compressed_bytes = 0_u64;
    let mut expanded_texels = 0_u64;
    for level in 0..cost_levels {
        let width = (header.pixel_width >> level).max(1);
        let height = (header.pixel_height.max(1) >> level).max(1);
        let depth = u64::from((header.pixel_depth.max(1) >> level).max(1));
        let blocks_x = u64::from(width.div_ceil(layout.block_width));
        let blocks_y = u64::from(height.div_ceil(layout.block_height));
        let level_bytes = blocks_x
            .checked_mul(blocks_y)
            .and_then(|blocks| blocks.checked_mul(depth))
            .and_then(|voxels| voxels.checked_mul(arrays_and_faces))
            .and_then(|slices| slices.checked_mul(layout.block_bytes))
            .ok_or_else(|| eyre!("KTX2 block-compressed byte count overflows u64"))?;
        compressed_bytes = compressed_bytes
            .checked_add(level_bytes)
            .ok_or_else(|| eyre!("KTX2 total block-compressed byte count overflows u64"))?;

        let expanded_level = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|px| px.checked_mul(depth))
            .and_then(|vx| vx.checked_mul(arrays_and_faces))
            .and_then(|sl| sl.checked_mul(layout.expanded_rgba_texel_bytes))
            .ok_or_else(|| eyre!("KTX2 expanded texel byte count overflows u64"))?;
        expanded_texels = expanded_texels
            .checked_add(expanded_level)
            .ok_or_else(|| eyre!("KTX2 total expanded texel byte count overflows u64"))?;
    }

    let resident = compressed_bytes
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(4096))
        .ok_or_else(|| eyre!("KTX2 resident byte count overflows u64"))?;
    let transient = region_bytes
        .checked_add(compressed_bytes)
        .and_then(|bytes| bytes.checked_add(max_decompressed_level))
        .ok_or_else(|| eyre!("KTX2 transient byte count overflows u64"))?;

    let mut estimate = ByteEstimate::conservative(
        resident,
        transient,
        "Dimensions, arrays/faces/depth, block-compressed formats and all mip levels (CPU copy + GPU texture) plus decode/upload headroom; compressed file bytes are transient only",
    );
    if !layout.known_format {
        estimate.quality = EstimateQuality::Unknown;
        estimate.notes.push(if raw_format == 0 {
            "Universal KTX2 color model or precision is unsupported; dimensional estimate uses 32 bytes per texel and requires fallback".to_owned()
        } else {
            format!("Unsupported Vulkan texture format {raw_format}; dimensional estimate uses 32 bytes per texel and requires fallback")
        });
    }
    if header
        .supercompression_scheme
        .is_some_and(|scheme| !matches!(scheme.value(), 1..=3))
    {
        estimate.quality = EstimateQuality::Unknown;
        estimate
            .notes
            .push("Unsupported KTX2 supercompression scheme".to_owned());
    }
    if header.level_count == 0 {
        estimate.notes.push(
            "Header requests generated mipmaps; reservation includes the complete mip chain"
                .to_owned(),
        );
    }

    let expanded_rgba_resident_bytes = expanded_texels
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(4096))
        .ok_or_else(|| eyre!("KTX2 expanded resident byte count overflows u64"))?;
    let expanded_rgba_peak_transient_bytes = region_bytes
        .checked_add(
            expanded_texels
                .checked_mul(2)
                .ok_or_else(|| eyre!("KTX2 expanded double byte count overflows u64"))?,
        )
        .and_then(|bytes| bytes.checked_add(max_decompressed_level))
        .ok_or_else(|| eyre!("KTX2 expanded transient byte count overflows u64"))?;

    Ok(Ktx2Inspection {
        estimate,
        expanded_rgba_resident_bytes,
        expanded_rgba_peak_transient_bytes,
    })
}

fn vulkan_texture_layout(raw_format: u32) -> TexelLayout {
    match raw_format {
        // BC1 (0.5 B/texel = 8 B / 4x4 block), BC4 (0.5 B/texel), ETC2 RGB/A1, EAC R11.
        131..=134 | 139..=140 | 147..=150 | 153..=154 => TexelLayout {
            block_width: 4,
            block_height: 4,
            block_bytes: 8,
            expanded_rgba_texel_bytes: 4,
            known_format: true,
        },
        // BC2, BC3, BC5, BC7, ETC2 RGBA8, EAC RG11 (1.0 B/texel = 16 B / 4x4 block).
        135..=138 | 141..=142 | 145..=146 | 151..=152 | 155..=156 => TexelLayout {
            block_width: 4,
            block_height: 4,
            block_bytes: 16,
            expanded_rgba_texel_bytes: 4,
            known_format: true,
        },
        // BC6H (16 B / 4x4 block on BC-capable GPUs; previous expanded bound used 8 B/texel).
        143..=144 => TexelLayout {
            block_width: 4,
            block_height: 4,
            block_bytes: 16,
            expanded_rgba_texel_bytes: 8,
            known_format: true,
        },
        // ASTC LDR/HDR 16 B per block.
        157 | 158 => astc_layout(4, 4),
        159 | 160 => astc_layout(5, 4),
        161 | 162 => astc_layout(5, 5),
        163 | 164 => astc_layout(6, 5),
        165 | 166 => astc_layout(6, 6),
        167 | 168 => astc_layout(8, 5),
        169 | 170 => astc_layout(8, 6),
        171 | 172 => astc_layout(8, 8),
        173 | 174 => astc_layout(10, 5),
        175 | 176 => astc_layout(10, 6),
        177 | 178 => astc_layout(10, 8),
        179 | 180 => astc_layout(10, 10),
        181 | 182 => astc_layout(12, 10),
        183 | 184 => astc_layout(12, 12),
        // Uncompressed formats: preserve conservative 4/8/16/32 B/texel tiers.
        1..=70 | 122..=127 => TexelLayout {
            block_width: 1,
            block_height: 1,
            block_bytes: 4,
            expanded_rgba_texel_bytes: 4,
            known_format: true,
        },
        71..=97 | 128..=130 => TexelLayout {
            block_width: 1,
            block_height: 1,
            block_bytes: 8,
            expanded_rgba_texel_bytes: 8,
            known_format: true,
        },
        98..=109 => TexelLayout {
            block_width: 1,
            block_height: 1,
            block_bytes: 16,
            expanded_rgba_texel_bytes: 16,
            known_format: true,
        },
        110..=121 => TexelLayout {
            block_width: 1,
            block_height: 1,
            block_bytes: 32,
            expanded_rgba_texel_bytes: 32,
            known_format: true,
        },
        // retail-enum: vkFormat unrecognized/future format IDs explicitly fall back to EstimateQuality::Unknown at 32 B/texel.
        _ => TexelLayout {
            block_width: 1,
            block_height: 1,
            block_bytes: 32,
            expanded_rgba_texel_bytes: 32,
            known_format: false,
        },
    }
}

fn astc_layout(block_width: u32, block_height: u32) -> TexelLayout {
    TexelLayout {
        block_width,
        block_height,
        block_bytes: 16,
        expanded_rgba_texel_bytes: 4,
        known_format: true,
    }
}

fn universal_texture_layout(
    file: &mut File,
    header: &ktx2::Header,
    region_offset: u64,
) -> Result<TexelLayout> {
    let unknown = TexelLayout {
        block_width: 1,
        block_height: 1,
        block_bytes: 32,
        expanded_rgba_texel_bytes: 32,
        known_format: false,
    };
    let length = u64::from(header.index.dfd_byte_length);
    if !(28..=MAX_KTX2_DFD_BYTES).contains(&length) {
        return Ok(unknown);
    }
    let dfd_offset = region_offset
        .checked_add(u64::from(header.index.dfd_byte_offset))
        .ok_or_else(|| eyre!("KTX2 data-format descriptor offset overflows u64"))?;
    file.seek(SeekFrom::Start(dfd_offset))?;
    let mut descriptor = vec![0; usize::try_from(length)?];
    file.read_exact(&mut descriptor)?;
    let declared_len: [u8; 4] = descriptor[..4]
        .try_into()
        .map_err(|_| eyre!("KTX2 data-format descriptor header is truncated"))?;
    ensure!(
        u64::from(u32::from_le_bytes(declared_len)) == length,
        "KTX2 data-format descriptor length is inconsistent"
    );
    let desc_type: [u8; 2] = descriptor[8..10]
        .try_into()
        .map_err(|_| eyre!("KTX2 data-format descriptor type is truncated"))?;
    if descriptor[4..8] != [0; 4] || u16::from_le_bytes(desc_type) != 2 {
        return Ok(unknown);
    }
    let block_len_bytes: [u8; 2] = descriptor[10..12]
        .try_into()
        .map_err(|_| eyre!("KTX2 data-format descriptor block length is truncated"))?;
    let block_length = usize::from(u16::from_le_bytes(block_len_bytes));
    ensure!(
        block_length >= 24 && block_length + 4 <= descriptor.len(),
        "KTX2 basic data-format descriptor is truncated"
    );
    let basic_bytes = &descriptor[12..4 + block_length];
    ensure!(
        !basic_bytes[4..8].contains(&u8::MAX),
        "KTX2 data-format descriptor block dimensions overflow"
    );
    let basic = ktx2::dfd::Basic::parse(basic_bytes)
        .map_err(|error| eyre!("invalid KTX2 basic descriptor: {error:?}"))?;
    let ldr = !basic.sample_information.is_empty()
        && basic.sample_information.iter().all(|sample| {
            !sample.channel_type_qualifiers.intersects(
                ktx2::dfd::ChannelTypeQualifiers::FLOAT
                    | ktx2::dfd::ChannelTypeQualifiers::EXPONENT,
            )
        });
    if !ldr {
        return Ok(unknown);
    }
    Ok(match basic.color_model {
        Some(ktx2::ColorModel::ETC1S) => TexelLayout {
            block_width: 4,
            block_height: 4,
            block_bytes: 8,
            expanded_rgba_texel_bytes: 4,
            known_format: true,
        },
        Some(ktx2::ColorModel::UASTC) => {
            // Single-channel UASTC (`channel_type == 4`, `Rrr`) transcodes to BC4 (8 B / 4x4 block);
            // all other UASTC layouts transcode to BC5/BC7/ASTC4x4 (16 B / 4x4 block).
            let block_bytes = if basic.sample_information[0].channel_type == 4 {
                8
            } else {
                16
            };
            TexelLayout {
                block_width: 4,
                block_height: 4,
                block_bytes,
                expanded_rgba_texel_bytes: 4,
                known_format: true,
            }
        }
        _ => unknown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> StreamingCostCatalog {
        StreamingCostCatalog::empty("a".repeat(64))
    }

    #[test]
    fn shared_dependencies_have_one_identity_across_scenes() {
        let mut catalog = catalog();
        let texture = "textures/shared.ktx2".to_owned();
        catalog.resources.insert(
            texture.clone(),
            ResourceCost::new(
                ResourceKind::Texture,
                ByteEstimate::conservative(1024, 2048, "fixture"),
            ),
        );
        for scene_key in ["meshes/a.glb", "meshes/b.glb"] {
            catalog.resources.insert(
                scene_key.to_owned(),
                ResourceCost::new(
                    ResourceKind::SceneGeometry,
                    ByteEstimate::conservative(100, 200, "fixture"),
                ),
            );
            catalog.scenes.insert(
                scene_key.to_owned(),
                SceneCost {
                    resource_keys: vec![scene_key.to_owned(), texture.clone()],
                    per_placement_collision: ByteEstimate::conservative(10, 20, "fixture"),
                    per_placement_ecs: ByteEstimate::conservative(30, 40, "fixture"),
                },
            );
        }
        catalog.validate(&"a".repeat(64)).unwrap();
        let mut unique = BTreeMap::new();
        for scene in ["meshes/a.glb", "meshes/b.glb", "meshes/a.glb"] {
            unique.extend(catalog.resolve_scene(scene, 4096).unwrap().resources);
        }
        assert_eq!(unique.len(), 3);
        assert_eq!(
            unique.values().map(|cost| cost.resident_bytes).sum::<u64>(),
            1224
        );
    }

    #[test]
    fn unknown_resources_are_explicit_and_never_free() {
        let resolved = catalog()
            .resolve_scene("Meshes\\Unlisted.glb", 4096)
            .unwrap();
        assert!(resolved.used_unknown_fallback);
        assert_eq!(
            resolved.resources["meshes/unlisted.glb"].resident_bytes,
            4096
        );
        assert_eq!(resolved.per_placement_collision.resident_bytes, 4096);
        assert_eq!(
            resolved.resources["meshes/unlisted.glb"].quality,
            EstimateQuality::Unknown
        );
        assert!(catalog().resolve_scene("meshes/a.glb", 0).is_err());
    }

    #[test]
    fn fingerprint_schema_and_paths_are_checked() {
        assert!(catalog().validate(&"b".repeat(64)).is_err());
        for invalid in [
            "../x.glb",
            "/x.glb",
            "C:\\x.glb",
            "meshes/%2e%2e/x.glb",
            "meshes/x.glb#Scene0",
        ] {
            assert!(canonical_resource_key(invalid).is_err(), "{invalid}");
        }
        let mut catalog = catalog();
        catalog.schema_version += 1;
        assert!(catalog.validate(&"a".repeat(64)).is_err());
    }

    #[test]
    fn arithmetic_overflow_and_dangling_dependencies_are_rejected() {
        let mut invalid_catalog = catalog();
        invalid_catalog.resources.insert(
            "meshes/a.glb".to_owned(),
            ResourceCost::new(
                ResourceKind::SceneGeometry,
                ByteEstimate::conservative(u64::MAX, 1, "overflow"),
            ),
        );
        assert!(invalid_catalog.validate(&"a".repeat(64)).is_err());
        invalid_catalog.resources.clear();
        invalid_catalog.scenes.insert(
            "meshes/a.glb".to_owned(),
            SceneCost {
                resource_keys: vec!["textures/missing.ktx2".to_owned()],
                per_placement_collision: ByteEstimate::unknown("fixture"),
                per_placement_ecs: ByteEstimate::unknown("fixture"),
            },
        );
        assert!(invalid_catalog.validate(&"a".repeat(64)).is_err());
        assert!(
            catalog()
                .resolve_scene("meshes/unknown.glb", u64::MAX)
                .is_err()
        );
    }
}
