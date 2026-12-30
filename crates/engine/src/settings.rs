//! Interactive rendering and control preferences. Automated runs keep explicit configuration.

use crate::{config::EngineConfig, world::components::StreamingCamera};
use bevy::{
    camera::{Exposure, visibility::NoCpuCulling},
    core_pipeline::{prepass::DepthPrepass, tonemapping::Tonemapping},
    light::{CascadeShadowConfig, DirectionalLightShadowMap, PointLightShadowMap},
    prelude::*,
    render::{
        occlusion_culling::OcclusionCulling, render_asset::RenderAssetBytesPerFrame,
        renderer::RenderAdapter, view::NoIndirectDrawing,
    },
    window::{MonitorSelection, PresentMode, PrimaryWindow, WindowMode},
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "settings_g6_tests.rs"]
mod g6_tests;

pub const TONE_MAPS: [Tonemapping; 9] = [
    Tonemapping::None,
    Tonemapping::Reinhard,
    Tonemapping::ReinhardLuminance,
    Tonemapping::AcesFitted,
    Tonemapping::AgX,
    Tonemapping::SomewhatBoringDisplayTransform,
    Tonemapping::TonyMcMapface,
    Tonemapping::BlenderFilmic,
    Tonemapping::KhronosPbrNeutral,
];
pub const MSAA_MODES: [Msaa; 4] = [Msaa::Off, Msaa::Sample2, Msaa::Sample4, Msaa::Sample8];
pub const SHADOW_SIZES: [usize; 4] = [512, 1024, 2048, 4096];

/// The index of `size` in [`SHADOW_SIZES`], or of the Ultra size where it is not a menu choice.
pub(crate) fn shadow_size_index(size: usize) -> usize {
    SHADOW_SIZES
        .iter()
        .position(|candidate| *candidate == size)
        .unwrap_or_else(|| {
            SHADOW_SIZES
                .iter()
                .position(|candidate| *candidate == crate::config::ULTRA_SUN_SHADOW_MAP_SIZE)
                .unwrap_or(SHADOW_SIZES.len() - 1)
        })
}
pub(crate) const SKYRIM_BRIGHTNESS_LABEL: &str = "Screen brightness";

pub const WINDOW_SIZES: [(u32, u32); 4] = [(1280, 720), (1600, 900), (1920, 1080), (2560, 1440)];

#[derive(Resource, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RenderingSettings {
    pub version: u32,
    /// Requested grass state; startup may disable rendering if the pack cache is invalid.
    /// Changes apply on the next start because grass plugins and caches are startup resources.
    pub grass: bool,
    /// Requested cell ring, applied on next start and clamped by explicit terrain limits.
    pub grass_radius: i32,
    pub point_lights: bool,
    pub point_light_budget: usize,
    pub point_light_shadows: bool,
    pub point_shadow_size: usize,
    pub sun: bool,
    pub sun_illuminance: f32,
    pub sun_color: [f32; 3],
    pub ambient_brightness: f32,
    pub ambient_color: [f32; 3],
    pub shadows: bool,
    pub shadow_size: usize,
    pub shadow_cascades: usize,
    pub shadow_distance_scale: f32,
    pub sky: bool,
    pub sky_brightness_scale: f32,
    pub fog: bool,
    pub fog_density_scale: f32,
    pub water_reflections: bool,
    pub water_reflection_strength: f32,
    pub water_waves: bool,
    /// No longer read: the flow-normal tilt had no Skyrim source and was removed (`#299`). The
    /// field stays so saved settings files keep loading.
    pub water_flow_normals: bool,
    pub wave_scale: f32,
    pub wave_speed: f32,
    pub wave_strength: f32,
    pub cpu_frustum_culling: bool,
    pub room_culling: bool,
    /// Saved drawing preference, applied to camera views at the next start.
    pub indirect_drawing: bool,
    /// Saved occlusion preference, applied with indirect drawing at the next start.
    pub occlusion_culling: bool,
    pub depth_prepass: bool,
    pub msaa: usize,
    pub exposure_ev100: f32,
    /// Saved gamma from the Skyrim brightness control. None uses the INI gamma.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skyrim_gamma: Option<f32>,
    #[serde(skip)]
    pub(crate) skyrim_hdr_config: crate::retail_hdr::RetailHdrConfig,
    pub tone_map: usize,
    /// Persisted grade mode; existing indices 0 through 4 remain stable.
    pub color_grade: usize,
    pub visual_preset: usize,
    pub grade_saturation: f32,
    pub grade_brightness: f32,
    pub grade_contrast: f32,
    pub grade_tint_amount: f32,
    pub grade_tint_red: f32,
    pub grade_tint_green: f32,
    pub grade_tint_blue: f32,
    pub grade_pivot: f32,
    /// Bit mask of explicitly edited grade fields; zero leaves source values intact.
    pub grade_override_mask: u16,
    /// Multiplier on retail fMouseHeadingSensitivity; 1 preserves the movement-type defaults.
    pub mouse_sensitivity: f32,
    /// Horizontal field of view in degrees, as retail's `fDefaultWorldFOV` and
    /// `fDefault1stPersonFOV` are (#904): the angle across a 16:9 window. Retail holds the
    /// matching vertical angle on other windows, measured at 4:3, 16:9 and 21:9, assumed for other
    /// shapes ([`RETAIL_FOV_REFERENCE_ASPECT`], `docs/research/retail/q7a-camera-states.md`). The
    /// field was a vertical angle named `fov_degrees` until #904; an older settings file keeps that
    /// key, which is ignored, so the retail default applies.
    pub horizontal_fov_degrees: f32,
    pub vsync: bool,
    pub window_mode: usize,
    pub window_size: usize,
    pub hud: bool,
    pub stream_radius: i32,
    pub unload_radius: i32,
    pub lod_level0_distance: f32,
    pub lod_level1_distance: f32,
    pub lod_maximum_distance: f32,
    pub lod_multiplier: f32,
    pub cell_commits: usize,
    pub commit_ms: f64,
    pub cell_unloads: usize,
    pub model_spawns: usize,
    pub upload_mib: usize,
    pub io_threads: usize,
    pub diagnostic_asset_fallbacks: bool,
    /// [`crate::visual_profile::VisualProfile`] index; read only at startup.
    pub visual_profile: usize,
    /// The grade mode the user chose under the `skyrim` profile, or `None` while they have not
    /// chosen one. `color_grade` is the `mudcrab` choice and stays the file's value for older
    /// builds. Under `skyrim` a saved `color_grade` is ignored: the approved grade is a Mudcrab
    /// artistic override, so `skyrim` starts with the grade off unless this field says otherwise.
    pub skyrim_color_grade: Option<usize>,
    /// True while the running profile is `skyrim`. Not saved: it says which grade default and
    /// which saved slot `color_grade` belongs to in this session.
    #[serde(skip)]
    pub running_skyrim: bool,
    /// Session-only window size from an interactive start shot, in logical points like
    /// [`WINDOW_SIZES`]. A window control edit or reset returns to the selected preference size;
    /// this value is never serialized.
    #[serde(skip)]
    pub window_size_override: Option<(u32, u32)>,
}

impl Default for RenderingSettings {
    /// Starts controls at the retail baseline and rendering at the approved defaults.
    fn default() -> Self {
        let config = EngineConfig::default();
        let weather = crate::sky::WeatherLighting::default();
        let sunlight = weather.sunlight.to_srgba();
        let ambient = weather.mean_ambient().to_srgba();
        Self {
            version: 2,
            grass: config.grass,
            grass_radius: config.grass_radius,
            // Retail lights every placed LIGH reference and has no INI key to turn them off (#955).
            point_lights: config.lights,
            point_light_budget: crate::lights::ENABLED_LIGHT_BUDGET,
            point_light_shadows: false,
            point_shadow_size: 1,
            sun: true,
            sun_illuminance: crate::lights::SUN_ILLUMINANCE,
            sun_color: [sunlight.red, sunlight.green, sunlight.blue],
            ambient_brightness: crate::lights::AMBIENT_ILLUMINANCE,
            ambient_color: [ambient.red, ambient.green, ambient.blue],
            shadows: true,
            // Ultra's 4096 and the compiled two cascades (`config.rs`, #949).
            shadow_size: shadow_size_index(config.sun_shadow_map_size),
            shadow_cascades: config.sun_shadow_cascades,
            // Mudcrab-only: a multiplier on the whole sun shadow range, with no retail key.
            // Mudcrab uses 1.0 so that `fShadowDistance` is unchanged.
            shadow_distance_scale: 1.0,
            sky: true,
            sky_brightness_scale: 1.0,
            fog: true,
            fog_density_scale: 1.0,
            water_reflections: true,
            water_reflection_strength: 1.0,
            water_waves: true,
            water_flow_normals: true,
            wave_scale: crate::render::DEFAULT_WAVE_SCALE,
            wave_speed: crate::render::DEFAULT_WAVE_SPEED,
            wave_strength: crate::render::WAVE_STRENGTH,
            cpu_frustum_culling: true,
            room_culling: true,
            indirect_drawing: true,
            occlusion_culling: true,
            depth_prepass: true,
            msaa: 0,
            exposure_ev100: crate::color_pipeline::DEFAULT_SCENE_EV100,
            skyrim_gamma: None,
            skyrim_hdr_config: crate::retail_hdr::RetailHdrConfig::default(),
            tone_map: 6,
            color_grade: 3,
            visual_preset: 1,
            grade_saturation: 1.66,
            grade_brightness: 1.38,
            grade_contrast: 1.50,
            grade_tint_amount: 0.56,
            grade_tint_red: 0.88,
            grade_tint_green: 0.81,
            grade_tint_blue: 0.72,
            grade_pivot: 0.18,
            grade_override_mask: 0,
            mouse_sensitivity: 1.0,
            horizontal_fov_degrees: config.camera_fov_degrees(),
            vsync: true,
            window_mode: 0,
            window_size: 1,
            hud: true,
            stream_radius: config.stream_radius,
            unload_radius: config.unload_radius,
            lod_level0_distance: config.terrain_lod.block_level0_distance,
            lod_level1_distance: config.terrain_lod.block_level1_distance,
            lod_maximum_distance: config.terrain_lod.block_maximum_distance,
            lod_multiplier: config.terrain_lod.split_distance_mult,
            cell_commits: config.max_cell_commits_per_frame,
            commit_ms: config.max_commit_micros_per_frame as f64 / 1000.0,
            cell_unloads: config.max_cell_unloads_per_frame,
            model_spawns: config.max_model_spawns_per_frame,
            upload_mib: config.max_upload_mib_per_frame,
            io_threads: config.io_threads,
            diagnostic_asset_fallbacks: config.diagnostic_asset_fallbacks,
            visual_profile: config.visual_profile.index(),
            skyrim_color_grade: None,
            running_skyrim: false,
            window_size_override: None,
        }
    }
}

/// The settings menu status line before any load notice.
const SETTINGS_STATUS_HINT: &str =
    "Changes apply now except startup settings. Choose Save to keep them across runs.";

impl RenderingSettings {
    /// Whether the "Status HUD" setting is on.
    pub fn hud_enabled(&self) -> bool {
        self.hud
    }

    /// What Reset restores for this session. The grade and the visual profile row follow the
    /// running profile, so Reset then Save under `skyrim` does not switch the next start to
    /// `mudcrab`.
    pub fn profile_defaults(&self) -> Self {
        let mut defaults = Self::default();
        if self.running_skyrim {
            defaults.color_grade = crate::visual_profile::VisualProfile::Skyrim
                .default_color_grade()
                .index();
            defaults.visual_profile = crate::visual_profile::VisualProfile::Skyrim.index();
            defaults.running_skyrim = true;
            defaults.skyrim_gamma = Some(crate::retail_hdr::GAMMA);
            defaults.skyrim_hdr_config = self.skyrim_hdr_config;
        }
        defaults
    }

    fn skyrim_brightness_position(&self) -> f64 {
        let mut config = self.skyrim_hdr_config;
        config.gamma = self.skyrim_gamma.unwrap_or(config.gamma);
        config.gamma_slider_position()
    }

    #[allow(clippy::cast_possible_truncation, reason = "the slider is in [0, 1]")]
    fn set_skyrim_brightness_position(&mut self, position: f64) {
        self.skyrim_gamma = Some(self.skyrim_hdr_config.gamma_for_slider(position as f32));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsPage {
    Graphics,
    Streaming,
    Controls,
}

#[derive(Clone, Copy)]
pub enum SettingKind {
    Toggle,
    Number { min: f64, max: f64, step: f64 },
    Choice(&'static [&'static str]),
}

pub struct SettingSpec {
    pub label: &'static str,
    pub page: SettingsPage,
    /// Heading the menu lists this setting under; entries of a group stay contiguous.
    pub group: &'static str,
    pub kind: SettingKind,
    /// When present and false, the setting has no visible effect and the menu dims it.
    pub requires: Option<fn(&RenderingSettings) -> bool>,
    pub read: fn(&RenderingSettings) -> f64,
    pub write: fn(&mut RenderingSettings, f64),
}

macro_rules! toggle {
    ($group:literal, $label:literal, $field:ident) => {
        SettingSpec {
            label: $label,
            page: SettingsPage::Graphics,
            group: $group,
            kind: SettingKind::Toggle,
            requires: None,
            read: |s| u8::from(s.$field) as f64,
            write: |s, value| s.$field = value != 0.0,
        }
    };
}
macro_rules! number {
    ($page:ident, $group:literal, $label:literal, $field:ident $( [$index:literal] )?; $min:expr, $max:expr, $step:expr) => { SettingSpec {
        label: $label, page: SettingsPage::$page, group: $group,
        kind: SettingKind::Number { min: $min, max: $max, step: $step },
        requires: None,
        read: |s| s.$field $( [$index] )? as f64, write: |s, value| s.$field $( [$index] )? = value as _,
    } };
}
macro_rules! grade_number {
    ($label:literal, $field:ident, $bit:literal; $min:expr, $max:expr, $step:expr) => {
        SettingSpec {
            label: $label,
            page: SettingsPage::Graphics,
            group: "Color grading",
            kind: SettingKind::Number {
                min: $min,
                max: $max,
                step: $step,
            },
            requires: None,
            read: |s| s.$field as f64,
            write: |s, value| {
                s.$field = value as f32;
                s.grade_override_mask |= 1 << $bit;
            },
        }
    };
}
macro_rules! choice {
    ($group:literal, $label:literal, $field:ident, $choices:expr) => {
        SettingSpec {
            label: $label,
            page: SettingsPage::Graphics,
            group: $group,
            kind: SettingKind::Choice($choices),
            requires: None,
            read: |s| s.$field as f64,
            write: |s, value| s.$field = value as usize,
        }
    };
}

/// One inventory supplies UI controls and saved-file validation.
pub static SETTING_SPECS: &[SettingSpec] = &[
    toggle!("Point lights", "Point lights", point_lights),
    number!(Graphics, "Point lights", "Enabled point-light budget", point_light_budget; 0.0, 256.0, 8.0)
        .when(|s| s.point_lights),
    toggle!("Point lights", "Point-light shadows", point_light_shadows).when(|s| s.point_lights),
    choice!(
        "Point lights",
        "Point-light shadow-map resolution",
        point_shadow_size,
        &["512", "1024", "2048", "4096"]
    )
    .when(|s| s.point_lights && s.point_light_shadows),
    toggle!("Grass (applies on next start)", "Grass", grass),
    // Keep menu coverage at the default window under G4's per-cell budgets.
    // Larger deliberate launch radii remain available through the CLI.
    number!(Graphics, "Grass (applies on next start)", "Grass radius", grass_radius; 1.0, 2.0, 1.0),
    toggle!("Sun and ambient light", "Sun lighting", sun),
    number!(Graphics, "Sun and ambient light", "Sun illuminance (lux)", sun_illuminance; 0.0, 100_000.0, 1000.0)
        .when(|s| s.sun),
    number!(Graphics, "Sun and ambient light", "Sun red", sun_color[0]; 0.0, 1.0, 0.05).when(|s| s.sun),
    number!(Graphics, "Sun and ambient light", "Sun green", sun_color[1]; 0.0, 1.0, 0.05).when(|s| s.sun),
    number!(Graphics, "Sun and ambient light", "Sun blue", sun_color[2]; 0.0, 1.0, 0.05).when(|s| s.sun),
    number!(Graphics, "Sun and ambient light", "Ambient brightness", ambient_brightness; 0.0, 2000.0, 20.0),
    number!(Graphics, "Sun and ambient light", "Ambient red", ambient_color[0]; 0.0, 1.0, 0.05),
    number!(Graphics, "Sun and ambient light", "Ambient green", ambient_color[1]; 0.0, 1.0, 0.05),
    number!(Graphics, "Sun and ambient light", "Ambient blue", ambient_color[2]; 0.0, 1.0, 0.05),
    toggle!("Sun shadows", "Sun shadows", shadows).when(|s| s.sun),
    choice!(
        "Sun shadows",
        "Sun shadow-map resolution",
        shadow_size,
        &["512", "1024", "2048", "4096"]
    )
    .when(|s| s.sun && s.shadows),
    number!(Graphics, "Sun shadows", "Sun shadow cascades", shadow_cascades; 1.0, 4.0, 1.0)
        .when(|s| s.sun && s.shadows),
    number!(Graphics, "Sun shadows", "Sun shadow-distance multiplier", shadow_distance_scale; 0.25, 4.0, 0.25)
        .when(|s| s.sun && s.shadows),
    toggle!("Sky and fog", "Sky dome", sky),
    number!(Graphics, "Sky and fog", "Sky-brightness multiplier", sky_brightness_scale; 0.0, 4.0, 0.1)
        .when(|s| s.sky),
    toggle!("Sky and fog", "Exterior distance fog", fog),
    number!(Graphics, "Sky and fog", "Fog-density multiplier", fog_density_scale; 0.0, 4.0, 0.1)
        .when(|s| s.fog),
    toggle!("Water", "Water reflections", water_reflections),
    number!(Graphics, "Water", "Water reflection multiplier", water_reflection_strength; 0.0, 1.0, 0.1)
        .when(|s| s.water_reflections),
    toggle!("Water", "Water waves", water_waves),
    number!(Graphics, "Water", "Water wave scale", wave_scale; 0.001, 0.05, 0.001).when(|s| s.water_waves),
    number!(Graphics, "Water", "Water wave speed", wave_speed; 0.0, 2.0, 0.05).when(|s| s.water_waves),
    number!(Graphics, "Water", "Water wave strength", wave_strength; 0.0, 2.0, 0.05).when(|s| s.water_waves),
    toggle!("Culling and drawing", "CPU frustum culling", cpu_frustum_culling),
    toggle!("Culling and drawing", "Room culling", room_culling),
    toggle!("Culling and drawing", "GPU indirect drawing (restart)", indirect_drawing),
    toggle!("Culling and drawing", "GPU occlusion culling (restart)", occlusion_culling),
    toggle!("Culling and drawing", "Depth prepass", depth_prepass),
    choice!("Image", "MSAA", msaa, &["Off", "2x", "4x", "8x"]),
    number!(Graphics, "Image", "Exposure (EV100)", exposure_ev100; -5.0, 20.0, 0.25),
    SettingSpec {
        label: SKYRIM_BRIGHTNESS_LABEL,
        page: SettingsPage::Graphics,
        group: "Image",
        kind: SettingKind::Number { min: 0.0, max: 1.0, step: 0.01 },
        requires: Some(|settings| settings.running_skyrim),
        read: RenderingSettings::skyrim_brightness_position,
        write: RenderingSettings::set_skyrim_brightness_position,
    },
    choice!(
        "Image",
        "Tone mapping",
        tone_map,
        &[
            "None",
            "Reinhard",
            "Reinhard luminance",
            "ACES fitted",
            "AgX",
            "Somewhat boring",
            "Tony McMapface",
            "Blender filmic",
            "Khronos PBR neutral",
        ]
    ),
    number!(Graphics, "Image", "Horizontal field of view at 16:9 (degrees)", horizontal_fov_degrees; crate::config::FOV_RANGE_DEGREES.0 as f64, crate::config::FOV_RANGE_DEGREES.1 as f64, 5.0),
    choice!(
        "Image",
        "Visual profile (restart)",
        visual_profile,
        &["Mudcrab", "Skyrim"]
    ),
    choice!("Color grading", "Grade mode", color_grade, &["Off", "Saturation", "Full", "Approved sRGB", "Snapshot linear", "Record sRGB"]),
    choice!("Color grading", "Sky and fog preset", visual_preset, &["Vivid", "Cool Gray"]),
    grade_number!("Grade saturation", grade_saturation, 0; 0.0, 3.0, 0.05).when(|s| s.color_grade != 0),
    grade_number!("Grade brightness", grade_brightness, 1; 0.0, 3.0, 0.025).when(|s| s.color_grade >= 2),
    grade_number!("Grade contrast", grade_contrast, 2; 0.0, 3.0, 0.025).when(|s| s.color_grade >= 2),
    grade_number!("Grade tint amount", grade_tint_amount, 3; 0.0, 1.0, 0.025).when(|s| s.color_grade >= 2),
    grade_number!("Grade tint red", grade_tint_red, 4; 0.0, 1.0, 0.025).when(|s| s.color_grade >= 2),
    grade_number!("Grade tint green", grade_tint_green, 5; 0.0, 1.0, 0.025).when(|s| s.color_grade >= 2),
    grade_number!("Grade tint blue", grade_tint_blue, 6; 0.0, 1.0, 0.025).when(|s| s.color_grade >= 2),
    grade_number!("Grade pivot", grade_pivot, 7; 0.01, 0.99, 0.01).when(|s| s.color_grade >= 2),
    toggle!("Window", "VSync", vsync),
    choice!(
        "Window",
        "Window mode",
        window_mode,
        &["Windowed", "Borderless fullscreen"]
    ),
    choice!(
        "Window",
        "Windowed resolution",
        window_size,
        &["1280 x 720", "1600 x 900", "1920 x 1080", "2560 x 1440"]
    ),
    toggle!("Interface and diagnostics", "Status HUD", hud),
    toggle!(
        "Interface and diagnostics",
        "Diagnostic fallbacks (new loads)",
        diagnostic_asset_fallbacks
    ),
    number!(Streaming, "Range", "Full-detail radius (cells)", stream_radius; 0.0, 16.0, 1.0),
    number!(Streaming, "Range", "Unload radius (cells)", unload_radius; 0.0, 32.0, 1.0),
    number!(Streaming, "Terrain level of detail", "Object LOD level-4 distance (units)", lod_level0_distance; 0.0, 1_000_000.0, 5000.0),
    number!(Streaming, "Terrain level of detail", "Object LOD level-8 distance (units)", lod_level1_distance; 0.0, 1_000_000.0, 5000.0),
    number!(Streaming, "Terrain level of detail", "Terrain LOD outer reach (units, times the split multiplier)", lod_maximum_distance; 0.0, 1_000_000.0, 10_000.0),
    number!(Streaming, "Terrain level of detail", "Terrain LOD split multiplier", lod_multiplier; 0.0, 4.0, 0.25),
    number!(Streaming, "Per-frame budgets", "Cell commits per frame (default 64)", cell_commits; 1.0, 64.0, 1.0),
    number!(Streaming, "Per-frame budgets", "Cell commit budget (ms)", commit_ms; 0.5, 100.0, 0.5),
    number!(Streaming, "Per-frame budgets", "Cell unloads per frame (0 = unlimited)", cell_unloads; 0.0, 128.0, 1.0),
    number!(Streaming, "Per-frame budgets", "Model spawns per frame (0 = unlimited)", model_spawns; 0.0, 512.0, 8.0),
    number!(Streaming, "Per-frame budgets", "Asset upload MiB per frame (0 = unlimited)", upload_mib; 0.0, 256.0, 4.0),
    number!(Streaming, "Threads", "IO threads (restart; 0 = automatic)", io_threads; 0.0, 64.0, 1.0),
    // Divide retail fMouseHeadingSensitivityMin (0.01) and fMouseHeadingSensitivityMax (0.05)
    // by the nominal default (0.0125) to get the UI multiplier bounds. See the settings UI spec.
    number!(Controls, "Mouse look", "Mouse sensitivity (x)", mouse_sensitivity; 0.8, 4.0, 0.05),
];

impl SettingSpec {
    const fn when(self, requires: fn(&RenderingSettings) -> bool) -> Self {
        Self {
            requires: Some(requires),
            ..self
        }
    }

    /// False when a controlling setting makes this one have no visible effect.
    pub fn relevant(&self, settings: &RenderingSettings) -> bool {
        self.requires.is_none_or(|requires| requires(settings))
    }

    /// True when the session value differs from what Reset defaults restores.
    pub fn is_modified(&self, settings: &RenderingSettings) -> bool {
        if let Some(bit) = grade_override_bit(self.label)
            && settings.grade_override_mask & (1 << bit) == 0
        {
            return false;
        }
        (self.read)(settings) != (self.read)(&settings.profile_defaults())
    }

    pub fn value_label(&self, settings: &RenderingSettings) -> String {
        let value = (self.read)(settings);
        match self.kind {
            SettingKind::Toggle => if value == 0.0 { "Off" } else { "On" }.to_owned(),
            SettingKind::Choice(labels) => {
                labels.get(value as usize).unwrap_or(&"Unknown").to_string()
            }
            SettingKind::Number { step, .. } => {
                let precision = if step < 0.01 {
                    3
                } else if step < 1.0 {
                    2
                } else {
                    0
                };
                format!("{value:.precision$}")
            }
        }
    }

    pub fn adjust(&self, settings: &mut RenderingSettings, direction: i32) {
        let old_occlusion = settings.occlusion_culling;
        let old_radius = settings.stream_radius;
        let old = (self.read)(settings);
        let value = match self.kind {
            SettingKind::Toggle => u8::from(old == 0.0) as f64,
            SettingKind::Choice(labels) => {
                (old as i32 + direction).rem_euclid(labels.len() as i32) as f64
            }
            SettingKind::Number { min, max, step } => {
                (old + f64::from(direction) * step).clamp(min, max)
            }
        };
        (self.write)(settings, value);
        if !old_occlusion && settings.occlusion_culling {
            settings.indirect_drawing = true;
            settings.depth_prepass = true;
        }
        if !settings.indirect_drawing || !settings.depth_prepass {
            settings.occlusion_culling = false;
        }
        if old_radius != settings.stream_radius {
            settings.unload_radius = settings.unload_radius.max(settings.stream_radius + 1);
        } else {
            settings.unload_radius = settings.unload_radius.max(settings.stream_radius);
        }
    }
}

fn grade_override_bit(label: &str) -> Option<u8> {
    Some(match label {
        "Grade saturation" => 0,
        "Grade brightness" => 1,
        "Grade contrast" => 2,
        "Grade tint amount" => 3,
        "Grade tint red" => 4,
        "Grade tint green" => 5,
        "Grade tint blue" => 6,
        "Grade pivot" => 7,
        _ => return None,
    })
}

impl RenderingSettings {
    /// Keep automatically sized grass inside terrain while retaining wider saved preferences.
    /// Explicit terrain limits and programmatic configurations retain their clamped grass ring.
    fn retain_grass_coverage(&mut self, config: &EngineConfig) {
        if !config.grass || !config.loads_world() || config.grass_settings_error.is_some() {
            return;
        }
        let automatic = config
            .settings_overrides
            .iter()
            .any(|flag| flag == "grass:stream-radius");
        let minimum = if automatic {
            config.grass_radius.saturating_add(1).max(2)
        } else {
            2
        };
        self.stream_radius = self.stream_radius.max(minimum);
        self.unload_radius = self
            .unload_radius
            .max(self.stream_radius.saturating_add(i32::from(automatic)));
    }

    pub(crate) fn grade_overrides(&self) -> crate::color_pipeline::SceneGradeOverrides {
        let value = |bit: u8, value| (self.grade_override_mask & (1 << bit) != 0).then_some(value);
        crate::color_pipeline::SceneGradeOverrides {
            saturation: value(0, self.grade_saturation),
            brightness: value(1, self.grade_brightness),
            contrast: value(2, self.grade_contrast),
            tint_amount: value(3, self.grade_tint_amount),
            tint_red: value(4, self.grade_tint_red),
            tint_green: value(5, self.grade_tint_green),
            tint_blue: value(6, self.grade_tint_blue),
            pivot: value(7, self.grade_pivot),
        }
    }

    /// Returns whether any shown value changed.
    pub(crate) fn show_resolved_grade(
        &mut self,
        grade: crate::color_pipeline::SkyrimCinematicGrade,
        pivot: f32,
    ) -> bool {
        let mut changed = false;
        for (bit, slot, value) in [
            (0, &mut self.grade_saturation, grade.saturation),
            (1, &mut self.grade_brightness, grade.brightness),
            (2, &mut self.grade_contrast, grade.contrast),
            (3, &mut self.grade_tint_amount, grade.tint_amount),
            (4, &mut self.grade_tint_red, grade.tint_rgb[0]),
            (5, &mut self.grade_tint_green, grade.tint_rgb[1]),
            (6, &mut self.grade_tint_blue, grade.tint_rgb[2]),
            (7, &mut self.grade_pivot, pivot),
        ] {
            // Assign only on a real difference: this runs inside `apply_render_settings`,
            // whose own `ResMut` change tick is what wakes the menu, the weather and the
            // scene grade pipeline. Writing an equal value would wake them for nothing.
            if self.grade_override_mask & (1 << bit) == 0 && *slot != value {
                *slot = value;
                changed = true;
            }
        }
        changed
    }

    fn restore_grade_controls(&mut self, saved: &Self) {
        self.color_grade = saved.color_grade;
        self.visual_preset = saved.visual_preset;
        self.grade_saturation = saved.grade_saturation;
        self.grade_brightness = saved.grade_brightness;
        self.grade_contrast = saved.grade_contrast;
        self.grade_tint_amount = saved.grade_tint_amount;
        self.grade_tint_red = saved.grade_tint_red;
        self.grade_tint_green = saved.grade_tint_green;
        self.grade_tint_blue = saved.grade_tint_blue;
        self.grade_pivot = saved.grade_pivot;
        self.grade_override_mask = saved.grade_override_mask;
    }

    fn restore_grade_values(&mut self, saved: &Self) {
        self.grade_saturation = saved.grade_saturation;
        self.grade_brightness = saved.grade_brightness;
        self.grade_contrast = saved.grade_contrast;
        self.grade_tint_amount = saved.grade_tint_amount;
        self.grade_tint_red = saved.grade_tint_red;
        self.grade_tint_green = saved.grade_tint_green;
        self.grade_tint_blue = saved.grade_tint_blue;
        self.grade_pivot = saved.grade_pivot;
        self.grade_override_mask = saved.grade_override_mask;
    }

    fn migrate_streaming_defaults(&mut self) {
        if self.version != 1 {
            return;
        }
        let defaults = EngineConfig::default();
        if self.cell_commits == 1 {
            self.cell_commits = defaults.max_cell_commits_per_frame;
        }
        if self.model_spawns == 32 {
            self.model_spawns = defaults.max_model_spawns_per_frame;
        }
        if self.upload_mib == 16 {
            self.upload_mib = defaults.max_upload_mib_per_frame;
        }
        if self.cell_unloads == 2 {
            self.cell_unloads = defaults.max_cell_unloads_per_frame;
        }
        self.version = 2;
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != 2 {
            return Err("unsupported settings version".into());
        }
        if self.grade_override_mask & !0xff != 0 {
            return Err("grade override mask contains unknown fields".into());
        }
        if self
            .skyrim_gamma
            .is_some_and(|gamma| !gamma.is_finite() || gamma <= 0.0)
        {
            return Err("Skyrim gamma must be positive and finite".into());
        }
        for spec in SETTING_SPECS {
            let grade_bit = grade_override_bit(spec.label);
            if grade_bit.is_some_and(|bit| self.grade_override_mask & (1 << bit) == 0) {
                continue;
            }
            let value = (spec.read)(self);
            let (min, max) = match spec.kind {
                SettingKind::Toggle => (0.0, 1.0),
                SettingKind::Choice(labels) => (0.0, (labels.len() - 1) as f64),
                SettingKind::Number { min, max, .. } => (min, max),
            };
            if !value.is_finite() || !(min..=max).contains(&value) {
                return Err(format!("{} must be between {min} and {max}", spec.label));
            }
        }
        if self.unload_radius < self.stream_radius {
            return Err("unload radius must cover the full-detail radius".into());
        }
        if self.occlusion_culling && (!self.depth_prepass || !self.indirect_drawing) {
            return Err("occlusion culling requires depth prepass and indirect drawing".into());
        }
        Ok(())
    }

    /// Copy launch values before optional grass coverage is imposed on the resolved preferences.
    fn take_launch_values(&mut self, config: &EngineConfig) {
        self.grass = config.grass || config.grass_disabled_by_terrain;
        self.grass_radius = config.grass_radius;
        self.color_grade = config.color_grade.index();
        self.visual_preset =
            usize::from(config.visual_preset == crate::color_pipeline::SceneVisualPreset::CoolGray);
        if grade_source_is_launch_owned(&config.settings_overrides) {
            self.grade_override_mask = 0;
        }
        self.point_lights = config.lights;
        self.horizontal_fov_degrees = config.camera_fov_degrees();
        (self.stream_radius, self.unload_radius) = config
            .grass_terrain_radii
            .unwrap_or((config.stream_radius, config.unload_radius));
        self.lod_level0_distance = config.terrain_lod.block_level0_distance;
        self.lod_level1_distance = config.terrain_lod.block_level1_distance;
        self.lod_maximum_distance = config.terrain_lod.block_maximum_distance;
        self.lod_multiplier = config.terrain_lod.split_distance_mult;
        self.cell_commits = config.max_cell_commits_per_frame;
        self.commit_ms = config.max_commit_micros_per_frame as f64 / 1000.0;
        self.cell_unloads = config.max_cell_unloads_per_frame;
        self.model_spawns = config.max_model_spawns_per_frame;
        self.upload_mib = config.max_upload_mib_per_frame;
        self.io_threads = config.io_threads;
        self.diagnostic_asset_fallbacks = config.diagnostic_asset_fallbacks;
        self.visual_profile = config.visual_profile.index();
        self.shadow_size = shadow_size_index(config.sun_shadow_map_size);
        self.shadow_cascades = config.sun_shadow_cascades;
    }

    /// Picks the grade for the profile this run will use. Saved settings come from any build, and
    /// the profile they name is applied after this runs, so this settles the profile first.
    ///
    /// Under `skyrim` the file's `color_grade` is the `mudcrab` choice and does not apply. The grade
    /// is `skyrim_color_grade` when the user saved one, and the profile default otherwise. An
    /// explicit `--color-grade` still wins (the config check refuses it under `skyrim`).
    fn apply_profile_grade(&mut self, config: &mut EngineConfig) {
        use crate::visual_profile::VisualProfile;
        let Some(profile) = VisualProfile::from_index(self.visual_profile) else {
            return;
        };
        if profile != VisualProfile::Skyrim {
            return;
        }
        let explicit = config
            .settings_overrides
            .iter()
            .any(|flag| flag == "--color-grade");
        if explicit {
            return;
        }
        let saved = self
            .skyrim_color_grade
            .filter(|index| crate::color_pipeline::SceneGradeMode::from_index(*index).is_some());
        config.color_grade = profile.default_color_grade();
        self.color_grade = saved.unwrap_or(config.color_grade.index());
    }

    fn retain_explicit_launch_values(&mut self, config: &EngineConfig) {
        let mut launch = RenderingSettings::default();
        launch.take_launch_values(config);
        self.take_launch_owned_values(&launch, &config.settings_overrides);
    }

    /// Copies from `source` the fields that the explicit launch `overrides` own.
    fn take_launch_owned_values(&mut self, source: &RenderingSettings, overrides: &[String]) {
        if overrides.iter().any(|flag| flag == "--visual-preset") {
            self.visual_preset = source.visual_preset;
        }
        if grade_source_is_launch_owned(overrides) {
            self.color_grade = source.color_grade;
            self.restore_grade_values(source);
        }
        for flag in overrides {
            match flag.as_str() {
                "--grass" | "--no-grass" | "ini:grass" => self.grass = source.grass,
                "--grass-radius" | "ini:grass-radius" => self.grass_radius = source.grass_radius,
                "--lights" | "--no-lights" => self.point_lights = source.point_lights,
                "ini:fov" => self.horizontal_fov_degrees = source.horizontal_fov_degrees,
                "--stream-radius" => {
                    self.stream_radius = source.stream_radius;
                    self.unload_radius = source.unload_radius;
                }
                "ini:stream-radius" => {
                    if !overrides.iter().any(|s| s == "--stream-radius") {
                        self.stream_radius = source.stream_radius;
                        self.unload_radius = source.unload_radius;
                    }
                }
                "ini:fBlockLevel0Distance" => self.lod_level0_distance = source.lod_level0_distance,
                "ini:fBlockLevel1Distance" => self.lod_level1_distance = source.lod_level1_distance,
                "ini:fBlockMaximumDistance" => {
                    self.lod_maximum_distance = source.lod_maximum_distance
                }
                "ini:fSplitDistanceMult" => self.lod_multiplier = source.lod_multiplier,
                "ini:iShadowMapResolution" => self.shadow_size = source.shadow_size,
                "ini:iNumSplits" => self.shadow_cascades = source.shadow_cascades,
                "--fixed-streaming" => {
                    self.cell_commits = source.cell_commits;
                    self.cell_unloads = source.cell_unloads;
                    self.model_spawns = source.model_spawns;
                    self.upload_mib = source.upload_mib;
                }
                "--max-commit-ms" => self.commit_ms = source.commit_ms,
                "--max-unloads-per-frame" => self.cell_unloads = source.cell_unloads,
                "--max-model-spawns-per-frame" => self.model_spawns = source.model_spawns,
                "--max-upload-mib-per-frame" => self.upload_mib = source.upload_mib,
                "--io-threads" => self.io_threads = source.io_threads,
                "--visual-profile" => self.visual_profile = source.visual_profile,
                "--diagnostic-asset-fallbacks" => {
                    self.diagnostic_asset_fallbacks = source.diagnostic_asset_fallbacks
                }
                _ => {}
            }
        }
    }

    pub(crate) fn apply_config(&self, config: &mut EngineConfig) {
        if let Some(mode) = crate::color_pipeline::SceneGradeMode::from_index(self.color_grade) {
            config.color_grade = mode;
        }
        config.visual_preset = if self.visual_preset == 0 {
            crate::color_pipeline::SceneVisualPreset::Vivid
        } else {
            crate::color_pipeline::SceneVisualPreset::CoolGray
        };
        config.lights = self.point_lights;
        config.stream_radius = self.stream_radius;
        config.unload_radius = self.unload_radius;
        config.terrain_lod.block_level0_distance = self.lod_level0_distance;
        config.terrain_lod.block_level1_distance = self.lod_level1_distance;
        config.terrain_lod.block_maximum_distance = self.lod_maximum_distance;
        config.terrain_lod.split_distance_mult = self.lod_multiplier;
        config.max_cell_commits_per_frame = self.cell_commits;
        config.max_commit_micros_per_frame = (self.commit_ms * 1000.0) as u64;
        config.max_cell_unloads_per_frame = self.cell_unloads;
        config.max_model_spawns_per_frame = self.model_spawns;
        config.max_upload_mib_per_frame = self.upload_mib;
        config.diagnostic_asset_fallbacks = self.diagnostic_asset_fallbacks;
    }

    fn config_differs(&self, config: &EngineConfig) -> bool {
        self.color_grade != config.color_grade.index()
            || self.visual_preset
                != usize::from(
                    config.visual_preset == crate::color_pipeline::SceneVisualPreset::CoolGray,
                )
            || self.point_lights != config.lights
            || self.stream_radius != config.stream_radius
            || self.unload_radius != config.unload_radius
            || self.lod_level0_distance != config.terrain_lod.block_level0_distance
            || self.lod_level1_distance != config.terrain_lod.block_level1_distance
            || self.lod_maximum_distance != config.terrain_lod.block_maximum_distance
            || self.lod_multiplier != config.terrain_lod.split_distance_mult
            || self.cell_commits != config.max_cell_commits_per_frame
            || (self.commit_ms * 1000.0) as u64 != config.max_commit_micros_per_frame
            || self.cell_unloads != config.max_cell_unloads_per_frame
            || self.model_spawns != config.max_model_spawns_per_frame
            || self.upload_mib != config.max_upload_mib_per_frame
            || self.diagnostic_asset_fallbacks != config.diagnostic_asset_fallbacks
    }
}

fn grade_source_is_launch_owned(overrides: &[String]) -> bool {
    [
        "--color-grade",
        "--grade-preset",
        "--tone-map",
        "--tone-map-params",
    ]
    .iter()
    .any(|flag| overrides.iter().any(|value| value == flag))
}

#[derive(Resource)]
pub struct SettingsFile {
    pub path: Option<PathBuf>,
    pub status: String,
    /// Preferences retained before launch overrides and automatic grass coverage are applied.
    /// Menu radius edits update these values before coverage restores its live minimum.
    stored: RenderingSettings,
    /// The explicit launch options from the run that loaded `stored`.
    launch_overrides: Vec<String>,
    /// Last effective coverage radii, used to identify independent menu edits on either axis.
    grass_coverage: Option<(i32, i32)>,
    preserve_unavailable_record_mode: bool,
    unavailable_record_mode_replaced: bool,
    /// The Metal drawing default applies only when no saved setting owns this choice.
    metal_drawing_default_available: bool,
    metal_drawing_auto_unowned: bool,
}

impl SettingsFile {
    /// Reflect startup's grass rollback in the live preferences and their save ownership.
    pub(crate) fn clear_grass_coverage(
        &mut self,
        settings: &mut RenderingSettings,
        config: &EngineConfig,
    ) {
        self.grass_coverage = None;
        self.status =
            "Grass is unavailable for this pack; the saved request is retained for next start."
                .into();
        settings.stream_radius = config.stream_radius;
        settings.unload_radius = config.unload_radius;
    }

    /// Apply launch-only start-shot framing while retaining saved preferences.
    pub(crate) fn apply_start_shot(
        &mut self,
        settings: &mut RenderingSettings,
        horizontal_fov_degrees: f32,
        dimensions: (u32, u32),
    ) {
        settings.horizontal_fov_degrees = horizontal_fov_degrees;
        settings.window_mode = 0;
        settings.window_size_override = Some(dimensions);
        if !self
            .launch_overrides
            .iter()
            .any(|flag| flag == "--start-shot")
        {
            self.launch_overrides.push("--start-shot".into());
        }
    }

    pub fn session_only() -> Self {
        Self {
            path: None,
            status:
                "Changes apply now except startup settings. This preview does not save preferences."
                    .into(),
            stored: RenderingSettings::default(),
            launch_overrides: Vec::new(),
            grass_coverage: None,
            preserve_unavailable_record_mode: false,
            unavailable_record_mode_replaced: false,
            metal_drawing_default_available: true,
            metal_drawing_auto_unowned: false,
        }
    }

    fn take_metal_drawing_default(&mut self) -> bool {
        std::mem::replace(&mut self.metal_drawing_default_available, false)
    }

    pub(crate) fn note_drawing_selection(&mut self) {
        self.metal_drawing_auto_unowned = false;
        self.metal_drawing_default_available = false;
    }

    pub(crate) fn note_grade_mode_selection(&mut self) {
        if self.preserve_unavailable_record_mode {
            self.unavailable_record_mode_replaced = true;
        }
    }

    pub(crate) fn restore_defaults(&mut self, settings: &mut RenderingSettings) {
        self.note_grade_mode_selection();
        self.metal_drawing_default_available = true;
        self.metal_drawing_auto_unowned = true;
        *settings = settings.profile_defaults();
        if let Some(coverage) = self.grass_coverage.as_mut()
            && self
                .launch_overrides
                .iter()
                .any(|flag| flag == "grass:stream-radius")
        {
            // Reset owns the default preferences; live application establishes coverage again.
            self.stored.stream_radius = settings.stream_radius;
            self.stored.unload_radius = settings.unload_radius;
            *coverage = (settings.stream_radius, settings.unload_radius);
        }
        self.status = if self
            .launch_overrides
            .iter()
            .any(|flag| flag == "--start-shot")
        {
            "Defaults selected. Settings marked restart apply on the next start. Save preserves the pre-launch FOV, window mode, and window size.".into()
        } else {
            "Defaults selected. Settings marked restart apply on the next start. Choose Save to keep them.".into()
        };
    }

    pub fn save(&mut self, settings: &RenderingSettings) {
        self.status = match self.path.as_ref() {
            Some(path) => match save_settings_with_drawing_ownership(
                path,
                &self.persisted(settings),
                self.metal_drawing_auto_unowned,
            ) {
                Ok(()) if self.launch_overrides.iter().any(|flag| flag == "--start-shot") =>
                    "Settings saved. Changes to grass, grass radius, drawing, occlusion, the visual profile and IO threads apply after restart. Save preserves the pre-launch FOV, window mode, and window size.".into(),
                Ok(()) => "Settings saved. Changes to grass, grass radius, drawing, occlusion, the visual profile and IO threads apply after restart.".into(),
                Err(error) => format!("Could not save settings: {error}"),
            },
            None => "Saving is unavailable for this session.".into(),
        };
    }

    /// What the file should hold for these settings. A field owned by an explicit launch option
    /// keeps the value the file held before the run, or the menu default when there was no valid
    /// file, so a launch value is never written. The running settings are not changed, and the
    /// launch value stays in effect until the next run.
    fn persisted(&self, settings: &RenderingSettings) -> RenderingSettings {
        let mut persisted = settings.clone();
        persisted.window_size_override = None;
        persisted.take_launch_owned_values(&self.stored, &self.launch_overrides);
        if let Some((stream_radius, unload_radius)) = self.grass_coverage {
            if persisted.stream_radius == stream_radius {
                persisted.stream_radius = self.stored.stream_radius;
            }
            if persisted.unload_radius == unload_radius {
                // A menu edit to the stream ring still needs a covering unload ring.
                persisted.unload_radius = self.stored.unload_radius.max(persisted.stream_radius);
            }
        }
        if self
            .launch_overrides
            .iter()
            .any(|flag| flag == "--start-shot")
        {
            persisted.horizontal_fov_degrees = self.stored.horizontal_fov_degrees;
            persisted.window_mode = self.stored.window_mode;
            persisted.window_size = self.stored.window_size;
        }
        if self.preserve_unavailable_record_mode && !self.unavailable_record_mode_replaced {
            persisted.color_grade = self.stored.color_grade;
        }
        if settings.running_skyrim {
            // `color_grade` holds the `skyrim` choice this session. The file's `color_grade` is
            // the `mudcrab` choice and must survive a `skyrim` run. The `skyrim` choice is saved
            // only once the user moves off the default or has saved one before.
            let default = crate::visual_profile::VisualProfile::Skyrim
                .default_color_grade()
                .index();
            persisted.skyrim_color_grade = (settings.color_grade != default
                || self.stored.skyrim_color_grade.is_some())
            .then_some(settings.color_grade);
            persisted.color_grade = self.stored.color_grade;
            if self.preserve_unavailable_record_mode && !self.unavailable_record_mode_replaced {
                persisted.skyrim_color_grade = self.stored.skyrim_color_grade;
            }
        } else {
            persisted.skyrim_color_grade = self.stored.skyrim_color_grade;
        }
        persisted.running_skyrim = false;
        persisted
    }
}

fn preferences_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let root = std::env::var_os("HOME")
        .map(|root| PathBuf::from(root).join("Library/Application Support"));
    #[cfg(target_os = "windows")]
    let root = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let root = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|root| Path::new(root).is_absolute())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|root| PathBuf::from(root).join(".config")));
    root.map(|root| root.join("Mudcrab/settings.json"))
}

pub(crate) fn prepare_settings(config: &mut EngineConfig) -> (RenderingSettings, SettingsFile) {
    prepare_settings_at(config, preferences_path())
}

/// Interactive runs automatically use the existing appearance format beside settings.json.
/// Explicit CLI/environment selections already in the config keep their developer precedence.
fn select_user_grass_tuning(config: &mut EngineConfig, preferences: Option<&Path>) {
    if config.grass_tuning.is_none()
        && let Some(path) = preferences
            .and_then(Path::parent)
            .map(|root| root.join("grass.toml"))
        && path.is_file()
    {
        config.grass_tuning = Some(path);
    }
}

/// Resolve saved preferences with launch ownership and active grass terrain coverage.
pub(crate) fn prepare_settings_at(
    config: &mut EngineConfig,
    path: Option<PathBuf>,
) -> (RenderingSettings, SettingsFile) {
    select_user_grass_tuning(config, path.as_deref());
    let mut settings = RenderingSettings::default();
    settings.take_launch_values(config);
    let no_preferences_path = path.is_none();
    let mut file = SettingsFile {
        path,
        status: SETTINGS_STATUS_HINT.into(),
        stored: RenderingSettings::default(),
        launch_overrides: config.settings_overrides.clone(),
        grass_coverage: None,
        preserve_unavailable_record_mode: false,
        unavailable_record_mode_replaced: false,
        metal_drawing_default_available: no_preferences_path,
        metal_drawing_auto_unowned: false,
    };
    if let Some(path) = &file.path {
        match std::fs::read(path) {
            Ok(bytes) => {
                let saved = serde_json::from_slice::<RenderingSettings>(&bytes)
                    .map_err(|e| e.to_string())
                    .and_then(|mut s| {
                        s.migrate_streaming_defaults();
                        let radius = s.grass_radius.clamp(1, 2);
                        if s.grass_radius != radius {
                            file.status = format!("Saved grass radius {} clamped to {radius}; larger radii are CLI-only.", s.grass_radius);
                            warn!(old = s.grass_radius, radius, "saved grass radius clamped");
                            s.grass_radius = radius;
                        }
                        s.validate().map(|()| s)
                    });
                match saved {
                    Ok(saved) => {
                        file.stored = saved.clone();
                        settings = saved;
                        file.metal_drawing_default_available =
                            serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|raw| {
                                raw.get("indirect_drawing").is_none()
                                    && raw.get("occlusion_culling").is_none()
                            });
                        settings.retain_explicit_launch_values(config);
                        settings.apply_profile_grade(config);
                        if settings.visual_profile
                            == crate::visual_profile::VisualProfile::Skyrim.index()
                            && file.stored.skyrim_color_grade.is_none()
                            && file.stored.color_grade != config.color_grade.index()
                            && !config
                                .settings_overrides
                                .iter()
                                .any(|flag| flag == "--color-grade")
                        {
                            file.status = "The saved grade mode belongs to the mudcrab profile. The skyrim profile starts with the grade off. Choose a grade mode and Save to keep one for skyrim.".into();
                        }
                        if let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&bytes)
                            && raw.get("fov_degrees").is_some()
                            && raw.get("horizontal_fov_degrees").is_none()
                        {
                            // The old key held a vertical angle (#904). It cannot be read as a
                            // horizontal one, so the retail default applies until the next Save.
                            let default = settings.horizontal_fov_degrees;
                            warn!(
                                default,
                                "saved vertical field of view ignored; the horizontal default applies"
                            );
                            let fov = format!(
                                "The saved vertical field of view was replaced by the horizontal default of {default} degrees."
                            );
                            // Keep an earlier status line, such as the skyrim grade notice.
                            file.status = if file.status == SETTINGS_STATUS_HINT {
                                fov
                            } else {
                                format!("{} {fov}", file.status)
                            };
                        }
                        if settings.color_grade
                            == crate::color_pipeline::SceneGradeMode::RecordSrgb.index()
                            && config.image_space_selection().ok().flatten().is_none()
                            && !config
                                .settings_overrides
                                .iter()
                                .any(|flag| flag == "--color-grade")
                        {
                            settings.color_grade = config.color_grade.index();
                            file.preserve_unavailable_record_mode = true;
                            file.status = "Saved record-srgb grade is unavailable without an explicit image-space selection; using the profile's default grade.".into();
                        }
                    }
                    Err(error) => {
                        file.status = format!("Saved settings ignored: {error}");
                        warn!(%error, "saved rendering settings ignored");
                        file.metal_drawing_default_available = true;
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                file.metal_drawing_default_available = true;
            }
            Err(error) => file.status = format!("Could not read settings: {error}"),
        }
    }
    // Resolve grass before sizing terrain. Menu edits remain next-start requests;
    // apply_config deliberately leaves the active grass state and radius alone.
    config.grass = settings.grass;
    config.grass_radius = settings.grass_radius;
    config.grass_disabled_by_terrain = false;
    config.disable_grass_outside_explicit_terrain();
    config.discard_inactive_grass_imports();
    config.grass_terrain_radii = None;
    let before_coverage = (settings.stream_radius, settings.unload_radius);
    settings.retain_grass_coverage(config);
    let after_coverage = (settings.stream_radius, settings.unload_radius);
    // Track automatic coverage even when wider saved radii already cover grass.
    let automatic_grass = config.grass
        && config.loads_world()
        && config
            .settings_overrides
            .iter()
            .any(|flag| flag == "grass:stream-radius");
    file.grass_coverage =
        (before_coverage != after_coverage || automatic_grass).then_some(after_coverage);
    if file.grass_coverage.is_some() {
        config.grass_terrain_radii = Some(before_coverage);
    }
    settings.apply_config(config);
    config.io_threads = settings.io_threads;
    if let Some(profile) = crate::visual_profile::VisualProfile::from_index(settings.visual_profile)
    {
        config.visual_profile = profile;
    }
    settings.running_skyrim = config.visual_profile == crate::visual_profile::VisualProfile::Skyrim;
    settings.skyrim_hdr_config = config.retail_hdr;
    (settings, file)
}

#[cfg(test)]
fn save_settings(path: &Path, settings: &RenderingSettings) -> Result<(), String> {
    save_settings_with_drawing_ownership(path, settings, false)
}

fn save_settings_with_drawing_ownership(
    path: &Path,
    settings: &RenderingSettings,
    omit_automatic_drawing: bool,
) -> Result<(), String> {
    settings.validate()?;
    let mut value = serde_json::to_value(settings).map_err(|e| e.to_string())?;
    if omit_automatic_drawing {
        let object = value
            .as_object_mut()
            .expect("settings serialize as an object");
        object.remove("indirect_drawing");
        object.remove("occlusion_culling");
    }
    let bytes = serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?;
    let parent = path.parent().ok_or("settings path has no parent")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let temporary = parent.join(format!("settings-{}-{stamp}.tmp", std::process::id()));
    let result = (|| {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|e: std::io::Error| e.to_string())
}

/// Retain live grass coverage without flagging unchanged renderer preferences.
fn retain_live_grass_coverage(mut settings: Mut<RenderingSettings>, config: &EngineConfig) {
    let before = (settings.stream_radius, settings.unload_radius);
    settings
        .bypass_change_detection()
        .retain_grass_coverage(config);
    if before != (settings.stream_radius, settings.unload_radius) {
        settings.set_changed();
    }
}

/// Targets affected by interactive renderer preferences, grouped under Bevy's system parameter limit.
#[derive(bevy::ecs::system::SystemParam)]
#[allow(clippy::type_complexity)]
pub(crate) struct RenderSettingsTargets<'w, 's> {
    cameras: Query<
        'w,
        's,
        (
            Entity,
            &'static mut Exposure,
            &'static mut Tonemapping,
            &'static mut Msaa,
            &'static mut Projection,
            Ref<'static, StreamingCamera>,
        ),
        With<StreamingCamera>,
    >,
    reflections: Query<'w, 's, (Entity, Ref<'static, crate::render::WaterReflectionCamera>)>,
    /// The game clock, for the hour of the weather-driven sky palette.
    clock: Option<Res<'w, crate::sun::GameClock>>,
    /// The sun and the "a sun light appeared since the last apply" check need conflicting
    /// access (`&mut DirectionalLight` against that component's change tick), so they share a
    /// `ParamSet`. Every other target's marker is not mutated by this system, so those live in
    /// `new_targets` as one query.
    sun: ParamSet<
        'w,
        's,
        (
            Query<
                'w,
                's,
                (
                    &'static mut DirectionalLight,
                    &'static mut CascadeShadowConfig,
                ),
            >,
            Query<'w, 's, (), Added<DirectionalLight>>,
        ),
    >,
    ambient: Option<ResMut<'w, GlobalAmbientLight>>,
    shadow_map: Option<ResMut<'w, DirectionalLightShadowMap>>,
    point_shadow_map: Option<ResMut<'w, PointLightShadowMap>>,
    upload: Option<ResMut<'w, RenderAssetBytesPerFrame>>,
    windows: Query<'w, 's, (&'static mut Window, Ref<'static, PrimaryWindow>)>,
    hud: Query<'w, 's, &'static mut Node, With<crate::physics::NoclipOverlay>>,
    /// Targets that appeared since the last apply. A camera, light, window or overlay
    /// spawned after the last preference change still needs the current settings, so
    /// `apply_render_settings` runs for it even though nothing else changed.
    new_targets: Query<
        'w,
        's,
        (),
        Or<(
            Added<StreamingCamera>,
            Added<crate::render::WaterReflectionCamera>,
            Added<PrimaryWindow>,
            Added<crate::physics::NoclipOverlay>,
        )>,
    >,
}

/// Applies the automatic Metal drawing default to noninteractive runs.
/// Interactive runs apply the same default through `apply_render_settings`.
pub struct RenderSettingsPlugin;

/// The drawing mode selected before this session's views are first extracted. Bevy retains
/// preprocessing buffers for that mode, so each view keeps it for its lifetime.
#[derive(Clone, Copy)]
pub(crate) struct SessionDrawingSettings {
    indirect_drawing: bool,
    occlusion_culling: bool,
}

impl SessionDrawingSettings {
    fn from_settings(settings: &RenderingSettings) -> Self {
        Self {
            indirect_drawing: settings.indirect_drawing,
            occlusion_culling: settings.occlusion_culling,
        }
    }
}

impl Plugin for RenderSettingsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<RenderingSettings>()
            .add_systems(Update, apply_metal_direct_default);
        if !app.world().contains_resource::<SettingsFile>() {
            app.insert_resource(SettingsFile::session_only());
        }
    }
}

fn should_enable_metal_direct_default(
    settings: &RenderingSettings,
    file: &mut SettingsFile,
    metal_backend: bool,
) -> bool {
    let eligible = metal_backend && file.take_metal_drawing_default();
    let apply = eligible && settings.indirect_drawing && settings.occlusion_culling;
    if apply {
        file.metal_drawing_auto_unowned = true;
    }
    apply
}

fn apply_metal_direct_default(
    mut settings: ResMut<RenderingSettings>,
    adapter: Option<Res<bevy::render::renderer::RenderAdapterInfo>>,
    mut file: ResMut<SettingsFile>,
    mut commands: Commands,
    world_views: Query<(Entity, Ref<StreamingCamera>)>,
    reflection_views: Query<(Entity, Ref<crate::render::WaterReflectionCamera>)>,
    mut automatic_direct: Local<Option<bool>>,
) {
    let Some(adapter) = adapter else {
        return;
    };
    let apply = *automatic_direct.get_or_insert_with(|| {
        let apply = should_enable_metal_direct_default(
            &settings,
            &mut file,
            adapter.backend == wgpu::Backend::Metal,
        );
        if apply {
            settings.indirect_drawing = false;
            settings.occlusion_culling = false;
        }
        apply
    });
    if !apply {
        return;
    }
    for (entity, camera) in &world_views {
        if camera.is_added() {
            commands
                .entity(entity)
                .insert(NoIndirectDrawing)
                .remove::<OcclusionCulling>();
        }
    }
    for (entity, camera) in &reflection_views {
        if camera.is_added() {
            commands
                .entity(entity)
                .insert(NoIndirectDrawing)
                .remove::<OcclusionCulling>();
        }
    }
}

/// The window shape retail's field of view keys are defined at. Retail holds the vertical angle
/// and shows more at the sides of a wider window (Hor+): FOV 80 is 80 degrees across a 16:9
/// window, and the vertical angle stays the same on other windows, measured at 4:3, 16:9 and
/// 21:9, assumed for other shapes
/// (`docs/research/retail/q7a-camera-states.md`, "Window shape").
pub const RETAIL_FOV_REFERENCE_ASPECT: f32 = 16.0 / 9.0;

/// Bevy's vertical angle for a retail field of view key: the vertical angle of that many degrees
/// across 16:9, held on every window (measured at 4:3, 16:9 and 21:9, assumed for other shapes).
pub fn retail_vertical_fov_radians(horizontal_degrees: f32) -> f32 {
    crate::shots::vertical_fov_degrees(horizontal_degrees, RETAIL_FOV_REFERENCE_ASPECT).to_radians()
}

/// The retail-convention angle that frames a `--shots` pose. A pose's `hfov` is the angle across
/// its own frame, so its vertical angle is expressed again as the angle across 16:9.
pub fn retail_fov_for_frame(hfov_degrees: f32, aspect: f32) -> f32 {
    let half_vertical = crate::shots::vertical_fov_degrees(hfov_degrees, aspect).to_radians() * 0.5;
    (half_vertical.tan() * RETAIL_FOV_REFERENCE_ASPECT)
        .atan()
        .to_degrees()
        * 2.0
}

/// Apply only on preference changes. Weather, light budgets and water read the same resource.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_render_settings(
    mut settings: ResMut<RenderingSettings>,
    mut config: ResMut<EngineConfig>,
    mut commands: Commands,
    grade_source: Option<Res<crate::color_pipeline::SceneGradeSource>>,
    mut tone_map_source: Option<ResMut<crate::tone_mapping::SceneToneMapSource>>,
    current_mode: Option<Res<crate::color_pipeline::SceneGradeMode>>,
    current_preset: Option<Res<crate::color_pipeline::SceneVisualPreset>>,
    current_overrides: Option<Res<crate::color_pipeline::SceneGradeOverrides>>,
    mut sky_palette: Option<ResMut<crate::sky::SkyPalette>>,
    mut targets: RenderSettingsTargets,
    mut previous: Local<Option<RenderingSettings>>,
    mut session_drawing: Local<Option<SessionDrawingSettings>>,
    adapter: Option<Res<RenderAdapter>>,
    adapter_info: Option<Res<bevy::render::renderer::RenderAdapterInfo>>,
    mut file: Option<ResMut<SettingsFile>>,
    mut grass_fade: Option<ResMut<crate::grass::GrassFade>>,
) {
    if let Some(file) = file.as_deref_mut()
        && should_enable_metal_direct_default(
            &settings,
            file,
            adapter_info.is_some_and(|info| info.backend == wgpu::Backend::Metal),
        )
    {
        settings.indirect_drawing = false;
        settings.occlusion_culling = false;
    }
    let drawing =
        *session_drawing.get_or_insert_with(|| SessionDrawingSettings::from_settings(&settings));
    // This system writes some of its own inputs (the shown grade values, the MSAA fallback and
    // the engine config), so the resource tick alone cannot mean "a preference changed": compare
    // against the snapshot left by the previous run, and also run when the engine config or the
    // renderer changed underneath it, or when a render target appeared since the last run.
    // A settled frame returns here and does none of the work below.
    let preferences_changed = settings.is_changed()
        || previous.as_ref() != Some(&*settings)
        || config.is_changed()
        || adapter.as_ref().is_some_and(|adapter| adapter.is_changed())
        || !targets.new_targets.is_empty()
        || !targets.sun.p1().is_empty();
    if !preferences_changed {
        return;
    }
    let before_coverage = (settings.stream_radius, settings.unload_radius);
    retain_live_grass_coverage(settings.reborrow(), &config);
    if let Some(file) = file.as_deref_mut()
        && let Some(coverage) = file.grass_coverage.as_mut()
    {
        let launch_owns_radii = file
            .launch_overrides
            .iter()
            .any(|flag| matches!(flag.as_str(), "--stream-radius" | "ini:stream-radius"));
        if !launch_owns_radii {
            // Retain menu intent before live coverage replaces a smaller preferred radius.
            if before_coverage.0 != coverage.0 {
                file.stored.stream_radius = before_coverage.0;
            }
            if before_coverage.1 != coverage.1 {
                file.stored.unload_radius = before_coverage.1;
            }
        }
        *coverage = (settings.stream_radius, settings.unload_radius);
    }
    if previous.as_ref().is_some_and(|previous| {
        previous.window_size != settings.window_size || previous.window_mode != settings.window_mode
    }) {
        settings.window_size_override = None;
    }
    let old_mode = current_mode
        .as_deref()
        .copied()
        .unwrap_or(crate::color_pipeline::SceneGradeMode::SnapshotSrgb);
    let old_preset = current_preset
        .as_deref()
        .copied()
        .unwrap_or(crate::color_pipeline::SceneVisualPreset::CoolGray);
    let mode = crate::color_pipeline::SceneGradeMode::from_index(settings.color_grade);
    let preset = if settings.visual_preset == 0 {
        crate::color_pipeline::SceneVisualPreset::Vivid
    } else {
        crate::color_pipeline::SceneVisualPreset::CoolGray
    };
    let source = grade_source.as_deref().cloned().unwrap_or_default();
    let mut tone = tone_map_source.as_deref().cloned().unwrap_or_default();
    let selected_tonemapping = TONE_MAPS[settings.tone_map];
    tone.bevy_tonemapping = selected_tonemapping;
    let tone_map_changed = tone_map_source
        .as_deref()
        .is_some_and(|source| source.bevy_tonemapping != selected_tonemapping);
    if tone_map_changed && let Some(source) = tone_map_source.as_deref_mut() {
        source.bevy_tonemapping = selected_tonemapping;
    }
    let overrides = settings.grade_overrides();
    let resolved = mode
        .ok_or_else(|| "unsupported persisted grade mode".to_owned())
        .and_then(|mode| tone.resolve_with_overrides(&source, mode, preset, overrides));
    match resolved {
        Ok(resolved) => {
            let mode = mode.expect("resolved mode is present");
            if previous
                .as_ref()
                .is_some_and(|previous| previous.color_grade != settings.color_grade)
                && let Some(file) = file.as_deref_mut()
            {
                file.note_grade_mode_selection();
            }
            // Through `ResMut` the call itself would mark the resource changed even when every
            // value already matches, so the tick is set only for a real difference.
            if settings
                .bypass_change_detection()
                .show_resolved_grade(resolved.grade, resolved.post.pivot)
            {
                settings.set_changed();
            }
            let next_palette = source.sky_palette(
                preset,
                targets
                    .clock
                    .as_deref()
                    .map_or(crate::sun::RETAIL_GAME_HOUR, |clock| clock.hour),
            );
            let palette_changed = sky_palette.as_deref() != Some(&next_palette);
            if palette_changed && let Some(palette) = sky_palette.as_deref_mut() {
                *palette = next_palette;
            }
            // Re-inserting an equal value still bumps the change tick, and every reader of
            // these resources (the scene grade pipeline, the menu) keys its work on that
            // tick. Insert only what actually differs.
            if current_mode.as_deref() != Some(&mode) {
                commands.insert_resource(mode);
            }
            if current_preset.as_deref() != Some(&preset) {
                commands.insert_resource(preset);
            }
            if current_overrides.as_deref() != Some(&overrides) {
                commands.insert_resource(overrides);
            }
        }
        Err(error) => {
            if let Some(previous) = previous.as_ref() {
                settings.restore_grade_controls(previous);
            } else {
                settings.color_grade = old_mode.index();
                settings.visual_preset =
                    usize::from(old_preset == crate::color_pipeline::SceneVisualPreset::CoolGray);
            }
            if let Some(file) = file.as_deref_mut() {
                file.status = format!("Grade change rejected: {error}");
            }
        }
    }
    let samples = [1, 2, 4, 8][settings.msaa];
    if settings.msaa != 0
        && let Some(adapter) = adapter
        && [
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureFormat::Depth32Float,
        ]
        .iter()
        .any(|format| {
            !adapter
                .get_texture_format_features(*format)
                .flags
                .sample_count_supported(samples)
        })
    {
        settings.msaa = 0;
        if let Some(file) = file.as_deref_mut() {
            file.status = format!("{samples}x MSAA is unavailable on this renderer; using Off.");
        }
    }
    if settings.config_differs(&config) {
        settings.apply_config(&mut config);
    }
    // Menu changes to the terrain ring retain the same fade clamp as startup.
    if config.grass
        && let Some(fade) = grass_fade.as_deref_mut()
    {
        let (start, end) = config.effective_grass_fade();
        fade.enabled = config.grass_enable_fade;
        fade.start = start;
        fade.end = end;
    }
    let shot_driven = config.shots.is_some() || config.matched_route.is_some();
    for (entity, mut exposure, mut tone_map, mut msaa, mut projection, camera) in
        &mut targets.cameras
    {
        exposure.ev100 = config
            .visual_profile
            .scene_exposure_ev100(settings.exposure_ev100);
        if tone.mode == crate::tone_mapping::SceneToneMapMode::Tony {
            *tone_map = config
                .visual_profile
                .display_tonemapping(TONE_MAPS[settings.tone_map]);
        }
        *msaa = MSAA_MODES[settings.msaa];
        // A shots or matched-route run frames each pose itself, from that pose's own angle.
        if !shot_driven && let Projection::Perspective(p) = &mut *projection {
            p.fov = retail_vertical_fov_radians(settings.horizontal_fov_degrees);
        }
        apply_camera_features(&mut commands, entity, &settings, drawing, camera.is_added());
    }
    for (entity, camera) in &targets.reflections {
        commands.entity(entity).insert(MSAA_MODES[settings.msaa]);
        apply_camera_features(&mut commands, entity, &settings, drawing, camera.is_added());
    }
    // Under `skyrim` the weather and the cell own the sun and ambient levels and colours, in
    // retail units (`retail_lighting.rs`, #1006): the menu's values are `mudcrab`'s lux. Its sun
    // switch still applies.
    let retail = crate::retail_lighting::LightUnits::of(config.visual_profile).is_retail();
    for (mut light, mut cascades) in &mut targets.sun.p0() {
        if !retail {
            light.illuminance = if settings.sun {
                settings.sun_illuminance
            } else {
                0.0
            };
            light.color = Color::srgb(
                settings.sun_color[0],
                settings.sun_color[1],
                settings.sun_color[2],
            );
        } else if !settings.sun {
            light.illuminance = 0.0;
        } else if light.illuminance == 0.0 {
            light.illuminance = crate::retail_lighting::LightUnits::Retail
                .startup_levels()
                .0;
        }
        light.shadow_maps_enabled = settings.sun && settings.shadows;
        *cascades = crate::sun::sun_shadow_cascades_for(
            &config,
            settings.shadow_cascades,
            settings.shadow_distance_scale,
        );
    }
    if !retail && let Some(ambient) = targets.ambient.as_deref_mut() {
        ambient.brightness = settings.ambient_brightness;
        ambient.color = Color::srgb(
            settings.ambient_color[0],
            settings.ambient_color[1],
            settings.ambient_color[2],
        );
    }
    if let Some(shadow_map) = targets.shadow_map.as_deref_mut() {
        shadow_map.size = SHADOW_SIZES[settings.shadow_size];
    }
    if let Some(shadow_map) = targets.point_shadow_map.as_deref_mut() {
        shadow_map.size = SHADOW_SIZES[settings.point_shadow_size];
    }
    if let Some(upload) = targets.upload.as_deref_mut() {
        *upload = RenderAssetBytesPerFrame {
            max_bytes: config.max_upload_bytes_per_frame(),
        };
    }
    for (mut window, primary) in &mut targets.windows {
        // A primary window that replaced the first one starts at its own defaults, so it
        // takes the configured mode and size whether or not the preference changed.
        let added = primary.is_added();
        window.present_mode = if settings.vsync {
            PresentMode::AutoVsync
        } else {
            PresentMode::AutoNoVsync
        };
        if added
            || previous
                .as_ref()
                .is_none_or(|previous| previous.window_mode != settings.window_mode)
        {
            window.mode = if settings.window_mode == 0 {
                WindowMode::Windowed
            } else {
                WindowMode::BorderlessFullscreen(MonitorSelection::Current)
            };
        }
        if added
            || (settings.window_mode == 0
                && previous.as_ref().is_none_or(|previous| {
                    previous.window_size != settings.window_size
                        || previous.window_mode != settings.window_mode
                        || previous.window_size_override != settings.window_size_override
                }))
        {
            // Both sizes are logical points: the window backend multiplies them by the display
            // scale factor, so a 2.0 display gets twice as many physical pixels.
            let (width, height) = settings
                .window_size_override
                .unwrap_or(WINDOW_SIZES[settings.window_size]);
            window.resolution.set(width as f32, height as f32);
        }
    }
    for mut node in &mut targets.hud {
        node.display = if settings.hud {
            Display::Flex
        } else {
            Display::None
        };
    }
    *previous = Some(settings.clone());
}

fn apply_camera_features(
    commands: &mut Commands,
    camera: Entity,
    settings: &RenderingSettings,
    drawing: SessionDrawingSettings,
    added: bool,
) {
    let mut camera = commands.entity(camera);
    if settings.cpu_frustum_culling {
        camera.remove::<NoCpuCulling>();
    } else {
        camera.insert(NoCpuCulling);
    }
    if added {
        if drawing.indirect_drawing {
            camera.remove::<NoIndirectDrawing>();
        } else {
            camera.insert(NoIndirectDrawing);
        }
        if drawing.occlusion_culling {
            camera.insert(OcclusionCulling);
        } else {
            camera.remove::<OcclusionCulling>();
        }
    }
    // Active occlusion retains its required depth prepass until the next start.
    if settings.depth_prepass || drawing.occlusion_culling {
        camera.insert(DepthPrepass);
    } else {
        camera.remove::<DepthPrepass>();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::ConfigAction, console::AppConsoleExt};

    fn launch(args: &[String]) -> EngineConfig {
        match EngineConfig::from_args(args.iter().cloned()).unwrap() {
            ConfigAction::Run(config) => *config,
            ConfigAction::Help | ConfigAction::Version => panic!("expected a run"),
        }
    }

    /// Exercise renderer preferences on a streamed world camera and a separate reflection camera.
    fn msaa_settings_app(
        config: EngineConfig,
        settings: RenderingSettings,
        file: SettingsFile,
    ) -> (App, Entity, Entity) {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(config)
            .insert_resource(settings)
            .insert_resource(file)
            .add_systems(Update, apply_render_settings);
        let camera = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                crate::color_pipeline::SceneColorPipeline::default(),
                StreamingCamera,
                Msaa::Sample4,
            ))
            .id();
        let reflection = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                crate::render::WaterReflectionCamera,
                Msaa::Sample4,
            ))
            .id();
        (app, camera, reflection)
    }

    /// No-op coverage checks stay clean, while actual radius repairs mark the resource changed.
    #[test]
    fn g3_live_grass_coverage_only_dirties_settings_when_radii_change() {
        for (args, radii, expected) in [
            (vec![], (1, 1), (1, 1)),
            (vec!["--benchmark-only", "--grass"], (1, 1), (1, 1)),
            (vec!["--grass", "--grass-radius", "7"], (8, 9), (8, 9)),
            (vec!["--grass", "--grass-radius", "7"], (11, 15), (11, 15)),
            (vec!["--grass", "--stream-radius", "3"], (3, 4), (3, 4)),
            (vec!["--grass", "--grass-radius", "7"], (2, 3), (8, 9)),
            (vec!["--grass", "--grass-radius", "7"], (8, 8), (8, 9)),
            (vec!["--grass", "--stream-radius", "3"], (1, 1), (2, 2)),
        ] {
            let mut config = launch(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
            if args.is_empty() {
                config.grass = false;
            }
            let mut world = World::new();
            world.insert_resource(RenderingSettings {
                stream_radius: radii.0,
                unload_radius: radii.1,
                ..default()
            });
            world.clear_trackers();
            retain_live_grass_coverage(world.resource_mut::<RenderingSettings>(), &config);
            let settings = world.resource::<RenderingSettings>();
            assert_eq!(
                (settings.stream_radius, settings.unload_radius),
                expected,
                "{args:?}"
            );
            assert_eq!(
                world.is_resource_changed::<RenderingSettings>(),
                radii != expected,
                "{args:?}: unchanged coverage must not dirty settings"
            );
            world.clear_trackers();
            retain_live_grass_coverage(world.resource_mut::<RenderingSettings>(), &config);
            assert!(
                !world.is_resource_changed::<RenderingSettings>(),
                "{args:?}: second check"
            );
            world.resource_mut::<RenderingSettings>().set_changed();
            retain_live_grass_coverage(world.resource_mut::<RenderingSettings>(), &config);
            assert!(
                world.is_resource_changed::<RenderingSettings>(),
                "{args:?}: existing change"
            );
        }
    }

    /// Saved narrow terrain radii cannot remove the ring required by automatically sized grass.
    #[test]
    fn g3_saved_preferences_keep_automatic_grass_streaming_coverage() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let saved = RenderingSettings {
            stream_radius: 2,
            unload_radius: 3,
            exposure_ev100: 8.5,
            ..default()
        };
        save_settings(&path, &saved).unwrap();
        let mut config = launch(&["--grass", "--grass-radius", "7"].map(String::from));
        assert_eq!((config.stream_radius, config.unload_radius), (8, 9));

        let (loaded, _) = prepare_settings_at(&mut config, Some(path));

        assert_eq!((config.stream_radius, config.unload_radius), (8, 9));
        assert_eq!((loaded.stream_radius, loaded.unload_radius), (8, 9));
        assert_eq!(config.effective_grass_radius(), 7);
        assert_eq!(loaded.exposure_ev100, saved.exposure_ev100);
        assert!(config.validate_grass().is_ok());
    }

    /// Exercise the production preference/cache startup sequence with isolated synthetic files.
    fn check_cache_startup_radii(cache_kind: &str, saved: bool, terrain_args: &[&str]) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        if saved {
            save_settings(
                &path,
                &RenderingSettings {
                    stream_radius: 2,
                    unload_radius: 5,
                    ..default()
                },
            )
            .unwrap();
        }
        let cache_path = directory.path().join("grass_cache.rkyv");
        match cache_kind {
            "missing" => {}
            "corrupt" => std::fs::write(&cache_path, b"broken").unwrap(),
            "old" | "valid" => {
                let cache = shared::grass::GrassCache {
                    version: if cache_kind == "old" {
                        5
                    } else {
                        shared::grass::GRASS_CACHE_VERSION
                    },
                    types: vec![],
                    cells: vec![],
                };
                std::fs::write(
                    &cache_path,
                    rkyv::to_bytes::<rkyv::rancor::Error>(&cache).unwrap(),
                )
                .unwrap();
            }
            _ => panic!("unknown fixture cache"),
        }
        let ini = directory.path().join("Skyrim.ini");
        std::fs::write(&ini, "[General]\nuGridsToLoad=9\n").unwrap();
        let terrain_args: Vec<String> = terrain_args
            .iter()
            .map(|arg| {
                if *arg == "INI" {
                    ini.to_str().unwrap()
                } else {
                    arg
                }
                .to_string()
            })
            .collect();
        let mut config = launch(
            &["--grass", "--grass-radius", "32"]
                .map(String::from)
                .into_iter()
                .chain(terrain_args.iter().cloned())
                .collect::<Vec<_>>(),
        );
        config.assets_dir = directory.path().to_path_buf();
        let mut preferences = prepare_settings_at(&mut config, Some(path.clone()));
        let cache =
            crate::app::load_optional_grass_cache(&mut config, true, Some(&mut preferences));
        let valid = cache_kind == "valid";
        assert_eq!(cache.is_some(), valid);
        assert_eq!(config.grass, valid);
        let mut without_grass = launch(
            &terrain_args
                .iter()
                .cloned()
                .chain(["--no-grass".into()])
                .collect::<Vec<_>>(),
        );
        let (baseline, _) = prepare_settings_at(&mut without_grass, Some(path.clone()));
        let expected = if valid && terrain_args.is_empty() {
            (33, 34)
        } else {
            (baseline.stream_radius, baseline.unload_radius)
        };
        assert_eq!((config.stream_radius, config.unload_radius), expected);
        assert_eq!(
            (preferences.0.stream_radius, preferences.0.unload_radius),
            expected
        );
        preferences.0.exposure_ev100 = 8.5;
        preferences.1.save(&preferences.0);
        assert!(
            preferences.1.status.starts_with("Settings saved"),
            "{}",
            preferences.1.status
        );
        let (reloaded, _) = prepare_settings_at(&mut launch(&["--no-grass".into()]), Some(path));
        assert_eq!(
            (reloaded.stream_radius, reloaded.unload_radius),
            if saved { (2, 5) } else { (2, 3) }
        );
        assert_eq!(reloaded.exposure_ev100, 8.5);
    }

    #[test]
    fn g3_missing_cache_preserves_wider_saved_radii() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(
            &path,
            &RenderingSettings {
                stream_radius: 11,
                unload_radius: 15,
                ..default()
            },
        )
        .unwrap();
        let mut config = launch(&["--grass".into(), "--grass-radius".into(), "7".into()]);
        config.assets_dir = directory.path().to_path_buf();
        let mut preferences = prepare_settings_at(&mut config, Some(path));
        assert!(
            crate::app::load_optional_grass_cache(&mut config, true, Some(&mut preferences))
                .is_none()
        );
        assert_eq!((config.stream_radius, config.unload_radius), (11, 15));
        assert_eq!(
            (preferences.0.stream_radius, preferences.0.unload_radius),
            (11, 15)
        );
    }

    #[test]
    /// An explicit narrow terrain window disables session grass after preferences resolve.
    fn g3_explicit_small_radius_disables_grass_after_preferences() {
        let mut config = launch(&["--grass".into(), "--stream-radius".into(), "1".into()]);
        let (settings, _) = prepare_settings_at(&mut config, None);
        assert!(!config.grass);
        assert!(settings.grass, "the next-start request is retained");
        assert_eq!((config.stream_radius, config.unload_radius), (1, 2));
        assert!(config.validate_grass().is_ok());
    }

    #[test]
    fn g3_excessive_automatic_grass_radius_cannot_expand_terrain() {
        let mut config = launch(&["--grass".into(), "--grass-radius".into(), "100000".into()]);
        assert!(config.validate_grass().is_err());
        assert_eq!((config.stream_radius, config.unload_radius), (2, 3));
        let (settings, _) = prepare_settings_at(&mut config, None);
        assert_eq!((settings.stream_radius, settings.unload_radius), (2, 3));
    }

    /// A missing cache disables grass, warns once and restores both saved terrain radii.
    #[test]
    fn g3_cache_startup_missing_restores_saved_radii_and_warns_once() {
        const PROBE: &str = "MUDCRAB_TEST_GRASS_CACHE_RADII";
        if std::env::var_os(PROBE).is_some() {
            check_cache_startup_radii("missing", true, &[]);
            return;
        }
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "settings::tests::g3_cache_startup_missing_restores_saved_radii_and_warns_once",
                "--nocapture",
            ])
            .env(PROBE, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert_eq!(
            stderr
                .matches("warning: grass disabled for this pack:")
                .count(),
            1,
            "{stderr}"
        );
        assert!(result.status.success(), "{stderr}");
    }

    /// Corrupt archives restore the saved radii as well as disabling grass.
    #[test]
    fn g3_cache_startup_corrupt_restores_saved_radii() {
        check_cache_startup_radii("corrupt", true, &[]);
    }

    /// Archives from an unsupported version also restore the non-grass terrain rings.
    #[test]
    fn g3_cache_startup_old_restores_saved_radii() {
        check_cache_startup_radii("old", true, &[]);
    }

    /// A valid archive keeps the widened ring while saves retain the user's preferences.
    #[test]
    fn g3_cache_startup_valid_keeps_coverage() {
        check_cache_startup_radii("valid", true, &[]);
    }

    /// Explicit CLI terrain limits win with either a missing or a valid grass archive.
    #[test]
    fn g3_cache_startup_explicit_stream_radius_wins() {
        for cache in ["missing", "valid"] {
            check_cache_startup_radii(cache, true, &["--stream-radius", "6"]);
        }
    }

    /// Without saved settings, failed grass startup recovers the default terrain radii.
    #[test]
    fn g3_cache_startup_missing_restores_unsaved_radii() {
        check_cache_startup_radii("missing", false, &[]);
    }

    /// Imported uGridsToLoad survives rollback rather than inheriting grass's larger ring.
    #[test]
    fn g3_cache_startup_missing_restores_ini_radii() {
        check_cache_startup_radii("missing", true, &["--ini", "INI"]);
    }

    /// Menu radius changes keep the existing grass fade inside the newly generated ring.
    #[test]
    fn g3_interactive_radius_updates_grass_fade_with_its_generated_ring() {
        let mut config = launch(&["--grass", "--stream-radius", "3"].map(String::from));
        let (start, end) = config.effective_grass_fade();
        let (settings, file) = prepare_settings_at(&mut config, None);
        let (mut app, _, _) = msaa_settings_app(config, settings, file);
        app.insert_resource(crate::grass::GrassFade {
            enabled: true,
            start,
            end,
        });
        for (radius, expected_start, expected_end) in [(2, 3584.0, 4096.0), (3, 7000.0, 8000.0)] {
            {
                let mut settings = app.world_mut().resource_mut::<RenderingSettings>();
                settings.stream_radius = radius;
                settings.unload_radius = radius + 1;
            }
            app.update();
            let config = app.world().resource::<EngineConfig>();
            assert_eq!(config.stream_radius, radius);
            let fade = app.world().resource::<crate::grass::GrassFade>();
            assert!((fade.start - expected_start).abs() < 0.001);
            assert_eq!(fade.end, expected_end);
            assert!(fade.end <= config.effective_grass_radius() as f32 * 4096.0);
        }
    }

    /// Explicit terrain limits still override saved preferences and clamp the generated grass ring.
    #[test]
    fn g3_saved_preferences_respect_explicit_grass_streaming_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(
            &path,
            &RenderingSettings {
                stream_radius: 10,
                unload_radius: 12,
                exposure_ev100: 8.5,
                ..default()
            },
        )
        .unwrap();
        let mut config =
            launch(&["--grass", "--grass-radius", "7", "--stream-radius", "2"].map(String::from));

        let (loaded, _) = prepare_settings_at(&mut config, Some(path));

        assert_eq!((config.stream_radius, config.unload_radius), (2, 3));
        assert_eq!((loaded.stream_radius, loaded.unload_radius), (2, 3));
        assert_eq!(config.effective_grass_radius(), 1);
        assert_eq!(loaded.exposure_ev100, 8.5);
        assert!(config.validate_grass().is_ok());
    }

    /// Automatic grass coverage is a minimum and retains wider saved load and unload rings.
    #[test]
    fn g3_grass_keeps_larger_saved_streaming_radii() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(
            &path,
            &RenderingSettings {
                stream_radius: 10,
                unload_radius: 12,
                ..default()
            },
        )
        .unwrap();
        let mut config = launch(&["--grass", "--grass-radius", "7"].map(String::from));

        let (loaded, _) = prepare_settings_at(&mut config, Some(path));

        assert_eq!((config.stream_radius, config.unload_radius), (10, 12));
        assert_eq!((loaded.stream_radius, loaded.unload_radius), (10, 12));
        assert_eq!(config.effective_grass_radius(), 7);
    }

    /// Saving unrelated preferences never turns automatic grass coverage into terrain preferences.
    #[test]
    fn g3_grass_automatic_radii_do_not_persist() {
        for saved in [None, Some((4, 6))] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("settings.json");
            if let Some((stream_radius, unload_radius)) = saved {
                save_settings(
                    &path,
                    &RenderingSettings {
                        stream_radius,
                        unload_radius,
                        ..default()
                    },
                )
                .unwrap();
            }
            let mut config = launch(&["--grass", "--grass-radius", "7"].map(String::from));
            let (mut settings, mut file) = prepare_settings_at(&mut config, Some(path.clone()));
            assert_eq!((settings.stream_radius, settings.unload_radius), (8, 9));
            settings.exposure_ev100 = 8.5;
            file.save(&settings);
            assert!(file.status.starts_with("Settings saved"), "{}", file.status);
            let (reloaded, _) =
                prepare_settings_at(&mut launch(&["--no-grass".into()]), Some(path));
            assert_eq!(
                (reloaded.stream_radius, reloaded.unload_radius),
                saved.unwrap_or((2, 3))
            );
            assert_eq!(reloaded.exposure_ev100, 8.5);
            assert_eq!((settings.stream_radius, settings.unload_radius), (8, 9));
        }
    }

    /// Reset, apply the live grass minimum, then save and reload the actual preferences file.
    fn assert_grass_reset_saves_default_radii(saved: (i32, i32), startup: (i32, i32)) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(
            &path,
            &RenderingSettings {
                stream_radius: saved.0,
                unload_radius: saved.1,
                ..default()
            },
        )
        .unwrap();
        let mut config = launch(&["--grass", "--grass-radius", "7"].map(String::from));
        let (settings, file) = prepare_settings_at(&mut config, Some(path.clone()));
        assert_eq!((settings.stream_radius, settings.unload_radius), startup);
        assert_eq!(file.grass_coverage, Some(startup));
        let (mut app, _, _) = msaa_settings_app(config, settings, file);
        app.update();
        app.world_mut()
            .resource_scope(|world, mut file: Mut<SettingsFile>| {
                file.restore_defaults(&mut world.resource_mut::<RenderingSettings>());
            });
        {
            let settings = app.world().resource::<RenderingSettings>();
            assert_eq!((settings.stream_radius, settings.unload_radius), (2, 3));
        }
        app.update();
        {
            let settings = app.world().resource::<RenderingSettings>();
            assert_eq!(
                (settings.stream_radius, settings.unload_radius),
                (8, 9),
                "active grass still needs terrain coverage after Reset"
            );
        }
        save_app_settings(&mut app);
        let file = app.world().resource::<SettingsFile>();
        assert!(file.status.starts_with("Settings saved"), "{}", file.status);
        let (reloaded, _) = prepare_settings_at(&mut launch(&["--no-grass".into()]), Some(path));
        assert_eq!(
            (reloaded.stream_radius, reloaded.unload_radius),
            (2, 3),
            "Reset must save default radii after live grass coverage, starting from {saved:?}"
        );
    }

    /// Automatic coverage replacing smaller saved radii retains Reset's default preference intent.
    #[test]
    fn skyrim_brightness_reset_stores_gamma_one_with_custom_bounds() {
        let mut settings = RenderingSettings {
            running_skyrim: true,
            skyrim_hdr_config: crate::retail_hdr::RetailHdrConfig {
                gamma_min: 0.5,
                gamma_max: 2.5,
                ..default()
            },
            ..default()
        };
        settings.set_skyrim_brightness_position(0.75);
        assert_eq!(settings.skyrim_gamma, Some(2.0));
        settings = settings.profile_defaults();
        assert_eq!(settings.skyrim_gamma, Some(1.0));
        assert_eq!(settings.skyrim_brightness_position(), 0.25);
    }

    #[test]
    fn g3_grass_reset_defaults_saves_default_radii_from_narrow_preferences() {
        assert_grass_reset_saves_default_radii((4, 6), (8, 9));
    }

    /// Reset recomputes automatic coverage when startup previously retained wider saved radii.
    #[test]
    fn g3_grass_reset_defaults_saves_default_radii_from_wider_preferences() {
        assert_grass_reset_saves_default_radii((10, 12), (10, 12));
    }

    /// Menu radius edits survive live coverage and persist independently across a restart.
    #[test]
    fn g3_grass_menu_radius_edits_persist() {
        for (label, direction, expected) in [
            ("Full-detail radius (cells)", 1, (9, 10)),
            ("Unload radius (cells)", 1, (2, 10)),
            ("Unload radius (cells)", -1, (2, 8)),
            ("Full-detail radius (cells)", -1, (7, 7)),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("settings.json");
            let mut config = launch(&["--grass", "--grass-radius", "7"].map(String::from));
            let (settings, file) = prepare_settings_at(&mut config, Some(path.clone()));
            let (mut app, _, _) = msaa_settings_app(config, settings, file);
            app.update();
            let radius = SETTING_SPECS
                .iter()
                .find(|setting| setting.label == label)
                .unwrap();
            radius.adjust(
                &mut app.world_mut().resource_mut::<RenderingSettings>(),
                direction,
            );
            app.update();
            save_app_settings(&mut app);
            let file = app.world().resource::<SettingsFile>();
            assert!(file.status.starts_with("Settings saved"), "{}", file.status);
            let (reloaded, _) =
                prepare_settings_at(&mut launch(&["--no-grass".into()]), Some(path));
            assert_eq!(
                (reloaded.stream_radius, reloaded.unload_radius),
                expected,
                "{label} {direction}"
            );
        }
    }

    /// Grass launch radii beyond the menu limit must not prevent saving other settings.
    #[test]
    fn g3_grass_large_launch_radii_allow_saving_preferences() {
        for radius in [16, 24, 32] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("settings.json");
            let mut config = launch(&[
                "--grass".into(),
                "--grass-radius".into(),
                radius.to_string(),
            ]);
            let (mut settings, mut file) = prepare_settings_at(&mut config, Some(path.clone()));
            assert_eq!(settings.stream_radius, radius + 1);
            settings.exposure_ev100 = 8.5;
            file.save(&settings);
            assert!(file.status.starts_with("Settings saved"), "{}", file.status);
            let (reloaded, _) =
                prepare_settings_at(&mut launch(&["--no-grass".into()]), Some(path));
            assert_eq!((reloaded.stream_radius, reloaded.unload_radius), (2, 3));
            assert_eq!(reloaded.exposure_ev100, 8.5);
        }
    }

    /// Grass imported through the shared INI reader requires the same terrain coverage as CLI grass.
    #[test]
    fn g3_ini_grass_radius_survives_saved_preference_loading() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let ini = directory.path().join("grass.ini");
        std::fs::write(&ini, "[Grass]\niGrassCellRadius=7\n").unwrap();
        save_settings(
            &path,
            &RenderingSettings {
                stream_radius: 2,
                unload_radius: 3,
                exposure_ev100: 8.5,
                ..default()
            },
        )
        .unwrap();
        let mut config = launch(&["--grass".into(), "--ini".into(), ini.display().to_string()]);
        assert_eq!(config.grass_radius, 7);

        let (loaded, _) = prepare_settings_at(&mut config, Some(path));

        assert_eq!((config.stream_radius, config.unload_radius), (8, 9));
        assert_eq!((loaded.stream_radius, loaded.unload_radius), (8, 9));
        assert_eq!(config.effective_grass_radius(), 7);
        assert_eq!(loaded.exposure_ev100, 8.5);
    }

    /// Disabled grass and no-world modes leave ordinary saved streaming and exposure values intact.
    #[test]
    fn g3_inactive_grass_leaves_saved_preferences_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let ini = directory.path().join("disabled.ini");
        std::fs::write(&ini, "[Grass]\nbDrawShaderGrass=0\niGrassCellRadius=7\n").unwrap();
        let saved = RenderingSettings {
            stream_radius: 2,
            unload_radius: 3,
            exposure_ev100: 8.5,
            ..default()
        };
        save_settings(&path, &saved).unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut cases = vec![
            vec!["--no-grass".into()],
            vec!["--no-grass".into(), "--grass-radius".into(), "7".into()],
            vec!["--ini".into(), ini.display().to_string()],
        ];
        for mode in [
            "--benchmark-only",
            "--material-fixture",
            "--terrain-water-fixture",
            "--transform-bounds-fixture",
            "--renderer-fixture",
            "--physics-fixture",
        ] {
            cases.push(
                [mode, "--grass", "--grass-radius", "7"]
                    .map(String::from)
                    .to_vec(),
            );
        }
        for args in cases {
            let mut config = launch(&args);
            assert!(!config.grass || !config.loads_world(), "{args:?}");

            let (loaded, _) = prepare_settings_at(&mut config, Some(path.clone()));

            assert_eq!(
                (config.stream_radius, config.unload_radius),
                (2, 3),
                "{args:?}"
            );
            assert_eq!(
                (loaded.stream_radius, loaded.unload_radius),
                (2, 3),
                "{args:?}"
            );
            assert_eq!(loaded.exposure_ev100, saved.exposure_ev100, "{args:?}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "{args:?}");
        }
    }

    /// Grass world cameras, reflections and the file retain
    /// the selected preference, including after an unrelated exposure change.
    #[test]
    fn g3_grass_world_msaa_survives_preferences_and_later_updates() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        for (index, selected) in MSAA_MODES.into_iter().enumerate() {
            save_settings(
                &path,
                &RenderingSettings {
                    msaa: index,
                    ..default()
                },
            )
            .unwrap();
            let mut config = launch(&["--grass".into()]);
            let (settings, file) = prepare_settings_at(&mut config, Some(path.clone()));
            let (mut app, camera, reflection) = msaa_settings_app(config, settings, file);

            app.update();
            assert_eq!(app.world().get::<Msaa>(reflection), Some(&selected));
            assert_eq!(app.world().get::<Msaa>(camera), Some(&selected));
            assert_eq!(app.world().resource::<RenderingSettings>().msaa, index);

            app.world_mut()
                .resource_mut::<RenderingSettings>()
                .exposure_ev100 = 8.5;
            app.update();
            assert_eq!(app.world().get::<Exposure>(camera).unwrap().ev100, 8.5);
            assert_eq!(app.world().get::<Msaa>(camera), Some(&selected));
            assert_eq!(app.world().get::<Msaa>(reflection), Some(&selected));
            assert_eq!(app.world().resource::<RenderingSettings>().msaa, index);
            save_app_settings(&mut app);
            let persisted =
                serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap())
                    .unwrap();
            assert_eq!(persisted.stream_radius, 2);
            assert_eq!(persisted.msaa, index);
            assert_eq!(persisted.exposure_ev100, 8.5);
        }
    }

    /// Without grass, both streaming and reflection cameras honor every selected MSAA mode.
    #[test]
    fn g3_disabled_grass_cameras_honor_selected_msaa() {
        for (index, selected) in MSAA_MODES.into_iter().enumerate() {
            let (mut app, camera, reflection) = msaa_settings_app(
                launch(&["--no-grass".into()]),
                RenderingSettings {
                    msaa: index,
                    ..default()
                },
                SettingsFile::session_only(),
            );

            app.update();

            assert_eq!(app.world().get::<Msaa>(camera), Some(&selected));
            assert_eq!(app.world().get::<Msaa>(reflection), Some(&selected));
            assert_eq!(app.world().resource::<RenderingSettings>().msaa, index);
        }
    }

    fn unavailable_record_fixture(path: &Path) -> (EngineConfig, RenderingSettings, SettingsFile) {
        save_settings(
            path,
            &RenderingSettings {
                color_grade: crate::color_pipeline::SceneGradeMode::RecordSrgb.index(),
                ..default()
            },
        )
        .unwrap();
        let mut config = EngineConfig::default();
        let (settings, file) = prepare_settings_at(&mut config, Some(path.to_owned()));
        assert!(file.preserve_unavailable_record_mode);
        assert_eq!(
            settings.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb.index()
        );
        (config, settings, file)
    }

    fn unavailable_record_app(path: &Path) -> App {
        let (config, settings, file) = unavailable_record_fixture(path);
        let mode = config.color_grade;
        let preset = config.visual_preset;
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(config)
            .insert_resource(settings)
            .insert_resource(file)
            .insert_resource(mode)
            .insert_resource(preset)
            .insert_resource(crate::color_pipeline::SceneGradeSource::default())
            .insert_resource(crate::tone_mapping::SceneToneMapSource::default())
            .insert_resource(crate::sky::SkyPalette::default())
            .add_systems(Update, apply_render_settings);
        app.update();
        app
    }

    fn adjust_grade_mode(app: &mut App, direction: i32) {
        let spec = SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Grade mode")
            .unwrap();
        spec.adjust(
            app.world_mut()
                .resource_mut::<RenderingSettings>()
                .into_inner(),
            direction,
        );
        app.update();
    }

    fn save_app_settings(app: &mut App) {
        let settings = app.world().resource::<RenderingSettings>().clone();
        app.world_mut()
            .resource_mut::<SettingsFile>()
            .save(&settings);
    }

    #[test]
    fn start_shot_reset_reports_preserved_framing() {
        let mut file = SettingsFile::session_only();
        let mut settings = RenderingSettings::default();
        file.restore_defaults(&mut settings);
        assert_eq!(
            file.status,
            "Defaults selected. Settings marked restart apply on the next start. Choose Save to keep them."
        );
        file.apply_start_shot(&mut settings, 60.0, (1920, 1080));
        file.restore_defaults(&mut settings);
        assert!(
            file.status
                .contains("Save preserves the pre-launch FOV, window mode, and window size")
        );
    }

    #[test]
    fn start_shot_save_reports_preserved_framing() {
        let directory = tempfile::tempdir().unwrap();
        let mut file = SettingsFile::session_only();
        file.path = Some(directory.path().join("settings.json"));
        let mut settings = RenderingSettings::default();
        file.save(&settings);
        assert_eq!(
            file.status,
            "Settings saved. Changes to grass, grass radius, drawing, occlusion, the visual profile and IO threads apply after restart."
        );
        file.apply_start_shot(&mut settings, 60.0, (1920, 1080));
        file.save(&settings);
        assert!(file.status.contains("preserves the pre-launch FOV"));
    }

    #[test]
    fn start_shot_size_is_logical_points_at_any_display_scale() {
        let (width, height) = (1280, 800);
        for scale in [1.0_f32, 2.0] {
            let mut app = App::new();
            let settings = RenderingSettings {
                window_size_override: Some((width, height)),
                ..default()
            };
            app.add_plugins(MinimalPlugins)
                .insert_resource(EngineConfig::default())
                .insert_resource(settings)
                .add_systems(Update, apply_render_settings);
            let window = app
                .world_mut()
                .spawn((Window::default(), PrimaryWindow))
                .id();
            app.world_mut()
                .get_mut::<Window>(window)
                .unwrap()
                .resolution
                .set_scale_factor(scale);
            app.update();
            let physical = |app: &App| {
                let resolution = &app.world().get::<Window>(window).unwrap().resolution;
                assert_eq!(resolution.scale_factor_override(), None);
                assert_eq!((resolution.width(), resolution.height()), (1280.0, 800.0));
                (resolution.physical_width(), resolution.physical_height())
            };
            // 1280x800 requests 1280x800 logical points: 2560x1600 physical at scale 2.0.
            let expected = (
                (width as f32 * scale) as u32,
                (height as f32 * scale) as u32,
            );
            assert_eq!(physical(&app), expected);
            // A fullscreen round trip keeps the logical size and never forces a scale factor.
            app.world_mut()
                .resource_mut::<RenderingSettings>()
                .window_mode = 1;
            app.update();
            app.world_mut()
                .resource_mut::<RenderingSettings>()
                .window_mode = 0;
            app.update();
            let resolution = &app.world().get::<Window>(window).unwrap().resolution;
            assert_eq!(resolution.scale_factor_override(), None);
            // Leaving fullscreen releases the session size for the preference size, also logical.
            let (preset_width, preset_height) =
                WINDOW_SIZES[RenderingSettings::default().window_size];
            assert_eq!(
                (resolution.width(), resolution.height()),
                (preset_width as f32, preset_height as f32)
            );
            assert_eq!(
                (resolution.physical_width(), resolution.physical_height()),
                (
                    (preset_width as f32 * scale) as u32,
                    (preset_height as f32 * scale) as u32
                )
            );
        }
    }

    #[test]
    fn defaults_preserve_world_lighting_on_first_launch_and_reset() {
        for minimal_file in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("settings.json");
            if minimal_file {
                std::fs::write(&path, r#"{"version":1}"#).unwrap();
            }
            let mut config = EngineConfig::default();
            let (settings, file) = prepare_settings_at(&mut config, Some(path.clone()));
            let weather = crate::sky::WeatherLighting::default();
            let mut app = App::new();
            app.add_plugins(MinimalPlugins)
                .insert_resource(settings)
                .insert_resource(file)
                .insert_resource(GlobalAmbientLight {
                    color: Color::srgb(0.2, 0.3, 0.4),
                    brightness: 321.0,
                    ..default()
                })
                .add_systems(Update, apply_render_settings);
            let sun = app
                .world_mut()
                .spawn((
                    DirectionalLight {
                        color: Color::srgb(0.4, 0.3, 0.2),
                        illuminance: 123.0,
                        ..default()
                    },
                    crate::sun::sun_shadow_cascades(&config),
                ))
                .id();
            app.insert_resource(config);
            let assert_lighting = |app: &App,
                                   sun_color: Color,
                                   sun_illuminance,
                                   ambient_color: Color,
                                   ambient_brightness| {
                let light = app.world().get::<DirectionalLight>(sun).unwrap();
                let ambient = app.world().resource::<GlobalAmbientLight>();
                for (actual, expected) in [(light.color, sun_color), (ambient.color, ambient_color)]
                {
                    for (actual, expected) in actual
                        .to_linear()
                        .to_f32_array()
                        .into_iter()
                        .zip(expected.to_linear().to_f32_array())
                    {
                        assert!((actual - expected).abs() < 1e-6);
                    }
                }
                assert_eq!(light.illuminance, sun_illuminance);
                assert_eq!(ambient.brightness, ambient_brightness);
            };
            let assert_defaults = |app: &App| {
                assert_lighting(
                    app,
                    weather.sunlight,
                    crate::lights::SUN_ILLUMINANCE,
                    weather.mean_ambient(),
                    crate::lights::AMBIENT_ILLUMINANCE,
                )
            };
            app.update();
            assert_defaults(&app);

            {
                let mut settings = app.world_mut().resource_mut::<RenderingSettings>();
                settings.sun_color = [1.0; 3];
                settings.ambient_color = [0.1; 3];
                settings.sun_illuminance = 4_000.0;
                settings.ambient_brightness = 100.0;
            }
            app.update();
            assert_lighting(
                &app,
                Color::srgb(1.0, 1.0, 1.0),
                4_000.0,
                Color::srgb(0.1, 0.1, 0.1),
                100.0,
            );
            app.world_mut()
                .resource_scope(|world, mut file: Mut<SettingsFile>| {
                    file.restore_defaults(&mut world.resource_mut::<RenderingSettings>());
                });
            app.update();
            assert_defaults(&app);
            save_app_settings(&mut app);
            let mut config = EngineConfig::default();
            let (reloaded, _) = prepare_settings_at(&mut config, Some(path));
            *app.world_mut().resource_mut::<RenderingSettings>() = reloaded;
            app.update();
            assert_defaults(&app);
        }
    }

    #[test]
    fn menu_numeric_adjustment_reaches_scene_camera_as_explicit_override() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(EngineConfig {
                grass: false,
                ..Default::default()
            })
            .insert_resource(RenderingSettings::default())
            .insert_resource(SettingsFile::session_only())
            .insert_resource(crate::color_pipeline::SceneGradeMode::SnapshotSrgb)
            .insert_resource(crate::color_pipeline::SceneVisualPreset::CoolGray)
            .insert_resource(crate::color_pipeline::SceneGradeSource::default())
            .insert_resource(crate::tone_mapping::SceneToneMapSource::default())
            .insert_resource(crate::sky::SkyPalette::default())
            .add_systems(Update, apply_render_settings)
            .add_systems(PostUpdate, crate::color_pipeline::apply_scene_grade_mode);
        let camera = app
            .world_mut()
            .spawn(crate::color_pipeline::SceneColorPipeline::default())
            .id();
        app.update();
        let before = app
            .world()
            .get::<crate::color_pipeline::SkyrimCinematicPost>(camera)
            .unwrap()
            .brightness;
        let spec = SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Grade brightness")
            .unwrap();
        spec.adjust(
            app.world_mut()
                .resource_mut::<RenderingSettings>()
                .into_inner(),
            1,
        );
        app.update();
        let after = app
            .world()
            .get::<crate::color_pipeline::SkyrimCinematicPost>(camera)
            .unwrap()
            .brightness;
        assert!(after > before);
        assert_eq!(
            app.world()
                .resource::<crate::color_pipeline::SceneGradeOverrides>()
                .brightness,
            Some(after)
        );
        assert!(spec.is_modified(app.world().resource::<RenderingSettings>()));
        app.world_mut()
            .resource_mut::<RenderingSettings>()
            .visual_preset = 0;
        app.update();
        assert_eq!(
            *app.world()
                .resource::<crate::color_pipeline::SceneVisualPreset>(),
            crate::color_pipeline::SceneVisualPreset::Vivid
        );
        assert_eq!(
            *app.world().resource::<crate::sky::SkyPalette>(),
            crate::sky::SkyPalette::SKYRIM_CLEAR_DAY
        );
        assert_eq!(
            app.world()
                .get::<crate::color_pipeline::SkyrimCinematicPost>(camera)
                .unwrap()
                .brightness,
            after
        );
    }

    /// What `apply_render_settings` did on the frame that just ran, seen by a system that
    /// runs after it on the same frame.
    #[derive(Resource, Default)]
    struct SettingsApplyProbe {
        settings_changed: bool,
        grade_mode_changed: bool,
    }

    /// Records, after the apply, whether the settings and the scene grade mode changed.
    fn probe_settings_apply(
        settings: Res<RenderingSettings>,
        mode: Option<Res<crate::color_pipeline::SceneGradeMode>>,
        mut probe: ResMut<SettingsApplyProbe>,
    ) {
        probe.settings_changed = settings.is_changed();
        probe.grade_mode_changed = mode.is_some_and(|mode| mode.is_changed());
    }

    /// With nothing changed, the apply leaves the settings and the scene grade untouched.
    #[test]
    fn settled_render_settings_are_not_reapplied_every_frame() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(EngineConfig::default())
            .insert_resource(RenderingSettings::default())
            .insert_resource(SettingsFile::session_only())
            .insert_resource(crate::color_pipeline::SceneGradeMode::SnapshotSrgb)
            .insert_resource(crate::color_pipeline::SceneVisualPreset::CoolGray)
            .insert_resource(crate::color_pipeline::SceneGradeSource::default())
            .insert_resource(crate::tone_mapping::SceneToneMapSource::default())
            .insert_resource(crate::sky::SkyPalette::default())
            .init_resource::<SettingsApplyProbe>()
            .add_systems(Update, apply_render_settings)
            .add_systems(Last, probe_settings_apply);
        app.update();
        // The launch frame legitimately applies the settings the run started with. Every
        // later frame with no menu action, no config change and no new target is settled:
        // it must not dirty `RenderingSettings` nor replace an identical scene grade.
        for frame in 1..=3 {
            app.update();
            let probe = app.world().resource::<SettingsApplyProbe>();
            assert!(
                !probe.settings_changed,
                "frame {frame}: apply_render_settings dirtied RenderingSettings with nothing changed"
            );
            assert!(
                !probe.grade_mode_changed,
                "frame {frame}: apply_render_settings replaced an identical SceneGradeMode"
            );
        }
        // A preference change that does not touch the grade (here the HUD toggle) still runs
        // the apply, but must not replace the identical scene grade resources: every reader
        // of `SceneGradeMode` keys its work on that change tick.
        app.world_mut().resource_mut::<RenderingSettings>().hud = !RenderingSettings::default().hud;
        app.update();
        assert!(
            !app.world()
                .resource::<SettingsApplyProbe>()
                .grade_mode_changed,
            "an unchanged scene grade was replaced after an unrelated preference change"
        );
    }

    /// A render target that appears later runs the apply again. That run must not dirty
    /// `RenderingSettings` when the shown grade is already current, and a replacement
    /// primary window must take the configured mode and size, which its defaults differ from.
    #[test]
    fn a_new_target_reapplies_without_dirtying_settings_and_sizes_a_new_window() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(EngineConfig::default())
            .insert_resource(RenderingSettings {
                window_mode: 1,
                window_size: 3,
                ..RenderingSettings::default()
            })
            .insert_resource(SettingsFile::session_only())
            .insert_resource(crate::color_pipeline::SceneGradeMode::SnapshotSrgb)
            .insert_resource(crate::color_pipeline::SceneVisualPreset::CoolGray)
            .insert_resource(crate::color_pipeline::SceneGradeSource::default())
            .insert_resource(crate::tone_mapping::SceneToneMapSource::default())
            .insert_resource(crate::sky::SkyPalette::default())
            .init_resource::<SettingsApplyProbe>()
            .add_systems(Update, apply_render_settings)
            .add_systems(Last, probe_settings_apply);
        app.update();
        app.update();
        let window = app
            .world_mut()
            .spawn((Window::default(), PrimaryWindow))
            .id();
        app.update();
        assert!(
            !app.world()
                .resource::<SettingsApplyProbe>()
                .settings_changed,
            "a new target dirtied RenderingSettings although no shown value changed"
        );
        let window = app.world().get::<Window>(window).unwrap();
        assert_eq!(
            window.mode,
            WindowMode::BorderlessFullscreen(MonitorSelection::Current)
        );
        let (width, height) = WINDOW_SIZES[3];
        assert_eq!(
            (window.resolution.width(), window.resolution.height()),
            (width as f32, height as f32)
        );
    }

    #[test]
    fn unedited_grade_rows_show_source_values_without_claiming_user_override() {
        let mut settings = RenderingSettings::default();
        let grade = crate::color_pipeline::SkyrimCinematicGrade {
            saturation: 1.91,
            brightness: 1.42,
            contrast: 1.37,
            tint_amount: 0.44,
            tint_rgb: [0.73, 0.82, 0.91],
        };
        settings.show_resolved_grade(grade, 0.23);
        let spec = SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Grade brightness")
            .unwrap();
        assert_eq!((spec.read)(&settings), f64::from(grade.brightness));
        assert_eq!(spec.value_label(&settings), "1.42");
        assert!(!spec.is_modified(&settings));
        assert_eq!(settings.grade_override_mask, 0);
    }

    #[test]
    fn rejected_record_mode_keeps_last_valid_menu_and_runtime_mode() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(EngineConfig {
                grass: false,
                ..Default::default()
            })
            .insert_resource(RenderingSettings::default())
            .insert_resource(SettingsFile::session_only())
            .insert_resource(crate::color_pipeline::SceneGradeMode::SnapshotSrgb)
            .insert_resource(crate::color_pipeline::SceneVisualPreset::CoolGray)
            .insert_resource(crate::color_pipeline::SceneGradeSource::default())
            .insert_resource(crate::tone_mapping::SceneToneMapSource::default())
            .add_systems(Update, apply_render_settings);
        app.update();
        app.world_mut()
            .resource_mut::<RenderingSettings>()
            .color_grade = crate::color_pipeline::SceneGradeMode::RecordSrgb.index();
        app.update();
        assert_eq!(
            app.world()
                .resource::<crate::color_pipeline::SceneGradeMode>(),
            &crate::color_pipeline::SceneGradeMode::SnapshotSrgb
        );
        assert_eq!(
            app.world().resource::<RenderingSettings>().color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb.index()
        );
        assert!(
            app.world()
                .resource::<SettingsFile>()
                .status
                .contains("record-srgb")
        );
        assert_eq!(
            *app.world()
                .resource::<crate::color_pipeline::SceneGradeOverrides>(),
            crate::color_pipeline::SceneGradeOverrides::default()
        );
        assert_eq!(
            app.world().resource::<EngineConfig>().color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb
        );
    }

    #[test]
    fn invalid_numeric_override_rolls_back_menu_and_effective_source_state() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(EngineConfig {
                grass: false,
                ..Default::default()
            })
            .insert_resource(RenderingSettings::default())
            .insert_resource(SettingsFile::session_only())
            .insert_resource(crate::color_pipeline::SceneGradeMode::SnapshotSrgb)
            .insert_resource(crate::color_pipeline::SceneVisualPreset::CoolGray)
            .insert_resource(crate::color_pipeline::SceneGradeSource::default())
            .insert_resource(crate::tone_mapping::SceneToneMapSource::default())
            .add_systems(Update, apply_render_settings);
        app.update();
        let baseline = app.world().resource::<RenderingSettings>().clone();
        app.world_mut()
            .resource_mut::<RenderingSettings>()
            .grade_brightness = f32::NAN;
        app.world_mut()
            .resource_mut::<RenderingSettings>()
            .grade_override_mask |= 1 << 1;
        app.update();
        let settings = app.world().resource::<RenderingSettings>();
        assert_eq!(settings.grade_brightness, baseline.grade_brightness);
        assert_eq!(settings.grade_override_mask, baseline.grade_override_mask);
        assert_eq!(settings.color_grade, baseline.color_grade);
        assert_eq!(
            *app.world()
                .resource::<crate::color_pipeline::SceneGradeOverrides>(),
            crate::color_pipeline::SceneGradeOverrides::default()
        );
        assert!(
            app.world()
                .resource::<SettingsFile>()
                .status
                .contains("finite")
        );
    }

    #[test]
    fn setting_groups_are_contiguous_per_page_so_the_menu_headings_do_not_repeat() {
        for page in [SettingsPage::Graphics, SettingsPage::Streaming] {
            let mut seen: Vec<&str> = Vec::new();
            for spec in SETTING_SPECS.iter().filter(|spec| spec.page == page) {
                if seen.last() != Some(&spec.group) {
                    assert!(!seen.contains(&spec.group), "{} is split", spec.group);
                    seen.push(spec.group);
                }
            }
        }
    }

    /// Mouse sensitivity belongs to Controls and preserves the retail baseline at 1x.
    #[test]
    fn mouse_sensitivity_has_a_control_setting_at_one_times() {
        let spec = SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Mouse sensitivity (x)")
            .expect("Controls must expose mouse sensitivity");
        assert!(spec.page == SettingsPage::Controls);
        assert_eq!((spec.read)(&RenderingSettings::default()), 1.0);
    }

    /// Saved multipliers round-trip and version-1 files without the field retain 1x.
    #[test]
    fn mouse_sensitivity_persists_and_old_preferences_keep_one_times() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let settings = RenderingSettings {
            mouse_sensitivity: 2.35,
            ..default()
        };
        save_settings(&path, &settings).unwrap();
        let (loaded, _) = prepare_settings_at(&mut EngineConfig::default(), Some(path.clone()));
        assert_eq!(loaded.mouse_sensitivity, 2.35);
        std::fs::write(&path, br#"{"version":1,"hud":false}"#).unwrap();
        let (old, _) = prepare_settings_at(&mut EngineConfig::default(), Some(path));
        assert_eq!(old.mouse_sensitivity, 1.0);
        assert!(!old.hud);
    }

    /// Bounds reject unusable file values and constrain keyboard changes at both ends.
    #[test]
    fn mouse_sensitivity_validates_and_adjusts_within_documented_bounds() {
        let spec = SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Mouse sensitivity (x)")
            .unwrap();
        for value in [0.0, 0.79, 4.01, f32::NAN, f32::INFINITY] {
            let invalid = RenderingSettings {
                mouse_sensitivity: value,
                ..default()
            };
            assert!(
                invalid
                    .validate()
                    .unwrap_err()
                    .contains("Mouse sensitivity")
            );
        }
        let mut settings = RenderingSettings::default();
        spec.adjust(&mut settings, -100);
        assert_eq!(settings.mouse_sensitivity, 0.8);
        settings.validate().unwrap();
        spec.adjust(&mut settings, 100);
        assert_eq!(settings.mouse_sensitivity, 4.0);
        settings.validate().unwrap();
    }

    #[test]
    fn dependent_settings_report_relevance_and_modification() {
        let budget = SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Enabled point-light budget")
            .unwrap();
        let lights = SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Point lights")
            .unwrap();
        let mut settings = RenderingSettings::default();
        // Point lights default to on (#955), so the budget is relevant at the default and not
        // once the lights are turned off.
        assert!(lights.relevant(&settings));
        assert!(!lights.is_modified(&settings));
        assert!(budget.relevant(&settings));
        lights.adjust(&mut settings, 1);
        assert!(!settings.point_lights);
        assert!(lights.is_modified(&settings));
        assert!(!budget.relevant(&settings));
        assert!(!budget.is_modified(&settings));
    }

    #[test]
    fn saved_visual_profile_selects_the_run_and_still_refuses_foreign_flags() {
        use crate::visual_profile::VisualProfile;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let saved = RenderingSettings {
            visual_profile: VisualProfile::Skyrim.index(),
            ..default()
        };
        save_settings(&path, &saved).unwrap();

        let mut config = EngineConfig::default();
        prepare_settings_at(&mut config, Some(path.clone()));
        assert_eq!(config.visual_profile, VisualProfile::Skyrim);
        config.check_visual_profile().unwrap();

        // The parser accepted --tone-map under the default profile; the saved one refuses it.
        let mut config = launch(&["--tone-map".into(), "tony".into()]);
        prepare_settings_at(&mut config, Some(path.clone()));
        assert!(matches!(
            config.check_visual_profile(),
            Err(crate::config::ConfigError::ForeignToProfile {
                option: "--tone-map",
                ..
            })
        ));

        let mut config = launch(&["--visual-profile".into(), "mudcrab".into()]);
        let (loaded, _) = prepare_settings_at(&mut config, Some(path));
        assert_eq!(config.visual_profile, VisualProfile::Mudcrab);
        assert_eq!(loaded.visual_profile, VisualProfile::Mudcrab.index());

        let unknown = RenderingSettings {
            visual_profile: 2,
            ..default()
        };
        assert!(unknown.validate().is_err());
    }

    /// Terrain preference ownership is independent of optional grass coverage.
    #[test]
    fn saved_preferences_round_trip_and_explicit_flags_win() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let saved = RenderingSettings {
            point_lights: true,
            stream_radius: 4,
            unload_radius: 5,
            upload_mib: 8,
            io_threads: 2,
            exposure_ev100: 8.0,
            ..default()
        };
        save_settings(&path, &saved).unwrap();
        let (loaded, _) = prepare_settings_at(&mut EngineConfig::default(), Some(path.clone()));
        assert_eq!(loaded, saved);
        let mut config = launch(&[
            "--no-grass".into(),
            "--stream-radius".into(),
            "1".into(),
            "--max-upload-mib-per-frame".into(),
            "0".into(),
            "--io-threads".into(),
            "0".into(),
        ]);
        let (loaded, _) = prepare_settings_at(&mut config, Some(path));
        assert_eq!((loaded.stream_radius, loaded.unload_radius), (1, 2));
        assert_eq!((loaded.upload_mib, loaded.io_threads), (0, 0));
        assert!(config.lights);
        assert_eq!(loaded.exposure_ev100, 8.0);
        assert_eq!(config.max_upload_bytes_per_frame(), None);
    }

    #[test]
    fn saved_grade_selection_is_applied_before_scene_sources_load() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let saved = RenderingSettings {
            color_grade: crate::color_pipeline::SceneGradeMode::SnapshotLinear.index(),
            visual_preset: 0,
            grade_brightness: 1.7,
            grade_override_mask: 1 << 1,
            ..default()
        };
        save_settings(&path, &saved).unwrap();

        let mut config = EngineConfig::default();
        let (active, _) = prepare_settings_at(&mut config, Some(path));
        assert_eq!(
            config.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotLinear
        );
        assert_eq!(
            config.visual_preset,
            crate::color_pipeline::SceneVisualPreset::Vivid
        );
        assert_eq!(active.color_grade, config.color_grade.index());
        assert_eq!(active.grade_overrides().brightness, Some(1.7));
        let source = crate::color_pipeline::SceneGradeSource::load(&config, false).unwrap();
        let tone = crate::tone_mapping::SceneToneMapSource::load(&config, &source).unwrap();
        let resolved = tone
            .resolve_with_overrides(
                &source,
                config.color_grade,
                config.visual_preset,
                active.grade_overrides(),
            )
            .unwrap();
        assert_eq!(resolved.grade.brightness, 1.7);
        assert_eq!(resolved.post.linear_domain, 1);
    }

    #[test]
    fn explicit_grade_launch_ownership_preserves_only_its_owned_preferences() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let saved = RenderingSettings {
            color_grade: crate::color_pipeline::SceneGradeMode::Full.index(),
            visual_preset: 1,
            tone_map: 3,
            grade_brightness: 1.8,
            grade_override_mask: 1 << 1,
            ..default()
        };
        save_settings(&path, &saved).unwrap();

        let mut custom_grade = launch(&[
            "--color-grade".into(),
            "snapshot-linear".into(),
            "--visual-preset".into(),
            "vivid".into(),
        ]);
        let (mut active, mut file) = prepare_settings_at(&mut custom_grade, Some(path.clone()));
        assert_eq!(
            active.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotLinear.index()
        );
        assert_eq!(active.visual_preset, 0);
        assert_eq!(active.grade_override_mask, 0);
        active.hud = !active.hud;
        file.save(&active);
        let persisted =
            serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(persisted.color_grade, saved.color_grade);
        assert_eq!(persisted.visual_preset, saved.visual_preset);
        assert_eq!(persisted.grade_override_mask, saved.grade_override_mask);
        assert_eq!(persisted.grade_brightness, saved.grade_brightness);
        assert_eq!(persisted.hud, active.hud);

        let mut visual_only = launch(&["--visual-preset".into(), "vivid".into()]);
        let (active, _) = prepare_settings_at(&mut visual_only, Some(path));
        assert_eq!(active.color_grade, saved.color_grade);
        assert_eq!(active.visual_preset, 0);
        assert_eq!(active.grade_override_mask, saved.grade_override_mask);
    }

    /// The sun shadow menu defaults are Ultra's 4096 map and retail's two cascades (#949, #857),
    /// and the multiplier keeps retail's `fShadowDistance`.
    #[test]
    fn sun_shadow_menu_defaults_are_the_retail_values() {
        let defaults = RenderingSettings::default();
        assert_eq!(SHADOW_SIZES[defaults.shadow_size], 4096);
        assert_eq!(defaults.shadow_cascades, 2);
        assert_eq!(defaults.shadow_distance_scale, 1.0);
        assert_eq!(shadow_size_index(1024), 1);
        assert_eq!(
            SHADOW_SIZES[shadow_size_index(3000)],
            4096,
            "a size the menu does not offer falls back to Ultra's"
        );
    }

    /// The menu path and the start-up path build the sun's cascades with one function, and nothing
    /// else writes them: with default settings `apply_render_settings` gives the start-up bounds,
    /// and the menu's cascade count and distance multiplier change them as asked.
    #[test]
    fn menu_apply_gives_the_start_up_cascade_bounds() {
        let config = EngineConfig::default();
        let startup = crate::sun::sun_shadow_cascades(&config);
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(RenderingSettings::default())
            .insert_resource(SettingsFile::session_only())
            .insert_resource(config)
            .add_systems(Update, apply_render_settings);
        // Start from Bevy's own default so that only the system can produce the expected bounds.
        let sun = app
            .world_mut()
            .spawn((DirectionalLight::default(), CascadeShadowConfig::default()))
            .id();
        app.update();
        let applied = app.world().get::<CascadeShadowConfig>(sun).unwrap();
        assert_eq!(applied.bounds, startup.bounds);
        assert_eq!(applied.minimum_distance, startup.minimum_distance);
        assert_eq!(applied.overlap_proportion, startup.overlap_proportion);

        {
            let mut settings = app.world_mut().resource_mut::<RenderingSettings>();
            settings.shadow_cascades = 3;
            settings.shadow_distance_scale = 2.0;
        }
        app.update();
        let applied = app.world().get::<CascadeShadowConfig>(sun).unwrap();
        assert_eq!(applied.bounds.len(), 3);
        // The range is the 10000-unit distance (the grid is wider), doubled by the multiplier.
        assert!(
            (applied.bounds[2] - 20_000.0).abs() < 0.01,
            "{:?}",
            applied.bounds
        );
        assert!(applied.bounds.windows(2).all(|pair| pair[0] < pair[1]));
    }

    /// An INI value replaces the default and beats a saved preference; with no INI, a saved
    /// preference beats the default.
    #[test]
    fn ini_sun_shadow_values_own_the_menu_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let saved = RenderingSettings {
            shadow_size: 0,
            shadow_cascades: 4,
            ..default()
        };
        save_settings(&path, &saved).unwrap();

        let mut no_ini = EngineConfig::default();
        let (active, _) = prepare_settings_at(&mut no_ini, Some(path.clone()));
        assert_eq!((active.shadow_size, active.shadow_cascades), (0, 4));

        let mut ini = crate::skyrim_ini::SkyrimIni::default();
        ini.merge_str("[Display]\niShadowMapResolution=1024\niNumSplits=3\n");
        let mut config = EngineConfig::default();
        ini.apply(&mut config);
        let (active, _) = prepare_settings_at(&mut config, Some(path));
        assert_eq!(SHADOW_SIZES[active.shadow_size], 1024);
        assert_eq!(active.shadow_cascades, 3);
    }

    #[test]
    fn source_launch_options_do_not_infer_record_mode_or_apply_stale_tuning() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let saved = RenderingSettings {
            color_grade: crate::color_pipeline::SceneGradeMode::RecordSrgb.index(),
            grade_brightness: 2.2,
            grade_override_mask: 1 << 1,
            ..default()
        };
        save_settings(&path, &saved).unwrap();

        for args in [
            vec!["--grade-preset".into(), "custom.json".into()],
            vec!["--tone-map".into(), "retail-curve".into()],
            vec!["--tone-map-params".into(), "curve.json".into()],
        ] {
            let mut config = launch(&args);
            let (mut active, mut file) = prepare_settings_at(&mut config, Some(path.clone()));
            assert_eq!(active.color_grade, config.color_grade.index());
            assert_ne!(
                config.color_grade,
                crate::color_pipeline::SceneGradeMode::RecordSrgb
            );
            assert_eq!(active.grade_override_mask, 0);
            active.hud = !active.hud;
            file.save(&active);
            let persisted =
                serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap())
                    .unwrap();
            assert_eq!(persisted.color_grade, saved.color_grade);
            assert_eq!(persisted.grade_override_mask, saved.grade_override_mask);
            assert_eq!(persisted.grade_brightness, saved.grade_brightness);
            assert_eq!(persisted.hud, active.hud);
            save_settings(&path, &saved).unwrap();
        }

        let mut selected_record = launch(&["--image-space".into(), "0x12F88".into()]);
        let (active, _) = prepare_settings_at(&mut selected_record, Some(path));
        assert_eq!(
            selected_record.color_grade,
            crate::color_pipeline::SceneGradeMode::RecordSrgb,
            "an explicit record source enables an already-persisted record mode"
        );
        assert_eq!(active.color_grade, saved.color_grade);
        assert_eq!(active.grade_overrides().brightness, Some(2.2));

        let mut selection_only = launch(&["--image-space".into(), "0x12F88".into()]);
        let (active, _) = prepare_settings_at(&mut selection_only, None);
        assert_eq!(
            selection_only.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb
        );
        assert_eq!(active.color_grade, selection_only.color_grade.index());
    }

    #[test]
    fn saved_record_mode_without_selection_falls_back_and_preserves_other_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let saved = RenderingSettings {
            color_grade: crate::color_pipeline::SceneGradeMode::RecordSrgb.index(),
            point_lights: true,
            hud: false,
            ..default()
        };
        save_settings(&path, &saved).unwrap();
        let mut config = EngineConfig::default();
        let (mut active, mut file) = prepare_settings_at(&mut config, Some(path.clone()));
        assert_eq!(
            active.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb.index()
        );
        assert_eq!(
            config.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb
        );
        assert!(active.point_lights);
        assert!(!active.hud);
        assert!(file.status.contains("record-srgb"));
        active.hud = true;
        file.save(&active);
        let persisted =
            serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(persisted.color_grade, saved.color_grade);
        assert!(persisted.point_lights);
        assert!(persisted.hud);
        let (reloaded, file) = prepare_settings_at(&mut EngineConfig::default(), Some(path));
        assert_eq!(
            reloaded.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb.index()
        );
        assert!(file.preserve_unavailable_record_mode);
    }

    #[test]
    fn choosing_a_valid_grade_replaces_unavailable_saved_record_mode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let mut app = unavailable_record_app(&path);
        adjust_grade_mode(&mut app, -1);
        assert_eq!(
            app.world().resource::<RenderingSettings>().color_grade,
            crate::color_pipeline::SceneGradeMode::Full.index()
        );
        save_app_settings(&mut app);

        let persisted =
            serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            persisted.color_grade,
            crate::color_pipeline::SceneGradeMode::Full.index()
        );
        let (reloaded, file) = prepare_settings_at(&mut EngineConfig::default(), Some(path));
        assert_eq!(reloaded.color_grade, persisted.color_grade);
        assert!(!file.preserve_unavailable_record_mode);
    }

    #[test]
    fn returning_to_fallback_grade_before_save_repairs_unavailable_record_mode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let mut app = unavailable_record_app(&path);
        adjust_grade_mode(&mut app, -1);
        adjust_grade_mode(&mut app, 1);
        assert_eq!(
            app.world().resource::<RenderingSettings>().color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb.index()
        );
        save_app_settings(&mut app);

        let persisted =
            serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            persisted.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb.index()
        );
        let (reloaded, file) = prepare_settings_at(&mut EngineConfig::default(), Some(path));
        assert_eq!(reloaded.color_grade, persisted.color_grade);
        assert!(!file.preserve_unavailable_record_mode);
    }

    #[test]
    fn reset_defaults_repairs_unavailable_record_mode_on_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let (mut config, mut settings, mut file) = unavailable_record_fixture(&path);
        file.restore_defaults(&mut settings);
        file.save(&settings);

        let persisted =
            serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            persisted.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb.index()
        );
        let (reloaded, file) = prepare_settings_at(&mut config, Some(path));
        assert_eq!(reloaded.color_grade, persisted.color_grade);
        assert!(!file.preserve_unavailable_record_mode);
    }

    #[test]
    fn rejected_record_grade_keeps_unavailable_preference_and_valid_runtime_state() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let mut app = unavailable_record_app(&path);
        adjust_grade_mode(&mut app, 2);
        assert_eq!(
            app.world().resource::<RenderingSettings>().color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb.index()
        );
        assert_eq!(
            *app.world()
                .resource::<crate::color_pipeline::SceneGradeMode>(),
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb
        );
        save_app_settings(&mut app);
        let persisted =
            serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            persisted.color_grade,
            crate::color_pipeline::SceneGradeMode::RecordSrgb.index()
        );
    }

    #[test]
    fn explicit_console_selection_of_fallback_repairs_unavailable_record_mode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let (config, settings, file) = unavailable_record_fixture(&path);
        let mut app = App::new();
        app.insert_resource(config.color_grade)
            .insert_resource(config.visual_preset)
            .insert_resource(settings)
            .insert_resource(file)
            .insert_resource(crate::color_pipeline::SceneGradeSource::default())
            .insert_resource(crate::tone_mapping::SceneToneMapSource::default())
            .insert_resource(crate::color_pipeline::SceneGradeOverrides::default())
            .init_resource::<crate::console::ConsoleState>()
            .add_console_command(crate::color_pipeline::scene_grade_command());

        crate::console::execute_line(app.world_mut(), "SceneGrade snapshot-srgb");
        save_app_settings(&mut app);

        let persisted =
            serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            persisted.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb.index()
        );
        let (reloaded, _) = prepare_settings_at(&mut EngineConfig::default(), Some(path));
        assert_eq!(reloaded.color_grade, persisted.color_grade);
    }

    const GRADE_OFF: usize = 0;
    const GRADE_SATURATION: usize = 1;
    const GRADE_FULL: usize = 2;
    const GRADE_APPROVED: usize = 3;

    fn grade_args(profile: Option<&str>) -> Vec<String> {
        profile
            .map(|profile| vec!["--visual-profile".to_owned(), profile.to_owned()])
            .unwrap_or_default()
    }

    /// Load `path` the way an interactive start does and return the settings, file and config.
    fn grade_session(
        path: &Path,
        profile: Option<&str>,
    ) -> (RenderingSettings, SettingsFile, EngineConfig) {
        let mut config = launch(&grade_args(profile));
        let (settings, file) = prepare_settings_at(&mut config, Some(path.to_owned()));
        (settings, file, config)
    }

    fn read_saved(path: &Path) -> RenderingSettings {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn grade_defaults_follow_the_profile_without_saved_settings() {
        let mudcrab = launch(&[]);
        assert_eq!(
            mudcrab.color_grade,
            crate::color_pipeline::SceneGradeMode::SnapshotSrgb
        );
        let skyrim = launch(&grade_args(Some("skyrim")));
        assert_eq!(
            skyrim.color_grade,
            crate::color_pipeline::SceneGradeMode::Off
        );
        let mut config = launch(&grade_args(Some("skyrim")));
        let (settings, _) = prepare_settings_at(&mut config, None);
        assert_eq!(settings.color_grade, GRADE_OFF);
        assert_eq!(
            config.color_grade,
            crate::color_pipeline::SceneGradeMode::Off
        );
        assert!(settings.running_skyrim);
        let mut config = launch(&[]);
        let (settings, _) = prepare_settings_at(&mut config, None);
        assert_eq!(settings.color_grade, GRADE_APPROVED);
        assert!(!settings.running_skyrim);
    }

    #[test]
    fn saved_grade_from_an_older_build_does_not_turn_the_grade_on_under_skyrim() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        // The shape older builds wrote: one grade mode, no skyrim slot.
        for saved_grade in [GRADE_APPROVED, GRADE_FULL, GRADE_SATURATION] {
            for (saved_profile, launch_profile) in [(1, None), (0, Some("skyrim"))] {
                std::fs::write(
                    &path,
                    format!(
                        r#"{{"version":1,"color_grade":{saved_grade},"visual_preset":1,"visual_profile":{saved_profile}}}"#
                    ),
                )
                .unwrap();
                let (settings, file, config) = grade_session(&path, launch_profile);
                assert_eq!(settings.color_grade, GRADE_OFF, "saved {saved_grade}");
                assert_eq!(
                    config.color_grade,
                    crate::color_pipeline::SceneGradeMode::Off
                );
                assert_eq!(
                    config.visual_profile,
                    crate::visual_profile::VisualProfile::Skyrim
                );
                assert!(settings.running_skyrim);
                if saved_profile == 1 {
                    assert!(
                        file.status
                            .contains("skyrim profile starts with the grade off")
                    );
                }
            }
        }
    }

    #[test]
    fn saved_grade_still_applies_under_mudcrab() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"version":1,"color_grade":2,"visual_preset":1,"visual_profile":0}"#,
        )
        .unwrap();
        let (settings, _, config) = grade_session(&path, None);
        assert_eq!(settings.color_grade, GRADE_FULL);
        assert_eq!(config.color_grade.index(), GRADE_FULL);
        assert!(!settings.running_skyrim);
        // A skyrim choice in the file does not leak into a mudcrab run.
        std::fs::write(
            &path,
            r#"{"version":1,"color_grade":2,"visual_profile":0,"skyrim_color_grade":1}"#,
        )
        .unwrap();
        let (settings, _, _) = grade_session(&path, None);
        assert_eq!(settings.color_grade, GRADE_FULL);
    }

    #[test]
    fn explicit_menu_choice_under_skyrim_is_saved_apart_from_the_mudcrab_choice() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"version":1,"color_grade":2,"visual_preset":1,"visual_profile":1}"#,
        )
        .unwrap();
        let (mut settings, mut file, _) = grade_session(&path, None);
        assert_eq!(settings.color_grade, GRADE_OFF);
        // Saving without a grade edit keeps the file's grade and pins nothing for skyrim.
        file.save(&settings);
        let saved = read_saved(&path);
        assert_eq!(saved.color_grade, GRADE_FULL);
        assert_eq!(saved.skyrim_color_grade, None);
        assert!(!saved.running_skyrim);
        let (settings_again, _, _) = grade_session(&path, None);
        assert_eq!(settings_again.color_grade, GRADE_OFF);

        // The user picks a grade in the menu and saves.
        settings.color_grade = GRADE_SATURATION;
        file.save(&settings);
        let saved = read_saved(&path);
        assert_eq!(saved.skyrim_color_grade, Some(GRADE_SATURATION));
        assert_eq!(saved.color_grade, GRADE_FULL, "the mudcrab choice survives");
        let (settings_skyrim, _, config) = grade_session(&path, None);
        assert_eq!(settings_skyrim.color_grade, GRADE_SATURATION);
        assert_eq!(
            config.color_grade,
            crate::color_pipeline::SceneGradeMode::Saturation
        );

        // Going back to Off after a saved choice keeps the explicit choice recorded as Off.
        let mut settings = settings_skyrim;
        settings.color_grade = GRADE_OFF;
        let (_, mut file, _) = grade_session(&path, None);
        file.save(&settings);
        assert_eq!(read_saved(&path).skyrim_color_grade, Some(GRADE_OFF));

        // A mudcrab start reads the mudcrab choice only.
        let mut mudcrab = read_saved(&path);
        mudcrab.visual_profile = 0;
        save_settings(&path, &mudcrab).unwrap();
        let (settings_mudcrab, _, _) = grade_session(&path, None);
        assert_eq!(settings_mudcrab.color_grade, GRADE_FULL);
    }

    #[test]
    fn saving_from_mudcrab_keeps_the_saved_skyrim_choice() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"version":1,"color_grade":2,"visual_profile":0,"skyrim_color_grade":1}"#,
        )
        .unwrap();
        let (mut settings, mut file, _) = grade_session(&path, None);
        settings.color_grade = GRADE_APPROVED;
        file.save(&settings);
        let saved = read_saved(&path);
        assert_eq!(saved.color_grade, GRADE_APPROVED);
        assert_eq!(saved.skyrim_color_grade, Some(GRADE_SATURATION));
    }

    #[test]
    fn reset_under_skyrim_restores_the_off_grade() {
        let mut config = launch(&grade_args(Some("skyrim")));
        let (mut settings, mut file) = prepare_settings_at(&mut config, None);
        let grade = SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Grade mode")
            .unwrap();
        assert!(!grade.is_modified(&settings), "Off is the skyrim default");
        settings.color_grade = GRADE_FULL;
        assert!(grade.is_modified(&settings));
        file.restore_defaults(&mut settings);
        assert_eq!(settings.color_grade, GRADE_OFF);
        assert!(settings.running_skyrim);
        // Reset keeps the running profile, so a later Save does not switch to mudcrab.
        assert_eq!(
            settings.visual_profile,
            crate::visual_profile::VisualProfile::Skyrim.index()
        );
        assert!(!grade.is_modified(&settings));
        // The same menu under mudcrab still treats the approved grade as the default.
        let mut config = launch(&[]);
        let (mut settings, mut file) = prepare_settings_at(&mut config, None);
        assert!(!grade.is_modified(&settings));
        settings.color_grade = GRADE_OFF;
        assert!(grade.is_modified(&settings));
        file.restore_defaults(&mut settings);
        assert_eq!(settings.color_grade, GRADE_APPROVED);
    }

    #[test]
    fn skyrim_grade_off_resolves_to_no_post_grade_and_leaves_the_tonemapper_alone() {
        use crate::color_pipeline::{SceneGradeMode, SceneGradeSource, SceneVisualPreset};
        let source = SceneGradeSource::default();
        let tone = crate::tone_mapping::SceneToneMapSource::default();
        let preset = SceneVisualPreset::CoolGray;
        let off = tone.resolve(&source, SceneGradeMode::Off, preset).unwrap();
        let approved = tone
            .resolve(&source, SceneGradeMode::SnapshotSrgb, preset)
            .unwrap();
        assert_eq!(off.post.enabled, 0.0);
        assert_eq!(approved.post.enabled, 1.0);
        assert_eq!(off.bevy_saturation, 1.0);
        // The grade mode does not pick the tonemapper or the retail curve fields.
        assert_eq!(off.tonemapping, approved.tonemapping);
        assert_eq!(off.post.tone_operator, approved.post.tone_operator);
        assert_eq!(off.post.tone_coefficient, approved.post.tone_coefficient);
    }

    #[test]
    fn old_settings_schema_defaults_new_grade_fields_without_overriding_custom_values() {
        let old = r#"{"version":1,"color_grade":2,"visual_preset":0,"grade_brightness":2.75}"#;
        let mut settings = serde_json::from_str::<RenderingSettings>(old).unwrap();
        settings.migrate_streaming_defaults();
        settings.validate().unwrap();
        assert_eq!(settings.grade_override_mask, 0);
        assert_eq!(settings.grade_brightness, 2.75);
        assert_eq!(settings.grade_overrides().brightness, None);
    }

    #[test]
    fn invalid_grade_mask_and_explicit_value_leave_saved_file_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(&path, &RenderingSettings::default()).unwrap();
        let before = std::fs::read(&path).unwrap();
        for invalid in [
            RenderingSettings {
                grade_override_mask: 1 << 12,
                ..default()
            },
            RenderingSettings {
                grade_brightness: f32::INFINITY,
                grade_override_mask: 1 << 1,
                ..default()
            },
        ] {
            let mut file = SettingsFile {
                path: Some(path.clone()),
                status: String::new(),
                stored: RenderingSettings::default(),
                launch_overrides: Vec::new(),
                grass_coverage: None,
                preserve_unavailable_record_mode: false,
                unavailable_record_mode_replaced: false,
                metal_drawing_default_available: false,
                metal_drawing_auto_unowned: false,
            };
            file.save(&invalid);
            assert!(file.status.contains("Could not save"));
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn preference_loading_excludes_automated_runs() {
        for args in [
            vec!["--headless".into()],
            vec!["--hidden-window".into()],
            vec!["--benchmark-only".into()],
            vec!["--benchmark-frames".into(), "2".into()],
            vec!["--acceptance-screenshot".into(), "capture.png".into()],
            vec!["--shots".into(), "shots.json".into()],
            vec!["--matched-route".into(), "route.json".into()],
            vec!["--streaming-fixture".into()],
            vec!["--auto-fly-speed".into(), "1".into()],
        ] {
            assert!(!launch(&args).interactive_world_physics(), "{args:?}");
        }
    }

    #[test]
    fn only_valid_explicit_ini_keys_override_saved_values() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let ini = directory.path().join("SkyrimPrefs.ini");
        let saved = RenderingSettings {
            stream_radius: 4,
            unload_radius: 5,
            lod_multiplier: 2.0,
            lod_level0_distance: 45_000.0,
            ..default()
        };
        save_settings(&path, &saved).unwrap();
        std::fs::write(
            &ini,
            "[TerrainManager]\nfSplitDistanceMult=3\nfBlockLevel0Distance=bad\n",
        )
        .unwrap();
        let mut config = launch(&["--ini".into(), ini.display().to_string()]);
        let (loaded, _) = prepare_settings_at(&mut config, Some(path));
        assert_eq!(loaded.lod_multiplier, 3.0);
        assert_eq!(loaded.lod_level0_distance, 45_000.0);
        assert_eq!((loaded.stream_radius, loaded.unload_radius), (4, 5));
    }

    #[test]
    fn version_one_streaming_defaults_migrate_per_field() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        for (version, old, expected) in [
            (1, [1, 32, 16, 2], [64, 0, 0, 0]),
            (1, [1, 12, 16, 4], [64, 12, 0, 4]),
            (1, [8, 32, 10, 2], [8, 0, 10, 0]),
            (2, [1, 32, 16, 2], [1, 32, 16, 2]),
        ] {
            let [cell_commits, model_spawns, upload_mib, cell_unloads] = old;
            let saved = RenderingSettings {
                version,
                cell_commits,
                model_spawns,
                upload_mib,
                cell_unloads,
                ..default()
            };
            std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
            let mut config = EngineConfig::default();
            let (loaded, file) = prepare_settings_at(&mut config, Some(path.clone()));
            assert_eq!(loaded.version, 2);
            assert_eq!(
                [
                    loaded.cell_commits,
                    loaded.model_spawns,
                    loaded.upload_mib,
                    loaded.cell_unloads
                ],
                expected
            );
            assert_eq!(file.stored.version, 2);
        }
    }

    /// Invalid files retain terrain-only launch values without imposing grass coverage.
    #[test]
    fn invalid_saved_choices_fall_back_without_losing_launch_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let invalid = RenderingSettings {
            tone_map: 999,
            ..default()
        };
        std::fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
        let mut config = EngineConfig {
            grass: false,
            lights: true,
            stream_radius: 1,
            unload_radius: 2,
            ..default()
        };
        let (loaded, file) = prepare_settings_at(&mut config, Some(path));
        assert!(loaded.point_lights);
        assert_eq!(loaded.stream_radius, 1);
        assert_eq!(loaded.tone_map, 6);
        assert!(file.status.contains("ignored"));
    }

    /// Explicit launch values outside the menu's ranges stay in the running settings, while the file
    /// keeps the values saved before the run. The persisted bytes validate, and an unrelated change
    /// still saves.
    #[test]
    fn save_keeps_launch_owned_fields_out_of_the_file_and_the_running_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let saved = RenderingSettings {
            stream_radius: 3,
            unload_radius: 4,
            commit_ms: 2.5,
            ..RenderingSettings::default()
        };
        save_settings(&path, &saved).unwrap();
        let launch_args = ["--stream-radius", "20", "--max-commit-ms", "250"].map(String::from);

        let (mut active, mut file) =
            prepare_settings_at(&mut launch(&launch_args), Some(path.clone()));
        assert_eq!(
            active.stream_radius, 20,
            "the launch value is the running value"
        );
        assert_eq!(
            active.commit_ms, 250.0,
            "the launch budget is the running value"
        );
        active.hud = !active.hud;
        let running = active.clone();

        file.save(&active);
        assert!(file.status.starts_with("Settings saved"), "{}", file.status);
        assert_eq!(
            active, running,
            "saving leaves the running settings unchanged"
        );
        let written = serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap())
            .expect("the persisted bytes parse");
        written.validate().expect("the persisted bytes validate");
        assert_eq!(
            (
                written.stream_radius,
                written.unload_radius,
                written.commit_ms
            ),
            (3, 4, 2.5),
            "the file keeps the values saved before the run"
        );
        assert_eq!(written.hud, running.hud, "the unrelated change is saved");

        let (reloaded, _) = prepare_settings_at(&mut EngineConfig::default(), Some(path.clone()));
        assert_eq!(reloaded.hud, running.hud, "the unrelated change reloads");
        assert_eq!((reloaded.stream_radius, reloaded.commit_ms), (3, 2.5));

        let (overridden, _) = prepare_settings_at(&mut launch(&launch_args), Some(path));
        assert_eq!(
            (overridden.stream_radius, overridden.commit_ms),
            (20, 250.0),
            "the explicit launch values still win on reload"
        );
    }

    /// Without a valid file, the saved baseline for launch-owned fields is the menu default, and the
    /// bytes written still validate.
    #[test]
    fn save_without_a_file_writes_valid_defaults_for_launch_owned_fields() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let launch_args = ["--stream-radius", "20", "--max-commit-ms", "250"].map(String::from);
        let (mut active, mut file) =
            prepare_settings_at(&mut launch(&launch_args), Some(path.clone()));
        active.hud = !active.hud;

        file.save(&active);
        assert!(file.status.starts_with("Settings saved"), "{}", file.status);
        let written = serde_json::from_slice::<RenderingSettings>(&std::fs::read(&path).unwrap())
            .expect("the persisted bytes parse");
        written.validate().expect("the persisted bytes validate");
        let defaults = RenderingSettings::default();
        assert_eq!(
            (
                written.stream_radius,
                written.unload_radius,
                written.commit_ms
            ),
            (
                defaults.stream_radius,
                defaults.unload_radius,
                defaults.commit_ms
            ),
            "a launch value is never written when there was no saved baseline"
        );
        assert_eq!(written.hud, active.hud);
    }

    #[test]
    fn rejected_save_keeps_previous_file_and_reports_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(&path, &RenderingSettings::default()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let invalid = RenderingSettings {
            exposure_ev100: f32::NAN,
            ..default()
        };
        let mut file = SettingsFile {
            path: Some(path.clone()),
            status: String::new(),
            stored: RenderingSettings::default(),
            launch_overrides: Vec::new(),
            grass_coverage: None,
            preserve_unavailable_record_mode: false,
            unavailable_record_mode_replaced: false,
            metal_drawing_default_available: false,
            metal_drawing_auto_unowned: false,
        };
        file.save(&invalid);
        assert!(file.status.contains("Could not save"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        let wrong_version = RenderingSettings {
            version: 3,
            ..RenderingSettings::default()
        };
        file.save(&wrong_version);
        assert!(
            file.status.contains("unsupported settings version"),
            "{}",
            file.status
        );
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[test]
    fn room_culling_defaults_on_for_old_settings_and_persists_the_menu_choice() {
        let mut settings: RenderingSettings =
            serde_json::from_value(serde_json::json!({"cpu_frustum_culling":false})).unwrap();
        assert_eq!(
            serde_json::to_value(&settings).unwrap()["room_culling"],
            true
        );
        let control = SETTING_SPECS
            .iter()
            .find(|setting| setting.label == "Room culling")
            .unwrap();
        control.adjust(&mut settings, 1);
        assert_eq!(control.value_label(&settings), "Off");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(&path, &settings).unwrap();
        let restored: RenderingSettings =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&restored).unwrap()["room_culling"],
            false
        );
        assert!(!restored.cpu_frustum_culling);
    }

    #[test]
    fn live_renderer_changes_preserve_startup_drawing_and_occlusion_dependencies() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(EngineConfig {
                grass: false,
                ..Default::default()
            })
            .insert_resource(RenderingSettings::default())
            .insert_resource(RenderAssetBytesPerFrame::default())
            .add_systems(Update, apply_render_settings);
        let camera = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                crate::color_pipeline::SceneColorPipeline::default(),
                StreamingCamera,
                Msaa::Off,
                DepthPrepass,
                OcclusionCulling,
            ))
            .id();
        app.update();
        {
            let mut settings = app.world_mut().resource_mut::<RenderingSettings>();
            settings.depth_prepass = false;
            settings.occlusion_culling = false;
            settings.indirect_drawing = false;
            settings.cpu_frustum_culling = false;
            settings.exposure_ev100 = 8.5;
            settings.horizontal_fov_degrees = 70.0;
            settings.upload_mib = 0;
            settings.io_threads = 4;
        }
        app.update();
        assert!(app.world().get::<DepthPrepass>(camera).is_some());
        assert!(app.world().get::<OcclusionCulling>(camera).is_some());
        assert!(app.world().get::<NoCpuCulling>(camera).is_some());
        assert!(app.world().get::<NoIndirectDrawing>(camera).is_none());
        assert_eq!(app.world().get::<Exposure>(camera).unwrap().ev100, 8.5);
        let Projection::Perspective(projection) = app.world().get::<Projection>(camera).unwrap()
        else {
            panic!("expected perspective");
        };
        assert!((projection.fov - retail_vertical_fov_radians(70.0)).abs() < 1e-6);
        assert_eq!(
            app.world().resource::<RenderAssetBytesPerFrame>().max_bytes,
            None
        );
        assert_eq!(app.world().resource::<EngineConfig>().io_threads, 0);
    }

    /// #904, #949: with no INI the camera starts at retail's 80 degrees horizontal, and the
    /// walking camera and the automated cameras take their own key.
    #[test]
    fn field_of_view_defaults_to_retail_without_an_ini() {
        assert_eq!(RenderingSettings::default().horizontal_fov_degrees, 80.0);
        let config = EngineConfig::default();
        assert_eq!(config.world_fov_degrees, 80.0);
        assert_eq!(config.first_person_fov_degrees, 80.0);
        let mut settings = RenderingSettings::default();
        settings.take_launch_values(&config);
        assert_eq!(settings.horizontal_fov_degrees, 80.0);

        let walking = EngineConfig {
            world_fov_degrees: 90.0,
            first_person_fov_degrees: 70.0,
            ..EngineConfig::default()
        };
        assert!(walking.interactive_world_physics());
        let automated = EngineConfig {
            headless: true,
            ..walking.clone()
        };
        assert!(!automated.interactive_world_physics());
        let mut settings = RenderingSettings::default();
        settings.take_launch_values(&walking);
        assert_eq!(settings.horizontal_fov_degrees, 70.0, "first person");
        settings.take_launch_values(&automated);
        assert_eq!(settings.horizontal_fov_degrees, 90.0, "world");
    }

    /// An older settings file holds the vertical angle under `fov_degrees`. The key is ignored, so
    /// 45 vertical is never read as 45 horizontal.
    #[test]
    fn an_older_vertical_field_of_view_is_ignored() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(&path, br#"{"version":1,"fov_degrees":45.0}"#).unwrap();
        let mut config = EngineConfig::default();
        let (settings, file) = prepare_settings_at(&mut config, Some(path));
        assert_eq!(settings.horizontal_fov_degrees, 80.0);
        assert_eq!(
            file.status,
            "The saved vertical field of view was replaced by the horizontal default of 80 degrees."
        );
        // A file that already holds the new key says nothing about the old one.
        let path = directory.path().join("current.json");
        std::fs::write(
            &path,
            br#"{"version":1,"fov_degrees":45.0,"horizontal_fov_degrees":90.0}"#,
        )
        .unwrap();
        let mut config = EngineConfig::default();
        let (settings, file) = prepare_settings_at(&mut config, Some(path));
        assert_eq!(settings.horizontal_fov_degrees, 90.0);
        assert!(!file.status.contains("vertical"));
    }

    /// An INI field of view owns the menu value; a saved value does not override it.
    #[test]
    fn an_ini_field_of_view_owns_the_menu_value() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let saved = RenderingSettings {
            horizontal_fov_degrees: 100.0,
            ..RenderingSettings::default()
        };
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let mut config = EngineConfig {
            first_person_fov_degrees: 75.0,
            settings_overrides: vec!["ini:fov".into()],
            ..EngineConfig::default()
        };
        let (settings, _) = prepare_settings_at(&mut config, Some(path.clone()));
        assert_eq!(settings.horizontal_fov_degrees, 75.0);
        // Without the INI the saved value stands.
        let mut config = EngineConfig::default();
        let (settings, _) = prepare_settings_at(&mut config, Some(path));
        assert_eq!(settings.horizontal_fov_degrees, 100.0);
    }

    /// Retail holds the vertical angle (Hor+, `docs/research/retail/q7a-camera-states.md`): a
    /// resized window keeps it and shows more or less at the sides. A shots run keeps the angle of
    /// its own pose.
    #[test]
    fn a_resized_window_keeps_the_vertical_field_of_view() {
        for (shots, resized) in [(None, true), (Some(PathBuf::from("shots.json")), false)] {
            let mut app = App::new();
            app.add_plugins(MinimalPlugins)
                .insert_resource(EngineConfig {
                    grass: false,
                    shots,
                    ..Default::default()
                })
                .insert_resource(RenderingSettings::default())
                .insert_resource(RenderAssetBytesPerFrame::default())
                .add_systems(Update, apply_render_settings);
            let camera = app
                .world_mut()
                .spawn((
                    Camera3d::default(),
                    crate::color_pipeline::SceneColorPipeline::default(),
                    StreamingCamera,
                    Msaa::Off,
                    Projection::Perspective(PerspectiveProjection {
                        fov: 0.5,
                        aspect_ratio: 16.0 / 9.0,
                        ..default()
                    }),
                ))
                .id();
            app.update();
            let fov = |app: &App| match app.world().get::<Projection>(camera).unwrap() {
                Projection::Perspective(p) => p.fov,
                _ => panic!("expected perspective"),
            };
            if !resized {
                assert_eq!(fov(&app), 0.5, "a shots run keeps its own angle");
                continue;
            }
            assert!(
                (fov(&app).to_degrees() - 50.54).abs() < 0.1,
                "{}",
                fov(&app).to_degrees()
            );
            let Some(mut projection) = app.world_mut().get_mut::<Projection>(camera) else {
                panic!("projection")
            };
            if let Projection::Perspective(p) = &mut *projection {
                p.aspect_ratio = 21.0 / 9.0;
            }
            app.update();
            assert!((fov(&app).to_degrees() - 50.54).abs() < 0.1, "Hor+");
        }
    }

    /// Measured on retail: FOV 80 is 80 degrees across 16:9 and the vertical angle is held, so a
    /// 4:3 window shows 64.4 degrees across and a 21:9 window 95.5. 16:10, 32:9 and the portrait
    /// 9:16 are not measured; they follow the same rule, and the portrait case catches an
    /// inverted aspect ratio.
    #[test]
    fn retail_field_of_view_is_horizontal_at_16_9_and_held_vertically() {
        let vertical = retail_vertical_fov_radians(80.0);
        assert!((vertical.to_degrees() - 50.534).abs() < 1e-2);
        for (name, aspect, across) in [
            ("16:9", 16.0 / 9.0, 80.0),
            ("4:3", 4.0 / 3.0, 64.37),
            ("21:9", 21.0_f32 / 9.0, 95.52),
            ("16:10", 16.0 / 10.0, 74.12),
            ("32:9", 32.0 / 9.0, 118.42),
            ("9:16 portrait", 9.0 / 16.0, 29.74),
        ] {
            let shown = ((vertical * 0.5).tan() * aspect).atan().to_degrees() * 2.0;
            assert!((shown - across).abs() < 0.05, "{name}: {shown}");
        }
        // A shots pose holds its own angle across its own frame; its retail-convention angle gives
        // back the same vertical angle.
        for (hfov, aspect) in [
            (80.0, 16.0 / 9.0),
            (18.0, 1379.0 / 911.0),
            (75.0, 4.0 / 3.0),
            (30.0, 9.0 / 16.0),
        ] {
            let retail = retail_fov_for_frame(hfov, aspect);
            let own = crate::shots::vertical_fov_degrees(hfov, aspect).to_radians();
            assert!(
                (retail_vertical_fov_radians(retail) - own).abs() < 1e-5,
                "{hfov} at {aspect}"
            );
        }
        assert!((retail_fov_for_frame(80.0, 16.0 / 9.0) - 80.0).abs() < 1e-3);
    }

    #[test]
    fn direct_drawing_settings_reach_world_and_reflection_cameras() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(EngineConfig::default())
            .insert_resource(RenderingSettings {
                indirect_drawing: false,
                occlusion_culling: false,
                ..default()
            })
            .add_systems(Update, apply_render_settings);
        let world = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                StreamingCamera,
                Exposure::default(),
                Tonemapping::TonyMcMapface,
                Projection::default(),
                Msaa::Off,
                DepthPrepass,
                OcclusionCulling,
            ))
            .id();
        let reflection = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                crate::render::WaterReflectionCamera,
                Msaa::Off,
                DepthPrepass,
                OcclusionCulling,
            ))
            .id();

        app.update();

        for camera in [world, reflection] {
            assert!(app.world().get::<NoIndirectDrawing>(camera).is_some());
            assert!(app.world().get::<OcclusionCulling>(camera).is_none());
            assert!(app.world().get::<DepthPrepass>(camera).is_some());
        }
    }

    fn drawing_settings_app(path: &Path) -> App {
        let mut config = EngineConfig::default();
        let (settings, file) = prepare_settings_at(&mut config, Some(path.to_owned()));
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(config)
            .insert_resource(settings)
            .insert_resource(file)
            .add_systems(Update, apply_render_settings);
        app
    }

    fn spawn_drawing_cameras(app: &mut App) -> [Entity; 2] {
        let world = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                StreamingCamera,
                Exposure::default(),
                Tonemapping::TonyMcMapface,
                Projection::default(),
                Msaa::Off,
                DepthPrepass,
                OcclusionCulling,
            ))
            .id();
        let reflection = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                crate::render::WaterReflectionCamera,
                Msaa::Off,
                DepthPrepass,
                OcclusionCulling,
            ))
            .id();
        [world, reflection]
    }

    fn assert_camera_drawing(
        app: &App,
        cameras: [Entity; 2],
        indirect: bool,
        occlusion: bool,
        depth: bool,
    ) {
        for camera in cameras {
            assert_eq!(
                app.world().get::<NoIndirectDrawing>(camera).is_none(),
                indirect
            );
            assert_eq!(
                app.world().get::<OcclusionCulling>(camera).is_some(),
                occlusion
            );
            assert_eq!(app.world().get::<DepthPrepass>(camera).is_some(), depth);
        }
    }

    #[test]
    fn drawing_toggle_and_save_keep_live_views_and_apply_on_the_next_start() {
        for label in ["GPU indirect drawing", "GPU occlusion culling"] {
            for enabled in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let path = directory.path().join("settings.json");
                let initial = RenderingSettings {
                    indirect_drawing: enabled,
                    occlusion_culling: enabled,
                    ..default()
                };
                save_settings(&path, &initial).unwrap();
                let mut app = drawing_settings_app(&path);
                let cameras = spawn_drawing_cameras(&mut app);
                app.update();
                assert_camera_drawing(&app, cameras, enabled, enabled, true);

                let control = SETTING_SPECS
                    .iter()
                    .find(|spec| spec.label.starts_with(label))
                    .unwrap();
                control.adjust(
                    app.world_mut()
                        .resource_mut::<RenderingSettings>()
                        .into_inner(),
                    1,
                );
                app.world_mut()
                    .resource_mut::<SettingsFile>()
                    .note_drawing_selection();
                app.update();
                save_app_settings(&mut app);
                app.update();
                let pending = app.world().resource::<RenderingSettings>().clone();
                let saved: RenderingSettings =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                assert_eq!(saved.indirect_drawing, pending.indirect_drawing);
                assert_eq!(saved.occlusion_culling, pending.occlusion_culling);
                assert_camera_drawing(&app, cameras, enabled, enabled, true);

                // Replacement views use the same session mode while saved choices await restart.
                let later = spawn_drawing_cameras(&mut app);
                app.update();
                assert_camera_drawing(&app, later, enabled, enabled, true);
                assert_camera_drawing(&app, cameras, enabled, enabled, true);

                let mut restarted = drawing_settings_app(&path);
                let cameras = spawn_drawing_cameras(&mut restarted);
                restarted.update();
                assert_camera_drawing(
                    &restarted,
                    cameras,
                    pending.indirect_drawing,
                    pending.occlusion_culling,
                    true,
                );
            }
        }
    }

    #[test]
    fn disabling_depth_prepass_keeps_active_occlusion_valid_until_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(&path, &RenderingSettings::default()).unwrap();
        let mut app = drawing_settings_app(&path);
        let cameras = spawn_drawing_cameras(&mut app);
        app.update();
        SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Depth prepass")
            .unwrap()
            .adjust(
                app.world_mut()
                    .resource_mut::<RenderingSettings>()
                    .into_inner(),
                1,
            );
        app.world_mut()
            .resource_mut::<SettingsFile>()
            .note_drawing_selection();
        app.update();
        save_app_settings(&mut app);
        app.update();
        assert_camera_drawing(&app, cameras, true, true, true);
        let mut restarted = drawing_settings_app(&path);
        let cameras = spawn_drawing_cameras(&mut restarted);
        restarted.update();
        assert_camera_drawing(&restarted, cameras, true, false, false);
    }

    #[test]
    fn restored_drawing_defaults_wait_for_the_next_start() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(
            &path,
            &RenderingSettings {
                indirect_drawing: false,
                occlusion_culling: false,
                depth_prepass: false,
                ..default()
            },
        )
        .unwrap();
        let mut app = drawing_settings_app(&path);
        let cameras = spawn_drawing_cameras(&mut app);
        app.update();
        let mut settings = app.world().resource::<RenderingSettings>().clone();
        app.world_mut()
            .resource_mut::<SettingsFile>()
            .restore_defaults(&mut settings);
        app.insert_resource(settings);
        app.update();
        save_app_settings(&mut app);
        app.update();
        assert_camera_drawing(&app, cameras, false, false, true);
        let mut restarted = drawing_settings_app(&path);
        let cameras = spawn_drawing_cameras(&mut restarted);
        restarted.update();
        assert_camera_drawing(&restarted, cameras, true, true, true);
    }

    #[test]
    fn interactive_metal_default_reaches_world_camera() {
        use bevy::render::renderer::{RenderAdapterInfo, WgpuWrapper};
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(EngineConfig::default())
            .insert_resource(RenderingSettings::default())
            .insert_resource(SettingsFile::session_only())
            .insert_resource(RenderAdapterInfo(WgpuWrapper::new(wgpu::AdapterInfo {
                name: "test Metal adapter".into(),
                vendor: 0,
                device: 0,
                device_type: wgpu::DeviceType::IntegratedGpu,
                device_pci_bus_id: String::new(),
                driver: String::new(),
                driver_info: String::new(),
                backend: wgpu::Backend::Metal,
                subgroup_min_size: 0,
                subgroup_max_size: 0,
                transient_saves_memory: false,
            })))
            .add_systems(Update, apply_render_settings);
        let camera = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                StreamingCamera,
                Exposure::default(),
                Tonemapping::TonyMcMapface,
                Projection::default(),
                Msaa::Off,
                DepthPrepass,
                OcclusionCulling,
            ))
            .id();
        app.update();
        assert!(app.world().get::<NoIndirectDrawing>(camera).is_some());
        assert!(app.world().get::<OcclusionCulling>(camera).is_none());
        let settings = app.world().resource::<RenderingSettings>();
        assert!(!settings.indirect_drawing && !settings.occlusion_culling);
    }

    #[test]
    fn noninteractive_metal_default_reaches_benchmark_world_and_reflection_cameras() {
        use bevy::render::renderer::{RenderAdapterInfo, WgpuWrapper};

        let mut app = App::new();
        app.add_plugins((MinimalPlugins, RenderSettingsPlugin))
            .insert_resource(RenderAdapterInfo(WgpuWrapper::new(wgpu::AdapterInfo {
                name: "test Metal adapter".into(),
                vendor: 0,
                device: 0,
                device_type: wgpu::DeviceType::IntegratedGpu,
                device_pci_bus_id: String::new(),
                driver: String::new(),
                driver_info: String::new(),
                backend: wgpu::Backend::Metal,
                subgroup_min_size: 0,
                subgroup_max_size: 0,
                transient_saves_memory: false,
            })));
        let world = app
            .world_mut()
            .spawn((Camera3d::default(), StreamingCamera, OcclusionCulling))
            .id();
        let reflection = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                crate::render::WaterReflectionCamera,
                OcclusionCulling,
            ))
            .id();

        app.update();

        for camera in [world, reflection] {
            assert!(app.world().get::<NoIndirectDrawing>(camera).is_some());
            assert!(app.world().get::<OcclusionCulling>(camera).is_none());
        }
        let settings = app.world().resource::<RenderingSettings>();
        assert!(!settings.indirect_drawing && !settings.occlusion_culling);

        let later = spawn_drawing_cameras(&mut app);
        app.update();
        assert_camera_drawing(&app, later, false, false, true);
    }

    #[test]
    fn saved_settings_disable_the_automatic_metal_drawing_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(&path, &RenderingSettings::default()).unwrap();

        let mut missing_config = EngineConfig::default();
        let (_, mut missing_file) = prepare_settings_at(&mut missing_config, None);
        assert!(missing_file.take_metal_drawing_default());

        let mut saved_config = EngineConfig::default();
        let (_, mut saved_file) = prepare_settings_at(&mut saved_config, Some(path));
        assert!(!saved_file.take_metal_drawing_default());
    }

    #[test]
    fn unknown_out_of_range_number_does_not_panic_or_enable_metal_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(&path, r#"{"version":1,"hud":false,"x":1e999}"#).unwrap();
        let (settings, mut file) = prepare_settings_at(&mut EngineConfig::default(), Some(path));
        assert!(!settings.hud);
        assert!(!file.take_metal_drawing_default());
    }

    #[test]
    fn restore_defaults_rearms_metal_drawing_default_and_does_not_pin_it_on_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        save_settings(&path, &RenderingSettings::default()).unwrap();
        let (mut settings, mut file) =
            prepare_settings_at(&mut EngineConfig::default(), Some(path.clone()));
        file.restore_defaults(&mut settings);
        // A save before the next update must not persist a backend-specific value either.
        file.save(&settings);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(saved.get("indirect_drawing").is_none());
        assert!(saved.get("occlusion_culling").is_none());
        assert!(should_enable_metal_direct_default(
            &settings, &mut file, true
        ));
        settings.indirect_drawing = false;
        settings.occlusion_culling = false;
        file.save(&settings);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(saved.get("indirect_drawing").is_none());
        assert!(saved.get("occlusion_culling").is_none());
    }

    #[test]
    fn missing_drawing_fields_remain_unowned_until_user_changes_them() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(&path, br#"{"version":1,"hud":false}"#).unwrap();
        let mut config = EngineConfig::default();
        let (mut settings, mut file) = prepare_settings_at(&mut config, Some(path.clone()));
        assert!(should_enable_metal_direct_default(
            &settings, &mut file, true
        ));
        settings.indirect_drawing = false;
        settings.occlusion_culling = false;
        file.save(&settings);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(saved.get("indirect_drawing").is_none());
        assert!(saved.get("occlusion_culling").is_none());
        assert_eq!(saved["hud"], false);

        file.note_drawing_selection();
        settings.indirect_drawing = true;
        file.save(&settings);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["indirect_drawing"], true);
        assert_eq!(saved["occlusion_culling"], false);
    }

    #[test]
    fn metal_default_changes_only_unowned_drawing_preferences() {
        let settings = RenderingSettings::default();
        let mut file = SettingsFile::session_only();
        assert!(!should_enable_metal_direct_default(
            &settings, &mut file, false
        ));
        assert!(settings.indirect_drawing && settings.occlusion_culling);

        let explicit = RenderingSettings {
            indirect_drawing: false,
            occlusion_culling: false,
            ..default()
        };
        let mut file = SettingsFile::session_only();
        assert!(!should_enable_metal_direct_default(
            &explicit, &mut file, true
        ));
        assert!(!explicit.indirect_drawing && !explicit.occlusion_culling);

        let defaults = RenderingSettings::default();
        let mut file = SettingsFile::session_only();
        assert!(should_enable_metal_direct_default(
            &defaults, &mut file, true
        ));
        assert!(defaults.indirect_drawing && defaults.occlusion_culling);
    }

    #[test]
    fn menu_changes_enforce_culling_dependencies_and_unload_coverage() {
        let mut settings = RenderingSettings::default();
        let depth = SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Depth prepass")
            .unwrap();
        let occlusion = SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "GPU occlusion culling (restart)")
            .unwrap();
        depth.adjust(&mut settings, 1);
        assert!(!settings.depth_prepass && !settings.occlusion_culling);
        occlusion.adjust(&mut settings, 1);
        assert!(settings.depth_prepass && settings.occlusion_culling && settings.indirect_drawing);
        settings.unload_radius = settings.stream_radius;
        SETTING_SPECS
            .iter()
            .find(|spec| spec.label == "Full-detail radius (cells)")
            .unwrap()
            .adjust(&mut settings, 1);
        assert!(settings.unload_radius > settings.stream_radius);
        settings.validate().unwrap();
    }
}
