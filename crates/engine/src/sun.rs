//! Clock/climate driven directional light geometry; shading and the sky palette stay separate.
//!
//! The sun path is the retail one, traced in SkyrimSE.exe 1.7.104.0 `0x14041bd90` (registry
//! RF-SUN-001 to RF-SUN-004, `rea-20261114/q4-sun.md`). Every value is read from the pack: the five
//! sun GMSTs (RF-SUN-003) and the worldspace climate TNAM (RF-SUN-001). A GMST the pack lacks takes
//! the retail exe default (`EXE_SUN_DEFAULTS`), so the same retail formula still runs. A world with
//! no climate timing has no sunrise or sunset: it gets no sun path and [`sun_rotation`] gives its
//! sun no authored direction (identity rotation).

use crate::{config::EngineConfig, streaming::ActiveSpace, world::environment::EnvironmentCatalog};
use bevy::{
    light::{CascadeShadowConfig, CascadeShadowConfigBuilder},
    prelude::*,
};

/// Retail `GameHour` (GLOB record, form id 0x38, editor id `GameHour`): 8.0 in the registered pack
/// data. It is the default start hour and the replacement for a non-finite hour. The matching
/// `TimeScale` record (GLOB 0x3A, editor id `TimeScale`) is 20.0; see `EngineConfig::timescale`.
pub const RETAIL_GAME_HOUR: f64 = 8.0;

/// GMST names in `SunSettings` order; the same names may be explicitly overridden in `[Sky]` INI
/// files (an engine extension; retail reads only the GMSTs). RF-SUN-003.
pub const SUN_KEYS: [&str; 5] = [
    "fSunXExtreme",
    "fSunYExtreme",
    "fSunZExtreme",
    "fSunDirXExtreme",
    "fSunAlphaTransTime",
];

/// The five sun GMSTs, read from the pack (RF-SUN-003):
/// `[0]` `fSunXExtreme`, the east-west half-span of the sun path (Skyrim.esm 400, GMST 0x12FC9);
/// `[1]` `fSunYExtreme`, the constant north offset of the path (40, 0x12FCB);
/// `[2]` `fSunZExtreme`, the vertical component of the light direction (-150, 0x12FCA);
/// `[3]` `fSunDirXExtreme`, the scale of the horizontal light direction (200, 0x93FA8);
/// `[4]` `fSunAlphaTransTime`, the fade window in hours around the sunrise and sunset midpoints
/// (0.5, 0x10FDC3). These are the sun path itself. The Skyrim.esm numbers above are for reference;
/// the code reads the pack and uses `EXE_SUN_DEFAULTS` only for a GMST the pack lacks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SunSettings(pub [f32; 5]);

/// The retail exe defaults of the five sun settings, used only for a GMST the pack lacks (Skyrim.esm
/// values win over them; RF-SUN-003, `rea-20261114/q4-sun.md` GMST table). The data addresses were
/// confirmed against the exe settings dump (record addresses 0x14209e940, 0x14209e958, 0x14209e970,
/// 0x14209e988, 0x14209e9a0; value at record + 8) and match the PR #214 research note
/// `skyrim-native-sun-trajectory-20261010`:
/// `fSunXExtreme` 400 (0x14209E960), `fSunYExtreme` 25 (0x14209E978), `fSunZExtreme` -100
/// (0x14209E990), `fSunDirXExtreme` 400 (0x14209E9A8), `fSunAlphaTransTime` 2.0 (0x14209E948).
pub const EXE_SUN_DEFAULTS: SunSettings = SunSettings([400.0, 25.0, -100.0, 400.0, 2.0]);

impl SunSettings {
    /// Validate each setting before accepting it from optional records or INI input.
    /// Bounds avoid zero division/degenerate vectors and leave ample room for modded paths.
    pub fn valid(index: usize, value: f32) -> bool {
        value.is_finite()
            && match index {
                0 | 2 => (0.001..=1_000_000.0).contains(&value.abs()),
                1 | 3 => value.abs() <= 1_000_000.0,
                4 => (0.0..24.0).contains(&value),
                _ => false,
            }
    }

    /// Take each value from a validated explicit override, else the pack's GMST, else the retail
    /// exe default of that setting (`EXE_SUN_DEFAULTS`).
    pub fn resolve(pack: [Option<f32>; 5], overrides: [Option<f32>; 5]) -> Self {
        let mut values = EXE_SUN_DEFAULTS.0;
        for (index, value) in values.iter_mut().enumerate() {
            if let Some(found) = overrides[index]
                .filter(|v| Self::valid(index, *v))
                .or(pack[index].filter(|v| Self::valid(index, *v)))
            {
                *value = found;
            }
        }
        Self(values)
    }
}

/// Climate TNAM boundaries (sunrise begin, sunrise end, sunset begin, sunset end) in ten-minute
/// units, so one unit is 1/6 hour (RF-SUN-001, `0x141869dd8`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SunTiming(pub [u8; 4]);

impl SunTiming {
    /// Accept ordered same-day transitions; a malformed climate gets no sun path and warns at load.
    pub fn valid(self) -> bool {
        let [a, b, c, d] = self.0;
        a <= b
            && b < c
            && c <= d
            && d <= 144
            && u16::from(c) + u16::from(d) - u16::from(a) - u16::from(b) < 288
    }
}

/// The day window of the retail sun update (RF-SUN-001): sunrise and sunset midpoints, the fade
/// half-width `T/2` (`T` = `fSunAlphaTransTime`), `A = riseMid - T/2` and `B = setMid + T/2`.
struct SunDay {
    rise_mid: f64,
    set_mid: f64,
    half_trans: f64,
    a: f64,
    b: f64,
}

impl SunDay {
    fn new(timing: SunTiming, settings: SunSettings) -> Option<Self> {
        if !timing.valid() || (0..5).any(|i| !SunSettings::valid(i, settings.0[i])) {
            return None;
        }
        let [rise_begin, rise_end, set_begin, set_end] = timing.0.map(|v| f64::from(v) / 6.0);
        let rise_mid = (rise_begin + rise_end) * 0.5;
        let set_mid = (set_begin + set_end) * 0.5;
        let half_trans = f64::from(settings.0[4]) * 0.5;
        let (a, b) = (rise_mid - half_trans, set_mid + half_trans);
        // The window must be a proper part of one day.
        ((0.0..24.0).contains(&(b - a)) && b > a).then_some(Self {
            rise_mid,
            set_mid,
            half_trans,
            a,
            b,
        })
    }

    /// Hours since `A`, wrapped to `[0, 24)`.
    fn elapsed(&self, hour: f64) -> f64 {
        let hour = if hour.is_finite() {
            hour
        } else {
            RETAIL_GAME_HOUR
        };
        (hour - self.a).rem_euclid(24.0)
    }
}

/// The sun's east-west position `x` in `[-X, X]` (RF-SUN-001). By day `u` runs 0..1 from `A` to
/// `B` and `x = (1 - 2u) * X` (east to west). At night `u` runs 0..1 from `B` back to `A` and
/// `x = (2u - 1) * X` (west to east).
fn sun_x(day: &SunDay, hour: f64, x_extreme: f64) -> f64 {
    let elapsed = day.elapsed(hour);
    let length = day.b - day.a;
    if elapsed < length {
        (1.0 - 2.0 * elapsed / length) * x_extreme
    } else {
        (2.0 * (elapsed - length) / (24.0 - length) - 1.0) * x_extreme
    }
}

/// Unit vector toward the sun in engine +Y-up space; light rays travel in the opposite direction.
///
/// Retail light direction (RF-SUN-002, `0x14041c49d` to `0x14041c540`): the direction the light
/// travels is `normalize(-(DirX/X) * x, -(DirX/X) * Y, Z)`; this function returns its negation.
/// The light keeps this geometry at night, so it never drops below the sunrise elevation; the
/// night look comes from the weather's night colours, not from this vector. `None` when an input
/// is invalid. A non-finite hour counts as the retail `GameHour` record (GLOB 0x38).
pub fn sun_direction(hour: f64, timing: SunTiming, settings: SunSettings) -> Option<Vec3> {
    let day = SunDay::new(timing, settings)?;
    let [x_extreme, y_extreme, z_extreme, dir_x_extreme, _] = settings.0.map(f64::from);
    let x = sun_x(&day, hour, x_extreme);
    let scale = dir_x_extreme / x_extreme;
    let toward_sun = bevy::math::DVec3::new(scale * x, scale * y_extreme, -z_extreme);
    let direction = toward_sun.try_normalize()?;
    Some(Vec3::from_array(
        shared::coordinates::creation_to_runtime_vector(direction.as_vec3().to_array()),
    ))
}

/// Sun visibility alpha (RF-SUN-004, `0x14041bd90`): 0 outside `[A, B]`, a linear ramp from 0 to 1
/// over `riseMid` +- `T/2`, 1 between the ramps, and a ramp from 1 to 0 over `setMid` +- `T/2`.
/// The visible sun disc and its glare (alpha times the weather byte at `+0x668` over 255) are not
/// part of this change, so nothing consumes this value yet.
pub fn sun_alpha(hour: f64, timing: SunTiming, settings: SunSettings) -> Option<f32> {
    let day = SunDay::new(timing, settings)?;
    let elapsed = day.elapsed(hour);
    let length = day.b - day.a;
    if elapsed > length {
        return Some(0.0);
    }
    let hour = day.a + elapsed;
    let width = 2.0 * day.half_trans;
    let alpha = if width <= 0.0 {
        1.0
    } else if hour < day.rise_mid + day.half_trans {
        (hour - (day.rise_mid - day.half_trans)) / width
    } else if hour > day.set_mid - day.half_trans {
        ((day.set_mid + day.half_trans) - hour) / width
    } else {
        1.0
    };
    Some(alpha.clamp(0.0, 1.0) as f32)
}

/// Game hour, days and game seconds per real second. Capture/benchmark runs freeze this at launch.
#[derive(Resource, Debug, Clone, Copy)]
pub struct GameClock {
    pub hour: f64,
    /// Midnights since the start.
    pub days: f64,
    pub timescale: f64,
}

impl GameClock {
    /// Start at the requested hour; automated captures must not drift while streaming settles.
    pub fn from_config(config: &EngineConfig) -> Self {
        let frozen = config.shots.is_some()
            || config.acceptance_screenshot.is_some()
            || config.is_benchmark_run()
            || config.benchmark_only
            || config.matched_route.is_some();
        Self {
            hour: config.game_hour,
            days: 0.0,
            timescale: if frozen { 0.0 } else { config.timescale },
        }
    }

    /// Advance smoothly using double precision, including a clean midnight wrap.
    pub fn advance(&mut self, seconds: f64) {
        let hour = self.hour + seconds * self.timescale / 3600.0;
        self.days += (hour / 24.0).floor();
        self.hour = hour.rem_euclid(24.0);
    }

    pub fn hour(&self) -> f64 {
        self.hour
    }

    /// Midnights since the start.
    pub fn days(&self) -> f64 {
        self.days
    }
}

/// Marks the world's sun so fixture and other directional lights are never rotated accidentally.
#[derive(Component)]
pub struct SunLight;

/// The sun rotation of a world that has no sun path: no authored direction exists, so the light
/// keeps Bevy's own orientation and nothing is invented. Retail worlds always carry climate
/// timing, so this is not retail behaviour (a fixture and benchmark path). Setup and the runtime
/// update both use it, so lighting never depends on travel history.
pub const NO_SUN_ROTATION: Quat = Quat::IDENTITY;

/// Creation units in a metre. A Creation unit is about 1.43 cm, and this engine renders one
/// Creation unit as one Bevy world unit, so a distance a renderer's default expresses in metres
/// is this many times larger here.
pub(crate) const CREATION_UNITS_PER_METRE: f32 = 70.0;

/// The widest cascade count Bevy supports for one light (`MAX_CASCADES_PER_LIGHT`,
/// `bevy_pbr-0.19.0` `src/render/light.rs:228`).
const MAX_SUN_SHADOW_CASCADES: usize = 4;

/// The most cells, from the camera's cell to the far edge of the drawn grid, that
/// [`sun_shadow_cascades`] fits the sun's shadow range to. `--stream-radius` accepts any integer,
/// and a radius of 100000 would ask for a range of hundreds of millions of units, in which the
/// outermost cascade's texels are wider than the cells they are meant to shadow. The engine's own
/// worlds are a handful of cells across, so the cap is far past anything that streams at a usable
/// frame rate: it only keeps a nonsense radius from asking for gigametre cascades.
pub(crate) const SUN_SHADOW_MAX_GRID_CELLS: i32 = 256;

/// The sun's shadow cascades, fitted to a world whose unit is about 1.43 cm.
///
/// # Why the sun cast no shadows
///
/// `DirectionalLight::shadow_maps_enabled` is already true, but without a [`CascadeShadowConfig`]
/// of its own the sun gets Bevy's default, which is built for a metre-scale world: four cascades
/// with a first far bound of 10 and a maximum distance of 150, split geometrically into the far
/// bounds 10 / 24.7 / 60.8 / 150. Read in Creation units that is a shadow map spent on the two
/// metres of ground around the camera, with every house, tree and cell of the streamed world
/// outside the last cascade - the sun lights the scene and none of it falls in shadow.
///
/// # The defaults (#949, #857)
///
/// Retail's count is `iNumSplits=2`, its range is `[Display] fShadowDistance`, its map is
/// `iShadowMapResolution`, and its split starts from `fFirstSliceDistance`. The Mudcrab defaults
/// are in `config.rs`: 2 cascades, 10000 units (`Ultra.ini`), 4096 texels (`Ultra.ini`) and a
/// first slice of 2000 (`Skyrim_Default.ini`). The far bounds come from the retail split
/// ([`retail_cascade_bounds`]), not from Bevy's geometric split.
///
/// # The range
///
/// The range starts as a property of the drawn world:
/// `streaming::plan_cells` requests `config.stream_radius` cells around the camera's cell and keeps
/// them until they leave `config.unload_radius`, which the command line sets one ring wider, so
/// cells - and the geometry they carry - keep drawing out to the unload ring rather than to the
/// requested radius. The camera stands somewhere inside its own cell, so that grid is at most
/// `unload_radius + 1` cells from it to the edge and [sqrt(2)] times that to the far corner, and
/// the grid range is the distance from the camera to that corner, the camera being
/// `config.camera_offset()` above the point it looks at. `[Display] fShadowDistance` caps that
/// range, as it caps retail's. Where the grid is smaller than the distance, it stops at the drawn
/// grid: nothing is drawn past the corner, so a wider range would only spend the same shadow map
/// on coarser cascades. Terrain standing above the ground plane at the corner is further from the
/// camera than the corner and is not accounted for.
/// [SUN_SHADOW_MAX_GRID_CELLS] caps the fit for radii the command line accepts but nothing could
/// stream. At the default `unload_radius` of 3 the grid range is about 23,200 units, so the
/// default 10000-unit distance is the limit.
///
/// # The cost
///
/// The shadow pass draws the union of the cascades, which is the camera's view out to the range, so
/// it draws on the order of what the main pass draws again. A frame rate that suffers is turned back
/// up by, in order of how much they give, the range, the cascade count, and the map size, which is
/// fill rate rather than geometry. The biases are left at Bevy's defaults. Measure that cost rather
/// than assume it: the synthetic scenario (`scripts/phase2-profile.ps1 -Scenario synthetic`) runs
/// this setup without game data, and `docs/roadmap/02-profiling.md` holds the campaign and its
/// regression thresholds.
///
/// [sqrt(2)]: std::f32::consts::SQRT_2
pub(crate) fn sun_shadow_cascades(config: &EngineConfig) -> CascadeShadowConfig {
    sun_shadow_cascades_for(config, config.sun_shadow_cascades, 1.0)
}

/// [`sun_shadow_cascades`] with an explicit cascade count and a multiplier on the whole range, as
/// the settings menu's "Sun shadow cascades" and "Sun shadow-distance multiplier" give them. The
/// count is clamped to 1 through [`MAX_SUN_SHADOW_CASCADES`].
pub(crate) fn sun_shadow_cascades_for(
    config: &EngineConfig,
    cascades: usize,
    distance_scale: f32,
) -> CascadeShadowConfig {
    // Cells draw out to `unload_radius`, one ring past the requested `stream_radius`, and the
    // `+ 1` is the camera's own cell: the grid is `unload_radius` cells around that cell rather
    // than around the camera, which may stand at the far edge of its own. The radius is clamped
    // at both ends: a negative one, which the command line allows, streams nothing and the range
    // derived from it would fall under the first cascade's near distance, while one past
    // [SUN_SHADOW_MAX_GRID_CELLS] is more grid than the shadow map can usefully cover.
    let unload_cells = config.unload_radius.saturating_add(1);
    let cells = unload_cells.clamp(1, SUN_SHADOW_MAX_GRID_CELLS);
    let corner = crate::world::components::CELL_SIZE * cells as f32 * std::f32::consts::SQRT_2;
    let grid_distance = corner.hypot(config.camera_offset().y);
    // `D` of the retail split: the exterior shadow distance, or the grid where code sets none.
    let nominal = config.sun_shadow_distance_limit.unwrap_or(grid_distance);
    let range = grid_distance.min(nominal);
    let scaled_range = range * distance_scale;
    CascadeShadowConfig {
        bounds: retail_cascade_bounds(
            cascades.clamp(1, MAX_SUN_SHADOW_CASCADES),
            config.sun_first_slice_distance,
            nominal * distance_scale,
            scaled_range,
            // A Mudcrab-only cap, to keep the bounds increasing: the split needs the near
            // distance below the range, and `fNearDistance` accepts up to 1000.
            config.near_distance.min(scaled_range * 0.5),
        ),
        // The overlap stays at Bevy's default. Retail's `fSplitOverlap=100` is in units; its
        // fraction for this layout is not derived yet (#949 audit row 8).
        overlap_proportion: CascadeShadowConfigBuilder::default().overlap_proportion,
        minimum_distance: 0.1 * CREATION_UNITS_PER_METRE,
    }
}

/// The far bound of each sun shadow cascade, from retail's split (verified by static reading of
/// 1.7.104, high confidence; skyrim_decomp PR 806, section 2,
/// <https://github.com/Mudcrab-Team/skyrim_decomp/pull/806>).
///
/// `count` is `N` (`iNumSplits`), `first_slice` is `fFirstSliceDistance`, `distance` is `D`
/// (`fShadowDistance`), `range` is `F` (the farthest distance shadowed) and `near` is `n`, the
/// camera near distance (`EngineConfig::near_distance`, `[Display] fNearDistance`). The
/// split fraction is `t0 = min(D / N, max(first_slice, 500)) / D`, and for `N >= 2`
/// `t_i = t0 + (1 - t0) * i / (N - 1)`. The far bound is
/// `E_i = 0.5 * (n * (F / n)^t_i + n + (F - n) * t_i)`, an even mix of a geometric and a linear
/// split. The last bound is `F`. Retail adds `fSplitOverlap` to each bound; Mudcrab uses Bevy's
/// `overlap_proportion` instead, since the units-to-fraction derivation is open (row 8).
///
/// `fFirstSliceDistance` is therefore not the first cascade's end: with `D = 10000`, a first slice
/// of 2000 and `n = 15`, the first bound is about 1030 units. One cascade reaches `range` (retail
/// does not trace that case).
fn retail_cascade_bounds(
    count: usize,
    first_slice: f32,
    distance: f32,
    range: f32,
    near: f32,
) -> Vec<f32> {
    if count <= 1 {
        return vec![range];
    }
    let n = count as f32;
    let t0 = (distance / n).min(first_slice.max(500.0)) / distance;
    (0..count)
        .map(|i| {
            let t = t0 + (1.0 - t0) * i as f32 / (n - 1.0);
            0.5 * (near * (range / near).powf(t) + near + (range - near) * t)
        })
        .collect()
}

/// Rotate toward the evaluated sun unless an explicit Creation bearing/elevation overrides it.
/// Directional lights emit along local -Z, opposite the toward-sun direction. Without an evaluated
/// sun (a world with no climate timing, so no sunrise or sunset) the sun has no authored direction
/// and keeps the identity rotation; no direction is invented. Retail worlds always carry climate
/// timing, so this is not retail behaviour: it affects only fixtures and benchmarks (a test-only
/// path).
pub(crate) fn sun_rotation(config: &EngineConfig, direction: Option<Vec3>) -> Quat {
    let Some((azimuth_degrees, elevation_degrees)) = config.sun_position else {
        return match direction {
            Some(direction) => Quat::from_rotation_arc(Vec3::Z, direction),
            None => NO_SUN_ROTATION,
        };
    };
    let azimuth = azimuth_degrees.to_radians();
    let elevation = elevation_degrees.to_radians();
    let (sin_azimuth, cos_azimuth) = azimuth.sin_cos();
    let (sin_elevation, cos_elevation) = elevation.sin_cos();
    let sun_direction = Vec3::new(
        sin_azimuth * cos_elevation,
        sin_elevation,
        -cos_azimuth * cos_elevation,
    );
    Quat::from_rotation_arc(Vec3::NEG_Z, -sun_direction)
}

/// The climate form id, timing and settings that decide the active world's sun path: the pack's
/// five GMSTs (retail exe defaults for a missing GMST) with explicit INI keys applied. `None` means
/// the world has no climate timing, so no sunrise or sunset exists.
fn world_sun_inputs(
    config: &EngineConfig,
    catalog: Option<&EnvironmentCatalog>,
    worldspace: u32,
) -> Option<(u32, SunTiming, SunSettings)> {
    let catalog = catalog?;
    let climate = catalog.worldspace_climate(worldspace)?;
    let timing = catalog.sun_timing(climate)?;
    let settings = SunSettings::resolve(catalog.sun_settings(), config.sun_settings_overrides);
    Some((climate, timing, settings))
}

/// Resolve the active world's sun direction. `None` means no sun path applies: the world has no
/// climate timing, or `sun_path_problem` reports an incompatible fade.
pub fn world_sun_direction(
    config: &EngineConfig,
    hour: f64,
    catalog: Option<&EnvironmentCatalog>,
    worldspace: u32,
) -> Option<Vec3> {
    let (_, timing, settings) = world_sun_inputs(config, catalog, worldspace)?;
    sun_direction(hour, timing, settings)
}

/// A climate whose timing cannot hold the resolved `fSunAlphaTransTime`: the fade window
/// `A = riseMid - T/2` to `B = setMid + T/2` must be shorter than 24 hours.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SunPathProblem {
    pub climate: u32,
    pub transition: f32,
    pub window_hours: f64,
}

/// Report why a world with climate timing gets no sun path. No recovery value is invented: the
/// world keeps `NO_SUN_ROTATION` and the caller warns.
pub fn sun_path_problem(
    config: &EngineConfig,
    catalog: Option<&EnvironmentCatalog>,
    worldspace: u32,
) -> Option<SunPathProblem> {
    let (climate, timing, settings) = world_sun_inputs(config, catalog, worldspace)?;
    if SunDay::new(timing, settings).is_some() {
        return None;
    }
    let [rise_begin, rise_end, set_begin, set_end] = timing.0.map(|v| f64::from(v) / 6.0);
    let transition = settings.0[4];
    Some(SunPathProblem {
        climate,
        transition,
        window_hours: (set_begin + set_end) * 0.5 - (rise_begin + rise_end) * 0.5
            + f64::from(transition),
    })
}

/// Advance before rendering; no allocations or database access occur per frame.
///
/// The clock advances by the delta of `Res<Time>`, which in `Update` is virtual time. Bevy clamps
/// a virtual-time delta to its default maximum (250 ms) and no production code changes that limit,
/// so a frame slower than 4 FPS advances the clock slower than real time. A pause of virtual time
/// (the console, the settings menu) stops the clock. Retail behaviour is not established.
pub(crate) fn update_sun(
    time: Res<Time>,
    mut clock: ResMut<GameClock>,
    config: Res<EngineConfig>,
    catalog: Option<Res<EnvironmentCatalog>>,
    space: Option<Res<ActiveSpace>>,
    // Sky modes 1 and 2 hold the sun with the cell key light (RF-LIGHT-CPU-011): the clock must
    // not turn it (`world::environment::interior`).
    mut sun: Query<
        &mut Transform,
        (
            With<SunLight>,
            Without<crate::world::environment::interior::ExteriorSunState>,
        ),
    >,
    mut reported: Local<Option<SunPathProblem>>,
) {
    clock.advance(time.delta_secs_f64());
    if config.sun_position.is_some() {
        return;
    }
    let worldspace = space.as_deref().map_or(config.worldspace_id, |s| {
        s.exterior_worldspace(config.worldspace_id)
    });
    let direction = world_sun_direction(&config, clock.hour, catalog.as_deref(), worldspace);
    let rotation = match direction {
        Some(direction) => {
            *reported = None;
            Quat::from_rotation_arc(Vec3::Z, direction)
        }
        None => {
            // Report an incompatible fade once per distinct problem, never every frame.
            let problem = sun_path_problem(&config, catalog.as_deref(), worldspace);
            if problem != *reported {
                if let Some(problem) = problem {
                    warn!(
                        "sun: fSunAlphaTransTime={} gives a {:.2}-hour day window with climate {:#x}; \
                         the window must be shorter than 24 hours, so this world gets no sun path \
                         (no recovery value is invented)",
                        problem.transition, problem.window_hours, problem.climate
                    );
                }
                *reported = problem;
            }
            NO_SUN_ROTATION
        }
    };
    for mut transform in &mut sun {
        if transform.rotation != rotation {
            transform.rotation = rotation;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Skyrim.esm sun GMSTs (RF-SUN-003; GMST 0x12FC9, 0x12FCB, 0x12FCA, 0x93FA8, 0x10FDC3) and the
    /// `DefaultClimate`/`SkyrimClimate` TNAM (CLMT 0x15F, 0x812). Test data only: the code under
    /// test takes both from the pack.
    const ESM: SunSettings = SunSettings([400.0, 40.0, -150.0, 200.0, 0.5]);
    const CLIMATE: SunTiming = SunTiming([33, 60, 96, 123]);
    /// `A = riseMid - T/2` and `B = setMid + T/2` for the data above (RF-SUN-001).
    const A: f64 = 7.5;
    const B: f64 = 18.5;

    fn elevation_degrees(direction: Vec3) -> f32 {
        direction.y.asin().to_degrees()
    }

    fn catalog(settings: [Option<f32>; 5]) -> EnvironmentCatalog {
        EnvironmentCatalog::with_sun_for_tests(
            EngineConfig::default().worldspace_id,
            1,
            CLIMATE,
            settings,
        )
    }

    const ESM_VALUES: [Option<f32>; 5] = [
        Some(400.0),
        Some(40.0),
        Some(-150.0),
        Some(200.0),
        Some(0.5),
    ];

    /// Exercise the scheduled clock advance rather than only the standalone arithmetic helper.
    #[test]
    fn runtime_driver_advances_hour_across_midnight() {
        let mut app = App::new();
        let mut time = Time::<()>::default();
        time.advance_by(std::time::Duration::from_secs_f64(3.6));
        app.insert_resource(time)
            .insert_resource(EngineConfig::default())
            .insert_resource(catalog(ESM_VALUES))
            .insert_resource(GameClock {
                hour: 23.99,
                days: 0.0,
                timescale: 20.0,
            })
            .add_systems(Update, update_sun);
        let light = app.world_mut().spawn((SunLight, Transform::default())).id();
        app.update();
        assert!((app.world().resource::<GameClock>().hour - 0.01).abs() < 1e-10);
        let direction = app.world().get::<Transform>(light).unwrap().back();
        assert!(direction.is_finite());
    }

    /// The actual scheduled system rotates only the marked sun and respects explicit overrides.
    #[test]
    fn runtime_driver_tracks_clock_and_preserves_override() {
        let mut app = App::new();
        app.insert_resource(Time::<()>::default())
            .insert_resource(EngineConfig::default())
            .insert_resource(catalog(ESM_VALUES))
            .insert_resource(GameClock {
                hour: 9.0,
                days: 0.0,
                timescale: 0.0,
            })
            .add_systems(Update, update_sun);
        let light = app.world_mut().spawn((SunLight, Transform::default())).id();
        let other = app.world_mut().spawn(Transform::default()).id();
        app.update();
        let at_nine = app.world().get::<Transform>(light).unwrap().rotation;
        app.world_mut().resource_mut::<GameClock>().hour = 17.0;
        app.update();
        let at_seventeen = app.world().get::<Transform>(light).unwrap().rotation;
        assert!((at_nine * Vec3::Z).distance(at_seventeen * Vec3::Z) > 1.0);
        assert_eq!(
            app.world().get::<Transform>(other).unwrap().rotation,
            Quat::IDENTITY
        );
        app.world_mut().resource_mut::<EngineConfig>().sun_position = Some((61.0, 74.0));
        app.world_mut().resource_mut::<GameClock>().hour = 12.0;
        app.update();
        assert_eq!(
            app.world().get::<Transform>(light).unwrap().rotation,
            at_seventeen
        );
    }

    /// A pack with a climate but without the sun GMSTs runs the same formula with the retail exe
    /// defaults. Reproduced by hand at A (6.75 h: `riseMid` 7.75 - T/2 with T = 2): `x = 400`,
    /// `scale = 400 / 400 = 1`, so the toward-sun vector is `(400, 25, 100) / 413.07` in Creation
    /// space and `(x, z, -y)` = (0.96836, 0.24209, -0.06052) in engine axes.
    #[test]
    fn a_pack_without_the_gmsts_runs_the_exe_default_path() {
        let direction = sun_direction(6.75, CLIMATE, EXE_SUN_DEFAULTS).unwrap();
        let length = (400.0_f32.powi(2) + 25.0_f32.powi(2) + 100.0_f32.powi(2)).sqrt();
        assert!(direction.distance(Vec3::new(400.0, 100.0, -25.0) / length) < 1e-6);
        assert!(direction.distance(Vec3::new(0.968_36, 0.242_09, -0.060_52)) < 1e-4);
        assert_eq!(SunSettings::resolve([None; 5], [None; 5]), EXE_SUN_DEFAULTS);
        let mut app = App::new();
        app.insert_resource(Time::<()>::default())
            .insert_resource(EngineConfig::default())
            .insert_resource(catalog([None; 5]))
            .insert_resource(GameClock {
                hour: 6.75,
                days: 0.0,
                timescale: 0.0,
            })
            .add_systems(Update, update_sun);
        let light = app.world_mut().spawn((SunLight, Transform::default())).id();
        app.update();
        let rotation = app.world().get::<Transform>(light).unwrap().rotation;
        assert!((rotation * Vec3::Z).distance(direction) < 1e-5);
    }

    /// A world with no climate timing has no sunrise or sunset: no sun path applies and the sun
    /// gets the no-direction rotation, whatever rotation it had before.
    #[test]
    fn a_world_without_a_climate_timing_gets_the_no_direction_rotation() {
        for environment in [None, Some(EnvironmentCatalog::default())] {
            let mut app = App::new();
            app.insert_resource(Time::<()>::default())
                .insert_resource(EngineConfig::default())
                .insert_resource(GameClock {
                    hour: 9.0,
                    days: 0.0,
                    timescale: 0.0,
                })
                .add_systems(Update, update_sun);
            if let Some(environment) = environment {
                app.insert_resource(environment);
            }
            let start = Quat::from_rotation_y(0.7);
            let light = app
                .world_mut()
                .spawn((SunLight, Transform::from_rotation(start)))
                .id();
            app.update();
            assert_eq!(
                app.world().get::<Transform>(light).unwrap().rotation,
                NO_SUN_ROTATION
            );
        }
    }

    /// Leaving a timed world for an untimed one gives the same no-direction rotation as starting
    /// there, so lighting does not depend on travel history. An explicit `sun_position` still wins.
    #[test]
    fn entering_a_world_without_timing_resets_the_sun_rotation() {
        let timed = EngineConfig::default().worldspace_id;
        let mut app = App::new();
        app.insert_resource(Time::<()>::default())
            .insert_resource(EngineConfig::default())
            .insert_resource(catalog(ESM_VALUES))
            .insert_resource(GameClock {
                hour: 9.0,
                days: 0.0,
                timescale: 0.0,
            })
            .add_systems(Update, update_sun);
        let light = app.world_mut().spawn((SunLight, Transform::default())).id();
        app.update();
        let rotation = |app: &App| app.world().get::<Transform>(light).unwrap().rotation;
        assert_ne!(rotation(&app), NO_SUN_ROTATION);
        app.world_mut().resource_mut::<EngineConfig>().worldspace_id = timed + 1;
        app.update();
        assert_eq!(rotation(&app), NO_SUN_ROTATION);
        app.world_mut().resource_mut::<EngineConfig>().worldspace_id = timed;
        app.update();
        assert_ne!(rotation(&app), NO_SUN_ROTATION);
        let explicit = &mut app.world_mut().resource_mut::<EngineConfig>();
        explicit.worldspace_id = timed + 1;
        explicit.sun_position = Some((61.0, 74.0));
        let before = rotation(&app);
        app.update();
        assert_eq!(rotation(&app), before);
    }

    /// With the climate timing 33/60/96/123, `fSunAlphaTransTime = 14` gives a 24.5-hour window
    /// (`18.25 - 7.75 + 14`). It passes the per-value check, so the world-level check reports it
    /// and the world gets no sun path; a compatible value reports nothing.
    #[test]
    fn an_incompatible_fade_is_reported_not_silently_dropped() {
        let environment = catalog(ESM_VALUES);
        let mut config = EngineConfig::default();
        config.sun_settings_overrides[4] = Some(14.0);
        assert!(SunSettings::valid(4, 14.0));
        let worldspace = config.worldspace_id;
        let problem = sun_path_problem(&config, Some(&environment), worldspace).unwrap();
        assert_eq!(problem.transition, 14.0);
        assert!((problem.window_hours - 24.5).abs() < 1e-9);
        assert!(world_sun_direction(&config, 12.0, Some(&environment), worldspace).is_none());
        let config = EngineConfig::default();
        assert!(sun_path_problem(&config, Some(&environment), worldspace).is_none());
        assert!(world_sun_direction(&config, 12.0, Some(&environment), worldspace).is_some());
    }

    /// RF-SUN-002: elevation is 36.7 degrees at A and at B and 82.4 degrees at the 13:00 midpoint.
    /// RF-SUN-001: `x = 400` at `u = 0` (east, toward +X) and `x = -400` at `u = 1`.
    #[test]
    fn retail_elevation_at_the_window_ends_and_at_the_midpoint() {
        let at_a = sun_direction(A, CLIMATE, ESM).unwrap();
        let at_b = sun_direction(B, CLIMATE, ESM).unwrap();
        let at_noon = sun_direction(13.0, CLIMATE, ESM).unwrap();
        assert!((elevation_degrees(at_a) - 36.7).abs() < 0.05, "{at_a:?}");
        assert!((elevation_degrees(at_b) - 36.7).abs() < 0.05, "{at_b:?}");
        assert!(
            (elevation_degrees(at_noon) - 82.4).abs() < 0.05,
            "{at_noon:?}"
        );
        // Runtime X is east: the sun rises in the east and sets in the west.
        assert!(at_a.x > 0.0 && at_b.x < 0.0 && at_noon.x.abs() < 1e-6);
        let day = SunDay::new(CLIMATE, ESM).unwrap();
        assert!((day.a - A).abs() < 1e-9 && (day.b - B).abs() < 1e-9);
        assert!((sun_x(&day, A, 400.0) - 400.0).abs() < 1e-9);
        assert!((sun_x(&day, B, 400.0) + 400.0).abs() < 1e-9);
        assert!(sun_x(&day, 13.0, 400.0).abs() < 1e-9);
    }

    /// RF-SUN-001: the path has a constant north offset of `fSunYExtreme` (positive: north).
    /// Creation +Y is north and maps to runtime -Z.
    #[test]
    fn the_path_tilts_north() {
        let at_noon = sun_direction(13.0, CLIMATE, ESM).unwrap();
        // normalize(0, 20, 150): 7.6 degrees to the north.
        assert!(at_noon.z < 0.0);
        assert!((at_noon.z + 20.0 / (20.0_f32.powi(2) + 150.0_f32.powi(2)).sqrt()).abs() < 1e-6);
        let mirrored = SunSettings([400.0, -40.0, -150.0, 200.0, 0.5]);
        assert!(sun_direction(13.0, CLIMATE, mirrored).unwrap().z > 0.0);
    }

    /// RF-SUN-002 at 12:00 (elevation 74.5 degrees, from the trace).
    #[test]
    fn noon_matches_the_traced_elevation_and_axis_mapping() {
        let direction = sun_direction(12.0, CLIMATE, ESM).unwrap();
        assert!((elevation_degrees(direction) - 74.5).abs() < 0.05);
        assert!(direction.distance(Vec3::new(0.233_646_62, 0.963_792_3, -0.128_505_65)) < 1e-6);
    }

    /// RF-SUN-001/-002: at night the same light runs from west to east and never drops below the
    /// 36.7 degree sunrise elevation.
    #[test]
    fn the_night_light_runs_west_to_east_above_the_sunrise_elevation() {
        let mut previous = f32::NEG_INFINITY;
        // From B (18.5 h) through midnight to A (7.5 h).
        for step in 0..=130 {
            let hour = B + f64::from(step) * 0.1;
            let direction = sun_direction(hour, CLIMATE, ESM).unwrap();
            assert!(direction.x >= previous - 1e-6, "x not increasing at {hour}");
            previous = direction.x;
            assert!(
                elevation_degrees(direction) >= 36.7 - 0.05,
                "below 36.7 at {hour}"
            );
        }
        assert!(sun_direction(B + 0.01, CLIMATE, ESM).unwrap().x < 0.0);
        assert!(sun_direction(A - 0.01, CLIMATE, ESM).unwrap().x > 0.0);
    }

    /// RF-SUN-004: alpha is 0 outside `[A, B]`, ramps over 0.25 h on each side of the sunrise and
    /// sunset midpoints (7.75 h and 18.25 h) and is 1 between.
    #[test]
    fn sun_alpha_ramps_over_a_quarter_hour_each_side_of_sunrise_and_sunset() {
        for (hour, expected) in [
            (3.0, 0.0),
            (7.5, 0.0),
            (7.625, 0.25),
            (7.75, 0.5),
            (7.875, 0.75),
            (8.0, 1.0),
            (13.0, 1.0),
            (18.0, 1.0),
            (18.125, 0.75),
            (18.25, 0.5),
            (18.375, 0.25),
            (18.5, 0.0),
            (23.0, 0.0),
        ] {
            let alpha = sun_alpha(hour, CLIMATE, ESM).unwrap();
            assert!(
                (alpha - expected).abs() < 1e-5,
                "alpha at {hour} was {alpha}"
            );
        }
    }

    /// An asymmetric synthetic climate/settings pair detects sign and midpoint mistakes.
    #[test]
    fn synthetic_day_sweep_has_independent_endpoints_and_midpoint() {
        let timing = SunTiming([18, 42, 108, 132]); // midpoints 5 and 20; expanded to 4 and 21
        let settings = SunSettings([200.0, -60.0, -120.0, 100.0, 2.0]);
        for (hour, expected) in [
            (4.0, Vec3::new(100.0, 120.0, 30.0)),
            (12.5, Vec3::new(0.0, 120.0, 30.0)),
            (21.0, Vec3::new(-100.0, 120.0, 30.0)),
            (0.5, Vec3::new(0.0, 120.0, 30.0)),
        ] {
            let direction = sun_direction(hour, timing, settings).unwrap();
            assert!(direction.distance(expected.normalize()) < 1e-6);
        }
    }

    /// Midnight and both day-window boundaries must be continuous; arbitrary hours wrap.
    #[test]
    fn path_is_continuous_and_periodic() {
        for timing in [
            CLIMATE,
            SunTiming([0, 6, 132, 143]),
            SunTiming([6, 12, 138, 144]),
        ] {
            for hour in [0.0, 5.0, 6.0, 12.0, 19.0, 23.999] {
                let a = sun_direction(hour, timing, ESM).unwrap();
                assert!(a.distance(sun_direction(hour + 24.0, timing, ESM).unwrap()) < 1e-6);
                assert!(a.distance(sun_direction(hour + 0.00001, timing, ESM).unwrap()) < 1e-4);
                assert!((a.length() - 1.0).abs() < 1e-6);
            }
        }
    }

    /// Override beats pack beats exe default; an invalid value is skipped for the next source.
    #[test]
    fn settings_resolve_override_then_pack_then_exe_default() {
        assert_eq!(SunSettings::resolve(ESM_VALUES, [None; 5]), ESM);
        let mut overrides = [None; 5];
        overrides[1] = Some(80.0);
        assert_eq!(SunSettings::resolve(ESM_VALUES, overrides).0[1], 80.0);
        let mut missing = ESM_VALUES;
        missing[0] = None;
        let resolved = SunSettings::resolve(missing, [None; 5]);
        assert_eq!(resolved.0[0], EXE_SUN_DEFAULTS.0[0]);
        assert_eq!(resolved.0[1], 40.0);
        let mut invalid = ESM_VALUES;
        invalid[4] = Some(24.0);
        let resolved = SunSettings::resolve(invalid, [None; 5]);
        assert_eq!(resolved.0[4], EXE_SUN_DEFAULTS.0[4]);
    }

    /// Malformed input never produces NaN or a degenerate rotation: it gives no direction.
    #[test]
    fn invalid_inputs_give_no_direction_and_a_bad_hour_stays_finite() {
        let bad = SunSettings([0.0, f32::NAN, 0.0, f32::MAX, 23.9]);
        for timing in [
            SunTiming([255, 0, 0, 255]),
            SunTiming([0, 1, 140, 143]),
            CLIMATE,
        ] {
            assert!(sun_direction(12.0, timing, bad).is_none());
        }
        assert!(sun_direction(12.0, SunTiming([255, 0, 0, 255]), ESM).is_none());
        for hour in [f64::NAN, f64::INFINITY, -23.0] {
            assert!(sun_direction(hour, CLIMATE, ESM).unwrap().is_normalized());
        }
    }

    /// A fractional tick survives midnight and captures cannot advance during settling.
    #[test]
    fn clock_advances_and_capture_runs_freeze() {
        let mut clock = GameClock {
            hour: 23.99,
            days: 0.0,
            timescale: 20.0,
        };
        clock.advance(3.6);
        assert!((clock.hour - 0.01).abs() < 1e-10);
        assert_eq!(clock.days, 1.0);
        clock.advance(2.0 * 24.0 * 180.0);
        assert_eq!(clock.days, 3.0);
        let config = EngineConfig {
            shots: Some("synthetic.json".into()),
            game_hour: 9.25,
            ..Default::default()
        };
        let mut clock = GameClock::from_config(&config);
        clock.advance(1234.0);
        assert_eq!(clock.hour, 9.25);
    }

    /// `--benchmark-only` alone is not a benchmark run (no frame or duration limit), but it
    /// still renders the synthetic sun, so it must freeze the clock too.
    #[test]
    fn benchmark_only_alone_freezes_the_clock() {
        let config = EngineConfig {
            benchmark_only: true,
            game_hour: 9.25,
            timescale: 20.0,
            ..Default::default()
        };
        assert!(!config.is_benchmark_run());
        let mut clock = GameClock::from_config(&config);
        clock.advance(1234.0);
        assert_eq!(clock.hour, 9.25);
    }

    /// A configuration whose sun shadow range is the drawn grid, with no `fShadowDistance` cap.
    fn grid_fitted(config: EngineConfig) -> EngineConfig {
        EngineConfig {
            sun_shadow_distance_limit: None,
            ..config
        }
    }

    /// The default sun shadows are retail's: two cascades out to Ultra's 10000 units, with the
    /// first far bound from the retail split rather than the first slice distance itself. The
    /// far bounds are usable for the shader, which takes the first bound a fragment is inside, so
    /// a bound out of order hands everything beyond it to a cascade that cannot see it.
    #[test]
    fn the_default_sun_shadows_are_retails_two_cascades_to_ultras_distance() {
        let config = EngineConfig::default();
        let cascades = sun_shadow_cascades(&config);
        assert_eq!(cascades.bounds.len(), 2, "iNumSplits");
        assert!(
            (cascades.bounds[1] - 10_000.0).abs() < 0.01,
            "fShadowDistance from Ultra.ini: {:?}",
            cascades.bounds
        );
        // t0 = min(10000 / 2, max(2000, 500)) / 10000 = 0.2;
        // E_0 = 0.5 * (15 * (10000 / 15)^0.2 + 15 + 9985 * 0.2) = 1033.5 (retail, without overlap).
        let expected = 0.5 * (15.0 * (10_000.0_f32 / 15.0).powf(0.2) + 15.0 + 9_985.0 * 0.2);
        assert!(
            (cascades.bounds[0] - expected).abs() < 0.01,
            "the first far bound is {} against the retail split's {expected}",
            cascades.bounds[0]
        );
        assert!((cascades.bounds[0] - 1_033.5).abs() < 0.5);
        assert_eq!(
            cascades.minimum_distance,
            0.1 * CREATION_UNITS_PER_METRE,
            "Bevy's 10 cm near clamp, in Creation units"
        );
        assert_eq!(
            cascades.overlap_proportion,
            CascadeShadowConfigBuilder::default().overlap_proportion,
            "the cascade overlap is the builder's default until retail's is derived (row 8)"
        );
        assert!(cascades.bounds.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(cascades.minimum_distance < cascades.bounds[0]);
    }

    /// The split's near distance is the camera's (`fNearDistance`), so an INI value moves the first
    /// bound and not the last, and a large one cannot make the bounds decrease.
    #[test]
    fn an_ini_near_distance_moves_the_first_cascade_bound() {
        let with_near = |near: &str, distance: &str| {
            let mut ini = crate::skyrim_ini::SkyrimIni::default();
            ini.merge_str(&format!(
                "[Display]\nfNearDistance={near}\nfShadowDistance={distance}\n"
            ));
            let mut config = EngineConfig::default();
            ini.apply(&mut config);
            sun_shadow_cascades(&config).bounds
        };
        let default = sun_shadow_cascades(&EngineConfig::default()).bounds;
        let moved = with_near("200", "10000");
        assert_eq!(with_near("15", "10000"), default, "15 is the default");
        assert!(moved[0] > default[0], "{moved:?} against {default:?}");
        assert_eq!(moved[1], default[1], "the range does not move");
        // E_0 = 0.5 * (200 * (10000 / 200)^0.2 + 200 + 9800 * 0.2), by hand.
        let expected = 0.5 * (200.0 * (10_000.0_f32 / 200.0).powf(0.2) + 200.0 + 9_800.0 * 0.2);
        assert!(
            (moved[0] - expected).abs() < 0.01,
            "{} against {expected}",
            moved[0]
        );
        // The largest accepted near distance on the shortest accepted range still gives increasing
        // bounds, because the split caps the near distance at half the range.
        let extreme = with_near("1000", "700");
        assert!(
            extreme.windows(2).all(|pair| pair[0] < pair[1]),
            "{extreme:?}"
        );
        assert!(extreme[0] > 7.0, "{extreme:?}");
    }

    /// The first slice distance feeds the retail split as its first fraction, floored at 500 and
    /// capped at an even share of the distance, and the last bound is always the range.
    #[test]
    fn the_retail_split_uses_the_first_slice_as_a_fraction() {
        let bounds = |count, first, distance: f32, range| {
            retail_cascade_bounds(count, first, distance, range, 15.0)
        };
        // A first slice of 1250 (the compiled value) moves the first bound down from 2000's.
        let template = bounds(2, 2_000.0, 8_000.0, 8_000.0);
        let compiled = bounds(2, 1_250.0, 8_000.0, 8_000.0);
        assert!(compiled[0] < template[0]);
        // The fraction is floored at 500 and capped at distance / count.
        assert_eq!(
            bounds(2, 100.0, 8_000.0, 8_000.0),
            bounds(2, 500.0, 8_000.0, 8_000.0)
        );
        assert_eq!(
            bounds(2, 9_000.0, 8_000.0, 8_000.0),
            bounds(2, 4_000.0, 8_000.0, 8_000.0)
        );
        for count in 2..=4 {
            let bounds = bounds(count, 2_000.0, 10_000.0, 10_000.0);
            assert_eq!(bounds.len(), count);
            assert!((bounds[count - 1] - 10_000.0).abs() < 0.01);
            assert!(
                bounds.windows(2).all(|pair| pair[0] < pair[1]),
                "{bounds:?}"
            );
        }
        assert_eq!(bounds(1, 2_000.0, 10_000.0, 7_000.0), vec![7_000.0]);
    }

    /// The sun's shadows reach the grid the streamer draws, whichever way the camera faces, when no
    /// `fShadowDistance` caps them. The near distance is Bevy's default read in metres; the last
    /// bound is this engine's drawn grid.
    #[test]
    fn the_sun_shadows_cover_the_drawn_grid() {
        let config = grid_fitted(EngineConfig {
            sun_shadow_cascades: 4,
            ..EngineConfig::default()
        });
        let cascades = sun_shadow_cascades(&config);
        let last = *cascades.bounds.last().unwrap();
        let cell = crate::world::components::CELL_SIZE;
        assert_eq!(config.stream_radius, 2);
        // Cells are requested inside the stream radius and kept until they leave the unload ring,
        // one wider, so the unload ring is the grid that keeps drawing.
        assert_eq!(config.unload_radius, 3);
        assert_eq!(cascades.bounds.len(), 4);

        // The camera stands somewhere inside its own cell and cells stay resident - and keep
        // drawing - out to `unload_radius` cells around that cell, so the grid is
        // `unload_radius + 1` cells from the camera to its edge and sqrt(2) times that to its far
        // corner.
        let axis = cell * (config.unload_radius as f32 + 1.0);
        let corner = axis * std::f32::consts::SQRT_2;
        let reach = corner.hypot(config.camera_offset().y);
        assert!(
            last > axis,
            "the grid straight ahead is shadowed: {last} covers {axis}"
        );
        assert!(
            (last - reach).abs() < 1.0,
            "and the far corner is inside the last cascade too: {last} against {reach}"
        );
        // The requested radius is not the drawn grid: a range fitted to `stream_radius` alone would
        // leave the ring the streamer keeps beyond it lit flat.
        let requested = cell * (config.stream_radius as f32 + 1.0) * std::f32::consts::SQRT_2;
        assert!(
            last > requested,
            "the unload ring is covered as well: {last} against {requested}"
        );

        assert!(
            cascades.bounds.windows(2).all(|pair| pair[0] < pair[1]),
            "the far bounds increase: {:?}",
            cascades.bounds
        );
        assert!(cascades.minimum_distance < cascades.bounds[0]);

        // "Not metre-scale" is what this fix is for: the first cascade on its own reaches further
        // than everything Bevy's default covered, 150 of its world units away.
        let metre_scale = CascadeShadowConfig::default();
        assert!(
            cascades.bounds[0] > *metre_scale.bounds.last().unwrap(),
            "a first cascade of {} units against Bevy's whole default range of {:?}",
            cascades.bounds[0],
            metre_scale.bounds
        );
    }

    #[test]
    fn the_skyrim_ini_shadow_distance_caps_the_grid_range() {
        let last = |limit| {
            let config = EngineConfig {
                sun_shadow_distance_limit: Some(limit),
                ..EngineConfig::default()
            };
            let cascades = sun_shadow_cascades(&config);
            assert!(cascades.bounds.windows(2).all(|pair| pair[0] < pair[1]));
            *cascades.bounds.last().unwrap()
        };
        assert!((last(8_000.0) - 8_000.0).abs() < 0.01);
        // The grid is smaller than 23,200 + 1: the cap is the drawn grid beyond it.
        let grid = *sun_shadow_cascades(&grid_fitted(EngineConfig::default()))
            .bounds
            .last()
            .unwrap();
        assert!((last(1.0e6) - grid).abs() < 0.01);
        assert!((last(700.0) - 700.0).abs() < 0.01);
    }

    /// Explicit CLI bearings retain their calibrated Creation-to-engine ray mapping.
    #[test]
    fn sun_position_maps_clockwise_bearing_and_elevation_to_light_rays() {
        for (azimuth, elevation, expected) in [
            (0.0, 0.0, Vec3::Z),
            (90.0, 0.0, Vec3::NEG_X),
            (180.0, 0.0, Vec3::NEG_Z),
            (270.0, 0.0, Vec3::X),
            (0.0, 90.0, Vec3::NEG_Y),
        ] {
            let config = EngineConfig {
                sun_position: Some((azimuth, elevation)),
                ..EngineConfig::default()
            };
            let rays = sun_rotation(&config, Some(Vec3::Y)) * Vec3::NEG_Z;
            assert!(
                rays.distance(expected) < 1.0e-5,
                "{azimuth},{elevation}: {rays:?}"
            );
        }
    }

    /// Without the CLI override, use the clock/climate evaluator rather than fixed Euler angles.
    #[test]
    fn absent_sun_position_uses_the_evaluated_direction() {
        let direction = Vec3::new(0.3, 0.8, -0.1).normalize();
        assert!(
            (sun_rotation(&EngineConfig::default(), Some(direction)) * Vec3::Z).distance(direction)
                < 1e-6
        );
    }

    /// A world with no climate timing has no authored sun direction: identity, nothing invented.
    #[test]
    fn no_evaluated_sun_has_no_authored_direction() {
        assert_eq!(sun_rotation(&EngineConfig::default(), None), Quat::IDENTITY);
    }

    /// Ultra's 10,000 default is measured from the camera, so the acceptance camera, 20,000 units
    /// above the ground, pins `None` (grid fit) to keep its ground inside the last cascade. A plain
    /// run and the streaming route benchmark stay at `ULTRA_SUN_SHADOW_DISTANCE`.
    #[test]
    fn overhead_acceptance_camera_keeps_its_sun_shadows() {
        let play = EngineConfig::run_from_args(["--headless".to_owned()]);
        let acceptance = EngineConfig::run_from_args([
            "--acceptance-screenshot".to_owned(),
            "acceptance.png".to_owned(),
        ]);
        let benchmark = EngineConfig::run_from_args(
            [
                "--streaming-benchmark-route-speed",
                "100",
                "--benchmark-duration",
                "5",
            ]
            .map(str::to_owned),
        );
        let last = |config: &EngineConfig| *sun_shadow_cascades(config).bounds.last().unwrap();
        let height = acceptance.camera_offset().y;
        assert!(
            last(&acceptance) > height + crate::world::components::CELL_SIZE,
            "the ground under a camera {height} up is inside the last cascade ({})",
            last(&acceptance)
        );
        // The figure that the doc of `ACCEPTANCE_SCREENSHOT_SUN_SHADOW_DISTANCE` states.
        assert!(
            (last(&acceptance) - 35_200.0).abs() < 50.0,
            "the default acceptance fit moved to {}",
            last(&acceptance)
        );
        assert_eq!(
            play.sun_shadow_distance_limit,
            Some(crate::config::ULTRA_SUN_SHADOW_DISTANCE)
        );
        assert_eq!(
            last(&benchmark),
            last(&play),
            "the route benchmark draws play's shadow range"
        );
    }

    /// The range is the camera's own distance to the far corner of the drawn grid, not the corner's
    /// distance from the grid centre: the acceptance screenshot camera is 20,000 units above the
    /// grid it looks at, and its shadows have to reach as far down and out as it looks.
    #[test]
    fn the_shadow_range_counts_the_camera_height() {
        let overhead = EngineConfig {
            acceptance_screenshot: Some(std::path::PathBuf::from("acceptance.png")),
            ..EngineConfig::default()
        };
        let cell = crate::world::components::CELL_SIZE;
        let corner = cell * (overhead.unload_radius as f32 + 1.0) * std::f32::consts::SQRT_2;
        let walk_around = corner.hypot(EngineConfig::default().camera_offset().y);
        let above = corner.hypot(overhead.camera_offset().y);
        assert!(above > walk_around, "the camera's height counts");

        let cascades = sun_shadow_cascades(&grid_fitted(overhead));
        let last = *cascades.bounds.last().unwrap();
        assert!(
            (last - above).abs() < 1.0,
            "the overhead camera's range reaches its own corner: {last} against {above}"
        );

        let walk_around_cascades = sun_shadow_cascades(&grid_fitted(EngineConfig::default()));
        let last = *walk_around_cascades.bounds.last().unwrap();
        assert!(
            (last - walk_around).abs() < 1.0,
            "and the walk-around camera's reaches its: {last} against {walk_around}"
        );
    }

    /// The range follows the grid the streamer draws: at each stream radius the command line takes,
    /// the far corner of the unload ring is inside the last cascade when no `fShadowDistance` caps
    /// the range.
    #[test]
    fn the_shadow_range_follows_the_drawn_grid() {
        let cell = crate::world::components::CELL_SIZE;
        let mut previous = 0.0;
        for radius in [0, 1, 2, 4, 8, 16] {
            // `--stream-radius` takes one radius and keeps cells a ring wider than it.
            let args = ["--stream-radius".to_owned(), radius.to_string()];
            let config = grid_fitted(EngineConfig::run_from_args(args));
            assert_eq!(
                (config.stream_radius, config.unload_radius),
                (radius, radius + 1)
            );
            let cascades = sun_shadow_cascades(&config);
            assert_eq!(cascades.bounds.len(), config.sun_shadow_cascades);
            let last = *cascades.bounds.last().unwrap();
            assert!(cascades.minimum_distance < cascades.bounds[0]);
            assert!(
                cascades.bounds.windows(2).all(|pair| pair[0] < pair[1]),
                "the far bounds increase at radius {radius}: {:?}",
                cascades.bounds
            );

            // The unload ring is what is still drawn: one ring wider than `stream_radius`.
            let axis = cell * (config.unload_radius as f32 + 1.0);
            let corner = axis * std::f32::consts::SQRT_2;
            let reach = corner.hypot(config.camera_offset().y);
            assert!(
                last > axis,
                "radius {radius} shadows the grid straight ahead: {last} covers {axis}"
            );
            assert!(
                (last - reach).abs() < 1.0,
                "radius {radius} reaches the far corner: {last} against {reach}"
            );
            assert!(last > previous, "a wider grid is more world to shadow");
            previous = last;
        }

        // The command line refuses a negative stream radius, but a configuration built in code can
        // still hold one. It streams nothing, and the range derived from it would fall under the
        // cascade near distance. The engine clamps it and starts.
        let nothing = EngineConfig {
            stream_radius: -4,
            unload_radius: -3,
            ..EngineConfig::default()
        };
        let cascades = sun_shadow_cascades(&nothing);
        assert!(*cascades.bounds.last().unwrap() > 10.0 * CREATION_UNITS_PER_METRE);
        assert!(cascades.bounds.windows(2).all(|pair| pair[0] < pair[1]));

        // A radius no engine could stream is capped rather than asked for: the range is fitted to
        // the widest grid `sun_shadow_cascades` will fit one to.
        let args = ["--stream-radius".to_owned(), "100000".to_owned()];
        let gigametres = grid_fitted(EngineConfig::run_from_args(args));
        let widest = cell * SUN_SHADOW_MAX_GRID_CELLS as f32 * std::f32::consts::SQRT_2;
        let reach = widest.hypot(gigametres.camera_offset().y);
        let cascades = sun_shadow_cascades(&gigametres);
        let last = *cascades.bounds.last().unwrap();
        assert!(
            (last - reach).abs() < 1.0,
            "a radius of 100000 cells is capped at {SUN_SHADOW_MAX_GRID_CELLS}: {last} against {reach}"
        );
    }
}
