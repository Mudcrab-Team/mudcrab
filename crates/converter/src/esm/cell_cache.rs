use crate::esm::{extractors::SubrecordView, records::RawRecord};
use color_eyre::{Result, eyre::WrapErr};
use memmap2::Mmap;
use rkyv::rancor::Error;
use shared::{CELL_CACHE_VERSION, CachedLand, CellCache, LAND_SIDE, TerrainLayer, TerrainWeight};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::Write,
    path::Path,
};

/// A flat authored height field (offset 0, zero deltas) for test LAND records. Tests that need a
/// published cell state their terrain; the converter never fills heights in for them.
#[cfg(test)]
pub(crate) fn flat_test_vhgt() -> Vec<u8> {
    let mut bytes = 0.0f32.to_le_bytes().to_vec();
    bytes.extend(vec![0; usize::from(LAND_SIDE).pow(2) + 3]);
    bytes
}

/// Why a LAND record gets no published heights: it has no usable `VHGT` field. The converter
/// does not publish zero heights for it (#811 F7, SI-21). Retail's behaviour for a height-less
/// LAND is unverified.
pub(crate) const LAND_WITHOUT_HEIGHTS: &str =
    "LAND has no VHGT height field; omitted, no heights invented";

/// A `VHGT` field that is present but has no bytes is an unusable authored field, not an absent
/// one. It stays a reader failure (data loss); only an absent `VHGT` is an intended omission.
pub(crate) const LAND_EMPTY_HEIGHTS: &str = "LAND VHGT is present but empty";

/// True when the record carries a `VHGT` field with at least one byte.
pub(crate) fn land_has_heights(view: &SubrecordView<'_>) -> bool {
    view.find(b"VHGT").is_some_and(|bytes| !bytes.is_empty())
}

/// Check one decoded terrain record before the tolerant reader publishes it.
/// Errors stay local to this record; the adapter counts and omits it.
/// A LAND without `VHGT` is rejected: the shared cache has no height to publish for it.
pub(crate) fn validate_inhouse_land(record: &RawRecord) -> Result<()> {
    let view = SubrecordView::new(&record.subrecords);
    color_eyre::eyre::ensure!(view.find(b"VHGT").is_some(), LAND_WITHOUT_HEIGHTS);
    color_eyre::eyre::ensure!(land_has_heights(&view), LAND_EMPTY_HEIGHTS);
    let heightmap = view.find(b"VHGT").unwrap_or_default();
    let heights = decode_vhgt(heightmap);
    let count = usize::from(LAND_SIDE).pow(2);
    color_eyre::eyre::ensure!(
        heights.len() == count && heights.iter().all(|h| h.is_finite()),
        "incomplete or non-finite authored VHGT"
    );
    color_eyre::eyre::ensure!(
        decode_normals(view.find(b"VNML").unwrap_or_default(), &heights).len() == count * 3,
        "incomplete VNML"
    );
    let colors = view.find(b"VCLR").unwrap_or_default();
    color_eyre::eyre::ensure!(
        colors.is_empty() || colors.len() == count * 3,
        "incomplete VCLR"
    );
    let (mut layers, _) = extract_texture_layers(&record.subrecords)?;
    normalize_texture_layers(&mut layers);
    for quadrant in 0..4 {
        let entries: Vec<_> = layers
            .iter()
            .filter(|layer| layer.quadrant == quadrant)
            .collect();
        color_eyre::eyre::ensure!(
            entries.is_empty() || entries.iter().filter(|layer| layer.is_base).count() == 1,
            "terrain quadrant must have one base layer"
        );
    }
    Ok(())
}

/// Write merged terrain deterministically when native source positions are unavailable.
/// Later winning load order takes precedence; same-plugin ties use FormID.
/// In-house publication supplies native positions through `write_cell_cache_with_source_order`.
pub fn write_cell_cache(records: &HashMap<u32, RawRecord>, path: &Path) -> Result<usize> {
    write_cell_cache_with_source_order(records, &HashMap::new(), path)
}

/// Preserve every normalized legacy terrain layer for consumers without the material's limit.
pub(crate) fn write_preserved_cell_cache(
    records: &HashMap<u32, RawRecord>,
    path: &Path,
) -> Result<usize> {
    write_preserved_cell_cache_with_source_layers(records, &HashMap::new(), &HashMap::new(), path)
}

/// Rank a winning LAND by plugin priority, native position, and a deterministic fallback.
fn land_source_priority(record: &RawRecord, source_offsets: &HashMap<u32, u64>) -> (u32, u64, u32) {
    (
        record.load_order,
        source_offsets.get(&record.form_id).copied().unwrap_or(0),
        record.form_id,
    )
}

/// Select the complete LAND projection for each parent CELL, excluding tombstones.
/// SQLite terrain rows and the archived cache must use this same selection rule.
/// Native offsets belong to each accepted winner's supplying plugin, not its ID owner.
pub(crate) fn land_winners_by_cell(
    records: &HashMap<u32, RawRecord>,
    source_offsets: &HashMap<u32, u64>,
) -> HashMap<u32, u32> {
    let mut winners = HashMap::new();
    for record in records
        .values()
        .filter(|record| &record.record_type == b"LAND" && !record.is_deleted())
    {
        let cell_id = record.cell_form_id.unwrap_or(record.form_id);
        let replaces = winners.get(&cell_id).is_none_or(|selected| {
            land_source_priority(record, source_offsets)
                > land_source_priority(&records[selected], source_offsets)
        });
        if replaces {
            winners.insert(cell_id, record.form_id);
        }
    }
    winners
}

/// The LAND each exterior cell keeps, as [`land_winners_by_cell`] chooses it, with the checks the
/// merged terrain stage makes on that choice. Every LAND a cell drops is named in a warning. Two
/// LANDs of one cell from the winning load-order slot are an error when either has no native
/// position to order it by: the game's choice between them is not established, so a silent
/// FormID pick would be wrong output.
pub(crate) fn merged_terrain_lands(
    records: &HashMap<u32, RawRecord>,
    source_offsets: &HashMap<u32, u64>,
) -> Result<(BTreeMap<u32, u32>, Vec<String>)> {
    let winners = land_winners_by_cell(records, source_offsets);
    let mut lands_by_cell: BTreeMap<u32, Vec<&RawRecord>> = BTreeMap::new();
    for record in records
        .values()
        .filter(|record| &record.record_type == b"LAND" && !record.is_deleted())
    {
        let cell_id = record.cell_form_id.unwrap_or(record.form_id);
        lands_by_cell.entry(cell_id).or_default().push(record);
    }
    // The map's iteration order is not the record order: sort each cell's LANDs by FormID so the
    // dropped-LAND warnings come out the same however the records were collected.
    for lands in lands_by_cell.values_mut() {
        lands.sort_unstable_by_key(|land| land.form_id);
    }
    let mut warnings = Vec::new();
    for (&cell_id, lands) in &lands_by_cell {
        if lands.len() < 2 {
            continue;
        }
        let kept = winners[&cell_id];
        let slot = records[&kept].load_order;
        let mut tied: Vec<u32> = lands
            .iter()
            .filter(|land| land.load_order == slot)
            .map(|land| land.form_id)
            .collect();
        tied.sort_unstable();
        if tied.len() > 1
            && tied
                .iter()
                .any(|form_id| !source_offsets.contains_key(form_id))
        {
            let ids = tied
                .iter()
                .map(|form_id| format!("{form_id:08X}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(color_eyre::eyre::eyre!(
                "cell {cell_id:08X} has {} LAND records from load-order slot {slot} ({ids}) and the game's choice between them is not established",
                tied.len()
            ));
        }
        for dropped in lands.iter().filter(|land| land.form_id != kept) {
            warnings.push(format!(
                "cell {cell_id:08X}: LAND {kept:08X} from load-order slot {slot} wins; dropped LAND {:08X} from load-order slot {}",
                dropped.form_id, dropped.load_order
            ));
        }
    }
    Ok((winners.into_iter().collect(), warnings))
}

/// Validate and serialize terrain using winning plugin priority and native record order.
/// Different LAND identities may share a parent CELL. The later winning plugin, then
/// the later physical record in that plugin, supplies the complete cached terrain.
/// FormID breaks ties only when source positions are missing or identical; it does
/// not give full or light plugin identities precedence over their load order.
/// Only the selected terrain is decoded; an irrelevant losing candidate cannot
/// prevent publication. Frontends validate candidates before replacing winners.
pub fn write_cell_cache_with_source_order(
    records: &HashMap<u32, RawRecord>,
    source_offsets: &HashMap<u32, u64>,
    path: &Path,
) -> Result<usize> {
    write_cell_cache_with_preserved_layers(records, source_offsets, &HashMap::new(), path)
}

/// Capture decoded global texture identities before missing-target clearing.
/// Resolve native duplicate slots and NULL assignments once, while their distinction
/// remains available. The caller may then clear unusable texture IDs without losing
/// the retained assignment's weights. Runtime capacity does not limit this source projection.
pub(crate) fn preserved_texture_layers(record: &RawRecord) -> Result<Vec<TerrainLayer>> {
    let (mut layers, _) = extract_texture_layers(&record.subrecords)?;
    normalize_texture_layers(&mut layers);
    validate_preserved_layers(&layers)?;
    Ok(layers)
}

/// Publish source-normalized layers for selected LAND identities, including cleared
/// zero-ID placeholders. Overrides must come from accepted decoded source records;
/// they are not normalized again. Malformed auxiliary layers fall back locally to
/// the ordinary record layers and cannot discard valid neighboring terrain.
/// Only this runtime projection drops the weakest overlays beyond six layers per quadrant.
pub(crate) fn write_cell_cache_with_preserved_layers(
    records: &HashMap<u32, RawRecord>,
    source_offsets: &HashMap<u32, u64>,
    layer_overrides: &HashMap<u32, Vec<TerrainLayer>>,
    path: &Path,
) -> Result<usize> {
    write_cell_cache_layers(records, source_offsets, layer_overrides, path, true)
}

/// Archive every normalized source layer without imposing the runtime material's capacity.
/// Grass baking uses this complete projection; the engine's terrain material continues to load
/// `cell_cache.rkyv` with its existing layer limit.
pub(crate) fn write_preserved_cell_cache_with_source_layers(
    records: &HashMap<u32, RawRecord>,
    source_offsets: &HashMap<u32, u64>,
    layer_overrides: &HashMap<u32, Vec<TerrainLayer>>,
    path: &Path,
) -> Result<usize> {
    write_cell_cache_layers(records, source_offsets, layer_overrides, path, false)
}

/// Share terrain selection and validation while applying capacity only to runtime output.
fn write_cell_cache_layers(
    records: &HashMap<u32, RawRecord>,
    source_offsets: &HashMap<u32, u64>,
    layer_overrides: &HashMap<u32, Vec<TerrainLayer>>,
    path: &Path,
    runtime: bool,
) -> Result<usize> {
    let water_by_cell = water_by_cell(records);
    let winners = land_winners_by_cell(records, source_offsets);
    let mut rejected_overrides: HashMap<u32, (usize, String)> = HashMap::new();
    let mut cells_by_id = HashMap::new();
    let mut land_records: Vec<_> = records
        .values()
        .filter(|record| &record.record_type == b"LAND" && !record.is_deleted())
        .collect();
    land_records.sort_unstable_by_key(|record| land_source_priority(record, source_offsets));
    // Winning LANDs without VHGT: no cell is published for them (no zero heights).
    let mut without_heights: Vec<(u32, u32)> = Vec::new();
    for record in land_records {
        let cell_id = record.cell_form_id.unwrap_or(record.form_id);
        if winners[&cell_id] != record.form_id {
            continue;
        }
        let view = SubrecordView::new(&record.subrecords);
        if !land_has_heights(&view) {
            without_heights.push((cell_id, record.form_id));
            continue;
        }
        let heightmap = view.find(b"VHGT").unwrap_or_default();
        let (water_height, water_type_form_id) =
            water_by_cell.get(&cell_id).copied().unwrap_or((None, None));
        if let Some(bytes) = heightmap.get(..4) {
            let offset = f32::from_le_bytes(bytes.try_into().expect("four-byte VHGT offset"));
            color_eyre::eyre::ensure!(
                offset.is_finite(),
                "LAND {cell_id:08X} contains a non-finite VHGT offset"
            );
            color_eyre::eyre::ensure!(
                (offset * 8.0).is_finite(),
                "LAND {cell_id:08X} VHGT offset is out of range"
            );
        }
        let heights = decode_vhgt(heightmap);
        color_eyre::eyre::ensure!(
            heights.iter().all(|height| height.is_finite()),
            "LAND {cell_id:08X} contains a non-finite VHGT height"
        );
        let normals = decode_normals(view.find(b"VNML").unwrap_or_default(), &heights);
        let vertex_colors = view.find(b"VCLR").unwrap_or_default().to_vec();
        let (mut layers, dropped_layers) = extract_texture_layers(&record.subrecords)
            .wrap_err_with(|| format!("invalid LAND layers for cell {cell_id:08X}"))?;
        for DroppedLayer {
            quadrant: q,
            layer: s,
            texture_form_id: id,
        } in dropped_layers
        {
            eprintln!(
                "warning: LAND {cell_id:08X} quadrant {q} ATXT layer slot {s}: dropped texture FormID {id:08X}; later entry kept"
            );
        }
        normalize_texture_layers(&mut layers);
        let vertex_count = usize::from(LAND_SIDE) * usize::from(LAND_SIDE);
        color_eyre::eyre::ensure!(
            heights.len() == vertex_count,
            "LAND {cell_id:08X} has an incomplete VHGT height field"
        );
        color_eyre::eyre::ensure!(
            normals.len() == vertex_count * 3,
            "LAND {cell_id:08X} has an incomplete VNML normal field"
        );
        color_eyre::eyre::ensure!(
            vertex_colors.is_empty() || vertex_colors.len() == vertex_count * 3,
            "LAND {cell_id:08X} has an incomplete VCLR field"
        );
        for quadrant in 0..4 {
            let quadrant_layers: Vec<_> = layers
                .iter()
                .filter(|layer| layer.quadrant == quadrant)
                .collect();
            let bases = quadrant_layers.iter().filter(|layer| layer.is_base).count();
            color_eyre::eyre::ensure!(
                quadrant_layers.is_empty() || bases == 1,
                "LAND {cell_id:08X} quadrant {quadrant} must be empty or have one BTXT"
            );
        }
        if let Some(preserved) = layer_overrides.get(&record.form_id) {
            match validate_preserved_layers(preserved) {
                Ok(()) => layers = copy_texture_layers(preserved),
                Err(error) => {
                    let (count, _) = rejected_overrides
                        .entry(record.load_order)
                        .or_insert_with(|| (0, format!("LAND {:08X}: {error}", record.form_id)));
                    *count += 1;
                }
            }
        }
        if runtime {
            let dropped = limit_runtime_texture_layers(&mut layers);
            if dropped.iter().any(|count| *count != 0) {
                eprintln!(
                    "warning: LAND {cell_id:08X} (record {:08X}, source priority {}): runtime terrain capacity is one base plus five overlays per quadrant; dropped weakest overlays by summed opacity (highest slot on ties), counts by quadrant {dropped:?}",
                    record.form_id, record.load_order,
                );
            }
        }
        cells_by_id.insert(
            cell_id,
            CachedLand {
                cell_id,
                width: LAND_SIDE,
                height: LAND_SIDE,
                heights,
                normals,
                vertex_colors,
                layers,
                water_height,
                water_type_form_id,
            },
        );
    }
    if let Some(&(cell_id, form_id)) = without_heights.iter().min() {
        eprintln!(
            "warning: {} winning LAND record(s) have no VHGT height field and publish no terrain cell; first cell {cell_id:08X}, record {form_id:08X}. Retail behaviour is unverified; no heights are invented",
            without_heights.len()
        );
    }
    let mut rejected_overrides: Vec<_> = rejected_overrides.into_iter().collect();
    rejected_overrides.sort_unstable_by_key(|(load_order, _)| *load_order);
    for (load_order, (count, first)) in rejected_overrides {
        eprintln!(
            "warning: terrain source priority {load_order}: ignored {count} invalid preserved layer override(s); first {first}; ordinary decoded layers retained"
        );
    }
    let mut cells: Vec<_> = cells_by_id.into_values().collect();
    cells.sort_unstable_by_key(|cell| cell.cell_id);
    let count = cells.len();
    let bytes = rkyv::to_bytes::<Error>(&CellCache {
        version: CELL_CACHE_VERSION,
        cells,
    })
    .wrap_err("failed to serialize cell cache")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Staged outputs may share an inode with a previous pack via
    // hard link; replace the path instead of writing through it.
    if path.is_file() {
        std::fs::remove_file(path)?;
    }
    let mut file = File::create(path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    validate_cell_cache(path)?;
    Ok(count)
}

struct WorldWaterDefaults {
    parent_world: Option<u32>,
    parent_flags: Option<u16>,
    default_water_height: Option<f32>,
    water_type_form_id: Option<u32>,
}

const WRLD_PNAM_USE_LAND_DATA: u16 = 0x1;
const WRLD_PNAM_USE_WATER_DATA: u16 = 0x8;

enum ResolvedWorldField<T> {
    Value(Option<T>),
    MissingParent(u32),
    Cycle,
}

fn resolve_world_water_field<T>(
    worlds: &HashMap<u32, WorldWaterDefaults>,
    mut world: u32,
    flag: u16,
    get: impl Fn(&WorldWaterDefaults) -> Option<T>,
) -> ResolvedWorldField<T> {
    for _ in 0..=worlds.len() {
        let Some(entry) = worlds.get(&world) else {
            return ResolvedWorldField::MissingParent(world);
        };
        if !matches!(entry.parent_flags, Some(flags) if flags & flag != 0) {
            return ResolvedWorldField::Value(get(entry));
        }
        let Some(parent) = entry.parent_world else {
            return ResolvedWorldField::MissingParent(0);
        };
        world = parent;
    }
    ResolvedWorldField::Cycle
}

fn resolve_world_water_field_warn<T>(
    worlds: &HashMap<u32, WorldWaterDefaults>,
    id: u32,
    flag: u16,
    label: &str,
    get: impl Fn(&WorldWaterDefaults) -> Option<T>,
    warnings: &mut Vec<String>,
) -> Option<T> {
    match resolve_world_water_field(worlds, id, flag, get) {
        ResolvedWorldField::Value(value) => value,
        ResolvedWorldField::MissingParent(parent) => {
            warnings.push(format!(
                "WRLD {id:08X} PNAM {label} references missing parent {parent:08X}; no default inherited"
            ));
            None
        }
        ResolvedWorldField::Cycle => {
            warnings.push(format!(
                "WRLD {id:08X} PNAM {label} has an inheritance cycle; no default inherited"
            ));
            None
        }
    }
}

/// Each cell's water height and water type, as the game resolves them.
///
/// A cell's `XCLW` is its water height, and `XCWT` its water type. Most exterior cells don't
/// state a height: they carry `XCLW` = FLT_MAX (or none), meaning "the worldspace's default".
/// That default is the second float of the worldspace's `WRLD/DNAM` (Tamriel: -14000, the sea
/// and the marshes around Morthal), with `WRLD/NAM2` as its water type. Child worldspaces follow
/// `WRLD/WNAM` along `WRLD/PNAM` bit `0x1` (`Use Land Data`, matching `TESWorldSpace`
/// `GetDefaultWaterHeight` in CommonLibSSE-NG) for `DNAM` water height and bit `0x8`
/// (`Use Water Data`) for `NAM2` (`docs/specs/converters/db-schema.md`). Without it every such
/// cell had no water: 10,630 of Tamriel's 11,187 exterior cells, including the open sea. A cell
/// whose terrain stays above the default draws no surface anyway (the engine only spawns water
/// below it).
type CellWaterMap = HashMap<u32, (Option<f32>, Option<u32>)>;

fn water_by_cell(records: &HashMap<u32, RawRecord>) -> CellWaterMap {
    let (water, warnings) = water_by_cell_with_warnings(records);
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
    water
}

fn water_by_cell_with_warnings(records: &HashMap<u32, RawRecord>) -> (CellWaterMap, Vec<String>) {
    let worlds: HashMap<u32, WorldWaterDefaults> = records
        .values()
        .filter(|record| &record.record_type == b"WRLD" && !record.is_deleted())
        .map(|record| {
            let view = SubrecordView::new(&record.subrecords);
            let height = view
                .find(b"DNAM")
                .filter(|bytes| bytes.len() >= 8)
                .map(|bytes| {
                    f32::from_le_bytes(bytes[4..8].try_into().expect("four-byte water height"))
                })
                .and_then(normalize_default_water_height);
            let parent_flags = view
                .find(b"PNAM")
                .filter(|bytes| bytes.len() >= 2)
                .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
            (
                record.form_id,
                WorldWaterDefaults {
                    parent_world: view.get_form_id(b"WNAM"),
                    parent_flags,
                    default_water_height: height,
                    water_type_form_id: view.get_form_id(b"NAM2"),
                },
            )
        })
        .collect();
    let mut world_ids: Vec<u32> = worlds.keys().copied().collect();
    world_ids.sort_unstable();
    let mut warnings = Vec::new();
    let defaults: HashMap<u32, (Option<f32>, Option<u32>)> = world_ids
        .into_iter()
        .map(|id| {
            let height = resolve_world_water_field_warn(
                &worlds,
                id,
                WRLD_PNAM_USE_LAND_DATA,
                "water height (bit 0x1)",
                |entry| entry.default_water_height,
                &mut warnings,
            );
            let water_type = resolve_world_water_field_warn(
                &worlds,
                id,
                WRLD_PNAM_USE_WATER_DATA,
                "water type (bit 0x8)",
                |entry| entry.water_type_form_id,
                &mut warnings,
            );
            (id, (height, water_type))
        })
        .collect();
    let by_cell = records
        .values()
        .filter(|record| &record.record_type == b"CELL")
        .map(|record| {
            let view = SubrecordView::new(&record.subrecords);
            let own = view
                .find(b"XCLW")
                .filter(|bytes| bytes.len() >= 4)
                .map(|bytes| {
                    f32::from_le_bytes(bytes[..4].try_into().expect("four-byte water height"))
                })
                .and_then(normalize_water_height);
            let default = record
                .worldspace_form_id
                .and_then(|worldspace| defaults.get(&worldspace).copied())
                .unwrap_or((None, None));
            let height = own.or(default.0);
            let water_type = view.get_form_id(b"XCWT").or(default.1);
            (record.form_id, (height, water_type))
        })
        .collect();
    (by_cell, warnings)
}

/// A worldspace's default water height, or `None` for the markers some worldspaces use to
/// mean "no water" (`MossMotherCavernWorld` 9,999,999, `DeepwoodRedoubtWorld` -500,000). No
/// real Skyrim water lies further than 100,000 units from zero. The bound is tighter than
/// `normalize_water_height`'s `+2^31` unset marker, which only rejects a cell's unset value
/// and would let `MossMotherCavernWorld`'s 9,999,999 through.
fn normalize_default_water_height(height: f32) -> Option<f32> {
    (height.is_finite() && height.abs() < 1.0e5).then_some(height)
}

pub(crate) const WATER_HEIGHT_SENTINEL_BOUND: f32 = 2_147_483_648.0;

pub(crate) fn normalize_water_height(height: f32) -> Option<f32> {
    // retail-default: XCLW >= +2^31 (including FLT_MAX) is unset and inherits the worldspace
    // default; values <= -2^31 clamp to -2^31 as a real below-world water height (unverified).
    if !height.is_finite() || height >= WATER_HEIGHT_SENTINEL_BOUND {
        return None;
    }
    Some(height.max(-WATER_HEIGHT_SENTINEL_BOUND))
}

pub(crate) fn decode_vhgt(bytes: &[u8]) -> Vec<f32> {
    let count = usize::from(LAND_SIDE) * usize::from(LAND_SIDE);
    // No bytes is no height field: never zero heights. Callers check `land_has_heights` first.
    if bytes.len() < 4 + count {
        return Vec::new();
    }
    let offset = f32::from_le_bytes(bytes[..4].try_into().expect("four-byte VHGT offset")) * 8.0;
    let deltas = &bytes[4..4 + count];
    let side = usize::from(LAND_SIDE);
    let mut heights = vec![0.0; count];
    let mut row_origin = offset;
    for row in 0..side {
        row_origin += (deltas[row * side] as i8 as f32) * 8.0;
        let mut height = row_origin;
        heights[row * side] = height;
        for column in 1..side {
            height += (deltas[row * side + column] as i8 as f32) * 8.0;
            heights[row * side + column] = height;
        }
    }
    heights
}

/// Preserve valid authored VNML samples; reconstruct missing or zero vectors from terrain heights.
pub(crate) fn decode_normals(bytes: &[u8], heights: &[f32]) -> Vec<i8> {
    let side = usize::from(LAND_SIDE);
    let count = side * side;
    if bytes.len() == count * 3
        && bytes
            .as_chunks::<3>()
            .0
            .iter()
            .all(|normal| normal != &[0, 0, 0])
    {
        return bytes.iter().map(|value| *value as i8).collect();
    }
    if (!bytes.is_empty() && bytes.len() != count * 3) || heights.len() != count {
        return Vec::new();
    }
    let mut normals = Vec::with_capacity(count * 3);
    for y in 0..side {
        for x in 0..side {
            let west = x.saturating_sub(1);
            let east = (x + 1).min(side - 1);
            let south = y.saturating_sub(1);
            let north = (y + 1).min(side - 1);
            // At a border the stencil spans one 128-unit interval, not two.
            // Divide each axis by its actual distance so a planar slope keeps
            // the same normal at edges/corners. f64 avoids squared overflow.
            let dx = (f64::from(heights[y * side + east]) - f64::from(heights[y * side + west]))
                / ((east - west) as f64 * 128.0);
            let dy = (f64::from(heights[north * side + x]) - f64::from(heights[south * side + x]))
                / ((north - south) as f64 * 128.0);
            let normal = [-dx, -dy, 1.0];
            let length =
                (normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2]).sqrt();
            normals.extend([
                (normal[0] / length * 127.0).round() as i8,
                (normal[1] / length * 127.0).round() as i8,
                (normal[2] / length * 127.0).round() as i8,
            ]);
        }
    }
    // Some shipped LAND records contain zero vectors. Reconstruct only those
    // invalid vertices from the height field; preserve every valid authored byte.
    for (normal, authored) in normals
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(bytes.as_chunks::<3>().0)
    {
        if authored != &[0, 0, 0] {
            *normal = authored.map(|value| value as i8);
        }
    }
    normals
}

/// An earlier non-null ATXT assignment discarded because a later entry uses the same slot.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DroppedLayer {
    pub(crate) quadrant: u8,
    pub(crate) layer: u16,
    pub(crate) texture_form_id: u32,
}

/// Count texture items omitted by the tolerant projection, even for records-only exports.
/// Reader diagnostics aggregate the count and first LAND without depending on grass baking.
pub(crate) fn malformed_texture_items(subrecords: &[(Vec<u8>, Vec<u8>)]) -> usize {
    let mut omitted = 0;
    let mut active = false;
    for (tag, data) in subrecords {
        match tag.as_slice() {
            b"BTXT" | b"ATXT" => {
                let minimum = if tag.as_slice() == b"BTXT" { 6 } else { 8 };
                if data.len() < minimum || data[4] >= 4 {
                    omitted += 1;
                    active = false;
                } else {
                    active = tag.as_slice() == b"ATXT";
                }
            }
            b"VTXT" => {
                if !active {
                    omitted += 1;
                    continue;
                }
                omitted += usize::from(!data.len().is_multiple_of(8));
                for &[lo, hi, _, _, a, b, c, d] in data.as_chunks::<8>().0 {
                    let vertex = u16::from_le_bytes([lo, hi]);
                    let opacity = f32::from_le_bytes([a, b, c, d]);
                    omitted += usize::from(
                        vertex >= 289 || !opacity.is_finite() || !(0.0..=1.0).contains(&opacity),
                    );
                }
            }
            _ => active = false,
        }
    }
    omitted
}

/// Recover individual malformed texture assignments/weights while retaining valid LAND neighbors.
/// The grass bake reports omitted raw items; duplicate-slot provenance is returned separately.
pub(crate) fn extract_texture_layers(
    subrecords: &[(Vec<u8>, Vec<u8>)],
) -> Result<(Vec<TerrainLayer>, Vec<DroppedLayer>)> {
    let mut layers = Vec::new();
    let mut active: Option<usize> = None;
    for (tag, data) in subrecords {
        match tag.as_slice() {
            b"BTXT" | b"ATXT" => {
                let minimum = if tag.as_slice() == b"BTXT" { 6 } else { 8 };
                if data.len() < minimum {
                    active = None;
                    continue;
                }
                let texture_form_id = u32::from_le_bytes(data[..4].try_into().unwrap());
                let quadrant = data[4];
                if quadrant >= 4 {
                    active = None;
                    continue;
                }
                let is_base = tag.as_slice() == b"BTXT";
                let layer = if is_base {
                    0
                } else {
                    u16::from_le_bytes(data[6..8].try_into().unwrap())
                };
                layers.push(TerrainLayer {
                    texture_form_id,
                    quadrant,
                    layer,
                    is_base,
                    weights: Vec::new(),
                });
                active = (!is_base).then_some(layers.len() - 1);
            }
            b"VTXT" => {
                let Some(index) = active else {
                    continue;
                };
                // Whole entries remain safe even when the payload has a truncated tail.
                for entry in data.as_chunks::<8>().0 {
                    let vertex = u16::from_le_bytes(entry[..2].try_into().unwrap());
                    let opacity = f32::from_le_bytes(entry[4..8].try_into().unwrap());
                    if vertex >= 17 * 17 || !opacity.is_finite() || !(0.0..=1.0).contains(&opacity)
                    {
                        continue;
                    }
                    layers[index]
                        .weights
                        .push(TerrainWeight { vertex, opacity });
                }
            }
            _ => active = None,
        }
    }
    // Source order defines repeated writes: the reference overwrites each vertex
    // and base assignment, so keep the last valid occurrence rather than a whole LAND error.
    for layer in layers.iter_mut().filter(|layer| !layer.is_base) {
        let mut vertices = std::collections::HashSet::new();
        layer.weights.reverse();
        layer
            .weights
            .retain(|weight| vertices.insert(weight.vertex));
        layer.weights.reverse();
    }
    // Resolve slots in reverse record order before sorting. Existing NULL overlay
    // normalization remains separate; a later NULL base still replaces an earlier base.
    let mut slots = std::collections::HashSet::new();
    let mut bases = std::collections::HashSet::new();
    let mut dropped_layers = Vec::new();
    layers.reverse();
    layers.retain(|layer| {
        if layer.is_base {
            return bases.insert(layer.quadrant);
        }
        if layer.texture_form_id == 0 || slots.insert((layer.quadrant, layer.layer)) {
            return true;
        }
        dropped_layers.push(DroppedLayer {
            quadrant: layer.quadrant,
            layer: layer.layer,
            texture_form_id: layer.texture_form_id,
        });
        false
    });
    layers.reverse();
    layers.sort_by_key(|layer| {
        (
            layer.quadrant,
            !layer.is_base,
            layer.layer,
            layer.texture_form_id,
        )
    });
    Ok((layers, dropped_layers))
}

/// Resolve native NULL assignments and implicit bases without discarding excess source layers.
fn normalize_texture_layers(layers: &mut Vec<TerrainLayer>) {
    // Official plugins contain null BTXT/ATXT references. They mean that no
    // texture is assigned, not that form 00000000 must resolve at runtime.
    // Recover usable VTXT entries first, then remove null layers before
    // synthesizing the implicit base used by overlays.
    layers.retain(|layer| layer.texture_form_id != 0);
    for quadrant in 0..4 {
        let has_layers = layers.iter().any(|layer| layer.quadrant == quadrant);
        let has_base = layers
            .iter()
            .any(|layer| layer.quadrant == quadrant && layer.is_base);
        if has_layers && !has_base {
            layers.push(TerrainLayer {
                texture_form_id: 0,
                quadrant,
                layer: 0,
                is_base: true,
                weights: Vec::new(),
            });
        }
    }
    layers.sort_by_key(|layer| {
        (
            layer.quadrant,
            !layer.is_base,
            layer.layer,
            layer.texture_form_id,
        )
    });
}

/// Keep the existing runtime subset and return bounded per-quadrant drop counts.
/// Cleared texture IDs remain placeholders; their weights participate in the same ranking.
fn limit_runtime_texture_layers(layers: &mut Vec<TerrainLayer>) -> [usize; 4] {
    let mut dropped = [0; 4];
    for quadrant in 0..4 {
        while layers
            .iter()
            .filter(|layer| layer.quadrant == quadrant)
            .count()
            > 6
        {
            let weakest = layers
                .iter()
                .enumerate()
                .filter(|(_, layer)| layer.quadrant == quadrant && !layer.is_base)
                .min_by(|(_, left), (_, right)| {
                    let left_weight: f32 = left.weights.iter().map(|weight| weight.opacity).sum();
                    let right_weight: f32 = right.weights.iter().map(|weight| weight.opacity).sum();
                    left_weight
                        .total_cmp(&right_weight)
                        .then_with(|| right.layer.cmp(&left.layer))
                })
                .map(|(index, _)| index)
                .expect("an over-capacity quadrant must contain an overlay");
            layers.remove(weakest);
            dropped[usize::from(quadrant)] += 1;
        }
    }
    dropped
}

/// Validate already normalized source layers without treating cleared IDs as NULL.
fn validate_preserved_layers(layers: &[TerrainLayer]) -> Result<()> {
    let sort_key = |layer: &TerrainLayer| {
        (
            layer.quadrant,
            !layer.is_base,
            layer.layer,
            layer.texture_form_id,
        )
    };
    color_eyre::eyre::ensure!(
        layers
            .windows(2)
            .all(|pair| sort_key(&pair[0]) <= sort_key(&pair[1])),
        "terrain layers are not in normalized quadrant/slot order"
    );
    let mut slots = std::collections::HashSet::new();
    for layer in layers {
        color_eyre::eyre::ensure!(layer.quadrant < 4, "terrain quadrant is outside 0..=3");
        if layer.is_base {
            color_eyre::eyre::ensure!(
                layer.layer == 0 && layer.weights.is_empty(),
                "base terrain layer has an overlay slot or weights"
            );
        } else {
            color_eyre::eyre::ensure!(
                slots.insert((layer.quadrant, layer.layer)),
                "terrain overlay repeats a quadrant/slot"
            );
        }
        let mut vertices = std::collections::HashSet::new();
        for weight in &layer.weights {
            color_eyre::eyre::ensure!(
                weight.vertex < 17 * 17,
                "terrain weight vertex is outside a LAND quadrant"
            );
            color_eyre::eyre::ensure!(
                weight.opacity.is_finite() && (0.0..=1.0).contains(&weight.opacity),
                "terrain weight opacity is invalid"
            );
            color_eyre::eyre::ensure!(
                vertices.insert(weight.vertex),
                "terrain overlay repeats a weight vertex"
            );
        }
    }
    for quadrant in 0..4 {
        let entries: Vec<_> = layers
            .iter()
            .filter(|layer| layer.quadrant == quadrant)
            .collect();
        color_eyre::eyre::ensure!(
            entries.is_empty() || entries.iter().filter(|layer| layer.is_base).count() == 1,
            "terrain quadrant must be empty or have one base"
        );
    }
    Ok(())
}

fn copy_texture_layers(layers: &[TerrainLayer]) -> Vec<TerrainLayer> {
    layers
        .iter()
        .map(|layer| TerrainLayer {
            texture_form_id: layer.texture_form_id,
            quadrant: layer.quadrant,
            layer: layer.layer,
            is_base: layer.is_base,
            weights: layer
                .weights
                .iter()
                .map(|weight| TerrainWeight {
                    vertex: weight.vertex,
                    opacity: weight.opacity,
                })
                .collect(),
        })
        .collect()
}

pub fn validate_cell_cache(path: &Path) -> Result<Mmap> {
    let file = File::open(path)?;
    // SAFETY: read-only mapping of the cell cache this process does not write while it is mapped.
    // An outside truncation or in-place rewrite would fault reads of the map; that
    // risk is accepted here (#633).
    let mmap = unsafe { Mmap::map(&file)? };
    let archived =
        rkyv::access::<shared::ArchivedCellCache, Error>(&mmap).wrap_err("invalid cell cache")?;
    color_eyre::eyre::ensure!(
        archived.version == CELL_CACHE_VERSION,
        "unsupported cell cache version"
    );
    Ok(mmap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_strategies::{arbitrary_bytes, config};
    use proptest::prelude::*;

    /// Native duplicate and NULL assignments exercise source normalization before clearing.
    fn preservation_land() -> RawRecord {
        let assignment = |tag: &[u8; 4], texture: u32, slot: u16| {
            let mut bytes = texture.to_le_bytes().to_vec();
            bytes.extend([0, 0]);
            bytes.extend(slot.to_le_bytes());
            (tag.to_vec(), bytes)
        };
        let weight = |vertex: u16, opacity: f32| {
            let mut bytes = vertex.to_le_bytes().to_vec();
            bytes.extend([0, 0]);
            bytes.extend(opacity.to_le_bytes());
            (b"VTXT".to_vec(), bytes)
        };
        let mut land = record(0x1234, b"LAND", None, &[(b"VHGT", flat_test_vhgt())]);
        land.cell_form_id = Some(0x5678);
        // These independent native assignments distinguish absent nonzero targets
        // from declared NULL, and distinguish the later slot's weights from earlier ones.
        land.subrecords = vec![
            (b"VHGT".to_vec(), flat_test_vhgt()),
            assignment(b"BTXT", 0x2000, 0),
            assignment(b"ATXT", 0x2200, 2),
            weight(5, 0.25),
            assignment(b"ATXT", 0x844, 2),
            weight(9, 0.75),
            assignment(b"ATXT", 0, 2),
            weight(11, 0.125),
        ];
        land
    }

    #[test]
    fn preserved_layers_resolve_missing_texture_duplicate_slot_before_target_clearing() {
        let source = preservation_land();
        let preserved = preserved_texture_layers(&source).unwrap();
        assert_eq!(preserved.len(), 2);
        assert_eq!(preserved[0].texture_form_id, 0x2000);
        assert_eq!(preserved[1].texture_form_id, 0x844);
        assert_eq!(preserved[1].layer, 2);
        assert_eq!(preserved[1].weights.len(), 1);
        assert_eq!(preserved[1].weights[0].vertex, 9);
        assert_eq!(preserved[1].weights[0].opacity.to_bits(), 0.75f32.to_bits());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.rkyv");
        let records = HashMap::from([(source.form_id, source.clone())]);
        write_cell_cache(&records, &path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut overrides = HashMap::from([(source.form_id, copy_texture_layers(&preserved))]);
        write_cell_cache_with_preserved_layers(&records, &HashMap::new(), &overrides, &path)
            .unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "source cache preserves every byte"
        );

        let mut cleared = source;
        for (tag, bytes) in &mut cleared.subrecords {
            if tag.as_slice() == b"ATXT" && bytes[..4] == 0x844u32.to_le_bytes() {
                bytes[..4].fill(0);
            }
        }
        let records = HashMap::from([(cleared.form_id, cleared)]);
        write_cell_cache(&records, &path).unwrap();
        let ordinary =
            rkyv::from_bytes::<CellCache, Error>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(ordinary.cells[0].layers[1].texture_form_id, 0x2200);
        assert_eq!(ordinary.cells[0].layers[1].weights[0].vertex, 5);

        overrides.get_mut(&0x1234).unwrap()[1].texture_form_id = 0;
        write_cell_cache_with_preserved_layers(&records, &HashMap::new(), &overrides, &path)
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let cache = rkyv::from_bytes::<CellCache, Error>(&bytes).unwrap();
        let layer = &cache.cells[0].layers[1];
        assert_eq!(cache.cells[0].layers.len(), 2);
        assert!(!layer.is_base);
        assert_eq!(layer.texture_form_id, 0);
        assert_eq!(layer.layer, 2);
        assert_eq!(layer.weights.len(), 1);
        assert_eq!(layer.weights[0].vertex, 9);
        assert_eq!(layer.weights[0].opacity.to_bits(), 0.75f32.to_bits());
        write_cell_cache_with_preserved_layers(&records, &HashMap::new(), &overrides, &path)
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn preserved_layers_drop_native_null_assignments_and_recover_bad_weights() {
        let mut land = preservation_land();
        land.subrecords.drain(..5);
        assert!(preserved_texture_layers(&land).unwrap().is_empty());
        land.subrecords[1].1[4..8].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(preserved_texture_layers(&land).unwrap().is_empty());
        assert_eq!(malformed_texture_items(&land.subrecords), 1);
    }

    /// Invalid auxiliary structures fall back locally while usable neighboring cells publish.
    #[test]
    fn preserved_layers_invalid_auxiliary_data_falls_back_and_publishes_neighbors() {
        let land = preservation_land();
        let neighbor = record(0x9876, b"LAND", None, &[(b"VHGT", flat_test_vhgt())]);
        let records = HashMap::from([(land.form_id, land.clone()), (neighbor.form_id, neighbor)]);
        let valid = preserved_texture_layers(&land).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.rkyv");
        write_cell_cache(&records, &path).unwrap();
        let ordinary = std::fs::read(&path).unwrap();
        for malformed in 0..10 {
            let mut layers = copy_texture_layers(&valid);
            match malformed {
                0 => layers[1].weights[0].opacity = f32::NAN,
                1 => layers[1].quadrant = 4,
                2 => layers[1].weights[0].vertex = 289,
                3 => layers.insert(0, copy_texture_layers(&layers[..1]).remove(0)),
                4 => layers.push(copy_texture_layers(&layers[1..]).remove(0)),
                5 => layers[1].weights.push(TerrainWeight {
                    vertex: 9,
                    opacity: 0.5,
                }),
                6 => {
                    layers.remove(0);
                }
                7 => layers[0].layer = 3,
                8 => layers[1].weights[0].opacity = 1.25,
                9 => layers.reverse(),
                _ => unreachable!(),
            }
            assert!(validate_preserved_layers(&layers).is_err());
            let overrides = HashMap::from([(land.form_id, layers)]);
            assert_eq!(
                write_cell_cache_with_preserved_layers(
                    &records,
                    &HashMap::new(),
                    &overrides,
                    &path
                )
                .unwrap(),
                2,
                "invalid auxiliary case {malformed} must retain both cells"
            );
            assert_eq!(
                std::fs::read(&path).unwrap(),
                ordinary,
                "auxiliary case {malformed}"
            );
        }
    }

    /// Distinct authored channels reveal selection of a complete LAND rather than a mixture.
    fn selection_land(form_id: u32, load_order: u32, offset: f32, marker: u8) -> RawRecord {
        let mut heightmap = offset.to_le_bytes().to_vec();
        heightmap.extend(vec![0; 33 * 33 + 3]);
        let mut land = record(
            form_id,
            b"LAND",
            None,
            &[
                (b"VNML", vec![marker; 33 * 33 * 3]),
                (b"VHGT", heightmap),
                (b"VCLR", vec![marker + 1; 33 * 33 * 3]),
            ],
        );
        land.cell_form_id = Some(0x7654);
        land.load_order = load_order;
        land
    }

    /// Old hash iteration necessarily loses the first candidate despite its later priority.
    #[test]
    fn same_parent_land_uses_winning_load_order_instead_of_hash_iteration() {
        let mut records = HashMap::from([
            (0x0200_8011, selection_land(0x0200_8011, 0, 3.0, 7)),
            (0xFE00_1821, selection_land(0xFE00_1821, 0, 11.0, 19)),
        ]);
        let first = records.values().next().unwrap().form_id;
        for land in records.values_mut() {
            land.load_order = if land.form_id == first { 17 } else { 5 };
        }
        let (expected_height, expected_marker) = if first == 0x0200_8011 {
            (24.0, 7u8)
        } else {
            (88.0, 19u8)
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.rkyv");
        assert_eq!(write_cell_cache(&records, &path).unwrap(), 1);
        let cache = rkyv::from_bytes::<CellCache, Error>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(cache.cells[0].heights, vec![expected_height; 33 * 33]);
        assert_eq!(
            cache.cells[0].normals,
            vec![expected_marker as i8; 33 * 33 * 3]
        );
        assert_eq!(
            cache.cells[0].vertex_colors,
            vec![expected_marker + 1; 33 * 33 * 3]
        );
    }

    #[test]
    fn malformed_losing_land_does_not_block_selected_terrain_or_neighbors() {
        let losing = selection_land(0x800, 1, f32::NAN, 7);
        let selected = selection_land(0x801, 2, 11.0, 19);
        let mut neighbor = selection_land(0x802, 1, 3.0, 7);
        neighbor.cell_form_id = Some(0x9876);
        let records = HashMap::from([
            (losing.form_id, losing),
            (selected.form_id, selected),
            (neighbor.form_id, neighbor),
        ]);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.rkyv");
        assert_eq!(write_cell_cache(&records, &path).unwrap(), 2);
        let cache = rkyv::from_bytes::<CellCache, Error>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(cache.cells[0].cell_id, 0x7654);
        assert_eq!(cache.cells[0].heights, vec![88.0; 33 * 33]);
        assert_eq!(cache.cells[1].cell_id, 0x9876);
        assert_eq!(cache.cells[1].heights, vec![24.0; 33 * 33]);
    }

    /// Physical order wins a same-plugin tie even when the later record has a smaller ID.
    #[test]
    fn same_parent_land_uses_native_offset_before_form_id() {
        let earlier = 0xFE00_1821;
        let later = 0x0200_8011;
        let source_offsets = HashMap::from([(earlier, 100), (later, 900)]);
        let directory = tempfile::tempdir().unwrap();
        let mut expected_bytes = None;
        for reverse in [false, true].into_iter().cycle().take(32) {
            let lands = [
                selection_land(earlier, 17, 3.0, 7),
                selection_land(later, 17, 11.0, 19),
            ];
            let mut records = HashMap::new();
            for index in if reverse { [1, 0] } else { [0, 1] } {
                let land = &lands[index];
                records.insert(land.form_id, land.clone());
            }
            let path = directory.path().join("cache.rkyv");
            assert_eq!(
                write_cell_cache_with_source_order(&records, &source_offsets, &path).unwrap(),
                1
            );
            let bytes = std::fs::read(&path).unwrap();
            let cache = rkyv::from_bytes::<CellCache, Error>(&bytes).unwrap();
            assert_eq!(cache.cells[0].heights, vec![88.0; 33 * 33]);
            assert_eq!(cache.cells[0].normals, vec![19; 33 * 33 * 3]);
            assert_eq!(cache.cells[0].vertex_colors, vec![20; 33 * 33 * 3]);
            if let Some(expected) = &expected_bytes {
                assert_eq!(&bytes, expected);
            } else {
                expected_bytes = Some(bytes);
            }
        }
    }

    /// Full/light ID magnitudes and physical offsets cannot override winning plugin priority.
    #[test]
    fn same_parent_land_priority_precedes_offset_and_light_identity() {
        let light = 0xFE00_1821;
        let full = 0x0200_8011;
        let source_offsets = HashMap::from([(light, 90_000), (full, 100)]);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.rkyv");
        for light_later in [false, true] {
            let records = HashMap::from([
                (
                    light,
                    selection_land(light, if light_later { 17 } else { 5 }, 3.0, 7),
                ),
                (
                    full,
                    selection_land(full, if light_later { 5 } else { 17 }, 11.0, 19),
                ),
            ]);
            write_cell_cache_with_source_order(&records, &source_offsets, &path).unwrap();
            let cache =
                rkyv::from_bytes::<CellCache, Error>(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                cache.cells[0].heights,
                vec![if light_later { 24.0 } else { 88.0 }; 33 * 33]
            );
        }
    }

    /// A tombstone carries no terrain and cannot displace a usable same-parent candidate.
    #[test]
    fn same_parent_land_ignores_deleted_candidates() {
        let live = selection_land(0x0200_8011, 5, 3.0, 7);
        let mut deleted = selection_land(0xFE00_1821, 17, f32::NAN, 19);
        deleted.flags = 0x20;
        let records = HashMap::from([(live.form_id, live), (deleted.form_id, deleted)]);
        let source_offsets = HashMap::from([(0x0200_8011, 100), (0xFE00_1821, 900)]);
        assert_eq!(
            land_winners_by_cell(&records, &source_offsets),
            HashMap::from([(0x7654, 0x0200_8011)])
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.rkyv");
        write_cell_cache_with_source_order(&records, &source_offsets, &path).unwrap();
        let cache = rkyv::from_bytes::<CellCache, Error>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(cache.cells[0].heights, vec![24.0; 33 * 33]);
    }

    /// Validate an explicitly supplied local plugin set without publishing into its asset pack.
    #[test]
    #[ignore = "requires explicit MUDCRAB_GRASS_DATA and MUDCRAB_GRASS_PLUGINS paths"]
    fn local_load_order_terrain_cache_passes_validation() {
        let data = std::path::PathBuf::from(std::env::var_os("MUDCRAB_GRASS_DATA").unwrap());
        let list = std::path::PathBuf::from(std::env::var_os("MUDCRAB_GRASS_PLUGINS").unwrap());
        let paths = crate::esm::read_plugins_txt(&list, &data).unwrap();
        let records = crate::esm::EsmParser::merge_plugins(&paths).unwrap();
        let output = tempfile::tempdir().unwrap();
        let count = write_cell_cache(&records, &output.path().join("cell_cache.rkyv")).unwrap();
        assert!(count > 0);
        eprintln!(
            "Validated {count} terrain cells from {} plugins",
            paths.len()
        );
    }

    #[test]
    fn decodes_vhgt_deltas_into_absolute_heights() {
        let count = usize::from(LAND_SIDE) * usize::from(LAND_SIDE);
        let mut bytes = 2.0f32.to_le_bytes().to_vec();
        bytes.extend(std::iter::repeat_n(1, count));
        let heights = decode_vhgt(&bytes);
        assert_eq!(heights.len(), count);
        assert_eq!(heights[0], 24.0);
        assert_eq!(heights[1], 32.0);
        assert_eq!(heights[usize::from(LAND_SIDE)], 32.0);
    }

    /// A LAND without VHGT has no heights: none are invented, and the cache omits the cell.
    #[test]
    fn omits_the_cell_when_land_has_no_vhgt() {
        assert!(decode_vhgt(&[]).is_empty(), "no zero-filled heights");
        let land = record(0x1234, b"LAND", None, &[(b"VNML", vec![1; 33 * 33 * 3])]);
        assert!(!land_has_heights(&SubrecordView::new(&land.subrecords)));
        let error = validate_inhouse_land(&land).unwrap_err().to_string();
        assert_eq!(error, LAND_WITHOUT_HEIGHTS);
        let empty = record(0x1234, b"LAND", None, &[(b"VHGT", Vec::new())]);
        assert!(!land_has_heights(&SubrecordView::new(&empty.subrecords)));
        // A present but empty VHGT is its own failure, not the absent-field omission.
        let error = validate_inhouse_land(&empty).unwrap_err().to_string();
        assert_eq!(error, LAND_EMPTY_HEIGHTS);
        assert!(!error.contains(LAND_WITHOUT_HEIGHTS));
    }

    /// Reconstructed normals come from authored heights only (retail zero-vector rule unverified).
    #[test]
    fn reconstructs_normals_from_authored_heights_only() {
        let heights = vec![0.0; usize::from(LAND_SIDE).pow(2)];
        let normals = decode_normals(&[], &heights);
        assert_eq!(normals.len(), heights.len() * 3);
        assert!(
            normals
                .as_chunks::<3>()
                .0
                .iter()
                .all(|normal| normal == &[0, 0, 127])
        );
        assert!(
            decode_normals(&[], &[]).is_empty(),
            "no heights, no normals"
        );
    }

    #[test]
    fn rejects_truncated_land_geometry_payloads() {
        let heights = vec![0.0; usize::from(LAND_SIDE).pow(2)];
        assert!(decode_vhgt(&[0; 16]).is_empty());
        assert!(decode_normals(&[0; 16], &heights).is_empty());
    }

    /// Reconstructed border normals must match the plane, while authored samples stay untouched.
    #[test]
    fn generated_normals_preserve_planar_slopes_at_edges_and_corners() {
        for (dx, dy) in [(64.0, 0.0), (0.0, -32.0), (64.0, -32.0)] {
            let heights: Vec<_> = (0..33)
                .flat_map(|y| (0..33).map(move |x| x as f32 * dx + y as f32 * dy))
                .collect();
            let normals = decode_normals(&[], &heights);
            let interior = &normals[(16 * 33 + 16) * 3..(16 * 33 + 16) * 3 + 3];
            assert!(
                normals
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .all(|normal| normal == interior)
            );
            assert!(interior[2] > 0);
            // Authored VNML must not be regenerated or normalized.
            let authored = vec![42; 33 * 33 * 3];
            assert_eq!(decode_normals(&authored, &heights), vec![42i8; 33 * 33 * 3]);
        }
    }

    /// Invalid geometry must fail before any bytes of a previous valid cache are replaced.
    #[test]
    fn invalid_land_fails_before_replacing_an_existing_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell_cache.rkyv");
        let valid = record(0x1234, b"LAND", None, &[(b"VHGT", flat_test_vhgt())]);
        let mut records = HashMap::from([(valid.form_id, valid)]);
        write_cell_cache(&records, &path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut bad_fields = Vec::new();
        for offset in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX] {
            let mut height = offset.to_le_bytes().to_vec();
            height.extend(vec![0; 33 * 33]);
            bad_fields.push((b"VHGT", height));
        }
        bad_fields.push((b"VNML", vec![127; 33 * 33 * 3 - 1]));
        for (tag, bytes) in bad_fields {
            let expected = if tag == b"VNML" {
                "incomplete VNML"
            } else if f32::from_le_bytes(bytes[..4].try_into().unwrap()).is_finite() {
                "out of range"
            } else {
                "non-finite"
            };
            let mut fields = vec![(tag.to_vec(), bytes)];
            if tag != b"VHGT" {
                fields.push((b"VHGT".to_vec(), flat_test_vhgt()));
            }
            records.get_mut(&0x1234).unwrap().subrecords = fields;
            let error = write_cell_cache(&records, &path).unwrap_err().to_string();
            assert!(error.contains("00001234"), "{error}");
            assert!(error.contains(expected), "{error}");
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    /// Assigned overlay indices are unique within a quadrant, not across the entire cell.
    #[test]
    fn overlay_indices_are_unique_within_each_quadrant() {
        let overlay = |texture: u32, quadrant: u8| {
            let mut bytes = texture.to_le_bytes().to_vec();
            bytes.extend([quadrant, 0, 2, 0]);
            (b"ATXT".to_vec(), bytes)
        };
        let (layers, dropped) = extract_texture_layers(&[overlay(1, 0), overlay(2, 0)]).unwrap();
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].texture_form_id, 2);
        assert_eq!(
            dropped,
            [DroppedLayer {
                quadrant: 0,
                layer: 2,
                texture_form_id: 1,
            }]
        );
        for subrecords in [
            [overlay(1, 0), overlay(1, 1)],
            [overlay(0, 0), overlay(1, 0)],
        ] {
            let (_, dropped) = extract_texture_layers(&subrecords).unwrap();
            assert!(dropped.is_empty());
        }
        let (_, dropped) =
            extract_texture_layers(&[overlay(1, 0), overlay(2, 1), overlay(3, 1), overlay(4, 0)])
                .unwrap();
        assert_eq!(
            dropped,
            [
                DroppedLayer {
                    quadrant: 1,
                    layer: 2,
                    texture_form_id: 2,
                },
                DroppedLayer {
                    quadrant: 0,
                    layer: 2,
                    texture_form_id: 1,
                },
            ]
        );
    }

    /// Publication retains the later record's texture and weights regardless of FormID order.
    #[test]
    fn duplicate_overlay_slots_publish_the_later_entry_deterministically() {
        let overlay = |texture: u32, quadrant: u8| {
            let mut bytes = texture.to_le_bytes().to_vec();
            bytes.extend([quadrant, 0, 2, 0]);
            (b"ATXT".to_vec(), bytes)
        };
        let weight = |vertex: u16, opacity: f32| {
            let mut bytes = vertex.to_le_bytes().to_vec();
            bytes.extend([0, 0]);
            bytes.extend(opacity.to_le_bytes());
            (b"VTXT".to_vec(), bytes)
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell_cache.rkyv");
        for textures in [[1, 2, 3], [3, 2, 1], [1, 1, 1]] {
            let mut land = record(0x1234, b"LAND", None, &[(b"VHGT", flat_test_vhgt())]);
            land.cell_form_id = Some(0x5678);
            land.subrecords = vec![
                (b"VHGT".to_vec(), flat_test_vhgt()),
                overlay(textures[0], 0),
                weight(5, 0.25),
                overlay(textures[1], 0),
                weight(6, 0.5),
                overlay(textures[2], 0),
                weight(7, 0.75),
                overlay(0, 0), // A later null assignment must not replace a real texture.
                overlay(4, 1), // The same slot in another quadrant is independent.
            ];
            let (_, dropped) = extract_texture_layers(&land.subrecords).unwrap();
            assert_eq!(
                dropped,
                [
                    DroppedLayer {
                        quadrant: 0,
                        layer: 2,
                        texture_form_id: textures[1],
                    },
                    DroppedLayer {
                        quadrant: 0,
                        layer: 2,
                        texture_form_id: textures[0],
                    },
                ]
            );
            let records = HashMap::from([(land.form_id, land)]);
            assert_eq!(write_cell_cache(&records, &path).unwrap(), 1);
            let original = std::fs::read(&path).unwrap();
            {
                let mmap = validate_cell_cache(&path).unwrap();
                let cache = rkyv::access::<shared::ArchivedCellCache, Error>(&mmap).unwrap();
                assert_eq!(cache.cells[0].cell_id, 0x5678);
                let layers = &cache.cells[0].layers;
                assert_eq!(layers.len(), 4, "two implicit bases and two overlays");
                let kept = &layers[1];
                assert!(!kept.is_base);
                assert_eq!(kept.quadrant, 0);
                assert_eq!(kept.layer, 2);
                assert_eq!(kept.texture_form_id, textures[2]);
                assert_eq!(kept.weights.len(), 1);
                assert_eq!(kept.weights[0].vertex, 7);
                assert_eq!(kept.weights[0].opacity, 0.75);
                assert_eq!(layers[3].texture_form_id, 4);
                assert_eq!(layers[3].quadrant, 1);
            }
            write_cell_cache(&records, &path).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    /// Repeated vertices on a losing overlay follow source precedence without rejecting LAND.
    #[test]
    fn discarded_duplicate_overlay_payloads_follow_source_precedence() {
        let overlay = (b"ATXT".to_vec(), vec![1, 0, 0, 0, 0, 0, 2, 0]);
        let weight = [0u8; 8];
        let (layers, dropped) = extract_texture_layers(&[
            overlay.clone(),
            (b"VTXT".to_vec(), [weight, weight].concat()),
            overlay,
        ])
        .unwrap();
        assert_eq!(layers.len(), 1);
        assert!(
            layers[0].weights.is_empty(),
            "the later overlay replaces the earlier one"
        );
        assert_eq!(dropped.len(), 1);
    }

    /// NULL overlays retain their separate normalization while repeated weights use last-write precedence.
    #[test]
    fn null_overlay_indices_are_ignored_when_publishing_the_cache() {
        let overlay = |texture: u32| {
            let mut bytes = texture.to_le_bytes().to_vec();
            bytes.extend([0, 0, 2, 0]);
            (b"ATXT".to_vec(), bytes)
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell_cache.rkyv");
        for textures in [[0, 1, 0], [1, 0, 0], [0, 0, 1]] {
            let mut land = record(0x1234, b"LAND", None, &[(b"VHGT", flat_test_vhgt())]);
            land.subrecords = std::iter::once((b"VHGT".to_vec(), flat_test_vhgt()))
                .chain(textures.into_iter().map(overlay))
                .collect();
            write_cell_cache(&HashMap::from([(land.form_id, land)]), &path).unwrap();
            let mmap = validate_cell_cache(&path).unwrap();
            let cache = rkyv::access::<shared::ArchivedCellCache, Error>(&mmap).unwrap();
            let layers = &cache.cells[0].layers;
            assert_eq!(layers.len(), 2, "implicit base plus the assigned overlay");
            assert!(layers[0].is_base);
            assert_eq!(layers[0].texture_form_id, 0);
            assert!(!layers[1].is_base);
            assert_eq!(layers[1].texture_form_id, 1);
            assert_eq!(layers[1].layer, 2);
        }
        // Truncated tails drop locally; repeated authored vertices keep the final value.
        let mut recovered = record(0x1234, b"LAND", None, &[(b"VHGT", flat_test_vhgt())]);
        recovered.subrecords = vec![
            (b"VHGT".to_vec(), flat_test_vhgt()),
            overlay(0),
            (b"VTXT".to_vec(), vec![0; 7]),
        ];
        write_cell_cache(&HashMap::from([(recovered.form_id, recovered)]), &path).unwrap();
        let mut land = record(0x1234, b"LAND", None, &[(b"VHGT", flat_test_vhgt())]);
        land.subrecords = vec![
            (b"VHGT".to_vec(), flat_test_vhgt()),
            overlay(0),
            (b"VTXT".to_vec(), vec![0; 16]),
        ];
        write_cell_cache(&HashMap::from([(land.form_id, land)]), &path).unwrap();
    }

    /// Repair individual invalid normals without overwriting neighboring authored values.
    #[test]
    fn zero_authored_normals_are_repaired_without_changing_valid_neighbors() {
        let heights = vec![0.0; 33 * 33];
        let mut authored = vec![42; 33 * 33 * 3];
        authored[300..303].fill(0);
        let repaired = decode_normals(&authored, &heights);
        assert_eq!(&repaired[300..303], &[0, 0, 127]);
        for (index, &normal) in repaired.iter().enumerate() {
            if !(300..303).contains(&index) {
                assert_eq!(normal, 42);
            }
        }
        let output = tempfile::tempdir().unwrap();
        let land = record(
            0x1234,
            b"LAND",
            None,
            &[(b"VHGT", flat_test_vhgt()), (b"VNML", authored)],
        );
        assert_eq!(
            write_cell_cache(
                &HashMap::from([(land.form_id, land)]),
                &output.path().join("cache.rkyv")
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn land_winner_cache_and_database_use_plugin_priority() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell_cache.rkyv");
        // Deliberately invert FormID and plugin priority.
        let mut earlier = record(
            0x222222,
            b"LAND",
            None,
            &[(b"VHGT", {
                let mut bytes = 1.0f32.to_le_bytes().to_vec();
                bytes.extend(vec![0; 33 * 33 + 3]);
                bytes
            })],
        );
        earlier.cell_form_id = Some(0x18df);
        let mut later = earlier.clone();
        later.form_id = 0x28df;
        later.load_order = 2;
        later.subrecords[0].1[..4].copy_from_slice(&9.0f32.to_le_bytes());
        let mut proof = None;
        for reverse in [false, true] {
            for _ in 0..16 {
                let mut records = HashMap::new();
                let pair = if reverse {
                    [&later, &earlier]
                } else {
                    [&earlier, &later]
                };
                for record in pair {
                    records.insert(record.form_id, record.clone());
                }
                write_cell_cache(&records, &path).unwrap();
                let bytes = std::fs::read(&path).unwrap();
                if let Some(expected) = &proof {
                    assert_eq!(&bytes, expected);
                } else {
                    proof = Some(bytes);
                }
                let mmap = validate_cell_cache(&path).unwrap();
                let cache = rkyv::access::<shared::ArchivedCellCache, Error>(&mmap).unwrap();
                assert_eq!(f32::from(cache.cells[0].heights[0]), 72.0);
                let conn = rusqlite::Connection::open_in_memory().unwrap();
                super::super::exporter::create_tables(&conn).unwrap();
                super::super::exporter::export_to_db(&conn, &records).unwrap();
                let heightmap: Vec<u8> = conn
                    .query_row(
                        "SELECT heightmap FROM land WHERE cell_id=?1",
                        [0x18df],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(decode_vhgt(&heightmap)[0], 72.0);
                assert_eq!(
                    conn.query_row(
                        "SELECT COUNT(*) FROM records WHERE record_type='LAND'",
                        [],
                        |row| row.get::<_, i64>(0)
                    )
                    .unwrap(),
                    2
                );
            }
        }
    }

    #[test]
    fn land_winner_priority_ties_preserve_unrelated_cells_and_raw_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell_cache.rkyv");
        let mut heightmap = 1.0f32.to_le_bytes().to_vec();
        heightmap.extend(vec![0; 33 * 33 + 3]);
        let mut a = record(1, b"LAND", None, &[(b"VHGT", heightmap)]);
        a.cell_form_id = Some(100);
        let mut b = a.clone();
        b.form_id = 2;
        b.subrecords[0].1[..4].copy_from_slice(&2.0f32.to_le_bytes());
        let mut unrelated = a.clone();
        unrelated.form_id = 3;
        unrelated.cell_form_id = Some(200);
        unrelated.subrecords[0].1[..4].copy_from_slice(&9.0f32.to_le_bytes());
        let mut proof = None;
        for reverse in [false, true] {
            for _ in 0..8 {
                let mut inputs = vec![a.clone(), b.clone(), unrelated.clone()];
                if reverse {
                    inputs.reverse();
                }
                let records = inputs.into_iter().map(|r| (r.form_id, r)).collect();
                assert_eq!(write_cell_cache(&records, &path).unwrap(), 2);
                let bytes = std::fs::read(&path).unwrap();
                if let Some(expected) = &proof {
                    assert_eq!(&bytes, expected);
                } else {
                    proof = Some(bytes);
                }
                let mmap = validate_cell_cache(&path).unwrap();
                let cache = rkyv::access::<shared::ArchivedCellCache, Error>(&mmap).unwrap();
                assert_eq!(f32::from(cache.cells[0].heights[0]), 16.0);
                assert_eq!(f32::from(cache.cells[1].heights[0]), 72.0);
                let conn = rusqlite::Connection::open_in_memory().unwrap();
                super::super::exporter::create_tables(&conn).unwrap();
                super::super::exporter::export_to_db(&conn, &records).unwrap();
                for (cell, expected) in [(100, 16.0), (200, 72.0)] {
                    let bytes: Vec<u8> = conn
                        .query_row(
                            "SELECT heightmap FROM land WHERE cell_id=?1",
                            [cell],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert_eq!(decode_vhgt(&bytes)[0], expected);
                }
                assert_eq!(
                    conn.query_row(
                        "SELECT COUNT(*) FROM records WHERE record_type='LAND'",
                        [],
                        |row| row.get::<_, i64>(0)
                    )
                    .unwrap(),
                    3
                );
            }
        }
    }

    /// A cell with a LAND in each of two plugins keeps the later plugin's LAND, and the dropped
    /// one is named: this is the vanilla Dawnguard case (Tamriel cells 0018DF, 0018FD).
    #[test]
    fn the_later_plugins_land_wins_and_the_dropped_one_is_reported() {
        let skyrim = land(0x1000, 0x2000, 0, 0.0);
        let dawnguard = land(0x1000, 0x2100, 1, 1.0);
        let records = HashMap::from([(skyrim.form_id, skyrim), (dawnguard.form_id, dawnguard)]);
        let (chosen, warnings) = merged_terrain_lands(&records, &HashMap::new()).unwrap();
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[&0x1000], 0x2100);
        assert_eq!(warnings.len(), 1);
        let warning = &warnings[0];
        assert!(warning.contains("cell 00001000"), "{warning}");
        assert!(
            warning.contains("LAND 00002100 from load-order slot 1"),
            "{warning}"
        );
        assert!(
            warning.contains("dropped LAND 00002000 from load-order slot 0"),
            "{warning}"
        );

        // The cell cache holds the later plugin's terrain, not the earlier one's.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell_cache.rkyv");
        write_cell_cache(&records, &path).unwrap();
        let mmap = validate_cell_cache(&path).unwrap();
        let cache = rkyv::access::<shared::ArchivedCellCache, Error>(&mmap).unwrap();
        assert_eq!(cache.cells.len(), 1);
        assert!(
            cache.cells[0].heights.iter().all(|height| *height == 8.0),
            "the chosen LAND's VHGT offset of 1.0 decodes to heights of 8.0"
        );
    }

    /// Swapping the two plugins' load-order slots swaps the choice and the cache with it: the
    /// answer depends on the load order alone, not on the FormIDs.
    #[test]
    fn swapping_the_load_order_swaps_the_land_choice() {
        let skyrim = land(0x1000, 0x2000, 1, 0.0);
        let dawnguard = land(0x1000, 0x2100, 0, 1.0);
        let records = HashMap::from([(skyrim.form_id, skyrim), (dawnguard.form_id, dawnguard)]);
        let (chosen, warnings) = merged_terrain_lands(&records, &HashMap::new()).unwrap();
        assert_eq!(chosen[&0x1000], 0x2000);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("LAND 00002000 from load-order slot 1")
                && warnings[0].contains("dropped LAND 00002100 from load-order slot 0"),
            "{}",
            warnings[0]
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell_cache.rkyv");
        write_cell_cache(&records, &path).unwrap();
        let mmap = validate_cell_cache(&path).unwrap();
        let cache = rkyv::access::<shared::ArchivedCellCache, Error>(&mmap).unwrap();
        assert!(
            cache.cells[0].heights.iter().all(|height| *height == 0.0),
            "the swapped load order keeps the other LAND's flat terrain"
        );
    }

    /// A deleted LAND is not a candidate: the remaining one wins with no warning, and a cell
    /// whose only LAND is deleted holds no terrain at all.
    #[test]
    fn a_deleted_land_is_ignored() {
        let mut deleted = land(0x1000, 0x2000, 1, 1.0);
        deleted.flags = 0x0000_0020;
        let kept = land(0x1000, 0x2100, 0, 0.0);
        let records = HashMap::from([(deleted.form_id, deleted.clone()), (kept.form_id, kept)]);
        let (chosen, warnings) = merged_terrain_lands(&records, &HashMap::new()).unwrap();
        assert_eq!(chosen[&0x1000], 0x2100);
        assert!(warnings.is_empty());

        let records = HashMap::from([(deleted.form_id, deleted)]);
        let (chosen, warnings) = merged_terrain_lands(&records, &HashMap::new()).unwrap();
        assert!(chosen.is_empty());
        assert!(warnings.is_empty());
    }

    /// Two distinct LANDs for one cell from the same load-order slot are an error when merged
    /// terrain is built and the records carry no native positions: the game's order for that case
    /// is not established, so nothing is picked, not even silently by FormID. With native
    /// positions for both, the later physical record wins as it does in the cell cache.
    #[test]
    fn two_lands_from_one_load_order_slot_are_an_error_without_native_positions() {
        let first = land(0x1000, 0x2000, 1, 0.0);
        let second = land(0x1000, 0x2100, 1, 1.0);
        let records = HashMap::from([(first.form_id, first), (second.form_id, second)]);
        let error = merged_terrain_lands(&records, &HashMap::new())
            .unwrap_err()
            .to_string();
        assert!(error.contains("cell 00001000"), "{error}");
        assert!(error.contains("00002000"), "{error}");
        assert!(error.contains("00002100"), "{error}");
        assert!(error.contains("slot 1"), "{error}");

        let positions = HashMap::from([(0x2000u32, 10u64), (0x2100u32, 20u64)]);
        let (chosen, warnings) = merged_terrain_lands(&records, &positions).unwrap();
        assert_eq!(chosen[&0x1000], 0x2100);
        assert_eq!(warnings.len(), 1);

        // The cell cache never refused the cell: it still writes the highest-ordered choice.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell_cache.rkyv");
        assert!(write_cell_cache(&records, &path).is_ok());
    }

    /// Three LANDs in one cell name every dropped LAND in FormID order, whatever order the records
    /// were collected in, and the winner is the same. The warnings are compared as a whole, not
    /// by containment, so a reordering would fail the test.
    #[test]
    fn dropped_lands_are_reported_in_formid_order_whatever_the_insertion_order() {
        let first = land(0x1000, 0x2300, 0, 0.0);
        let second = land(0x1000, 0x2100, 1, 1.0);
        let third = land(0x1000, 0x2200, 2, 2.0);
        let forward = HashMap::from([
            (first.form_id, first.clone()),
            (second.form_id, second.clone()),
            (third.form_id, third.clone()),
        ]);
        let reverse = HashMap::from([
            (third.form_id, third),
            (second.form_id, second),
            (first.form_id, first),
        ]);
        let (winners, warnings) = merged_terrain_lands(&forward, &HashMap::new()).unwrap();
        let (reversed_winners, reversed_warnings) =
            merged_terrain_lands(&reverse, &HashMap::new()).unwrap();
        assert_eq!(winners, reversed_winners);
        assert_eq!(winners[&0x1000], 0x2200, "the highest load-order slot wins");
        assert_eq!(warnings.len(), 2);
        assert_eq!(warnings, reversed_warnings);
        assert!(
            warnings[0].contains("dropped LAND 00002100")
                && warnings[1].contains("dropped LAND 00002300"),
            "{warnings:?}"
        );
    }

    /// A cell with one LAND keeps it and says nothing: the rule changes only multi-LAND cells.
    #[test]
    fn a_cell_with_one_land_is_unchanged() {
        let only = land(0x1000, 0x2000, 3, 0.5);
        let records = HashMap::from([(only.form_id, only)]);
        let (chosen, warnings) = merged_terrain_lands(&records, &HashMap::new()).unwrap();
        assert_eq!(chosen[&0x1000], 0x2000);
        assert!(warnings.is_empty());
    }

    fn record(
        form_id: u32,
        record_type: &[u8; 4],
        worldspace: Option<u32>,
        subrecords: &[(&[u8; 4], Vec<u8>)],
    ) -> RawRecord {
        RawRecord {
            form_id,
            record_type: *record_type,
            flags: 0,
            subrecords: subrecords
                .iter()
                .map(|(tag, bytes)| (tag.to_vec(), bytes.clone()))
                .collect(),
            cell_form_id: None,
            worldspace_form_id: worldspace,
            load_order: 0,
        }
    }

    /// A LAND of one cell, from load-order slot `slot`, flat except for a VHGT offset that
    /// discriminates which LAND a cache or mesh was built from.
    fn land(cell_id: u32, form_id: u32, slot: u32, offset: f32) -> RawRecord {
        let count = usize::from(LAND_SIDE) * usize::from(LAND_SIDE);
        let mut vhgt = offset.to_le_bytes().to_vec();
        vhgt.extend(vec![0; count]);
        let mut land = record(form_id, b"LAND", None, &[(b"VHGT", vhgt)]);
        land.cell_form_id = Some(cell_id);
        land.load_order = slot;
        land
    }

    fn floats(values: &[f32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }

    #[test]
    fn exterior_cells_without_their_own_water_height_take_the_worldspace_default() {
        let tamriel = record(
            0x3C,
            b"WRLD",
            None,
            &[
                (b"DNAM", floats(&[-27000.0, -14000.0])),
                // An arbitrary water type id, not retail data (Tamriel's real NAM2 is 0x18).
                (b"NAM2", 0x0001_8F2Cu32.to_le_bytes().to_vec()),
            ],
        );
        let no_water_world = record(
            0x0001_1111,
            b"WRLD",
            None,
            &[(b"DNAM", floats(&[0.0, 9_999_999.0]))],
        );
        // Morthal's marsh: FLT_MAX ("use the default") with its own water type.
        let marsh = record(
            0x937C,
            b"CELL",
            Some(0x3C),
            &[
                (b"XCLW", f32::MAX.to_le_bytes().to_vec()),
                (b"XCWT", 0x0010_5CC3u32.to_le_bytes().to_vec()),
            ],
        );
        // No XCLW at all, no XCWT: the default height and the worldspace's water type.
        let sea = record(0x9000, b"CELL", Some(0x3C), &[]);
        // Riverwood's river states its own height.
        let river = record(
            0x9712,
            b"CELL",
            Some(0x3C),
            &[(b"XCLW", (-250.0f32).to_le_bytes().to_vec())],
        );
        // -FLT_MAX is <= -2^31: kept as a clamped below-world height, not worldspace default.
        let abyss = record(
            0x9800,
            b"CELL",
            Some(0x3C),
            &[(b"XCLW", (-f32::MAX).to_le_bytes().to_vec())],
        );
        let cave = record(0x2222, b"CELL", Some(0x0001_1111), &[]);
        let interior = record(0x3333, b"CELL", None, &[]);
        let records: HashMap<u32, RawRecord> = [
            tamriel,
            no_water_world,
            marsh,
            sea,
            river,
            abyss,
            cave,
            interior,
        ]
        .into_iter()
        .map(|record| (record.form_id, record))
        .collect();

        let water = water_by_cell(&records);
        assert_eq!(water[&0x937C], (Some(-14000.0), Some(0x0010_5CC3)));
        assert_eq!(water[&0x9000], (Some(-14000.0), Some(0x0001_8F2C)));
        assert_eq!(water[&0x9712], (Some(-250.0), Some(0x0001_8F2C)));
        assert_eq!(water[&0x9800], (Some(-2_147_483_648.0), Some(0x0001_8F2C)));
        assert_eq!(
            water[&0x2222],
            (None, None),
            "a 'no water' marker default is not a height"
        );
        assert_eq!(water[&0x3333], (None, None));
    }

    #[test]
    fn child_worldspaces_inherit_dnam_height_on_pnam_1_and_nam2_water_on_pnam_8() {
        let parent = record(
            0x3C,
            b"WRLD",
            None,
            &[
                (b"DNAM", floats(&[-27000.0, -14000.0])),
                (b"NAM2", 0x18u32.to_le_bytes().to_vec()),
            ],
        );
        // Inherits both land (0x1) and water (0x8), e.g. WindhelmWorld/WhiterunWorld.
        let inherit_both = record(
            0x100,
            b"WRLD",
            None,
            &[
                (b"WNAM", 0x3Cu32.to_le_bytes().to_vec()),
                (b"PNAM", 0x007Fu16.to_le_bytes().to_vec()),
                (b"DNAM", floats(&[0.0, 500.0])),
                (b"NAM2", 0x99u32.to_le_bytes().to_vec()),
            ],
        );
        // Inherits land/default water height (0x1) while keeping its own water type (0x8 clear).
        let inherit_land_only = record(
            0x101,
            b"WRLD",
            None,
            &[
                (b"WNAM", 0x3Cu32.to_le_bytes().to_vec()),
                (b"PNAM", 0x0077u16.to_le_bytes().to_vec()),
                (b"NAM2", 0x77u32.to_le_bytes().to_vec()),
            ],
        );
        // Keeps its own DNAM height (0x1 clear) while inheriting NAM2 water type (0x8 set).
        let inherit_water_only = record(
            0x102,
            b"WRLD",
            None,
            &[
                (b"WNAM", 0x3Cu32.to_le_bytes().to_vec()),
                (b"PNAM", 0x000Cu16.to_le_bytes().to_vec()),
                (b"DNAM", floats(&[1024.0, 0.0])),
            ],
        );
        // Multi-hop grandchild via inherit_both.
        let grandchild = record(
            0x103,
            b"WRLD",
            None,
            &[
                (b"WNAM", 0x100u32.to_le_bytes().to_vec()),
                (b"PNAM", 0x0009u16.to_le_bytes().to_vec()),
            ],
        );
        // Cycle and missing parent safely produce None.
        let cycle = record(
            0x104,
            b"WRLD",
            None,
            &[
                (b"WNAM", 0x104u32.to_le_bytes().to_vec()),
                (b"PNAM", 0x0009u16.to_le_bytes().to_vec()),
                (b"DNAM", floats(&[0.0, 123.0])),
                (b"NAM2", 0x55u32.to_le_bytes().to_vec()),
            ],
        );
        let missing = record(
            0x105,
            b"WRLD",
            None,
            &[
                (b"WNAM", 0x999u32.to_le_bytes().to_vec()),
                (b"PNAM", 0x0009u16.to_le_bytes().to_vec()),
                (b"DNAM", floats(&[0.0, 123.0])),
                (b"NAM2", 0x55u32.to_le_bytes().to_vec()),
            ],
        );
        let cells = [
            record(0x200, b"CELL", Some(0x100), &[]),
            record(0x201, b"CELL", Some(0x101), &[]),
            record(0x202, b"CELL", Some(0x102), &[]),
            record(0x203, b"CELL", Some(0x103), &[]),
            record(0x204, b"CELL", Some(0x104), &[]),
            record(0x205, b"CELL", Some(0x105), &[]),
        ];
        let records: HashMap<u32, RawRecord> = [
            parent,
            inherit_both,
            inherit_land_only,
            inherit_water_only,
            grandchild,
            cycle,
            missing,
        ]
        .into_iter()
        .chain(cells)
        .map(|record| (record.form_id, record))
        .collect();

        let (water, warnings) = water_by_cell_with_warnings(&records);
        assert_eq!(water[&0x200], (Some(-14000.0), Some(0x18)));
        assert_eq!(water[&0x201], (Some(-14000.0), Some(0x77)));
        assert_eq!(water[&0x202], (Some(0.0), Some(0x18)));
        assert_eq!(water[&0x203], (Some(-14000.0), Some(0x18)));
        assert_eq!(water[&0x204], (None, None));
        assert_eq!(water[&0x205], (None, None));
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("00000104") && w.contains("cycle"))
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("00000105") && w.contains("00000999"))
        );
    }

    #[test]
    fn rejects_skyrim_no_water_sentinel() {
        assert_eq!(normalize_water_height(f32::MAX), None);
        assert_eq!(normalize_water_height(2_147_483_648.0), None);
        assert_eq!(normalize_water_height(f32::INFINITY), None);
        assert_eq!(normalize_water_height(f32::NEG_INFINITY), None);
        assert_eq!(normalize_water_height(f32::NAN), None);
        assert_eq!(
            normalize_water_height(2_147_483_520.0),
            Some(2_147_483_520.0)
        );
        assert_eq!(normalize_water_height(-11592.0), Some(-11592.0));
        assert_eq!(
            normalize_water_height(-2_147_483_648.0),
            Some(-2_147_483_648.0)
        );
        assert_eq!(normalize_water_height(-3.0e9), Some(-2_147_483_648.0));
        assert_eq!(normalize_water_height(-f32::MAX), Some(-2_147_483_648.0));
    }

    #[test]
    fn preserves_btxt_base_and_reads_atxt_u16_layer() {
        let mut base = 0x1234u32.to_le_bytes().to_vec();
        base.extend([2, 0, 0, 0]);
        let mut alpha = 0x5678u32.to_le_bytes().to_vec();
        alpha.extend([2, 0]);
        alpha.extend(0x0102u16.to_le_bytes());
        let mut weight = 18u16.to_le_bytes().to_vec();
        weight.extend([0, 0]);
        weight.extend(0.75f32.to_le_bytes());
        let (layers, dropped) = extract_texture_layers(&[
            (b"BTXT".to_vec(), base),
            (b"ATXT".to_vec(), alpha),
            (b"VTXT".to_vec(), weight),
        ])
        .unwrap();
        assert!(dropped.is_empty());
        assert!(layers[0].is_base);
        assert_eq!(layers[1].layer, 0x0102);
        assert_eq!(layers[1].weights[0].vertex, 18);
        assert_eq!(layers[1].weights[0].opacity, 0.75);
    }

    #[test]
    /// Invalid texture assignments omit themselves rather than their whole LAND.
    fn drops_invalid_land_layer_payloads() {
        assert!(
            extract_texture_layers(&[(b"BTXT".to_vec(), vec![0; 5])])
                .unwrap()
                .0
                .is_empty()
        );
        let mut alpha = 1u32.to_le_bytes().to_vec();
        alpha.extend([4, 0, 0, 0]);
        assert!(
            extract_texture_layers(&[(b"ATXT".to_vec(), alpha)])
                .unwrap()
                .0
                .is_empty()
        );
    }

    /// The reference reads base identity/quadrant from six bytes; paint still needs eight.
    #[test]
    fn reference_sized_base_assignments_are_valid() {
        for size in [6, 7, 8] {
            let mut base = vec![0; size];
            base[..4].copy_from_slice(&30u32.to_le_bytes());
            base[4] = 2;
            let fields = vec![(b"BTXT".to_vec(), base)];
            assert_eq!(malformed_texture_items(&fields), 0);
            let (layers, _) = extract_texture_layers(&fields).unwrap();
            assert_eq!(layers.len(), 1);
            assert_eq!((layers[0].texture_form_id, layers[0].quadrant), (30, 2));
        }
    }

    /// Repeated bases and weights have a defined source order, including a NULL final base.
    #[test]
    fn duplicate_base_and_vertex_assignments_keep_last_valid_values() {
        let base = |id: u32| (b"BTXT".to_vec(), [id.to_le_bytes(), [0; 4]].concat());
        let overlay = (b"ATXT".to_vec(), [30u32.to_le_bytes(), [0; 4]].concat());
        let weight = |vertex: u16, opacity: f32| {
            [
                vertex.to_le_bytes().as_slice(),
                &[0; 2],
                &opacity.to_le_bytes(),
            ]
            .concat()
        };
        for final_base in [41, 0] {
            let fields = vec![
                base(40),
                base(final_base),
                overlay.clone(),
                (
                    b"VTXT".to_vec(),
                    [weight(7, 0.2), weight(8, 0.35), weight(7, 0.65)].concat(),
                ),
            ];
            assert_eq!(malformed_texture_items(&fields), 0);
            let (layers, dropped) = extract_texture_layers(&fields).unwrap();
            assert!(dropped.is_empty());
            assert_eq!(layers.len(), 2);
            assert_eq!(layers[0].texture_form_id, final_base);
            assert_eq!(layers[1].weights.len(), 2);
            assert_eq!(
                layers[1]
                    .weights
                    .iter()
                    .find(|weight| weight.vertex == 7)
                    .unwrap()
                    .opacity,
                0.65
            );
            assert_eq!(
                layers[1]
                    .weights
                    .iter()
                    .find(|weight| weight.vertex == 8)
                    .unwrap()
                    .opacity,
                0.35
            );
        }
    }

    /// Source normalization keeps the implicit base and every authored nonnull overlay.
    #[test]
    fn preserves_implicit_base_and_excess_overlays_before_runtime_capacity() {
        let mut layers = (0..6)
            .map(|layer| TerrainLayer {
                texture_form_id: u32::from(layer) + 1,
                quadrant: 2,
                layer,
                is_base: false,
                weights: vec![TerrainWeight {
                    vertex: layer,
                    opacity: if layer == 4 { 0.01 } else { 0.5 },
                }],
            })
            .collect::<Vec<_>>();
        normalize_texture_layers(&mut layers);
        assert_eq!(layers.len(), 7);
        validate_preserved_layers(&layers).unwrap();
        let dropped = limit_runtime_texture_layers(&mut layers);
        assert_eq!(dropped, [0, 0, 1, 0]);
        assert_eq!(layers.len(), 6);
        assert!(layers[0].is_base);
        assert_eq!(layers[0].texture_form_id, 0);
        assert!(!layers.iter().any(|layer| layer.texture_form_id == 5));
    }

    /// Runtime trimming counts each quadrant independently and keeps cleared-ID weights.
    #[test]
    fn runtime_capacity_keeps_placeholders_and_uses_highest_slot_to_break_weight_ties() {
        let mut layers = Vec::new();
        for quadrant in [0, 2] {
            layers.push(TerrainLayer {
                texture_form_id: 0x2000 + u32::from(quadrant),
                quadrant,
                layer: 0,
                is_base: true,
                weights: Vec::new(),
            });
            let overlays = if quadrant == 0 { 7 } else { 6 };
            for slot in 1..=overlays {
                layers.push(TerrainLayer {
                    // This is a cleared target, not a native NULL assignment.
                    texture_form_id: if slot == 1 {
                        0
                    } else {
                        0x3000 + u32::from(slot)
                    },
                    quadrant,
                    layer: slot,
                    is_base: false,
                    weights: vec![TerrainWeight {
                        vertex: slot + 10,
                        opacity: if slot >= 5 { 0.25 } else { 0.75 },
                    }],
                });
            }
        }
        validate_preserved_layers(&layers).unwrap();
        assert_eq!(limit_runtime_texture_layers(&mut layers), [2, 0, 1, 0]);
        for quadrant in [0, 2] {
            let retained = layers.iter().filter(|layer| layer.quadrant == quadrant);
            assert_eq!(retained.clone().count(), 6);
            assert_eq!(
                retained.map(|layer| layer.layer).collect::<Vec<_>>(),
                [0, 1, 2, 3, 4, 5]
            );
            let placeholder = layers
                .iter()
                .find(|layer| layer.quadrant == quadrant && layer.layer == 1 && !layer.is_base)
                .unwrap();
            assert_eq!(placeholder.texture_form_id, 0);
            assert_eq!(
                placeholder.weights,
                [TerrainWeight {
                    vertex: 11,
                    opacity: 0.75
                }]
            );
        }
        assert_eq!(limit_runtime_texture_layers(&mut layers), [0; 4]);
    }

    #[test]
    fn drops_null_official_layers_without_creating_a_texture_reference() {
        let mut layers = vec![
            TerrainLayer {
                texture_form_id: 0,
                quadrant: 1,
                layer: 0,
                is_base: true,
                weights: Vec::new(),
            },
            TerrainLayer {
                texture_form_id: 0,
                quadrant: 2,
                layer: 4,
                is_base: false,
                weights: vec![TerrainWeight {
                    vertex: 7,
                    opacity: 0.5,
                }],
            },
        ];

        normalize_texture_layers(&mut layers);

        assert!(layers.is_empty());
    }

    #[test]
    fn replaces_a_null_base_when_the_quadrant_has_real_overlays() {
        let mut layers = vec![
            TerrainLayer {
                texture_form_id: 0,
                quadrant: 3,
                layer: 0,
                is_base: true,
                weights: Vec::new(),
            },
            TerrainLayer {
                texture_form_id: 0x1234,
                quadrant: 3,
                layer: 2,
                is_base: false,
                weights: vec![TerrainWeight {
                    vertex: 9,
                    opacity: 0.75,
                }],
            },
        ];

        normalize_texture_layers(&mut layers);

        assert_eq!(layers.len(), 2);
        assert!(layers[0].is_base);
        assert_eq!(layers[0].texture_form_id, 0);
        assert_eq!(layers[1].texture_form_id, 0x1234);
    }

    proptest! {
        #![proptest_config(config(256))]

        #[test]
        fn land_decoders_never_panic_on_arbitrary_bytes(
            // Arbitrary lengths reach only the decoders' length checks, so half the cases are
            // arbitrary bytes at the lengths the decoders accept: a VHGT record (with up to its
            // three padding bytes) and a raw VNML grid.
            heights in prop_oneof![
                arbitrary_bytes(2 * 4 + 33 * 33),
                proptest::collection::vec(any::<u8>(), 4 + 33 * 33..=4 + 33 * 33 + 3),
            ],
            normals in prop_oneof![
                arbitrary_bytes(3 * 33 * 33),
                proptest::collection::vec(any::<u8>(), 3 * 33 * 33),
            ],
            subrecords in arbitrary_bytes(512),
        ) {
            let decoded = decode_vhgt(&heights);
            let _ = decode_normals(&normals, &decoded);
            let _ = decode_normals(&[], &decoded);
            if let Ok(decoded) = crate::esm::extractors::extract_subrecords(&subrecords) {
                let _ = extract_texture_layers(&decoded);
            }
        }
    }
}
