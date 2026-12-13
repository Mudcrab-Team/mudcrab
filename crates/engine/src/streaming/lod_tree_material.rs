//! Material and retail lighting for DistantTree LOD billboard chunks (`#901`). The retail rows
//! named here are RF-S9-B3 in `docs/research/lod-brightness-spec9.md`.

use super::lod_object_material::{
    active_weather_form_id, missing_lighting_reason, resolved_sun_direction, world_editor_id,
};
use crate::{
    color_pipeline::SceneGradeSource,
    config::EngineConfig,
    lights::AMBIENT_ILLUMINANCE,
    retail_lighting::raw_colour,
    sky::WeatherLighting,
    sun::GameClock,
    visual_profile::VisualProfile,
    weather_sky::{LightingGap, distant_tree_light, gap_label, slot_weights},
    world::environment::{EnvironmentCatalog, TimeOfDay, interior::AmbientCube},
};
use bevy::{
    image::{ImageAddressMode, ImageLoaderSettings, ImageSampler, ImageSamplerDescriptor},
    material::OpaqueRendererMethod,
    pbr::{ExtendedMaterial, MaterialExtension, MaterialPlugin},
    prelude::*,
    render::render_resource::{AsBindGroup, ShaderType},
    shader::ShaderRef,
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

/// Alpha below this is discarded; an equal value passes (RF-S9-B3-20 and B3-22).
// STAND-IN(#1215): the property alpha is taken as 1; the live value for trees is not established.
pub(crate) const TREE_ALPHA_CUTOFF: f32 = 128.0 / 255.0;
const FRAGMENT_SHADER: &str = "embedded://engine/shaders/lod_tree.wgsl";
const PREPASS_SHADER: &str = "embedded://engine/shaders/lod_tree_prepass.wgsl";

pub(crate) type TreeMaterial = ExtendedMaterial<StandardMaterial, TreeLightingExt>;

#[derive(Clone, Copy, Debug, Default, PartialEq, ShaderType)]
pub(crate) struct TreeLighting {
    pub(crate) sun_direction: Vec4,
    pub(crate) sun_diffuse: Vec4,
    pub(crate) ambient: Vec4,
    /// `x` is 1.0 under `skyrim` (raw retail sun + ambient) and 0.0 under `mudcrab`.
    pub(crate) profile: Vec4,
}

impl TreeLighting {
    fn for_profile(profile: VisualProfile) -> Self {
        Self {
            profile: Vec4::new(f32::from(profile == VisualProfile::Skyrim), 0.0, 0.0, 0.0),
            ..default()
        }
    }
}

#[derive(Asset, TypePath, AsBindGroup, Clone)]
pub(crate) struct TreeLightingExt {
    #[uniform(100)]
    pub(crate) lighting: TreeLighting,
}

impl MaterialExtension for TreeLightingExt {
    fn fragment_shader() -> ShaderRef {
        FRAGMENT_SHADER.into()
    }

    fn prepass_fragment_shader() -> ShaderRef {
        PREPASS_SHADER.into()
    }
}

/// Per-world tree LOD materials shared across all resident tree chunks in that world.
#[derive(Resource, Default)]
pub(crate) struct TreeMaterialCatalog {
    pub(crate) pack: PathBuf,
    pub(crate) materials: HashMap<u32, Handle<TreeMaterial>>,
    /// Worlds whose `skyrim` lighting inputs are missing and already logged.
    unlit: HashSet<u32>,
    /// Weather values already logged as missing: the world, the row and the day part.
    incomplete: HashSet<(u32, LightingGap)>,
    /// Worlds without a sun direction, already logged.
    sunless: HashSet<u32>,
}

impl TreeMaterialCatalog {
    pub(crate) fn reset(&mut self, pack: PathBuf) {
        self.pack = pack;
        self.materials.clear();
        self.unlit.clear();
        self.incomplete.clear();
        self.sunless.clear();
    }

    pub(crate) fn get_or_insert(
        &mut self,
        worldspace_id: u32,
        atlas: Handle<Image>,
        profile: VisualProfile,
        materials: &mut Assets<TreeMaterial>,
    ) -> Handle<TreeMaterial> {
        self.materials
            .entry(worldspace_id)
            .or_insert_with(|| {
                materials.add(ExtendedMaterial {
                    base: tree_atlas_base(atlas, profile),
                    extension: TreeLightingExt {
                        lighting: TreeLighting::for_profile(profile),
                    },
                })
            })
            .clone()
    }
}

/// The tree atlas sampler. Clamp addressing is retail's (RF-S9-B3-25).
// STAND-IN(#1215): linear filtering with 16x anisotropy; the retail filter is not established.
fn tree_atlas_sampler() -> ImageSampler {
    ImageSampler::Descriptor(ImageSamplerDescriptor {
        address_mode_u: ImageAddressMode::ClampToEdge,
        address_mode_v: ImageAddressMode::ClampToEdge,
        address_mode_w: ImageAddressMode::ClampToEdge,
        anisotropy_clamp: 16,
        ..ImageSamplerDescriptor::linear()
    })
}

/// Loads the converted shared tree atlas (`trees_atlas.opensky-srgb.ktx2`). Under `skyrim`,
/// `RawTexelImageLoader` handles the `.opensky-srgb` UNORM retag.
pub(crate) fn load_tree_atlas_handle(assets: &AssetServer, payload_path: String) -> Handle<Image> {
    assets
        .load_builder()
        .with_settings(|settings: &mut ImageLoaderSettings| {
            settings.sampler = tree_atlas_sampler();
        })
        .load(payload_path)
}

pub(crate) fn tree_atlas_base(atlas: Handle<Image>, profile: VisualProfile) -> StandardMaterial {
    StandardMaterial {
        // Under `skyrim` the tree draw has no shader fog (RF-S9-B3-28); the opaque fog composite
        // reads its depth and fogs it (RF-S9-B3-31, inferred).
        fog_enabled: profile != VisualProfile::Skyrim,
        base_color: Color::WHITE,
        base_color_texture: Some(atlas),
        alpha_mode: AlphaMode::Mask(TREE_ALPHA_CUTOFF),
        cull_mode: None,
        double_sided: true,
        opaque_render_method: OpaqueRendererMethod::Forward,
        ..default()
    }
}

pub(super) fn build(app: &mut App) {
    app.init_resource::<TreeMaterialCatalog>()
        .add_plugins(MaterialPlugin::<TreeMaterial>::default())
        .add_systems(Update, update_tree_lighting);
}

fn update_tree_lighting(
    clock: Option<Res<GameClock>>,
    catalog: Option<Res<EnvironmentCatalog>>,
    source: Option<Res<SceneGradeSource>>,
    config: Res<EngineConfig>,
    mut materials: ResMut<Assets<TreeMaterial>>,
    mut trees: ResMut<TreeMaterialCatalog>,
) {
    let skyrim = config.visual_profile() == VisualProfile::Skyrim;
    let weather_id = active_weather_form_id(source.as_deref());
    if trees.pack != config.assets_dir() {
        trees.reset(config.assets_dir().to_path_buf());
    }
    let TreeMaterialCatalog {
        materials: handles,
        unlit,
        incomplete,
        sunless,
        ..
    } = &mut *trees;
    let (Some(clock), Some(catalog)) = (clock, catalog) else {
        if skyrim {
            for world in handles.keys() {
                warn_unlit(
                    &config,
                    unlit,
                    *world,
                    "no game clock or environment catalog",
                );
            }
        }
        return;
    };
    for (&world, handle) in handles.iter() {
        let mut gaps = Vec::new();
        let lighting = if skyrim {
            retail_tree_lighting(
                &catalog,
                &config,
                clock.hour(),
                world,
                weather_id,
                &mut gaps,
            )
        } else {
            mudcrab_tree_lighting(&catalog, clock.hour(), world, weather_id)
        };
        let Some(lighting) = lighting else {
            if skyrim {
                warn_unlit(
                    &config,
                    unlit,
                    world,
                    missing_lighting_reason(&catalog, world, weather_id),
                );
            }
            continue;
        };
        unlit.remove(&world);
        for gap in unreported_gaps(incomplete, world, &gaps) {
            warn!(
                world = %world_editor_id(config.assets_dir(), world),
                "tree LOD keeps the fixed day light at every hour: the weather record has no {} (#1007)",
                gap_label(gap)
            );
        }
        if skyrim && lighting.sun_direction == Vec4::ZERO {
            if sunless.insert(world) {
                warn!(
                    world = %world_editor_id(config.assets_dir(), world),
                    "tree LOD takes no sun: the world has no sun direction"
                );
            }
        } else {
            sunless.remove(&world);
        }
        if materials
            .get(handle)
            .is_some_and(|material| material.extension.lighting != lighting)
            && let Some(mut material) = materials.get_mut(handle)
        {
            material.extension.lighting = lighting;
        }
    }
}

fn warn_unlit(config: &EngineConfig, unlit: &mut HashSet<u32>, world: u32, reason: &str) {
    if unlit.insert(world) {
        warn!(
            world = %world_editor_id(config.assets_dir(), world),
            "tree LOD is black under the skyrim profile: {reason}"
        );
    }
}

/// The weather values of `world` that are not yet logged. Each one is returned once.
fn unreported_gaps(
    reported: &mut HashSet<(u32, LightingGap)>,
    world: u32,
    gaps: &[LightingGap],
) -> Vec<LightingGap> {
    gaps.iter()
        .copied()
        .filter(|gap| reported.insert((world, *gap)))
        .collect()
}

/// Retail DistantTree light: the raw `WTHR.NAM0` sunlight and ambient colours, bytes over 255,
/// mixed by day part (RF-S9-B3-26 to B3-28, and B2-13 for the mix). It takes no `SunlightScale`,
/// light fade or directional ambient. A weather that lacks a value gives no partial mix: the trees
/// then take what the near objects keep, the fixed day light, and `gaps` names each value.
// STAND-IN(#946): the single exterior weather, with no weather transition or lightning flash.
fn retail_tree_lighting(
    catalog: &EnvironmentCatalog,
    config: &EngineConfig,
    hour: f64,
    world: u32,
    weather_id: u32,
    gaps: &mut Vec<LightingGap>,
) -> Option<TreeLighting> {
    let weather = catalog.weather(weather_id)?;
    let timing = catalog
        .worldspace_climate(world)
        .and_then(|id| catalog.sun_timing(id))?;
    let (sun, ambient) = match distant_tree_light(weather, timing, hour) {
        Ok(light) => (raw_colour(light.sunlight), raw_colour(light.ambient)),
        Err(missing) => {
            gaps.extend(missing);
            // STAND-IN(#1007): the near objects' fixed day light replaces the record at every
            // hour. Its ambient is the mean `DALC` face, not a `NAM0` Ambient colour.
            WeatherLighting::default().retail_flat_colours()
        }
    };
    let raw = |colour: Color| {
        let colour = colour.to_linear();
        Vec4::new(colour.red, colour.green, colour.blue, 0.0)
    };
    let mut lighting = TreeLighting::for_profile(VisualProfile::Skyrim);
    lighting.sun_diffuse = raw(sun);
    lighting.ambient = raw(ambient);
    lighting.sun_direction = resolved_sun_direction(catalog, config, hour, world);
    Some(lighting)
}

fn mudcrab_tree_lighting(
    catalog: &EnvironmentCatalog,
    hour: f64,
    world: u32,
    weather_id: u32,
) -> Option<TreeLighting> {
    let weather = catalog.weather(weather_id)?;
    let timing = catalog
        .worldspace_climate(world)
        .and_then(|id| catalog.sun_timing(id))?;
    let mut lighting = TreeLighting::for_profile(VisualProfile::Mudcrab);
    for (time, weight) in TimeOfDay::ALL.into_iter().zip(slot_weights(hour, timing)) {
        if weight == 0.0 {
            continue;
        }
        if let Some(dalc) = weather.directional_ambient.get(&time) {
            let cube = AmbientCube::from_dalc(dalc);
            lighting.ambient +=
                (Vec3::from_array(cube.mean) * (weight * AMBIENT_ILLUMINANCE)).extend(0.0);
        }
    }
    Some(lighting)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::weather_sky::DEFAULT_WEATHER_FORM_ID;
    use crate::world::environment::{DirectionalAmbient, ImageSpace, Weather};
    use bevy::ecs::schedule::SingleThreadedExecutor;

    const WORLD: u32 = 1;
    const TIMING: crate::sun::SunTiming = crate::sun::SunTiming([33, 60, 96, 123]);
    const DAY_SPACE: u32 = 0x20;

    fn assert_near(actual: Vec4, expected: [f32; 4]) {
        for (a, e) in actual.to_array().into_iter().zip(expected) {
            assert!((a - e).abs() < 1.0e-5, "{actual:?} != {expected:?}");
        }
    }

    /// A weather with every value the tree light reads, the same in all four day parts.
    fn day_weather() -> Weather {
        let mut weather = Weather::default();
        for time in TimeOfDay::ALL {
            let mut dalc = DirectionalAmbient::default();
            dalc.colors.fill([128, 255, 0]);
            weather.directional_ambient.insert(time, dalc);
            weather
                .colors
                .insert(("sunlight".to_owned(), time), [255, 51, 0]);
            weather
                .colors
                .insert(("ambient".to_owned(), time), [10, 20, 30]);
        }
        weather.image_spaces[1] = Some(DAY_SPACE);
        weather
    }

    fn test_catalog(spaces: Vec<(u32, ImageSpace)>) -> EnvironmentCatalog {
        EnvironmentCatalog::with_sun_for_tests(WORLD, 1, TIMING, [Some(400.0); 5])
            .with_weather_for_tests(DEFAULT_WEATHER_FORM_ID, day_weather(), spaces)
    }

    #[test]
    fn tree_base_material_matches_retail_double_sided_alpha_mask_contract() {
        let base = tree_atlas_base(Handle::default(), VisualProfile::Skyrim);
        assert!(!base.fog_enabled);
        assert!(tree_atlas_base(Handle::default(), VisualProfile::Mudcrab).fog_enabled);
        assert_eq!(base.alpha_mode, AlphaMode::Mask(TREE_ALPHA_CUTOFF));
        assert_eq!(base.cull_mode, None);
        assert!(base.double_sided);
        assert_eq!(base.opaque_render_method, OpaqueRendererMethod::Forward);
    }

    #[test]
    fn retail_tree_lighting_takes_raw_weather_colours_and_mudcrab_keeps_the_dalc_mean() {
        let catalog = test_catalog(vec![(
            DAY_SPACE,
            ImageSpace {
                sunlight_scale: Some(4.0),
                ..default()
            },
        )]);

        let config = EngineConfig::default();
        let mut gaps = Vec::new();
        let retail = retail_tree_lighting(
            &catalog,
            &config,
            12.0,
            WORLD,
            DEFAULT_WEATHER_FORM_ID,
            &mut gaps,
        )
        .unwrap();
        assert!(gaps.is_empty(), "{gaps:?}");
        assert_eq!(retail.profile.x, 1.0);
        // SunlightScale 4.0 must NOT multiply retail DistantTree sun diffuse.
        assert_near(retail.sun_diffuse, [1.0, 51.0 / 255.0, 0.0, 0.0]);
        // The `NAM0` ambient row, not the `DALC` rows.
        assert_near(
            retail.ambient,
            [10.0 / 255.0, 20.0 / 255.0, 30.0 / 255.0, 0.0],
        );

        let mudcrab =
            mudcrab_tree_lighting(&catalog, 12.0, WORLD, DEFAULT_WEATHER_FORM_ID).unwrap();
        assert_eq!(mudcrab.profile.x, 0.0);
        assert_eq!(mudcrab.sun_diffuse, Vec4::ZERO);
        assert_near(
            mudcrab.ambient,
            [
                (128.0 / 255.0) * AMBIENT_ILLUMINANCE,
                AMBIENT_ILLUMINANCE,
                0.0,
                0.0,
            ],
        );
    }

    fn tree_lighting_app(config: EngineConfig) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .init_resource::<Assets<TreeMaterial>>()
            .init_resource::<TreeMaterialCatalog>()
            .insert_resource(config)
            .insert_resource(GameClock {
                hour: 12.0,
                timescale: 0.0,
            })
            .insert_resource(test_catalog(Vec::new()))
            .add_systems(Update, update_tree_lighting)
            .edit_schedule(Update, |schedule| {
                schedule.set_executor(SingleThreadedExecutor::new());
            });
        app
    }

    /// Registers the material of [`WORLD`] under the pack path of the default config.
    fn insert_tree_material(app: &mut App) -> Handle<TreeMaterial> {
        let pack = app
            .world()
            .resource::<EngineConfig>()
            .assets_dir()
            .to_path_buf();
        let world = app.world_mut();
        let mut materials = world.resource_mut::<Assets<TreeMaterial>>();
        let mut tree_catalog = TreeMaterialCatalog { pack, ..default() };
        let handle = tree_catalog.get_or_insert(
            WORLD,
            Handle::default(),
            VisualProfile::Skyrim,
            &mut materials,
        );
        *world.resource_mut::<TreeMaterialCatalog>() = tree_catalog;
        handle
    }

    #[test]
    fn update_tree_lighting_populates_resident_material_uniform() {
        let mut app = tree_lighting_app(EngineConfig {
            visual_profile: VisualProfile::Skyrim,
            ..default()
        });
        let handle = insert_tree_material(&mut app);
        app.update();
        let materials = app.world().resource::<Assets<TreeMaterial>>();
        let lighting = materials.get(&handle).unwrap().extension.lighting;
        assert_near(lighting.sun_diffuse, [1.0, 51.0 / 255.0, 0.0, 0.0]);
        assert_near(
            lighting.ambient,
            [10.0 / 255.0, 20.0 / 255.0, 30.0 / 255.0, 0.0],
        );
    }

    /// One missing value, in a day part with no weight at noon, drops the whole record: the trees
    /// show what the near objects keep, and no mix of the remaining rows.
    #[test]
    fn a_missing_weather_value_gives_the_near_objects_fixed_day_light() {
        let (sun, ambient) = WeatherLighting::default().retail_flat_colours();
        let (sun, ambient) = (sun.to_linear(), ambient.to_linear());
        for (row, time) in [
            ("ambient", TimeOfDay::Night),
            ("ambient", TimeOfDay::Day),
            ("sunlight", TimeOfDay::Sunset),
            ("DALC", TimeOfDay::Sunrise),
        ] {
            let mut weather = day_weather();
            if row == "DALC" {
                weather.directional_ambient.remove(&time);
            } else {
                weather.colors.remove(&(row.to_owned(), time));
            }
            let catalog =
                EnvironmentCatalog::with_sun_for_tests(WORLD, 1, TIMING, [Some(400.0); 5])
                    .with_weather_for_tests(DEFAULT_WEATHER_FORM_ID, weather, Vec::new());
            let mut gaps = Vec::new();
            let lighting = retail_tree_lighting(
                &catalog,
                &EngineConfig::default(),
                12.0,
                WORLD,
                DEFAULT_WEATHER_FORM_ID,
                &mut gaps,
            )
            .unwrap();
            assert_eq!(gaps, [(row, time)]);
            assert_near(lighting.sun_diffuse, [sun.red, sun.green, sun.blue, 0.0]);
            assert_near(
                lighting.ambient,
                [ambient.red, ambient.green, ambient.blue, 0.0],
            );
        }
    }

    #[test]
    fn each_missing_weather_value_is_reported_once_per_world() {
        let night = ("ambient", TimeOfDay::Night);
        let day = ("ambient", TimeOfDay::Day);
        let sun = ("sunlight", TimeOfDay::Night);
        let mut reported = HashSet::new();
        assert_eq!(unreported_gaps(&mut reported, WORLD, &[night]), [night]);
        assert!(unreported_gaps(&mut reported, WORLD, &[night]).is_empty());
        assert_eq!(
            unreported_gaps(&mut reported, WORLD, &[night, day, sun]),
            [day, sun]
        );
        assert_eq!(unreported_gaps(&mut reported, WORLD + 1, &[night]), [night]);
    }

    /// `fSunAlphaTransTime = 14` gives the test climate no sun path (`sun::sun_path_problem`).
    #[test]
    fn a_world_without_a_sun_direction_is_recorded_for_its_one_warning() {
        let mut config = EngineConfig {
            visual_profile: VisualProfile::Skyrim,
            ..default()
        };
        config.sun_settings_overrides[4] = Some(14.0);
        let mut app = tree_lighting_app(config);
        let handle = insert_tree_material(&mut app);
        app.update();
        app.update();
        let trees = app.world().resource::<TreeMaterialCatalog>();
        assert_eq!(trees.sunless, HashSet::from([WORLD]));
        let materials = app.world().resource::<Assets<TreeMaterial>>();
        let lighting = materials.get(&handle).unwrap().extension.lighting;
        assert_eq!(lighting.sun_direction, Vec4::ZERO);

        app.world_mut()
            .resource_mut::<EngineConfig>()
            .sun_settings_overrides[4] = None;
        app.update();
        assert!(
            app.world()
                .resource::<TreeMaterialCatalog>()
                .sunless
                .is_empty()
        );
    }

    #[test]
    fn tree_atlas_sampler_clamps() {
        let ImageSampler::Descriptor(sampler) = tree_atlas_sampler() else {
            panic!("the tree atlas needs its own sampler");
        };
        for mode in [sampler.address_mode_u, sampler.address_mode_v] {
            assert!(matches!(mode, ImageAddressMode::ClampToEdge), "{mode:?}");
        }
    }

    /// The stipple table of RF-S9-B3-13 and B3-14, indexed by `4 * (x & 3) + (y & 3)`.
    const STIPPLE_T: [f32; 16] = [
        1.0 / 255.0,
        8.0 / 15.0,
        2.0 / 15.0,
        10.0 / 15.0,
        12.0 / 15.0,
        4.0 / 15.0,
        14.0 / 15.0,
        6.0 / 15.0,
        3.0 / 15.0,
        11.0 / 15.0,
        1.0 / 15.0,
        9.0 / 15.0,
        254.0 / 255.0,
        7.0 / 15.0,
        13.0 / 15.0,
        5.0 / 15.0,
    ];

    /// CPU mirror of `tree_stipple_discard` in `lod_tree_functions.wgsl`.
    fn stipple_keeps(x: u32, y: u32, fade: f32) -> bool {
        fade + STIPPLE_T[(4 * (x & 3) + (y & 3)) as usize] - 1.0 >= 0.0
    }

    /// The mask this table replaced: standard Bayer axes with thresholds `(m + 0.5) / 16`.
    fn old_stipple_keeps(x: u32, y: u32, fade: f32) -> bool {
        const BAYER: [u8; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
        let threshold = (f32::from(BAYER[(4 * (y & 3) + (x & 3)) as usize]) + 0.5) / 16.0;
        fade >= 1.0 || (fade > 0.0 && fade >= threshold)
    }

    #[test]
    fn stipple_keeps_the_retail_pixel_counts() {
        // The pixel-count table of RF-S9-B3, per 4 x 4 block: the retail pixels kept, and those
        // that the old mask kept too.
        for (fade, kept, same) in [
            (0.0, 0, 0),
            (0.004, 1, 0),
            (0.25, 4, 0),
            (0.5, 8, 0),
            (0.75, 12, 8),
            (1.0, 16, 16),
        ] {
            let pixels = || (0..4).flat_map(|x| (0..4).map(move |y| (x, y)));
            let count = pixels().filter(|&(x, y)| stipple_keeps(x, y, fade)).count();
            assert_eq!(count, kept, "F = {fade}");
            let shared = pixels()
                .filter(|&(x, y)| stipple_keeps(x, y, fade) && old_stipple_keeps(x, y, fade))
                .count();
            assert_eq!(shared, same, "F = {fade}");
        }
        // The one pixel at F = 0.004, and the pattern repeats every 4 pixels.
        assert!(stipple_keeps(3, 0, 0.004));
        assert!(stipple_keeps(7, 4, 0.004));
        assert!(!stipple_keeps(0, 3, 0.004));
    }

    #[test]
    fn stipple_shader_holds_the_same_table_index_and_rule() {
        let shader = include_str!("../shaders/lod_tree_functions.wgsl");
        let table = shader
            .split_once("array<f32, 16>(")
            .and_then(|(_, rest)| rest.split_once(");"))
            .expect("the shader declares the table")
            .0;
        let values: Vec<f32> = table
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                let (top, bottom) = entry.split_once('/').expect("a ratio");
                top.trim().parse::<f32>().unwrap() / bottom.trim().parse::<f32>().unwrap()
            })
            .collect();
        assert_eq!(values, STIPPLE_T);
        assert!(shader.contains("t[cell.x * 4u + cell.y]"));
        assert!(shader.contains("fade + tree_stipple_threshold(vec2<u32>(pixel_xy)) - 1.0 < 0.0"));
    }

    /// Forcing a non-default weather in `SceneGradeSource` drives tree LOD lighting under both
    /// `skyrim` and `mudcrab` profiles, instead of staying pinned to `DEFAULT_WEATHER_FORM_ID`.
    #[test]
    fn forced_weather_drives_tree_lod_lighting() {
        const FORCED_ID: u32 = 0x12F89;
        let mut forced_weather = Weather {
            editor_id: Some("TestStorm".to_owned()),
            ..Default::default()
        };
        for time in TimeOfDay::ALL {
            for (name, rgb) in [
                ("sky_upper", [10, 20, 30]),
                ("sky_lower", [20, 30, 40]),
                ("horizon", [30, 40, 50]),
                ("fog_near", [40, 50, 60]),
                ("fog_far", [50, 60, 70]),
                ("sunlight", [0, 102, 204]),
                ("ambient", [51, 153, 255]),
            ] {
                forced_weather.colors.insert((name.to_owned(), time), rgb);
            }
            forced_weather.directional_ambient.insert(
                time,
                DirectionalAmbient {
                    colors: [[0, 0, 255]; 6],
                    ..default()
                },
            );
        }
        let forced_sky =
            crate::weather_sky::WeatherSky::from_weather(FORCED_ID, &forced_weather, TIMING)
                .unwrap();
        let make_catalog = || {
            test_catalog(Vec::new()).with_weather_for_tests(
                FORCED_ID,
                forced_weather.clone(),
                Vec::new(),
            )
        };

        for profile in [VisualProfile::Skyrim, VisualProfile::Mudcrab] {
            let mut app = tree_lighting_app(EngineConfig {
                visual_profile: profile,
                ..default()
            });
            app.insert_resource(make_catalog());
            let mut source = SceneGradeSource::default().with_weather(profile, None);
            source.set_forced_weather(forced_sky.clone());
            app.insert_resource(source);
            let handle = insert_tree_material(&mut app);
            app.update();
            let lighting = app
                .world()
                .resource::<Assets<TreeMaterial>>()
                .get(&handle)
                .unwrap()
                .extension
                .lighting;
            if profile == VisualProfile::Skyrim {
                assert_near(lighting.sun_diffuse, [0.0, 0.4, 0.8, 0.0]);
                assert_near(lighting.ambient, [0.2, 0.6, 1.0, 0.0]);
            } else {
                assert_near(lighting.ambient, [0.0, 0.0, AMBIENT_ILLUMINANCE, 0.0]);
            }
        }
    }
}
