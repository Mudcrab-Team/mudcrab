//! Material and retail lighting for DistantTree LOD billboard chunks (`#901`).

use super::lod_object_material::{
    atlas_sampler, missing_lighting_reason, resolved_sun_direction, world_editor_id,
};
use crate::{
    config::EngineConfig,
    lights::AMBIENT_ILLUMINANCE,
    sun::GameClock,
    visual_profile::VisualProfile,
    weather_sky::{DEFAULT_WEATHER_FORM_ID, slot_weights},
    world::environment::{EnvironmentCatalog, TimeOfDay, interior::AmbientCube},
};
use bevy::{
    image::ImageLoaderSettings,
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

// STAND-IN(#1213): 128/255 alpha cutout threshold replaces the unverified retail DistantTree cutoff.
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
}

impl TreeMaterialCatalog {
    pub(crate) fn reset(&mut self, pack: PathBuf) {
        self.pack = pack;
        self.materials.clear();
        self.unlit.clear();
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
                    base: tree_atlas_base(atlas),
                    extension: TreeLightingExt {
                        lighting: TreeLighting::for_profile(profile),
                    },
                })
            })
            .clone()
    }
}

/// Loads the converted shared tree atlas (`trees_atlas.opensky-srgb.ktx2`) with clamp + 16x
/// anisotropy. Under `skyrim`, `RawTexelImageLoader` handles the `.opensky-srgb` UNORM retag.
pub(crate) fn load_tree_atlas_handle(assets: &AssetServer, payload_path: String) -> Handle<Image> {
    assets
        .load_builder()
        .with_settings(|settings: &mut ImageLoaderSettings| {
            settings.sampler = atlas_sampler();
        })
        .load(payload_path)
}

pub(crate) fn tree_atlas_base(atlas: Handle<Image>) -> StandardMaterial {
    StandardMaterial {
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
    config: Res<EngineConfig>,
    mut materials: ResMut<Assets<TreeMaterial>>,
    mut trees: ResMut<TreeMaterialCatalog>,
) {
    let skyrim = config.visual_profile() == VisualProfile::Skyrim;
    if trees.pack != config.assets_dir() {
        trees.reset(config.assets_dir().to_path_buf());
    }
    let TreeMaterialCatalog {
        materials: handles,
        unlit,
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
        let lighting = if skyrim {
            retail_tree_lighting(&catalog, &config, clock.hour(), world)
        } else {
            mudcrab_tree_lighting(&catalog, clock.hour(), world)
        };
        let Some(lighting) = lighting else {
            if skyrim {
                warn_unlit(
                    &config,
                    unlit,
                    world,
                    missing_lighting_reason(&catalog, world),
                );
            }
            continue;
        };
        unlit.remove(&world);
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

/// Retail DistantTree lighting: raw weather sunlight diffuse and mean ambient, without
/// SunlightScale, pass light fade, or shader fog k.
fn retail_tree_lighting(
    catalog: &EnvironmentCatalog,
    config: &EngineConfig,
    hour: f64,
    world: u32,
) -> Option<TreeLighting> {
    let weather = catalog.weather(DEFAULT_WEATHER_FORM_ID)?;
    let timing = catalog
        .worldspace_climate(world)
        .and_then(|id| catalog.sun_timing(id))?;
    let mut lighting = TreeLighting::for_profile(VisualProfile::Skyrim);
    for (time, weight) in TimeOfDay::ALL.into_iter().zip(slot_weights(hour, timing)) {
        if weight == 0.0 {
            continue;
        }
        // STAND-IN(#901): use DALC cube.mean for tree ambient light until runtime capture verifies
        // whether retail DistantTree NiLight.ambient differs from DALC mean.
        if let Some(dalc) = weather.directional_ambient.get(&time) {
            let cube = AmbientCube::from_dalc(dalc);
            lighting.ambient += (Vec3::from_array(cube.mean) * weight).extend(0.0);
        }
        if let Some(sunlight) = weather.color("sunlight", time) {
            lighting.sun_diffuse +=
                (Vec3::from_array(sunlight.map(f32::from)) * (weight / 255.0)).extend(0.0);
        }
    }
    lighting.sun_direction = resolved_sun_direction(catalog, config, hour, world);
    Some(lighting)
}

fn mudcrab_tree_lighting(
    catalog: &EnvironmentCatalog,
    hour: f64,
    world: u32,
) -> Option<TreeLighting> {
    let weather = catalog.weather(DEFAULT_WEATHER_FORM_ID)?;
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

    fn day_weather() -> Weather {
        let mut weather = Weather::default();
        weather
            .directional_ambient
            .insert(TimeOfDay::Day, DirectionalAmbient::default());
        weather
            .directional_ambient
            .get_mut(&TimeOfDay::Day)
            .unwrap()
            .colors
            .fill([128, 255, 0]);
        weather
            .colors
            .insert(("sunlight".to_owned(), TimeOfDay::Day), [255, 51, 0]);
        weather.image_spaces[1] = Some(DAY_SPACE);
        weather
    }

    fn test_catalog(spaces: Vec<(u32, ImageSpace)>) -> EnvironmentCatalog {
        EnvironmentCatalog::with_sun_for_tests(WORLD, 1, TIMING, [Some(400.0); 5])
            .with_weather_for_tests(DEFAULT_WEATHER_FORM_ID, day_weather(), spaces)
    }

    #[test]
    fn tree_base_material_matches_retail_double_sided_alpha_mask_contract() {
        let base = tree_atlas_base(Handle::default());
        assert_eq!(base.alpha_mode, AlphaMode::Mask(TREE_ALPHA_CUTOFF));
        assert_eq!(base.cull_mode, None);
        assert!(base.double_sided);
        assert_eq!(base.opaque_render_method, OpaqueRendererMethod::Forward);
    }

    #[test]
    fn retail_tree_lighting_omits_sunlight_scale_while_mudcrab_uses_ambient_illuminance() {
        let catalog = test_catalog(vec![(
            DAY_SPACE,
            ImageSpace {
                sunlight_scale: Some(4.0),
                ..default()
            },
        )]);

        let config = EngineConfig::default();
        let retail = retail_tree_lighting(&catalog, &config, 12.0, WORLD).unwrap();
        assert_eq!(retail.profile.x, 1.0);
        // SunlightScale 4.0 must NOT multiply retail DistantTree sun diffuse.
        assert_near(retail.sun_diffuse, [1.0, 51.0 / 255.0, 0.0, 0.0]);
        assert_near(retail.ambient, [128.0 / 255.0, 1.0, 0.0, 0.0]);

        let mudcrab = mudcrab_tree_lighting(&catalog, 12.0, WORLD).unwrap();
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

    #[test]
    fn update_tree_lighting_populates_resident_material_uniform() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .init_resource::<Assets<TreeMaterial>>()
            .init_resource::<TreeMaterialCatalog>()
            .insert_resource(EngineConfig {
                visual_profile: VisualProfile::Skyrim,
                ..default()
            })
            .insert_resource(GameClock {
                hour: 12.0,
                timescale: 0.0,
            });
        let catalog = test_catalog(Vec::new());
        app.insert_resource(catalog)
            .add_systems(Update, update_tree_lighting)
            .edit_schedule(Update, |schedule| {
                schedule.set_executor(SingleThreadedExecutor::new());
            });

        let handle = {
            let world = app.world_mut();
            let mut materials = world.resource_mut::<Assets<TreeMaterial>>();
            let mut tree_catalog = TreeMaterialCatalog {
                pack: PathBuf::from("modern_assets"),
                ..default()
            };
            let handle = tree_catalog.get_or_insert(
                WORLD,
                Handle::default(),
                VisualProfile::Skyrim,
                &mut materials,
            );
            *world.resource_mut::<TreeMaterialCatalog>() = tree_catalog;
            handle
        };
        app.update();
        let materials = app.world().resource::<Assets<TreeMaterial>>();
        let lighting = materials.get(&handle).unwrap().extension.lighting;
        assert_near(lighting.sun_diffuse, [1.0, 51.0 / 255.0, 0.0, 0.0]);
        assert_near(lighting.ambient, [128.0 / 255.0, 1.0, 0.0, 0.0]);
    }
}
