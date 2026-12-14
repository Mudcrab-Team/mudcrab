//! Authored lighting, weather, climate and image space from the world database (#269 gaps 1, 2).
//!
//! The converter publishes the environment tables documented in db-schema.md ("Cell and
//! Worldspace Environment", "Weather, Climate, Image Space and Lighting Templates"). They are
//! optional: a database converted before them, or with a table of another shape, loads an empty
//! map for that table and the engine keeps its built-in lighting. The clock/climate sun path
//! consumes this catalog; other lighting and sky work can consume the remaining fields (#264).
//! [`interior`] applies the authored interior lighting in sky modes 1 and 2 (RF-LIGHT-CPU-010).

pub mod interior;

use bevy::prelude::*;
use rusqlite::{Connection, OpenFlags, Row};
use std::{collections::HashMap, path::Path};

/// The four times of day Skyrim keys weather colours, image spaces and directional ambient by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TimeOfDay {
    Sunrise,
    Day,
    Sunset,
    Night,
}

impl TimeOfDay {
    pub const ALL: [Self; 4] = [Self::Sunrise, Self::Day, Self::Sunset, Self::Night];

    fn parse(name: &str) -> Option<Self> {
        match name {
            "sunrise" => Some(Self::Sunrise),
            "day" => Some(Self::Day),
            "sunset" => Some(Self::Sunset),
            "night" => Some(Self::Night),
            _ => None,
        }
    }
}

/// A directional ambient block (`DALC`): six colours in file order, F0 to F5. The field names in
/// the converter schema (`x_pos`, `x_neg`, ...) follow the editor's labels and are unverified. The
/// retail shader applies them as F0 on -X, F1 on +X, F2 on -Y, F3 on +Y, F4 on -Z and F5 on +Z,
/// in Creation axes (NEEDS 41, reviewed). Specular colour and scale are optional. Colours are
/// 8-bit sRGB.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize)]
pub struct DirectionalAmbient {
    pub colors: [[u8; 3]; 6],
    pub specular: Option<[u8; 3]>,
    pub scale: Option<f32>,
}

/// The lighting fields an `XCLL` and an `LGTM` `DATA` share. A field is `None` when the block is
/// absent or too short to hold it. Colours are 8-bit sRGB; rotations are degrees, as authored.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize)]
pub struct Lighting {
    pub ambient: Option<[u8; 3]>,
    pub directional: Option<[u8; 3]>,
    pub fog_near_color: Option<[u8; 3]>,
    pub fog_near: Option<f32>,
    pub fog_far: Option<f32>,
    pub directional_rotation_xy: Option<i32>,
    pub directional_rotation_z: Option<i32>,
    pub directional_fade: Option<f32>,
    pub fog_clip_distance: Option<f32>,
    pub fog_power: Option<f32>,
    pub directional_ambient: Option<DirectionalAmbient>,
    pub fog_far_color: Option<[u8; 3]>,
    pub fog_max: Option<f32>,
    pub light_fade_begin: Option<f32>,
    pub light_fade_end: Option<f32>,
}

/// A cell's `XCLL` lighting and `LTMP` template.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CellLighting {
    /// Authored XCLL length in bytes (92, or 72 for the short form). None means absent: the
    /// converter ignores a block under 72 bytes, so it is stored as None too.
    pub xcll_size: Option<u32>,
    pub lighting_template: Option<u32>,
    pub lighting: Lighting,
    /// Which fields come from the lighting template instead (db-schema.md lists the bits).
    pub inherit_flags: Option<u32>,
}

/// A lighting template (`LGTM`): its `DATA` lighting and its separate `DALC` subrecord.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LightingTemplate {
    pub lighting: Lighting,
    pub directional_ambient: Option<DirectionalAmbient>,
}

/// `WRLD DATA` flag bit marking a worldspace as having no grass
/// ([skyrim_decomp#879](https://github.com/Mudcrab-Team/skyrim_decomp/issues/879)).
pub const WORLDSPACE_NO_GRASS: u8 = 0x80;

/// A worldspace's climate, water, LOD multiplier, lighting template, music and flags.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WorldspaceEnvironment {
    pub data_flags: Option<u8>,
    pub parent_flags: Option<u8>,
    pub climate: Option<u32>,
    pub water: Option<u32>,
    pub lighting_template: Option<u32>,
    pub music: Option<u32>,
    pub lod_multiplier: Option<f32>,
}

/// A weather's fog distances (`FNAM`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WeatherFog {
    pub day_near: Option<f32>,
    pub day_far: Option<f32>,
    pub night_near: Option<f32>,
    pub night_far: Option<f32>,
    pub day_power: Option<f32>,
    pub night_power: Option<f32>,
    pub day_max: Option<f32>,
    pub night_max: Option<f32>,
}

/// A weather's `DATA` block: the 19 raw bytes that drive wind, transitions, precipitation and
/// lightning. A field is `None` when the block is absent or too short to hold it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WeatherData {
    pub wind_speed: Option<u8>,
    pub transition_delta: Option<u8>,
    pub sun_glare: Option<u8>,
    pub sun_damage: Option<u8>,
    pub precipitation_begin: Option<u8>,
    pub precipitation_end: Option<u8>,
    pub lightning_begin: Option<u8>,
    pub lightning_end: Option<u8>,
    pub lightning_frequency: Option<u8>,
    /// `DATA[11]`: `0x1` pleasant, `0x2` cloudy, `0x4` rainy, `0x8` snow.
    pub classification_flags: Option<u8>,
    /// `DATA[12..14]` as one colour; `None` unless all three are present.
    pub lightning_color: Option<[u8; 3]>,
    pub visual_effect_begin: Option<u8>,
    pub visual_effect_end: Option<u8>,
    pub wind_direction: Option<u8>,
    pub wind_direction_range: Option<u8>,
}

/// A weather (`WTHR`): fog, image spaces, `NAM0` colours, directional ambient, the `DATA` block
/// and the record links a consumer needs (`SPGD`, `RFCT`, `STAT`, `LENS`, `VOLI`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Weather {
    pub editor_id: Option<String>,
    pub fog: WeatherFog,
    /// `IMSP`, indexed like [`TimeOfDay::ALL`].
    pub image_spaces: [Option<u32>; 4],
    /// `NAM0` colours by colour type (`sky_upper`, `fog_near`, `ambient`, `sunlight`, ...).
    pub colors: HashMap<(String, TimeOfDay), [u8; 3]>,
    pub directional_ambient: HashMap<TimeOfDay, DirectionalAmbient>,
    pub data: WeatherData,
    /// `MNAM` -> `SPGD`.
    pub precipitation: Option<u32>,
    /// `NNAM` -> `RFCT`.
    pub visual_effect: Option<u32>,
    /// The first `TNAM` -> `STAT`. The authored list is longer; only one id is published.
    pub sky_static: Option<u32>,
    /// `GNAM` -> `LENS`.
    pub sun_glare_lens: Option<u32>,
    /// `HNAM`, indexed like [`TimeOfDay::ALL`].
    pub volumetric_lighting: [Option<u32>; 4],
    /// The published `disabled_cloud_layers` bit mask (bit n set: cloud layer n is disabled).
    pub disabled_cloud_layers: Option<u32>,
}

impl Weather {
    pub fn color(&self, color_type: &str, time: TimeOfDay) -> Option<[u8; 3]> {
        self.colors.get(&(color_type.to_owned(), time)).copied()
    }
}

/// An image space (`IMGS`): HDR, cinematic and tint values.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ImageSpace {
    pub eye_adaptation_speed: Option<f32>,
    pub bloom_blur_radius: Option<f32>,
    pub bloom_threshold: Option<f32>,
    pub bloom_scale: Option<f32>,
    pub receive_bloom_threshold: Option<f32>,
    pub white: Option<f32>,
    pub sunlight_scale: Option<f32>,
    pub sky_scale: Option<f32>,
    pub eye_adaptation_strength: Option<f32>,
    pub saturation: Option<f32>,
    pub brightness: Option<f32>,
    pub contrast: Option<f32>,
    pub tint_amount: Option<f32>,
    pub tint: Option<[f32; 3]>,
    pub depth_of_field: [Option<f32>; 4],
}

/// One entry of a climate's weather list (`WLST`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClimateWeather {
    pub weather: Option<u32>,
    pub chance: i32,
    pub chance_global: Option<u32>,
}

#[derive(Resource, Debug, Default, PartialEq)]
pub struct EnvironmentCatalog {
    /// Whether the `cell_lighting` table could be read. When it could not, the catalog knows
    /// nothing about any cell, which is not the same as an authored cell without XCLL.
    cell_lighting_available: bool,
    cells: HashMap<u32, CellLighting>,
    cell_flags: HashMap<u32, Option<u32>>,
    /// `cell_environment.image_space_id` (XCIM) by cell. A cell is absent when the table or the
    /// column is missing. A present entry may hold `None` (the cell has no XCIM).
    cell_image_spaces: HashMap<u32, Option<u32>>,
    /// The XCIM link of each exterior cell, by world space and grid square, for the world spaces
    /// whose record names a lighting template.
    exterior_cell_image_spaces: HashMap<(u32, i32, i32), Option<u32>>,
    worldspaces: HashMap<u32, WorldspaceEnvironment>,
    templates: HashMap<u32, LightingTemplate>,
    weathers: HashMap<u32, Weather>,
    image_spaces: HashMap<u32, ImageSpace>,
    climate_weathers: HashMap<u32, Vec<ClimateWeather>>,
    sun_timings: HashMap<u32, crate::sun::SunTiming>,
    parent_worlds: HashMap<u32, u32>,
    /// The pack's winning sun GMSTs in `sun::SUN_KEYS` order; `None` where the pack has none.
    sun_settings: [Option<f32>; 5],
    /// Winning `GameHour` global (`GLOB` `0x38` / `GameHour`) from the pack's `records` table.
    game_hour: Option<f64>,
    /// Winning `TimeScale` global (`GLOB` `0x3A` / `TimeScale`) from the pack's `records` table.
    timescale: Option<f64>,
    /// Room marker data by cell, in reference ID order.
    room_bounds: HashMap<u32, Vec<RoomBound>>,
}

/// A room marker's box and its `LNAM` lighting template (`room_bounds`, db-schema.md). Position
/// and rotation are the reference's Creation-axis values (rotation in radians); `half` is the
/// half extent along the box's own Creation axes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoomBound {
    pub ref_id: u32,
    pub position: [f32; 3],
    pub rotation: [f32; 3],
    pub half: [f32; 3],
    pub lighting_template: Option<u32>,
    pub image_space: Option<u32>,
}

impl RoomBound {
    pub(crate) fn contains(&self, position: bevy::prelude::Vec3) -> bool {
        use crate::streaming::{creation_rotation_to_bevy, creation_to_bevy};
        use bevy::prelude::Vec3;
        let center = creation_to_bevy(Vec3::from_array(self.position));
        let rotation = creation_rotation_to_bevy(self.rotation).inverse();
        let half = creation_to_bevy(Vec3::from_array(self.half)).abs();
        (rotation * (position - center)).abs().cmple(half).all()
    }
}

/// A directional ambient block's 22 columns after `prefix`.
fn dalc_columns(prefix: &str) -> String {
    let mut columns: Vec<String> = [
        "x_pos", "x_neg", "y_pos", "y_neg", "z_pos", "z_neg", "specular",
    ]
    .iter()
    .flat_map(|colour| ["r", "g", "b"].map(|channel| format!("{prefix}{colour}_{channel}")))
    .collect();
    columns.push(format!("{prefix}scale"));
    columns.join(",")
}

/// The 44 columns `cell_lighting` and `lighting_templates` share, in [`lighting`]'s order.
fn lighting_columns() -> String {
    format!(
        "ambient_r,ambient_g,ambient_b,directional_r,directional_g,directional_b,\
         fog_near_r,fog_near_g,fog_near_b,fog_near,fog_far,\
         directional_rotation_xy,directional_rotation_z,directional_fade,fog_clip_distance,fog_power,\
         {},fog_far_r,fog_far_g,fog_far_b,fog_max,light_fade_begin,light_fade_end",
        dalc_columns("dalc_")
    )
}

const LIGHTING_WIDTH: usize = 44;
const DALC_WIDTH: usize = 22;

fn rgb(row: &Row<'_>, first: usize) -> rusqlite::Result<Option<[u8; 3]>> {
    Ok(
        match (
            row.get::<_, Option<u8>>(first)?,
            row.get::<_, Option<u8>>(first + 1)?,
            row.get::<_, Option<u8>>(first + 2)?,
        ) {
            (Some(r), Some(g), Some(b)) => Some([r, g, b]),
            _ => None,
        },
    )
}

/// A directional ambient block, or `None` unless all six directional colours are present.
fn dalc(row: &Row<'_>, first: usize) -> rusqlite::Result<Option<DirectionalAmbient>> {
    let mut colors = [[0; 3]; 6];
    for (index, colour) in colors.iter_mut().enumerate() {
        let Some(value) = rgb(row, first + index * 3)? else {
            return Ok(None);
        };
        *colour = value;
    }
    Ok(Some(DirectionalAmbient {
        colors,
        specular: rgb(row, first + 18)?,
        scale: row.get(first + 21)?,
    }))
}

fn lighting(row: &Row<'_>, first: usize) -> rusqlite::Result<Lighting> {
    let at = |offset: usize| first + offset;
    Ok(Lighting {
        ambient: rgb(row, at(0))?,
        directional: rgb(row, at(3))?,
        fog_near_color: rgb(row, at(6))?,
        fog_near: row.get(at(9))?,
        fog_far: row.get(at(10))?,
        directional_rotation_xy: row.get(at(11))?,
        directional_rotation_z: row.get(at(12))?,
        directional_fade: row.get(at(13))?,
        fog_clip_distance: row.get(at(14))?,
        fog_power: row.get(at(15))?,
        directional_ambient: dalc(row, at(16))?,
        fog_far_color: rgb(row, at(16 + DALC_WIDTH))?,
        fog_max: row.get(at(19 + DALC_WIDTH))?,
        light_fade_begin: row.get(at(20 + DALC_WIDTH))?,
        light_fade_end: row.get(at(21 + DALC_WIDTH))?,
    })
}

impl EnvironmentCatalog {
    /// Reads every environment table. A missing table, or one without every column read here,
    /// gives an empty map with one log line, never an error: the environment is optional.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(Self::from_connection(&connection))
    }

    /// Load optional authored tables and sun game settings without requiring a complete pack.
    pub fn from_connection(connection: &Connection) -> Self {
        let cell_lighting_sql = format!(
            "SELECT cell_id, lighting_template_id, {}, inherit_flags, xcll_size FROM cell_lighting",
            lighting_columns()
        );
        // A pack converted before the environment tables, or one whose rows cannot be read, tells
        // the engine nothing about any cell. That is different from a cell without a row, which
        // the converter writes only for cells with an XCLL or LTMP.
        let cells_read = try_read_rows(connection, &cell_lighting_sql, |row| {
            Ok((
                row.get(0)?,
                CellLighting {
                    xcll_size: row.get(3 + LIGHTING_WIDTH)?,
                    lighting_template: row.get(1)?,
                    lighting: lighting(row, 2)?,
                    inherit_flags: row.get(2 + LIGHTING_WIDTH)?,
                },
            ))
        });
        let cell_lighting_available = cells_read.is_ok();
        let cells: HashMap<u32, CellLighting> = cells_read
            .unwrap_or_else(|error| {
                // A warning, not info: no interior gets authored lighting and the built-in lights
                // stay, which changes the picture.
                warn!(
                    "environment: no usable `cell_lighting` table ({error}); interiors keep the built-in lights"
                );
                Vec::new()
            })
            .into_iter()
            .collect();
        let cell_env_columns = table_column_names(connection, "cell_environment");
        let (cell_flags, cell_image_spaces) = if cell_env_columns.iter().any(|c| c == "data_flags")
            && cell_env_columns.iter().any(|c| c == "image_space_id")
        {
            let mut flags = HashMap::new();
            let mut spaces = HashMap::new();
            for (cell_id, data_flags, image_space_id) in read_rows(
                connection,
                "SELECT cell_id, data_flags, image_space_id FROM cell_environment",
                "cell_environment",
                |row| Ok((row.get::<_, u32>(0)?, row.get(1)?, row.get(2)?)),
            ) {
                flags.insert(cell_id, data_flags);
                spaces.insert(cell_id, image_space_id);
            }
            (flags, spaces)
        } else {
            let cell_flags = read(
                connection,
                "SELECT cell_id, data_flags FROM cell_environment",
                "cell_environment",
                |row| Ok((row.get(0)?, row.get(1)?)),
            );
            // A separate read: a database converted without the `image_space_id` column still loads
            // its flags, and reports the cell image space as missing.
            let cell_image_spaces = read(
                connection,
                "SELECT cell_id, image_space_id FROM cell_environment",
                "cell_environment.image_space_id",
                |row| Ok((row.get(0)?, row.get(1)?)),
            );
            (cell_flags, cell_image_spaces)
        };
        let exterior_cell_image_spaces = read_rows(
            connection,
            "SELECT c.worldspace_id, c.grid_x, c.grid_y, e.image_space_id FROM cells c \
             JOIN worldspace_environment w ON w.worldspace_id = c.worldspace_id \
             LEFT JOIN cell_environment e ON e.cell_id = c.id \
             WHERE w.lighting_template_id <> 0 AND c.grid_x IS NOT NULL AND c.grid_y IS NOT NULL",
            "exterior cell image spaces",
            |row| Ok(((row.get(0)?, row.get(1)?, row.get(2)?), row.get(3)?)),
        )
        .into_iter()
        .collect();
        let mut worldspaces = read(
            connection,
            "SELECT worldspace_id, data_flags, parent_flags, climate_id, water_id, \
             lighting_template_id, music_id FROM worldspace_environment",
            "worldspace_environment",
            |row| {
                Ok((
                    row.get(0)?,
                    WorldspaceEnvironment {
                        data_flags: row.get(1)?,
                        parent_flags: row.get(2)?,
                        climate: row.get(3)?,
                        water: row.get(4)?,
                        lighting_template: row.get(5)?,
                        music: row.get(6)?,
                        lod_multiplier: None,
                    },
                ))
            },
        );
        // Read optional NAMA separately so legacy databases without lod_multiplier still retain
        // the core worldspace_environment fields.
        for (id, multiplier) in read(
            connection,
            "SELECT worldspace_id, lod_multiplier FROM worldspace_environment",
            "worldspace_environment.lod_multiplier",
            |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, Option<f64>>(1)?.map(|value| value as f32),
                ))
            },
        ) {
            if let Some(entry) = worldspaces.get_mut(&id) {
                entry.lod_multiplier = multiplier;
            }
        }
        let templates = read(
            connection,
            &format!(
                "SELECT id, {}, {} FROM lighting_templates",
                lighting_columns(),
                dalc_columns("subrecord_dalc_")
            ),
            "lighting_templates",
            |row| {
                Ok((
                    row.get(0)?,
                    LightingTemplate {
                        lighting: lighting(row, 1)?,
                        directional_ambient: dalc(row, 1 + LIGHTING_WIDTH)?,
                    },
                ))
            },
        );
        let image_space_columns = table_column_names(connection, "image_spaces");
        let has_image_space_dof = ["dof_strength", "dof_distance", "dof_range"]
            .iter()
            .all(|col| image_space_columns.iter().any(|known| known == col));
        let image_spaces = if has_image_space_dof {
            read(
                connection,
                "SELECT id, eye_adaptation_speed, bloom_blur_radius, bloom_threshold, bloom_scale, \
                 receive_bloom_threshold, white, sunlight_scale, sky_scale, eye_adaptation_strength, \
                 saturation, brightness, contrast, tint_amount, tint_r, tint_g, tint_b, \
                 dof_strength, dof_distance, dof_range FROM image_spaces",
                "image_spaces",
                |row| image_space_from_row(row, true),
            )
        } else {
            let mut image_spaces = read(
                connection,
                "SELECT id, eye_adaptation_speed, bloom_blur_radius, bloom_threshold, bloom_scale, \
                 receive_bloom_threshold, white, sunlight_scale, sky_scale, eye_adaptation_strength, \
                 saturation, brightness, contrast, tint_amount, tint_r, tint_g, tint_b FROM image_spaces",
                "image_spaces",
                |row| image_space_from_row(row, false),
            );
            // Older packs can still supply HDR values without the DNAM columns.
            for (id, depth_of_field) in read_rows(
                connection,
                "SELECT id, dof_strength, dof_distance, dof_range FROM image_spaces",
                "image_spaces DNAM",
                |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        [row.get(1)?, row.get(2)?, row.get(3)?, None],
                    ))
                },
            ) {
                if let Some(image_space) = image_spaces.get_mut(&id) {
                    image_space.depth_of_field = depth_of_field;
                }
            }
            image_spaces
        };
        let parent_worlds = read(
            connection,
            "SELECT id, parent_world FROM worldspaces WHERE parent_world IS NOT NULL",
            "worldspaces",
            |row| Ok((row.get(0)?, row.get(1)?)),
        );
        let sun_timings = read_sun_timings(connection);
        let sun_settings = read_sun_settings(connection);
        let (game_hour, timescale) = read_clock_globals(connection);
        let weathers = read_weathers(connection);
        let mut climate_weathers: HashMap<u32, Vec<ClimateWeather>> = HashMap::new();
        for (climate, entry) in read_rows(
            connection,
            "SELECT climate_id, weather_id, chance, chance_global_id FROM climate_weathers \
             ORDER BY climate_id, position",
            "climate_weathers",
            |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    ClimateWeather {
                        weather: row.get(1)?,
                        chance: row.get(2)?,
                        chance_global: row.get(3)?,
                    },
                ))
            },
        ) {
            climate_weathers.entry(climate).or_default().push(entry);
        }
        info!(
            "environment: {} cells with authored lighting, {} worldspaces, {} lighting templates, \
             {} weathers, {} image spaces, {} climates",
            cells.len(),
            worldspaces.len(),
            templates.len(),
            weathers.len(),
            image_spaces.len(),
            climate_weathers.len()
        );
        let mut room_bounds: HashMap<u32, Vec<RoomBound>> = HashMap::new();
        let room_image_space_column = if connection
            .prepare("SELECT image_space_id FROM room_bounds LIMIT 0")
            .is_ok()
        {
            "image_space_id"
        } else {
            "NULL"
        };
        for (cell, room) in read_rows(
            connection,
            &format!(
                "SELECT cell_id, ref_id, pos_x, pos_y, pos_z, rot_x, rot_y, rot_z, half_x, half_y, \
                 half_z, lighting_template_id, {room_image_space_column} FROM room_bounds ORDER BY ref_id"
            ),
            "room_bounds",
            |row| {
                let f = |index: usize| row.get::<_, f64>(index).map(|value| value as f32);
                Ok((
                    row.get::<_, u32>(0)?,
                    RoomBound {
                        ref_id: row.get(1)?,
                        position: [f(2)?, f(3)?, f(4)?],
                        rotation: [f(5)?, f(6)?, f(7)?],
                        half: [f(8)?, f(9)?, f(10)?],
                        lighting_template: row.get(11)?,
                        image_space: row.get(12)?,
                    },
                ))
            },
        ) {
            room_bounds.entry(cell).or_default().push(room);
        }
        Self {
            room_bounds,
            cell_lighting_available,
            cells,
            cell_flags,
            cell_image_spaces,
            exterior_cell_image_spaces,
            worldspaces,
            templates,
            weathers,
            image_spaces,
            climate_weathers,
            sun_timings,
            parent_worlds,
            sun_settings,
            game_hour,
            timescale,
        }
    }

    /// The cell's room markers in reference ID order.
    pub fn room_bounds(&self, cell_id: u32) -> &[RoomBound] {
        self.room_bounds.get(&cell_id).map_or(&[], Vec::as_slice)
    }

    /// CELL DATA flags, including independent Show Sky and Use Sky Lighting bits.
    pub fn cell_flags(&self, cell_id: u32) -> Option<u32> {
        self.cell_flags.get(&cell_id).copied().flatten()
    }

    /// The cell's XCIM image space (`cell_environment.image_space_id`). `None` means the database
    /// has no value for the cell (old database or no row). `Some(None)` means the cell has no XCIM.
    pub fn cell_image_space(&self, cell_id: u32) -> Option<Option<u32>> {
        self.cell_image_spaces.get(&cell_id).copied()
    }

    /// Whether the database has the `cell_lighting` table at all. Without it no interior has
    /// authored lighting to apply (an older pack), and the built-in lights stay.
    pub fn has_cell_lighting_table(&self) -> bool {
        self.cell_lighting_available
    }

    /// The cell's authored lighting, or `None` when it has none or the database predates it.
    pub fn cell_lighting(&self, cell_id: u32) -> Option<&CellLighting> {
        self.cells.get(&cell_id)
    }

    pub fn worldspace(&self, worldspace_id: u32) -> Option<&WorldspaceEnvironment> {
        self.worldspaces.get(&worldspace_id)
    }

    /// True when the winning `WRLD DATA` for `worldspace_id` sets bit `0x80` (`no_grass`),
    /// skipping grass generation and drawing in this worldspace
    /// ([skyrim_decomp#879](https://github.com/Mudcrab-Team/skyrim_decomp/issues/879)).
    pub fn worldspace_no_grass(&self, worldspace_id: u32) -> bool {
        self.worldspaces
            .get(&worldspace_id)
            .and_then(|environment| environment.data_flags)
            .is_some_and(|flags| flags & WORLDSPACE_NO_GRASS != 0)
    }

    pub fn lighting_template(&self, id: u32) -> Option<&LightingTemplate> {
        self.templates.get(&id)
    }

    pub fn weather(&self, id: u32) -> Option<&Weather> {
        self.weathers.get(&id)
    }

    pub fn image_space(&self, id: u32) -> Option<&ImageSpace> {
        self.image_spaces.get(&id)
    }

    /// Whether the world space's record names a lighting template.
    pub fn worldspace_has_lighting_template(&self, worldspace_id: u32) -> bool {
        self.worldspaces
            .get(&worldspace_id)
            .and_then(|world| world.lighting_template)
            .is_some_and(|template| template != 0)
    }

    /// The XCIM link of an exterior cell of a world space with a lighting template. `None` when
    /// the database has no such cell, `Some(None)` when the cell names no image space.
    pub fn exterior_cell_image_space(
        &self,
        worldspace_id: u32,
        grid_x: i32,
        grid_y: i32,
    ) -> Option<Option<u32>> {
        self.exterior_cell_image_spaces
            .get(&(worldspace_id, grid_x, grid_y))
            .copied()
    }

    /// Follow `WRLD PNAM` inheritance for `flag` across `parent_worlds`. Missing parents or
    /// cycles return `None`. The catalog size bounds traversal without allocating a visited set.
    fn resolve_worldspace_id(&self, mut worldspace: u32, flag: u8) -> Option<u32> {
        for _ in 0..=self.worldspaces.len() {
            let environment = self.worldspaces.get(&worldspace)?;
            if !matches!(environment.parent_flags, Some(flags) if flags & flag != 0) {
                return Some(worldspace);
            }
            worldspace = *self.parent_worlds.get(&worldspace)?;
        }
        None
    }

    /// Resolve WRLD PNAM bit 0x10 (use parent's climate). Missing parents or cycles return None.
    pub fn worldspace_climate(&self, worldspace: u32) -> Option<u32> {
        let resolved = self.resolve_worldspace_id(worldspace, 0x10)?;
        self.worldspaces.get(&resolved)?.climate
    }

    /// Resolve WRLD PNAM bit 0x02 (`Use LOD Data`, CommonLibSSE-NG `TESWorldSpace::GetTerrainManager`)
    /// to the worldspace whose LOD chunks and origin apply. Missing parents or cycles return None.
    pub fn worldspace_lod(&self, worldspace: u32) -> Option<u32> {
        self.resolve_worldspace_id(worldspace, 0x02)
    }

    /// Current worldspace `WRLD NAMA` distant LOD multiplier (`RF-LOD-005`: read on the active
    /// worldspace directly, not inherited via PNAM bit 0x02).
    pub fn worldspace_lod_multiplier(&self, worldspace: u32) -> Option<f32> {
        self.worldspaces.get(&worldspace)?.lod_multiplier
    }

    /// Authored TNAM in ten-minute units, absent for incomplete or invalid climates.
    pub fn sun_timing(&self, climate_id: u32) -> Option<crate::sun::SunTiming> {
        self.sun_timings.get(&climate_id).copied()
    }

    /// Winning GMST sun settings in `sun::SUN_KEYS` order. A key the pack lacks stays `None`;
    /// `sun::SunSettings::resolve` then uses the retail exe default for it (RF-SUN-003).
    pub fn sun_settings(&self) -> [Option<f32>; 5] {
        self.sun_settings
    }

    /// Winning `GameHour` global (`GLOB` `0x38` / `GameHour`) from the pack's `records` table,
    /// when present and valid in `[0, 24)`.
    pub fn game_hour(&self) -> Option<f64> {
        self.game_hour
    }

    /// Winning `TimeScale` global (`GLOB` `0x3A` / `TimeScale`) from the pack's `records` table,
    /// when present and valid in `[0, 1_000_000]`.
    pub fn timescale(&self) -> Option<f64> {
        self.timescale
    }

    /// Test catalog with one worldspace climate, its sun timing and the given GMSTs.
    #[cfg(test)]
    pub(crate) fn with_sun_for_tests(
        worldspace: u32,
        climate: u32,
        timing: crate::sun::SunTiming,
        settings: [Option<f32>; 5],
    ) -> Self {
        let mut catalog = Self::default();
        catalog.worldspaces.insert(
            worldspace,
            WorldspaceEnvironment {
                climate: Some(climate),
                ..Default::default()
            },
        );
        catalog.sun_timings.insert(climate, timing);
        catalog.sun_settings = settings;
        catalog
    }

    /// Test catalog with explicit `WRLD DATA` flags per worldspace.
    #[cfg(test)]
    pub(crate) fn with_worldspace_flags_for_tests(
        flags: impl IntoIterator<Item = (u32, Option<u8>)>,
    ) -> Self {
        let mut catalog = Self::default();
        for (worldspace, data_flags) in flags {
            catalog.worldspaces.insert(
                worldspace,
                WorldspaceEnvironment {
                    data_flags,
                    ..Default::default()
                },
            );
        }
        catalog
    }

    /// Test catalog with explicit worldspace parent links, `PNAM` flags and `NAMA` multipliers.
    #[cfg(test)]
    pub(crate) fn with_worldspace_lod_for_tests(
        worlds: impl IntoIterator<Item = (u32, Option<u32>, Option<u8>, Option<f32>)>,
    ) -> Self {
        let mut catalog = Self::default();
        for (worldspace, parent_world, parent_flags, lod_multiplier) in worlds {
            catalog.worldspaces.insert(
                worldspace,
                WorldspaceEnvironment {
                    parent_flags,
                    lod_multiplier,
                    ..Default::default()
                },
            );
            if let Some(parent) = parent_world {
                catalog.parent_worlds.insert(worldspace, parent);
            }
        }
        catalog
    }

    /// A climate's weather list in authored order; empty when unknown.
    pub fn climate_weathers(&self, climate_id: u32) -> &[ClimateWeather] {
        self.climate_weathers
            .get(&climate_id)
            .map_or(&[], Vec::as_slice)
    }

    /// Add one weather and its image spaces to a test catalog.
    #[cfg(test)]
    pub(crate) fn with_weather_for_tests(
        mut self,
        id: u32,
        weather: Weather,
        image_spaces: Vec<(u32, ImageSpace)>,
    ) -> Self {
        self.weathers.insert(id, weather);
        self.image_spaces.extend(image_spaces);
        self
    }
}

/// Retain good climate rows when one optional TNAM row is incomplete or malformed.
fn read_sun_timings(connection: &Connection) -> HashMap<u32, crate::sun::SunTiming> {
    let mut timings = HashMap::new();
    let Ok(mut query) = connection
        .prepare("SELECT id, sunrise_begin, sunrise_end, sunset_begin, sunset_end FROM climates")
    else {
        return timings;
    };
    let Ok(rows) = query.query_map([], |row| {
        Ok((
            row.get::<_, u32>(0)?,
            [
                row.get::<_, u8>(1)?,
                row.get::<_, u8>(2)?,
                row.get::<_, u8>(3)?,
                row.get::<_, u8>(4)?,
            ],
        ))
    }) else {
        return timings;
    };
    let mut invalid = 0;
    for row in rows {
        match row {
            Ok((id, values)) if crate::sun::SunTiming(values).valid() => {
                timings.insert(id, crate::sun::SunTiming(values));
            }
            _ => invalid += 1,
        }
    }
    if invalid > 0 {
        eprintln!(
            "warning: environment: ignored {invalid} unusable climate sun timings; those climates get no sun path"
        );
    }
    timings
}

/// Read winning canonical GMST payloads already published by the converter. A corrupt optional
/// record must not discard valid neighbors, and a missing table or record leaves its key `None`.
fn read_sun_settings(connection: &Connection) -> [Option<f32>; 5] {
    let mut settings = [None; 5];
    let Ok(mut query) = connection
        .prepare("SELECT data FROM records WHERE record_type='GMST' ORDER BY load_order, form_id")
    else {
        return settings;
    };
    let Ok(rows) = query.query_map([], |row| row.get::<_, Vec<u8>>(0)) else {
        return settings;
    };
    let mut invalid = 0;
    for row in rows {
        let Ok(bytes) = row else {
            invalid += 1;
            continue;
        };
        let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(bytes.len());
        aligned.extend_from_slice(&bytes);
        let Ok(record) =
            rkyv::from_bytes::<shared::records::ArchivedRecordData, rkyv::rancor::Error>(&aligned)
        else {
            invalid += 1;
            continue;
        };
        let mut edids = record.subrecords.iter().filter(|sub| sub.tag == *b"EDID");
        let Some(edid) = edids.next() else {
            continue;
        };
        let Ok(name) = std::str::from_utf8(&edid.data) else {
            continue;
        };
        let Some(index) = crate::sun::SUN_KEYS
            .iter()
            .position(|key| key.eq_ignore_ascii_case(name.trim_end_matches('\0')))
        else {
            continue;
        };
        let mut blocks = record.subrecords.iter().filter(|sub| sub.tag == *b"DATA");
        let value = blocks
            .next()
            .and_then(|sub| <[u8; 4]>::try_from(sub.data.as_slice()).ok())
            .map(f32::from_le_bytes);
        if edids.next().is_none()
            && blocks.next().is_none()
            && let Some(value) = value.filter(|v| crate::sun::SunSettings::valid(index, *v))
        {
            settings[index] = Some(value);
        } else {
            invalid += 1;
        }
    }
    if invalid > 0 {
        eprintln!(
            "warning: environment: ignored {invalid} unusable optional GMST sun inputs; retaining valid settings"
        );
    }
    settings
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClockGlobal {
    GameHour,
    TimeScale,
}

impl ClockGlobal {
    fn from_form_id(form_id: u32) -> Option<Self> {
        match form_id {
            0x38 => Some(Self::GameHour),
            0x3A => Some(Self::TimeScale),
            _ => None,
        }
    }

    fn from_editor_id(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("GameHour") {
            Some(Self::GameHour)
        } else if name.eq_ignore_ascii_case("TimeScale") {
            Some(Self::TimeScale)
        } else {
            None
        }
    }

    fn valid(self, value: f64) -> bool {
        value.is_finite()
            && match self {
                Self::GameHour => (0.0..24.0).contains(&value),
                Self::TimeScale => (0.0..=1_000_000.0).contains(&value),
            }
    }
}

/// Read winning `GameHour` (`0x38`) and `TimeScale` (`0x3A`) `GLOB` payloads already published by
/// the converter. Malformed or out-of-range records warn and are ignored while keeping valid
/// neighbors, and a missing `records` table or missing record leaves its value `None`.
fn read_clock_globals(connection: &Connection) -> (Option<f64>, Option<f64>) {
    let mut game_hour = None;
    let mut timescale = None;
    let has_deletions = matches!(
        connection.query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='subset_nonplacement_deletions' LIMIT 1",
            [],
            |_| Ok(()),
        ),
        Ok(())
    );
    let sql = if has_deletions {
        "SELECT r.form_id, r.data FROM records r \
         WHERE r.record_type='GLOB' \
           AND NOT EXISTS (SELECT 1 FROM subset_nonplacement_deletions d WHERE d.form_id = r.form_id) \
         ORDER BY r.load_order, r.form_id"
    } else {
        "SELECT form_id, data FROM records WHERE record_type='GLOB' ORDER BY load_order, form_id"
    };
    let Ok(mut query) = connection.prepare(sql) else {
        return (game_hour, timescale);
    };
    let Ok(rows) = query.query_map([], |row| {
        Ok((row.get::<_, u32>(0)?, row.get::<_, Vec<u8>>(1)?))
    }) else {
        return (game_hour, timescale);
    };
    let mut invalid = 0;
    for row in rows {
        let Ok((form_id, bytes)) = row else {
            invalid += 1;
            continue;
        };
        let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(bytes.len());
        aligned.extend_from_slice(&bytes);
        let Ok(record) =
            rkyv::from_bytes::<shared::records::ArchivedRecordData, rkyv::rancor::Error>(&aligned)
        else {
            invalid += 1;
            continue;
        };
        let id_target = ClockGlobal::from_form_id(form_id);
        let mut edids = record.subrecords.iter().filter(|sub| sub.tag == *b"EDID");
        let first_edid = edids.next();
        let extra_edid = edids.next().is_some();
        let edid_target = match first_edid {
            Some(edid) => match std::str::from_utf8(&edid.data) {
                Ok(name) => ClockGlobal::from_editor_id(name.trim_end_matches('\0')),
                Err(_) => {
                    if id_target.is_some() {
                        invalid += 1;
                    }
                    continue;
                }
            },
            None => None,
        };
        let target = match (id_target, edid_target) {
            (Some(id_kind), Some(edid_kind)) if id_kind != edid_kind => {
                invalid += 1;
                continue;
            }
            (Some(kind), _) | (None, Some(kind)) => kind,
            (None, None) => continue,
        };
        let mut fltvs = record.subrecords.iter().filter(|sub| sub.tag == *b"FLTV");
        let value = fltvs.next().and_then(|sub| {
            let raw: [u8; 4] = match sub.data.as_slice().try_into() {
                Ok(bytes) => bytes,
                Err(_) => return None,
            };
            Some(f64::from(f32::from_le_bytes(raw)))
        });
        if !extra_edid
            && fltvs.next().is_none()
            && let Some(value) = value.filter(|&v| target.valid(v))
        {
            match target {
                ClockGlobal::GameHour => game_hour = Some(value),
                ClockGlobal::TimeScale => timescale = Some(value),
            }
        } else {
            invalid += 1;
        }
    }
    if invalid > 0 {
        eprintln!(
            "warning: environment: ignored {invalid} unusable optional GLOB clock inputs; retaining valid settings"
        );
    }
    (game_hour, timescale)
}

/// The `weathers` columns behind [`WeatherData`], in read order.
const WEATHER_DATA_COLUMNS: [&str; 17] = [
    "wind_speed",
    "transition_delta",
    "sun_glare",
    "sun_damage",
    "precipitation_begin",
    "precipitation_end",
    "lightning_begin",
    "lightning_end",
    "lightning_frequency",
    "classification_flags",
    "lightning_r",
    "lightning_g",
    "lightning_b",
    "visual_effect_begin",
    "visual_effect_end",
    "wind_direction",
    "wind_direction_range",
];

/// The weather record links, in read order.
const WEATHER_LINK_COLUMNS: [&str; 8] = [
    "precipitation_id",
    "visual_effect_id",
    "sky_static_id",
    "sun_glare_lens_id",
    "volumetric_lighting_sunrise_id",
    "volumetric_lighting_day_id",
    "volumetric_lighting_sunset_id",
    "volumetric_lighting_night_id",
];

/// Other published `weathers` columns, read after the links.
const WEATHER_EXTRA_COLUMNS: [&str; 1] = ["disabled_cloud_layers"];

fn image_space_from_row(row: &Row<'_>, with_dof: bool) -> rusqlite::Result<(u32, ImageSpace)> {
    let tint = match (row.get(14)?, row.get(15)?, row.get(16)?) {
        (Some(r), Some(g), Some(b)) => Some([r, g, b]),
        _ => None,
    };
    let depth_of_field = if with_dof {
        [row.get(17)?, row.get(18)?, row.get(19)?, None]
    } else {
        [None; 4]
    };
    Ok((
        row.get(0)?,
        ImageSpace {
            eye_adaptation_speed: row.get(1)?,
            bloom_blur_radius: row.get(2)?,
            bloom_threshold: row.get(3)?,
            bloom_scale: row.get(4)?,
            receive_bloom_threshold: row.get(5)?,
            white: row.get(6)?,
            sunlight_scale: row.get(7)?,
            sky_scale: row.get(8)?,
            eye_adaptation_strength: row.get(9)?,
            saturation: row.get(10)?,
            brightness: row.get(11)?,
            contrast: row.get(12)?,
            tint_amount: row.get(13)?,
            tint,
            depth_of_field,
        },
    ))
}

/// The names `table` actually has. Empty when the table is absent.
fn table_column_names(connection: &Connection, table: &str) -> Vec<String> {
    let sql = format!("SELECT name FROM pragma_table_info('{table}')");
    let Ok(mut statement) = connection.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

fn read_weathers(connection: &Connection) -> HashMap<u32, Weather> {
    // The `DATA` columns and the links are additive: a database converted before them reads
    // NULL and every consumer keeps its fallback, as with the other optional environment tables.
    let known = table_column_names(connection, "weathers");
    let column = |name: &str| {
        if known.iter().any(|known| known == name) {
            name.to_owned()
        } else {
            format!("NULL AS {name}")
        }
    };
    let data: Vec<String> = WEATHER_DATA_COLUMNS
        .iter()
        .map(|name| column(name))
        .collect();
    let links: Vec<String> = WEATHER_LINK_COLUMNS
        .iter()
        .chain(WEATHER_EXTRA_COLUMNS.iter())
        .map(|name| column(name))
        .collect();
    let mut weathers = read(
        connection,
        &format!(
            "SELECT id, editor_id, fog_day_near, fog_day_far, fog_night_near, fog_night_far, \
             fog_day_power, fog_night_power, fog_day_max, fog_night_max, image_space_sunrise_id, \
             image_space_day_id, image_space_sunset_id, image_space_night_id, {}, {} FROM weathers",
            data.join(", "),
            links.join(", "),
        ),
        "weathers",
        |row| {
            Ok((
                row.get(0)?,
                Weather {
                    editor_id: row.get(1)?,
                    fog: WeatherFog {
                        day_near: row.get(2)?,
                        day_far: row.get(3)?,
                        night_near: row.get(4)?,
                        night_far: row.get(5)?,
                        day_power: row.get(6)?,
                        night_power: row.get(7)?,
                        day_max: row.get(8)?,
                        night_max: row.get(9)?,
                    },
                    image_spaces: [row.get(10)?, row.get(11)?, row.get(12)?, row.get(13)?],
                    data: WeatherData {
                        wind_speed: row.get(14)?,
                        transition_delta: row.get(15)?,
                        sun_glare: row.get(16)?,
                        sun_damage: row.get(17)?,
                        precipitation_begin: row.get(18)?,
                        precipitation_end: row.get(19)?,
                        lightning_begin: row.get(20)?,
                        lightning_end: row.get(21)?,
                        lightning_frequency: row.get(22)?,
                        classification_flags: row.get(23)?,
                        lightning_color: rgb(row, 24)?,
                        visual_effect_begin: row.get(27)?,
                        visual_effect_end: row.get(28)?,
                        wind_direction: row.get(29)?,
                        wind_direction_range: row.get(30)?,
                    },
                    precipitation: row.get(31)?,
                    visual_effect: row.get(32)?,
                    sky_static: row.get(33)?,
                    sun_glare_lens: row.get(34)?,
                    volumetric_lighting: [row.get(35)?, row.get(36)?, row.get(37)?, row.get(38)?],
                    disabled_cloud_layers: row.get(39)?,
                    ..Default::default()
                },
            ))
        },
    );
    for (weather, color_type, time, color) in read_rows(
        connection,
        "SELECT weather_id, color_type, time_of_day, r, g, b FROM weather_colors",
        "weather_colors",
        |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                [row.get(3)?, row.get(4)?, row.get(5)?],
            ))
        },
    ) {
        if let (Some(entry), Some(time)) = (weathers.get_mut(&weather), TimeOfDay::parse(&time)) {
            entry.colors.insert((color_type, time), color);
        }
    }
    for (weather, time, block) in read_rows(
        connection,
        &format!(
            "SELECT weather_id, time_of_day, {} FROM weather_directional_ambient",
            dalc_columns("")
        ),
        "weather_directional_ambient",
        |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, String>(1)?,
                dalc(row, 2)?,
            ))
        },
    ) {
        if let (Some(entry), Some(time), Some(block)) =
            (weathers.get_mut(&weather), TimeOfDay::parse(&time), block)
        {
            entry.directional_ambient.insert(time, block);
        }
    }
    weathers
}

fn read<T>(
    connection: &Connection,
    sql: &str,
    table: &str,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<(u32, T)>,
) -> HashMap<u32, T> {
    read_rows(connection, sql, table, map).into_iter().collect()
}

fn read_rows<T>(
    connection: &Connection,
    sql: &str,
    table: &str,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Vec<T> {
    try_read_rows(connection, sql, map).unwrap_or_else(|error| {
        info!("environment: no usable `{table}` table ({error}); authored fields unavailable");
        Vec::new()
    })
}

fn try_read_rows<T>(
    connection: &Connection,
    sql: &str,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    connection.prepare(sql).and_then(|mut statement| {
        statement
            .query_map([], map)?
            .collect::<rusqlite::Result<Vec<_>>>()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An older pack's `cell_lighting` has fewer columns, or no table exists: the catalog reports
    /// the table as unavailable, which is not the same as a table without a row for a cell.
    #[test]
    fn cell_lighting_availability_follows_what_can_be_read() {
        let connection = Connection::open_in_memory().unwrap();
        assert!(!EnvironmentCatalog::from_connection(&connection).has_cell_lighting_table());
        connection
            .execute_batch("CREATE TABLE cell_lighting(cell_id INTEGER PRIMARY KEY);")
            .unwrap();
        assert!(!EnvironmentCatalog::from_connection(&connection).has_cell_lighting_table());
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        assert!(EnvironmentCatalog::from_connection(&connection).has_cell_lighting_table());
    }

    /// A child uses the parent climate only when PNAM requests it; cycles are safely absent.
    #[test]
    fn sun_climate_respects_parent_flags_and_bounds_cycles() {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        connection.execute_batch("INSERT INTO worldspaces(id,editor_id,parent_world,flags) VALUES (100,'parent',NULL,0),(101,'inherit',100,0),(102,'own',100,0),(103,'cycle',103,0),(104,'missing',999,0);
            INSERT INTO worldspace_environment(worldspace_id,parent_flags,climate_id) VALUES (100,0,123),(101,16,456),(102,0,456),(103,16,123),(104,16,123);").unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        assert_eq!(catalog.worldspace_climate(101), Some(123));
        assert_eq!(catalog.worldspace_climate(102), Some(456));
        assert_eq!(catalog.worldspace_climate(103), None);
        assert_eq!(catalog.worldspace_climate(104), None);
        assert_eq!(catalog.worldspace_climate(999), None);
    }

    #[test]
    fn worldspace_pnam_resolves_lod_and_keeps_own_nama() {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        connection
            .execute_batch(
                "INSERT INTO worldspaces(id,editor_id,parent_world,flags) VALUES
                    (60,'Tamriel',NULL,0),
                    (101,'WhiterunWorld',60,0),
                    (102,'RiftenWorld',60,0),
                    (103,'KarthspireRedoubtWorld',60,0),
                    (104,'CycleWorld',104,0),
                    (105,'MissingParentWorld',999,0);
                 INSERT INTO worldspace_environment(
                    worldspace_id,parent_flags,lod_multiplier
                 ) VALUES
                    (60, 0, 1.0),
                    (101, 127, 0.25),
                    (102, 119, 1.0),
                    (103, 12, 1.0),
                    (104, 11, 0.5),
                    (105, 11, 0.5);",
            )
            .unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        // 0x7f (127) and 0x77 (119): inherit LOD (0x2), keep own NAMA (0.25 / 1.0).
        assert_eq!(catalog.worldspace_lod(101), Some(60));
        assert_eq!(catalog.worldspace_lod_multiplier(101), Some(0.25));
        assert_eq!(catalog.worldspace_lod(102), Some(60));
        // 0x0c (12): keeps own LOD (0x2 clear).
        assert_eq!(catalog.worldspace_lod(103), Some(103));
        // Cycles and missing parents return None for inherited LOD, while NAMA stays direct.
        for bad in [104, 105, 999] {
            assert_eq!(catalog.worldspace_lod(bad), None);
        }
        assert_eq!(catalog.worldspace_lod_multiplier(104), Some(0.5));
        assert_eq!(catalog.worldspace_lod_multiplier(999), None);
    }

    /// Synthetic optional records are read independently; malformed neighbors preserve good data.
    #[test]
    fn sun_catalog_reads_winning_settings_and_retains_valid_neighbors() {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        connection.execute_batch("INSERT INTO climates(id,sunrise_begin,sunrise_end,sunset_begin,sunset_end) VALUES (123,18,42,108,132),(456,200,1,2,3),(789,NULL,NULL,NULL,NULL);").unwrap();
        for (id, name, value) in [
            (1, "fSunYExtreme", 40.0_f32),
            (2, "fSunZExtreme", -150.0),
            (3, "fSunDirXExtreme", 200.0),
            (4, "fSunAlphaTransTime", 0.5),
            (5, "fSunXExtreme", 0.0),
        ] {
            let bytes = converter::esm::extractors::serialize_subrecords(&[
                (b"EDID".to_vec(), format!("{name}\0").into_bytes()),
                (b"DATA".to_vec(), value.to_le_bytes().to_vec()),
            ]);
            connection.execute("INSERT INTO records(form_id,record_type,load_order,data) VALUES(?1,'GMST',0,?2)",rusqlite::params![id,bytes]).unwrap();
        }
        connection.execute("INSERT INTO records(form_id,record_type,load_order,data) VALUES(6,'GMST',0,X'010203')",[]).unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        assert_eq!(
            catalog.sun_timing(123),
            Some(crate::sun::SunTiming([18, 42, 108, 132]))
        );
        assert_eq!(catalog.sun_timing(456), None);
        assert_eq!(catalog.sun_timing(789), None);
        // The invalid fSunXExtreme record (0.0) leaves that key absent; nothing replaces it.
        assert_eq!(
            catalog.sun_settings(),
            [None, Some(40.0), Some(-150.0), Some(200.0), Some(0.5)]
        );
    }

    #[test]
    fn a_database_without_the_tables_gives_an_empty_catalog() {
        let connection = Connection::open_in_memory().unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        assert!(catalog.cell_lighting(1).is_none());
        assert!(catalog.worldspace(1).is_none());
        assert!(catalog.weather(1).is_none());
        assert!(catalog.climate_weathers(1).is_empty());
    }

    #[test]
    fn a_table_of_another_shape_gives_an_empty_catalog() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE cell_lighting(cell_id INTEGER PRIMARY KEY, ambient_r INTEGER);
                 INSERT INTO cell_lighting VALUES(1, 2);
                 CREATE TABLE worldspace_environment(worldspace_id INTEGER PRIMARY KEY);
                 INSERT INTO worldspace_environment VALUES(60);
                 CREATE TABLE weathers(id INTEGER PRIMARY KEY);
                 INSERT INTO weathers VALUES(7);",
            )
            .unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        assert!(catalog.cell_lighting(1).is_none());
        assert!(catalog.worldspace(60).is_none());
        assert!(catalog.weather(7).is_none());
    }

    #[test]
    fn published_weather_data_and_links_reach_the_catalog() {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        connection
            .execute_batch(
                "INSERT INTO weathers(id, editor_id, fog_day_near, fog_day_far, fog_night_near, \
                 fog_night_far, fog_day_power, fog_night_power, fog_day_max, fog_night_max, \
                 image_space_sunrise_id, image_space_day_id, image_space_sunset_id, \
                 image_space_night_id, wind_speed, transition_delta, sun_glare, sun_damage, \
                 precipitation_begin, precipitation_end, lightning_begin, lightning_end, \
                 lightning_frequency, classification_flags, lightning_r, lightning_g, \
                 lightning_b, visual_effect_begin, visual_effect_end, wind_direction, \
                 wind_direction_range, precipitation_id, visual_effect_id, sky_static_id, \
                 sun_glare_lens_id, volumetric_lighting_sunrise_id, volumetric_lighting_day_id, \
                 volumetric_lighting_sunset_id, volumetric_lighting_night_id, \
                 disabled_cloud_layers) \
                 VALUES (2074, 'SkyrimClear', 0, 80000, 0, 40000, 0.4, 0.4, 0.85, 0.85, \
                 101, 102, 103, 104, 25, 125, 255, 0, 6, 7, 8, 9, 10, 1, 200, 100, 50, \
                 15, 16, 200, 10, 900, 901, 902, 903, 904, 905, 906, 907, 4024925952);",
            )
            .unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        let weather = catalog.weather(2074).unwrap();
        assert_eq!(weather.data.wind_speed, Some(25));
        assert_eq!(weather.data.transition_delta, Some(125));
        assert_eq!(weather.data.sun_glare, Some(255));
        assert_eq!(weather.data.sun_damage, Some(0));
        assert_eq!(weather.data.precipitation_begin, Some(6));
        assert_eq!(weather.data.precipitation_end, Some(7));
        assert_eq!(weather.data.lightning_begin, Some(8));
        assert_eq!(weather.data.lightning_end, Some(9));
        assert_eq!(weather.data.lightning_frequency, Some(10));
        assert_eq!(weather.data.classification_flags, Some(1));
        assert_eq!(weather.data.lightning_color, Some([200, 100, 50]));
        assert_eq!(weather.data.visual_effect_begin, Some(15));
        assert_eq!(weather.data.visual_effect_end, Some(16));
        assert_eq!(weather.data.wind_direction, Some(200));
        assert_eq!(weather.data.wind_direction_range, Some(10));
        assert_eq!(weather.precipitation, Some(900));
        assert_eq!(weather.visual_effect, Some(901));
        assert_eq!(weather.sky_static, Some(902));
        assert_eq!(weather.sun_glare_lens, Some(903));
        assert_eq!(
            weather.volumetric_lighting,
            [Some(904), Some(905), Some(906), Some(907)]
        );
        assert_eq!(weather.disabled_cloud_layers, Some(4_024_925_952));
    }

    /// A raw source row: `SkyrimClear` as the v0.1.0 candidate pack stores it (read with
    /// `sqlite3 -readonly`, `select * from weathers where editor_id='SkyrimClear'`). Every
    /// value below is copied from that row, NULL links included, so a column swap or a wrong
    /// type shows here. The distinct-value test above guards the column order.
    #[test]
    fn the_skyrim_clear_row_from_a_real_pack_reads_back_unchanged() {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        connection
            .execute_batch(
                "INSERT INTO weathers(id, editor_id, fog_day_near, fog_day_far, fog_night_near, \
                 fog_night_far, fog_day_power, fog_night_power, fog_day_max, fog_night_max, \
                 wind_speed, transition_delta, sun_glare, sun_damage, precipitation_begin, \
                 precipitation_end, lightning_begin, lightning_end, lightning_frequency, \
                 classification_flags, lightning_r, lightning_g, lightning_b, \
                 visual_effect_begin, visual_effect_end, wind_direction, wind_direction_range, \
                 disabled_cloud_layers, precipitation_id, visual_effect_id, sky_static_id, \
                 sun_glare_lens_id, image_space_sunrise_id, image_space_day_id, \
                 image_space_sunset_id, image_space_night_id, volumetric_lighting_sunrise_id, \
                 volumetric_lighting_day_id, volumetric_lighting_sunset_id, \
                 volumetric_lighting_night_id) \
                 VALUES (2074, 'SkyrimClear', 0.0, 80000.0, 0.0, 40000.0, 0.40000000596046448, \
                 0.40000000596046448, 0.85000002384185791, 0.85000002384185791, 25, 125, 191, \
                 255, 0, 0, 0, 0, 255, 1, 0, 0, 0, 0, 0, 43, 43, 4024925952, NULL, NULL, \
                 1098961, NULL, 819720, 77704, 819721, 819722, 16780627, 16780625, 16780626, \
                 16780632);",
            )
            .unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        let weather = catalog.weather(2074).unwrap();
        assert_eq!(weather.editor_id.as_deref(), Some("SkyrimClear"));
        assert_eq!(weather.fog.day_far, Some(80_000.0));
        assert_eq!(weather.fog.night_far, Some(40_000.0));
        assert_eq!(
            weather.image_spaces,
            [Some(819_720), Some(77_704), Some(819_721), Some(819_722)]
        );
        let data = weather.data;
        assert_eq!(
            (
                data.wind_speed,
                data.transition_delta,
                data.sun_glare,
                data.sun_damage
            ),
            (Some(25), Some(125), Some(191), Some(255))
        );
        assert_eq!(data.lightning_frequency, Some(255));
        assert_eq!(data.classification_flags, Some(1));
        assert_eq!(data.lightning_color, Some([0, 0, 0]));
        assert_eq!(
            (data.wind_direction, data.wind_direction_range),
            (Some(43), Some(43))
        );
        assert_eq!(weather.precipitation, None);
        assert_eq!(weather.visual_effect, None);
        assert_eq!(weather.sky_static, Some(1_098_961));
        assert_eq!(weather.sun_glare_lens, None);
        assert_eq!(
            weather.volumetric_lighting,
            [
                Some(16_780_627),
                Some(16_780_625),
                Some(16_780_626),
                Some(16_780_632)
            ]
        );
        assert_eq!(weather.disabled_cloud_layers, Some(4_024_925_952));
    }

    #[test]
    fn a_weathers_table_without_the_data_columns_still_reads_fog() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE weathers(id INTEGER PRIMARY KEY, editor_id TEXT, fog_day_near REAL, \
                 fog_day_far REAL, fog_night_near REAL, fog_night_far REAL, fog_day_power REAL, \
                 fog_night_power REAL, fog_day_max REAL, fog_night_max REAL, \
                 image_space_sunrise_id INTEGER, image_space_day_id INTEGER, \
                 image_space_sunset_id INTEGER, image_space_night_id INTEGER);
                 INSERT INTO weathers VALUES(1, 'Old', 0, 100, 0, 50, 0.2, 0.3, 0.4, 0.5, \
                 NULL, NULL, NULL, NULL);",
            )
            .unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        let weather = catalog.weather(1).unwrap();
        assert_eq!(weather.fog.day_far, Some(100.0));
        assert_eq!(weather.fog.night_power, Some(0.3));
        assert_eq!(weather.data, WeatherData::default());
        assert_eq!(weather.precipitation, None);
        assert_eq!(weather.volumetric_lighting, [None; 4]);
        assert_eq!(weather.disabled_cloud_layers, None);
    }

    #[test]
    fn optional_dalc_fields_survive_weather_template_and_cell_reads() {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();

        let cases = [
            ("24-byte", 18, true),
            ("28-byte", 21, true),
            ("32-byte", 22, true),
            ("incomplete-colors", 17, false),
        ];
        for (index, (name, value_count, _)) in cases.into_iter().enumerate() {
            let cell_id = 100 + index as u32;
            let template_id = 200 + index as u32;
            let weather_id = 300 + index as u32;
            connection
                .execute("INSERT INTO cell_lighting(cell_id) VALUES (?1)", [cell_id])
                .unwrap();
            connection
                .execute(
                    "INSERT INTO lighting_templates(id) VALUES (?1)",
                    [template_id],
                )
                .unwrap();
            connection
                .execute("INSERT INTO weathers(id) VALUES (?1)", [weather_id])
                .unwrap();
            connection
                .execute(
                    "INSERT INTO weather_directional_ambient(weather_id, time_of_day) VALUES (?1, 'day')",
                    [weather_id],
                )
                .unwrap();

            let seed = 40 + index as u8 * 40;
            for (table, key, prefix) in [
                ("cell_lighting", cell_id, "dalc_"),
                ("lighting_templates", template_id, "subrecord_dalc_"),
                ("weather_directional_ambient", weather_id, ""),
            ] {
                let columns: Vec<_> = dalc_columns(prefix).split(',').map(str::to_owned).collect();
                let updates = columns
                    .iter()
                    .enumerate()
                    .map(|(column_index, column)| {
                        if column_index < value_count {
                            let value = if column_index == 21 {
                                format!("{}", 2.5 + index as f32)
                            } else {
                                (seed + column_index as u8).to_string()
                            };
                            format!("{column}={value}")
                        } else {
                            format!("{column}=NULL")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let key_column = match table {
                    "cell_lighting" => "cell_id",
                    "lighting_templates" => "id",
                    _ => "weather_id",
                };
                connection
                    .execute(
                        &format!("UPDATE {table} SET {updates} WHERE {key_column}=?1"),
                        [key],
                    )
                    .unwrap_or_else(|error| panic!("{name} {table}: {error}"));
            }
        }

        let catalog = EnvironmentCatalog::from_connection(&connection);
        for (index, (_, _, complete)) in cases.into_iter().enumerate() {
            let seed = 40 + index as u8 * 40;
            let expected = complete.then(|| DirectionalAmbient {
                colors: std::array::from_fn(|color| {
                    std::array::from_fn(|channel| seed + (color * 3 + channel) as u8)
                }),
                specular: (cases[index].1 >= 21)
                    .then(|| std::array::from_fn(|channel| seed + (18 + channel) as u8)),
                scale: (cases[index].1 == 22).then_some(2.5 + index as f32),
            });
            assert_eq!(
                catalog
                    .cell_lighting(100 + index as u32)
                    .unwrap()
                    .lighting
                    .directional_ambient,
                expected,
                "cell lighting case {}",
                cases[index].0
            );
            assert_eq!(
                catalog
                    .lighting_template(200 + index as u32)
                    .unwrap()
                    .directional_ambient,
                expected,
                "lighting template case {}",
                cases[index].0
            );
            assert_eq!(
                catalog
                    .weather(300 + index as u32)
                    .unwrap()
                    .directional_ambient
                    .get(&TimeOfDay::Day)
                    .copied(),
                expected,
                "weather case {}",
                cases[index].0
            );
        }
    }

    /// The tables exactly as the converter creates them, read back through the catalog.
    #[test]
    fn reads_the_converter_tables() {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        let dalc = |prefix: &str| {
            dalc_columns(prefix)
                .split(',')
                .enumerate()
                .map(|(index, column)| format!("{column}={}", index + 1))
                .collect::<Vec<_>>()
                .join(",")
        };
        connection
            .execute_batch(&format!(
                "INSERT INTO cell_lighting(cell_id, lighting_template_id, ambient_r, ambient_g, ambient_b,
                     fog_near, inherit_flags, dalc_x_pos_r, dalc_x_pos_g, dalc_x_pos_b)
                 VALUES(0x1000, 0x2000, 10, 20, 30, 64.5, 1024, 1, 2, 3);
                 INSERT INTO worldspace_environment(worldspace_id, data_flags, climate_id, music_id)
                 VALUES(60, 32, 0x3000, 0x4000);
                 INSERT INTO lighting_templates(id, editor_id, fog_far) VALUES(0x2000, 'Template', 9000);
                 UPDATE lighting_templates SET {} WHERE id=0x2000;
                 INSERT INTO weathers(id, editor_id, fog_day_near, fog_day_far, image_space_day_id)
                 VALUES(0x81A, 'SkyrimClear', 1024, 200000, 0x5000);
                 INSERT INTO weather_colors VALUES(0x81A, 'sunlight', 'day', 255, 240, 200);
                 INSERT INTO weather_directional_ambient(weather_id, time_of_day) VALUES(0x81A, 'day');
                 UPDATE weather_directional_ambient SET {} WHERE weather_id=0x81A;
                 INSERT INTO image_spaces(id, saturation, tint_amount, tint_r, tint_g, tint_b)
                 VALUES(0x5000, 1.5, 0.25, 0.5, 0.75, 1.0);
                 INSERT INTO climate_weathers VALUES(0x3000, 1, 0x81B, 20, NULL);
                 INSERT INTO climate_weathers VALUES(0x3000, 0, 0x81A, 80, 0x6000);",
                dalc("subrecord_dalc_"),
                dalc("")
            ))
            .unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);

        let cell = catalog.cell_lighting(0x1000).unwrap();
        assert_eq!(cell.lighting_template, Some(0x2000));
        assert_eq!(cell.lighting.ambient, Some([10, 20, 30]));
        assert_eq!(cell.lighting.fog_near, Some(64.5));
        assert_eq!(cell.inherit_flags, Some(1024));
        assert_eq!(cell.lighting.directional, None);
        assert_eq!(
            cell.lighting.directional_ambient, None,
            "one direction alone is not a full block"
        );

        let world = catalog.worldspace(60).unwrap();
        assert_eq!(world.data_flags, Some(32));
        assert_eq!(world.climate, Some(0x3000));
        assert_eq!(world.music, Some(0x4000));

        let template = catalog.lighting_template(0x2000).unwrap();
        assert_eq!(template.lighting.fog_far, Some(9000.0));
        let block = template.directional_ambient.unwrap();
        assert_eq!(block.colors[0], [1, 2, 3]);
        assert_eq!(block.specular, Some([19, 20, 21]));
        assert_eq!(block.scale, Some(22.0));

        let weather = catalog.weather(0x81A).unwrap();
        assert_eq!(weather.editor_id.as_deref(), Some("SkyrimClear"));
        assert_eq!(weather.fog.day_far, Some(200_000.0));
        assert_eq!(weather.image_spaces[1], Some(0x5000));
        assert_eq!(
            weather.color("sunlight", TimeOfDay::Day),
            Some([255, 240, 200])
        );
        assert_eq!(weather.color("sunlight", TimeOfDay::Night), None);
        assert_eq!(
            weather.directional_ambient[&TimeOfDay::Day].colors[5],
            [16, 17, 18]
        );

        let image_space = catalog.image_space(0x5000).unwrap();
        assert_eq!(image_space.saturation, Some(1.5));
        assert_eq!(image_space.tint, Some([0.5, 0.75, 1.0]));

        let climate = catalog.climate_weathers(0x3000);
        assert_eq!(climate.len(), 2);
        assert_eq!(climate[0].weather, Some(0x81A), "authored order");
        assert_eq!(climate[0].chance_global, Some(0x6000));
        assert_eq!(climate[1].chance, 20);
    }

    #[test]
    fn worldspace_no_grass_honours_wrld_data_bit_0x80() {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        connection
            .execute_batch(
                "INSERT INTO worldspace_environment(worldspace_id, data_flags) VALUES
                    (1, 128),
                    (2, 129),
                    (3, 127),
                    (4, 0),
                    (5, NULL);",
            )
            .unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        assert!(catalog.worldspace_no_grass(1));
        assert!(catalog.worldspace_no_grass(2));
        assert!(!catalog.worldspace_no_grass(3));
        assert!(!catalog.worldspace_no_grass(4));
        assert!(!catalog.worldspace_no_grass(5));
        assert!(!catalog.worldspace_no_grass(99));
    }

    #[test]
    fn single_pass_cell_environment_and_image_spaces_match_reduced_schemas() {
        let full = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&full).unwrap();
        full.execute_batch(
            "INSERT INTO cell_environment(cell_id, data_flags, image_space_id) VALUES (10, 3, 200);
             INSERT INTO image_spaces(id, saturation, dof_strength, dof_distance, dof_range)
             VALUES (200, 1.25, 0.5, 100.0, 250.0);",
        )
        .unwrap();
        let full_catalog = EnvironmentCatalog::from_connection(&full);
        assert_eq!(full_catalog.cell_flags(10), Some(3));
        assert_eq!(full_catalog.cell_image_space(10), Some(Some(200)));
        let imgs = full_catalog.image_space(200).unwrap();
        assert_eq!(imgs.saturation, Some(1.25));
        assert_eq!(
            imgs.depth_of_field,
            [Some(0.5), Some(100.0), Some(250.0), None]
        );

        let reduced = Connection::open_in_memory().unwrap();
        reduced
            .execute_batch(
                "CREATE TABLE cell_environment(cell_id INTEGER PRIMARY KEY, data_flags INTEGER);
                 INSERT INTO cell_environment VALUES (10, 3);
                 CREATE TABLE image_spaces(
                     id INTEGER PRIMARY KEY, eye_adaptation_speed REAL, bloom_blur_radius REAL,
                     bloom_threshold REAL, bloom_scale REAL, receive_bloom_threshold REAL,
                     white REAL, sunlight_scale REAL, sky_scale REAL, eye_adaptation_strength REAL,
                     saturation REAL, brightness REAL, contrast REAL, tint_amount REAL,
                     tint_r REAL, tint_g REAL, tint_b REAL
                 );
                 INSERT INTO image_spaces(id, saturation) VALUES (200, 1.25);",
            )
            .unwrap();
        let reduced_catalog = EnvironmentCatalog::from_connection(&reduced);
        assert_eq!(reduced_catalog.cell_flags(10), Some(3));
        assert_eq!(reduced_catalog.cell_image_space(10), None);
        let reduced_imgs = reduced_catalog.image_space(200).unwrap();
        assert_eq!(reduced_imgs.saturation, Some(1.25));
        assert_eq!(reduced_imgs.depth_of_field, [None; 4]);
    }

    fn insert_glob(
        connection: &Connection,
        form_id: u32,
        load_order: i32,
        edid: Option<&str>,
        fltv: Option<&[u8]>,
    ) {
        let mut subrecords = Vec::new();
        if let Some(name) = edid {
            subrecords.push((b"EDID".to_vec(), format!("{name}\0").into_bytes()));
        }
        if let Some(bytes) = fltv {
            subrecords.push((b"FLTV".to_vec(), bytes.to_vec()));
        }
        let data = converter::esm::extractors::serialize_subrecords(&subrecords);
        connection
            .execute(
                "INSERT INTO records(form_id, record_type, load_order, data) VALUES(?1, 'GLOB', ?2, ?3)",
                rusqlite::params![form_id, load_order, data],
            )
            .unwrap();
    }

    #[test]
    fn glob_clock_reads_form_id_case_insensitive_edid_and_load_order() {
        let empty = Connection::open_in_memory().unwrap();
        let empty_catalog = EnvironmentCatalog::from_connection(&empty);
        assert_eq!(empty_catalog.game_hour(), None);
        assert_eq!(empty_catalog.timescale(), None);

        // Matched by canonical FormID (0x38, 0x3A) even without an EDID.
        let by_id = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&by_id).unwrap();
        insert_glob(&by_id, 0x38, 0, None, Some(&8.5_f32.to_le_bytes()));
        insert_glob(&by_id, 0x3A, 0, None, Some(&15.0_f32.to_le_bytes()));
        let catalog = EnvironmentCatalog::from_connection(&by_id);
        assert_eq!(catalog.game_hour(), Some(8.5));
        assert_eq!(catalog.timescale(), Some(15.0));

        // Matched by case-insensitive EDID with non-standard FormIDs, and overridden by higher
        // load_order.
        let by_edid = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&by_edid).unwrap();
        insert_glob(
            &by_edid,
            0x1001,
            0,
            Some("gamehour"),
            Some(&6.0_f32.to_le_bytes()),
        );
        insert_glob(
            &by_edid,
            0x1002,
            0,
            Some("TIMESCALE"),
            Some(&10.0_f32.to_le_bytes()),
        );
        insert_glob(
            &by_edid,
            0x1003,
            0,
            Some("OtherGlobal"),
            Some(&99.0_f32.to_le_bytes()),
        );
        insert_glob(
            &by_edid,
            0x38,
            2,
            Some("GameHour"),
            Some(&14.25_f32.to_le_bytes()),
        );
        insert_glob(
            &by_edid,
            0x3A,
            3,
            Some("TimeScale"),
            Some(&0.0_f32.to_le_bytes()),
        );
        let catalog = EnvironmentCatalog::from_connection(&by_edid);
        assert_eq!(catalog.game_hour(), Some(14.25));
        assert_eq!(catalog.timescale(), Some(0.0));
    }

    #[test]
    fn glob_clock_ignores_malformed_and_out_of_range_while_keeping_valid_neighbors() {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        // Valid lower-load-order entries.
        insert_glob(
            &connection,
            0x38,
            0,
            Some("GameHour"),
            Some(&9.5_f32.to_le_bytes()),
        );
        insert_glob(
            &connection,
            0x3A,
            0,
            Some("TimeScale"),
            Some(&25.0_f32.to_le_bytes()),
        );
        // Higher-load-order malformed / out-of-range overrides must be ignored, retaining 9.5 and
        // 25.0.
        insert_glob(&connection, 0x2001, 1, Some("GameHour"), Some(&[1, 2])); // short FLTV
        insert_glob(&connection, 0x2002, 2, Some("GameHour"), None); // missing FLTV
        insert_glob(
            &connection,
            0x2003,
            3,
            Some("GameHour"),
            Some(&24.0_f32.to_le_bytes()),
        );
        insert_glob(
            &connection,
            0x2004,
            4,
            Some("GameHour"),
            Some(&(-0.5_f32).to_le_bytes()),
        );
        insert_glob(
            &connection,
            0x2005,
            5,
            Some("GameHour"),
            Some(&f32::NAN.to_le_bytes()),
        );
        insert_glob(
            &connection,
            0x2006,
            1,
            Some("TimeScale"),
            Some(&(-1.0_f32).to_le_bytes()),
        );
        insert_glob(
            &connection,
            0x2007,
            2,
            Some("TimeScale"),
            Some(&1_000_001.0_f32.to_le_bytes()),
        );
        insert_glob(
            &connection,
            0x2008,
            3,
            Some("TimeScale"),
            Some(&f32::INFINITY.to_le_bytes()),
        );
        connection
            .execute(
                "INSERT INTO records(form_id, record_type, load_order, data) VALUES(0x9999, 'GLOB', 4, X'010203')",
                [],
            )
            .unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        assert_eq!(catalog.game_hour(), Some(9.5));
        assert_eq!(catalog.timescale(), Some(25.0));
    }

    #[test]
    fn glob_clock_ignores_subset_nonplacement_deletions() {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        connection
            .execute(
                "CREATE TABLE IF NOT EXISTS subset_nonplacement_deletions (form_id INTEGER PRIMARY KEY)",
                [],
            )
            .unwrap();
        insert_glob(
            &connection,
            0x38,
            0,
            Some("GameHour"),
            Some(&23.0_f32.to_le_bytes()),
        );
        insert_glob(
            &connection,
            0x3A,
            0,
            Some("TimeScale"),
            Some(&12.0_f32.to_le_bytes()),
        );
        connection
            .execute(
                "INSERT INTO subset_nonplacement_deletions(form_id) VALUES (?1)",
                [0x38_u32],
            )
            .unwrap();
        let catalog = EnvironmentCatalog::from_connection(&connection);
        assert_eq!(catalog.game_hour(), None);
        assert_eq!(catalog.timescale(), Some(12.0));
    }
}
