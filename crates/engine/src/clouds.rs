//! The weather's cloud layers, drawn over the sky dome.
//!
//! Skyrim draws its clouds as the shapes of `meshes/sky/clouds.nif`. Each shape is one layer: its
//! position among the mesh root's geometry children is the layer number, and the weather record gives
//! that layer's texture, colour, alpha and scroll speed (skyrim_decomp SPEC-4 sections 6.3 and 8.2). A
//! clear-noon capture of retail 1.7.104.0 agrees: `SkyrimClear` draws its twelve shown layers in
//! ascending order with the record's day colours and alphas.
//!
//! The converter saves that position on each sky shape as `skyChildIndex`. We can't just count the
//! converted meshes, because a shape that a mod scales to zero never makes it into the pack and
//! everything after it would be off by one. Older packs don't have the number or the
//! `weather_cloud_layers` table, so they get a warning and no clouds.
//!
//! Each layer is its own alpha-blended draw, parented to the camera's [`SkyDome`] so it moves and
//! hides with it. Still to do: weather transitions, lightning flashes and clouds in reflections.

use crate::{
    color_pipeline::SceneGradeSource,
    sky::{DOME_SORT_BIAS, FogLook, RetailSkyInputs, SkyDome, SkyPalette},
    sun::GameClock,
    weather_sky::{SlotWeights, WeatherSky},
    world::environment::{CloudLayer, Weather},
};
use bevy::{
    asset::{LoadState, RecursiveDependencyLoadState, embedded_asset},
    camera::visibility::{NoFrustumCulling, RenderLayers},
    gltf::{Gltf, GltfMesh, GltfNode},
    image::{
        ImageAddressMode, ImageFilterMode, ImageLoaderSettings, ImageSampler,
        ImageSamplerDescriptor,
    },
    light::NotShadowCaster,
    math::DVec2,
    mesh::MeshVertexBufferLayoutRef,
    pbr::{Material, MaterialPipeline, MaterialPipelineKey, MaterialPlugin},
    prelude::*,
    render::render_resource::{
        AsBindGroup, RenderPipelineDescriptor, ShaderType, SpecializedMeshPipelineError,
    },
    shader::ShaderRef,
};

use std::collections::HashMap;

const CLOUD_SHADER: &str = "embedded://engine/shaders/clouds.wgsl";
const CLOUD_MODEL: &str = "meshes/sky/clouds.glb";

/// Layers the retail cloud object holds at most (SPEC-4 section 8.2).
const MAX_LAYERS: u8 = 32;

/// `fWeatherCloudSpeedMax` (SPEC-4 section 3): the speed of byte 254, and minus that of byte 0.
/// This is the built-in value. A mod can change it with a `GMST` record, which we don't read yet.
const SPEED_MAX: f32 = 0.1;

/// Texture units a layer moves per second at speed 1 (SPEC-4 section 8.2). Nobody has traced what
/// unit retail's time is in (O18 there), so seconds are an assumption. Our clear-noon capture only
/// backs up the direction and the ratio between layers, not this rate.
const SCROLL_RATE: f32 = 0.1;

/// The speed byte of both axes when the weather's layer count is zero or less.
const FALLBACK_SPEED: u8 = 0x33;
/// The colours of a layer in that case: sunrise, day, sunset, night.
const FALLBACK_COLOURS: [[u8; 3]; 4] = [
    [0x46, 0x4b, 0x5b],
    [0x9b, 0x9b, 0x9b],
    [0x53, 0x59, 0x6c],
    [0x0f, 0x14, 0x1c],
];
/// The values a weather object holds before its record is read (SPEC-4 section 3).
const DEFAULT_SPEED: u8 = 0x7f;
const DEFAULT_LAYER_COUNT: i32 = 3;

/// Sort gap between two layers. This looks huge, but `f32` only has steps of 64 units out at
/// [`DOME_SORT_BIAS`], and the gap also has to swamp each layer's distance from the camera.
const LAYER_SORT_STEP: f32 = 1.0e6;

/// One shown cloud layer of a weather, ready to blend at any game hour.
#[derive(Debug, Clone, PartialEq)]
pub struct CloudLook {
    /// The position of its shape among the root's geometry children in `clouds.nif`.
    pub layer: u8,
    /// The converted texture path.
    pub texture: String,
    /// Texture units per second.
    velocity: Vec2,
    colours: [[u8; 3]; 4],
    alphas: [f32; 4],
}

impl CloudLook {
    /// The layer colour (record bytes / 255) and alpha for the four time-of-day weights. The alpha
    /// is not limited to 1.
    fn colour_at(&self, weights: SlotWeights) -> Vec4 {
        let mut mixed = Vec4::ZERO;
        for ((rgb, alpha), weight) in self.colours.iter().zip(self.alphas).zip(weights) {
            let [r, g, b] = rgb.map(|byte| f32::from(byte) / 255.0);
            mixed += weight * Vec4::new(r, g, b, alpha);
        }
        mixed.truncate().min(Vec3::ONE).extend(mixed.w)
    }
}

fn speed(byte: u8) -> f32 {
    -SPEED_MAX + f32::from(byte) * 2.0 * SPEED_MAX / 254.0
}

/// The layers `weather` shows, in layer order, plus any layers we refused for a bad texture path.
///
/// A layer at or past the weather's layer count borrows layer 0's colour, alpha and speed but keeps
/// its own texture (SPEC-4 section 6.3).
pub fn cloud_looks(weather: &Weather) -> (Vec<CloudLook>, Vec<u8>) {
    let disabled = weather.disabled_cloud_mask();
    let count = weather
        .authored_cloud_layer_count()
        .unwrap_or(DEFAULT_LAYER_COUNT);
    let record = |layer: u8| {
        weather
            .cloud_layers()
            .iter()
            .find(|cloud| cloud.layer == layer)
    };
    let mut looks = Vec::new();
    let mut refused = Vec::new();
    for cloud in weather.cloud_layers() {
        let layer = cloud.layer;
        let Some(texture) = &cloud.texture else {
            continue;
        };
        if layer >= MAX_LAYERS || disabled >> layer & 1 == 1 {
            continue;
        }
        let Some(texture) = shared::texture_aliases::converted_record_texture_path(texture) else {
            refused.push(layer);
            continue;
        };
        let (colours, alphas, [x, y]) = if count <= 0 {
            (FALLBACK_COLOURS, [1.0; 4], [FALLBACK_SPEED; 2])
        } else {
            let source = if i32::from(layer) < count { layer } else { 0 };
            let values = record(source).cloned().unwrap_or(CloudLayer::default());
            (
                values.colors.map(Option::unwrap_or_default),
                values.alphas.map(|alpha| alpha.unwrap_or(1.0)),
                values.speed.map(|byte| byte.unwrap_or(DEFAULT_SPEED)),
            )
        };
        looks.push(CloudLook {
            layer,
            texture,
            velocity: SCROLL_RATE * Vec2::new(speed(x), speed(y)),
            colours,
            alphas,
        });
    }
    looks.sort_by_key(|look| look.layer);
    (looks, refused)
}

#[derive(ShaderType, Debug, Clone, PartialEq)]
pub struct CloudUniform {
    colour: Vec4,
    params: Vec4,
    retail: Vec4,
}

#[derive(Asset, TypePath, AsBindGroup, Debug, Clone)]
pub struct CloudMaterial {
    #[uniform(0)]
    cloud: CloudUniform,
    /// `None` when the texture is not a flat colour image: the layer then draws nothing.
    #[texture(1)]
    #[sampler(2)]
    texture: Option<Handle<Image>>,
    layer: u8,
}

impl CloudMaterial {
    /// Lets `keep` drop a texture the shader can't read before it reaches the GPU. The layer goes
    /// invisible if it does. Returns how many slots were cleared.
    pub(crate) fn sanitize_texture(
        &mut self,
        keep: impl FnOnce(&mut Option<Handle<Image>>) -> bool,
    ) -> usize {
        let kept = keep(&mut self.texture);
        if !kept {
            self.cloud.colour.w = 0.0;
        }
        usize::from(!kept)
    }
}

/// The sort offset of a layer: after the dome, in ascending layer order, before everything else.
fn layer_sort_bias(layer: u8) -> f32 {
    DOME_SORT_BIAS + (f32::from(layer) + 1.0) * LAYER_SORT_STEP
}

impl Material for CloudMaterial {
    fn vertex_shader() -> ShaderRef {
        CLOUD_SHADER.into()
    }

    fn fragment_shader() -> ShaderRef {
        CLOUD_SHADER.into()
    }

    fn alpha_mode(&self) -> AlphaMode {
        AlphaMode::Blend
    }

    fn depth_bias(&self) -> f32 {
        layer_sort_bias(self.layer)
    }

    fn enable_prepass() -> bool {
        false
    }

    fn enable_shadows() -> bool {
        false
    }

    fn specialize(
        _pipeline: &MaterialPipeline,
        descriptor: &mut RenderPipelineDescriptor,
        layout: &MeshVertexBufferLayoutRef,
        _key: MaterialPipelineKey<Self>,
    ) -> Result<(), SpecializedMeshPipelineError> {
        descriptor.vertex.buffers = vec![layout.0.get_layout(&[
            Mesh::ATTRIBUTE_POSITION.at_shader_location(0),
            Mesh::ATTRIBUTE_UV_0.at_shader_location(1),
            Mesh::ATTRIBUTE_COLOR.at_shader_location(2),
        ])?];
        // The camera sits inside the mesh, so don't rely on which way a shape faces.
        descriptor.primitive.cull_mode = None;
        Ok(())
    }
}

/// How far each layer's texture has moved. Retail keeps a running position per layer, so clouds
/// carry on from where they are when their speed changes instead of jumping ([SPEC-4] section 8.2).
///
/// [SPEC-4]: https://github.com/Mudcrab-Team/skyrim_decomp/blob/main/findings/spec-sky-weather-retail-facts.md
///
/// The shader does the moving, from the clock it already has. Writing a new offset every frame made
/// Bevy prepare all the cloud materials again, which cost about 0.3 ms a frame.
#[derive(Resource, Debug, Default)]
pub struct CloudScroll {
    layers: [LayerScroll; MAX_LAYERS as usize],
    /// The shader clock of the last frame, in seconds.
    clock: f64,
    /// Set for automated captures, otherwise two shots of the same view would never match.
    frozen: bool,
}

/// The texture is at `start + velocity * clock`. `start` only changes when the speed does, or when
/// the clock wraps.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct LayerScroll {
    start: DVec2,
    velocity: Vec2,
}

impl LayerScroll {
    fn offset(&self, clock: f64) -> DVec2 {
        self.start + self.velocity.as_dvec2() * clock
    }
}

impl CloudScroll {
    pub fn from_config(config: &crate::config::EngineConfig) -> Self {
        Self {
            frozen: crate::sun::is_frozen_run(config),
            ..default()
        }
    }

    /// Moves on to `clock`, the shader clock of this frame, which goes back to zero every `wrap`
    /// seconds. A layer that isn't shown stays where it is.
    fn advance(&mut self, looks: &[CloudLook], clock: f64, wrap: f64) {
        if self.frozen {
            return;
        }
        let wrapped = clock < self.clock;
        self.clock = clock;
        for (index, layer) in self.layers.iter_mut().enumerate() {
            if wrapped {
                layer.start = layer.offset(wrap).fract();
            }
            let velocity = looks
                .iter()
                .find(|look| usize::from(look.layer) == index)
                .map_or(Vec2::ZERO, |look| look.velocity);
            if velocity != layer.velocity {
                let start = layer.offset(clock) - velocity.as_dvec2() * clock;
                // The textures repeat, so only the fraction matters.
                *layer = LayerScroll {
                    start: start.fract(),
                    velocity,
                };
            }
        }
    }

    fn layer(&self, layer: u8) -> LayerScroll {
        self.layers
            .get(usize::from(layer))
            .copied()
            // silent-ok: `cloud_looks` never gives a layer past the end
            .unwrap_or_default()
    }
}

/// A drawn cloud layer.
#[derive(Component, Debug)]
struct CloudShape(CloudLook);

/// The cloud model while it loads, and the shapes read from it.
#[derive(Resource, Default)]
enum CloudModel {
    #[default]
    Unloaded,
    Loading(Handle<Gltf>),
    Ready(Vec<LayerShape>),
    /// Something went wrong and we've already logged it, so don't keep trying.
    Unavailable,
}

#[derive(Debug, Clone)]
struct LayerShape {
    layer: u8,
    mesh: Handle<Mesh>,
    transform: Transform,
}

/// The layers a dome was built for. A weather with other layers replaces them.
#[derive(Component)]
struct BuiltClouds(Vec<CloudLook>);

pub struct CloudsPlugin;

impl Plugin for CloudsPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "shaders/clouds.wgsl");
        let scroll = app
            .world()
            .get_resource::<crate::config::EngineConfig>()
            .map_or_else(CloudScroll::default, CloudScroll::from_config);
        app.insert_resource(scroll)
            .add_plugins(MaterialPlugin::<CloudMaterial>::default())
            .init_resource::<CloudModel>()
            .init_resource::<CloudReadiness>()
            .add_systems(
                Update,
                (
                    load_cloud_model,
                    build_cloud_layers,
                    advance_clouds,
                    read_cloud_readiness,
                )
                    .chain(),
            )
            // After the dome, so both draw this frame's image space.
            .add_systems(PostUpdate, drive_clouds.after(crate::sky::SkyApplied));
    }
}

fn load_cloud_model(
    mut model: ResMut<CloudModel>,
    source: Option<Res<SceneGradeSource>>,
    server: Option<Res<AssetServer>>,
    gltfs: Option<Res<Assets<Gltf>>>,
    nodes: Option<Res<Assets<GltfNode>>>,
    gltf_meshes: Option<Res<Assets<GltfMesh>>>,
    meshes: Option<Res<Assets<Mesh>>>,
) {
    let (Some(server), Some(gltfs), Some(nodes), Some(gltf_meshes), Some(meshes)) =
        (server, gltfs, nodes, gltf_meshes, meshes)
    else {
        return;
    };
    match &*model {
        CloudModel::Unloaded => {
            let shows_clouds = source
                .as_ref()
                .and_then(|source| source.weather.as_ref())
                .is_some_and(|weather| !weather.clouds.is_empty());
            if shows_clouds {
                *model = CloudModel::Loading(server.load(CLOUD_MODEL));
            }
        }
        CloudModel::Loading(handle) => match server.recursive_dependency_load_state(handle) {
            RecursiveDependencyLoadState::Loaded => {
                let Some(gltf) = gltfs.get(handle) else {
                    return;
                };
                let next = match layer_shapes(gltf, &nodes, &gltf_meshes, &meshes) {
                    Ok(shapes) => CloudModel::Ready(shapes),
                    Err(reason) => {
                        warn!("clouds: {CLOUD_MODEL}: {reason}; no clouds are drawn");
                        CloudModel::Unavailable
                    }
                };
                *model = next;
            }
            RecursiveDependencyLoadState::Failed(error) => {
                warn!("clouds: {CLOUD_MODEL} did not load ({error}); no clouds are drawn");
                *model = CloudModel::Unavailable;
            }
            _ => {}
        },
        CloudModel::Ready(_) | CloudModel::Unavailable => {}
    }
}

/// What a mesh primitive says about its cloud layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerTag {
    /// No layer number: not a cloud shape, or a pack converted before the number.
    Absent,
    Layer(u8),
    /// A readable number past [`MAX_LAYERS`].
    PastLimit(u64),
}

/// Reads the layer number the converter wrote on a sky shape. No number is fine (it's just not a
/// cloud), but one we can't read is an error.
fn layer_tag(extras: Option<&str>) -> Result<LayerTag, String> {
    let Some(extras) = extras else {
        return Ok(LayerTag::Absent);
    };
    let extras: serde_json::Value =
        serde_json::from_str(extras).map_err(|error| format!("unreadable extras: {error}"))?;
    let Some(value) = extras.pointer("/openSkyrim/skyChildIndex") else {
        return Ok(LayerTag::Absent);
    };
    let number = value
        .as_u64()
        .ok_or_else(|| format!("layer number {value} is not a whole number"))?;
    Ok(match u8::try_from(number) {
        Ok(layer) if layer < MAX_LAYERS => LayerTag::Layer(layer),
        _ => LayerTag::PastLimit(number),
    })
}

/// Orders the nodes so every parent comes before its children. `children[i]` holds the positions of
/// node `i`'s children. Two parents or a cycle that no root reaches is an error, because skipping
/// those nodes would quietly lose their shapes.
fn parents_first(children: &[Vec<usize>]) -> Result<Vec<(usize, Option<usize>)>, &'static str> {
    let mut is_child = vec![false; children.len()];
    for &child in children.iter().flatten() {
        *is_child.get_mut(child).ok_or("a child node is missing")? = true;
    }
    let mut pending: Vec<(usize, Option<usize>)> = (0..children.len())
        .filter(|&node| !is_child[node])
        .map(|root| (root, None))
        .collect();
    let mut visited = vec![false; children.len()];
    let mut order = Vec::with_capacity(children.len());
    while let Some((node, parent)) = pending.pop() {
        if std::mem::replace(&mut visited[node], true) {
            return Err("a node has more than one parent");
        }
        order.push((node, parent));
        pending.extend(children[node].iter().map(|&child| (child, Some(node))));
    }
    if order.len() != children.len() {
        return Err("some nodes form a cycle that no root reaches");
    }
    Ok(order)
}

/// Every cloud shape of the model with its transform under the sky root.
fn layer_shapes(
    gltf: &Gltf,
    nodes: &Assets<GltfNode>,
    gltf_meshes: &Assets<GltfMesh>,
    meshes: &Assets<Mesh>,
) -> Result<Vec<LayerShape>, String> {
    let loaded: Vec<&GltfNode> = gltf
        .nodes
        .iter()
        .map(|node| nodes.get(node).ok_or("a node is missing"))
        .collect::<Result<_, _>>()?;
    let position: HashMap<_, _> = gltf
        .nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id(), index))
        .collect();
    let children: Vec<Vec<usize>> = loaded
        .iter()
        .map(|node| {
            node.children
                .iter()
                // Point an unknown child past the end so `parents_first` rejects it.
                .map(|child| position.get(&child.id()).copied().unwrap_or(loaded.len()))
                .collect()
        })
        .collect();
    let mut transforms = vec![Transform::IDENTITY; loaded.len()];
    let mut shapes = Vec::new();
    for (index, parent) in parents_first(&children)? {
        let node = loaded[index];
        let transform = parent.map_or(node.transform, |parent| transforms[parent] * node.transform);
        transforms[index] = transform;
        let Some(mesh) = node.mesh.as_ref() else {
            continue;
        };
        let mesh = gltf_meshes.get(mesh).ok_or("a mesh is missing")?;
        for primitive in &mesh.primitives {
            let extras = primitive
                .extras
                .as_ref()
                .map(|extras| extras.value.as_str());
            let layer = match layer_tag(extras) {
                Ok(LayerTag::Layer(layer)) => layer,
                Ok(LayerTag::Absent) => continue,
                Ok(LayerTag::PastLimit(number)) => {
                    info!(
                        "clouds: shape {} is layer {number}; Skyrim draws layers 0 to {}",
                        node.name,
                        MAX_LAYERS - 1
                    );
                    continue;
                }
                Err(reason) => {
                    warn!("clouds: shape {}: {reason}; skipped", node.name);
                    continue;
                }
            };
            let drawable = meshes.get(&primitive.mesh).is_some_and(|mesh| {
                mesh.contains_attribute(Mesh::ATTRIBUTE_UV_0)
                    && mesh.contains_attribute(Mesh::ATTRIBUTE_COLOR)
            });
            if !drawable {
                warn!(
                    "clouds: shape {} (layer {layer}) has no texture coordinates or vertex colours; skipped",
                    node.name
                );
                continue;
            }
            shapes.push(LayerShape {
                layer,
                mesh: primitive.mesh.clone(),
                transform,
            });
        }
    }
    if shapes.is_empty() {
        return Err(
            "no shape carries a usable layer number; convert the game data again with this version"
                .to_owned(),
        );
    }
    shapes.sort_by_key(|shape| shape.layer);
    Ok(shapes)
}

fn cloud_texture(server: &AssetServer, path: &str) -> Handle<Image> {
    server
        .load_builder()
        .with_settings(|settings: &mut ImageLoaderSettings| {
            // The shader wants the raw bytes in both profiles, so don't let the GPU decode sRGB.
            settings.is_srgb = false;
            // Retail wraps cloud textures and filters them bilinearly (SPEC-4 section 9.3).
            settings.sampler = ImageSampler::Descriptor(ImageSamplerDescriptor {
                address_mode_u: ImageAddressMode::Repeat,
                address_mode_v: ImageAddressMode::Repeat,
                mag_filter: ImageFilterMode::Linear,
                min_filter: ImageFilterMode::Linear,
                mipmap_filter: ImageFilterMode::Nearest,
                ..default()
            });
        })
        .load(path.to_owned())
}

/// Builds the layers for a new dome and swaps them out when the weather's layers change. They pop
/// straight in, since we don't blend between the two sets yet.
fn build_cloud_layers(
    mut commands: Commands,
    domes: Query<(Entity, Option<&BuiltClouds>), With<SkyDome>>,
    drawn: Query<(Entity, &ChildOf), With<CloudShape>>,
    model: Res<CloudModel>,
    source: Option<Res<SceneGradeSource>>,
    server: Option<Res<AssetServer>>,
    mut materials: ResMut<Assets<CloudMaterial>>,
) {
    let (CloudModel::Ready(shapes), Some(server)) = (&*model, server) else {
        return;
    };
    let weather = source.as_ref().and_then(|source| source.weather.as_ref());
    let looks: &[CloudLook] = weather.map_or(&[], |weather| &weather.clouds);
    for (dome, built) in &domes {
        if built.is_some_and(|built| built.0 == looks) {
            continue;
        }
        for (shape, _) in drawn.iter().filter(|(_, parent)| parent.parent() == dome) {
            commands.entity(shape).despawn();
        }
        commands.entity(dome).insert(BuiltClouds(looks.to_vec()));
        for look in looks {
            let mut drawn = false;
            // Every mesh we've seen has one shape per layer, but draw all the matches anyway so a
            // mod that splits a layer doesn't lose half of it.
            for shape in shapes.iter().filter(|shape| shape.layer == look.layer) {
                drawn = true;
                let material = materials.add(CloudMaterial {
                    cloud: CloudUniform {
                        colour: Vec4::ZERO,
                        params: Vec4::ZERO,
                        retail: Vec4::ZERO,
                    },
                    texture: Some(cloud_texture(&server, &look.texture)),
                    layer: look.layer,
                });
                commands.spawn((
                    Name::new(format!("Cloud layer {}", look.layer)),
                    CloudShape(look.clone()),
                    ChildOf(dome),
                    Mesh3d(shape.mesh.clone()),
                    MeshMaterial3d(material),
                    shape.transform,
                    NotShadowCaster,
                    NoFrustumCulling,
                    RenderLayers::layer(crate::render::CLOUD_LAYER),
                ));
            }
            if !drawn {
                info!(
                    "clouds: the weather shows layer {}, which {CLOUD_MODEL} has no shape for",
                    look.layer
                );
            }
        }
    }
}

fn advance_clouds(
    time: Res<Time>,
    source: Option<Res<SceneGradeSource>>,
    mut scroll: ResMut<CloudScroll>,
) {
    if let Some(weather) = source.as_ref().and_then(|source| source.weather.as_ref()) {
        // Has to be the value Bevy uploads as `globals.time`.
        let clock = f64::from(time.elapsed_secs_wrapped());
        scroll.advance(&weather.clouds, clock, time.wrap_period().as_secs_f64());
    }
}

/// Whether the clouds the weather shows are still loading. An automated shot waits for it.
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CloudReadiness {
    pub pending: bool,
}

impl CloudReadiness {
    /// Whether a capture must still wait for the clouds.
    pub fn is_pending(&self) -> bool {
        self.pending
    }
}

/// Waits for the model and textures to load or fail. A failure is final, so it mustn't hold a shot
/// open forever. Loaded doesn't mean drawn yet, but the shot's quiet window covers those last few
/// frames.
fn read_cloud_readiness(
    domes: Query<Option<&BuiltClouds>, With<SkyDome>>,
    drawn: Query<&MeshMaterial3d<CloudMaterial>, With<CloudShape>>,
    materials: Res<Assets<CloudMaterial>>,
    model: Res<CloudModel>,
    source: Option<Res<SceneGradeSource>>,
    server: Option<Res<AssetServer>>,
    mut readiness: ResMut<CloudReadiness>,
) {
    let weather = source.as_ref().and_then(|source| source.weather.as_ref());
    let looks: &[CloudLook] = weather.map_or(&[], |weather| &weather.clouds);
    let pending = !looks.is_empty()
        && match &*model {
            CloudModel::Unloaded | CloudModel::Loading(_) => true,
            CloudModel::Unavailable => false,
            CloudModel::Ready(_) => {
                domes
                    .iter()
                    .any(|built| built.is_none_or(|built| built.0 != looks))
                    || drawn
                        .iter()
                        .filter_map(|material| materials.get(&material.0)?.texture.as_ref())
                        .any(|texture| {
                            server.as_ref().is_some_and(|server| {
                                matches!(
                                    server.get_load_state(texture.id()),
                                    Some(LoadState::NotLoaded | LoadState::Loading)
                                )
                            })
                        })
            }
        };
    readiness.set_if_neq(CloudReadiness { pending });
}

/// The uniform of one layer at `weights`, with its texture moving as `scroll` says.
fn cloud_uniform(
    look: &CloudLook,
    weights: SlotWeights,
    scroll: LayerScroll,
    brightness: f32,
    retail_sky_scale: Option<f32>,
) -> CloudUniform {
    let (scale, added_light, retail) = match retail_sky_scale {
        Some(sky_scale) => {
            let k = crate::retail_lighting::OUTPUT_SCALE;
            (k * brightness, k * sky_scale, 1.0)
        }
        None => (brightness, 0.0, 0.0),
    };
    CloudUniform {
        colour: look.colour_at(weights),
        params: scroll.start.as_vec2().extend(scale).extend(added_light),
        retail: Vec4::new(retail, scroll.velocity.x, scroll.velocity.y, 0.0),
    }
}

/// Writes each layer's uniform. Distinguishes failed texture loads from pending loads, and clears
/// failed handles so the layer remains transparent and the error is only logged once.
#[expect(
    clippy::too_many_arguments,
    reason = "a Bevy system: each argument is a resource or query it reads"
)]
fn drive_clouds(
    shapes: Query<(&CloudShape, &MeshMaterial3d<CloudMaterial>)>,
    scroll: Res<CloudScroll>,
    game_clock: Option<Res<GameClock>>,
    source: Option<Res<SceneGradeSource>>,
    palette: Option<Res<SkyPalette>>,
    settings: Option<Res<crate::settings::RenderingSettings>>,
    retail: RetailSkyInputs,
    server: Res<AssetServer>,
    mut materials: ResMut<Assets<CloudMaterial>>,
) {
    let (Some(game_clock), Some(palette)) = (game_clock, palette) else {
        return;
    };

    let Some(weather): Option<&WeatherSky> =
        source.as_ref().and_then(|source| source.weather.as_ref())
    else {
        return;
    };

    let weights = weather.slot_weights_at(game_clock.hour);
    let brightness = crate::sky::scaled_palette(&palette, settings.as_deref()).brightness;
    let sky_scale = (retail.look() == FogLook::Retail).then(|| retail.sky_scale());

    for (shape, material) in &shapes {
        let Some(current) = materials.get(&material.0) else {
            continue;
        };

        // Check whether the texture has permanently failed to load.
        let failed = if let Some(handle) = current.texture.as_ref()
            && let Some(LoadState::Failed(error)) = server.get_load_state(handle.id())
        {
            warn!("Cloud texture failed to load: {error}");
            true
        } else {
            false
        };

        let layer = scroll.layer(shape.0.layer);
        let mut cloud = cloud_uniform(&shape.0, weights, layer, brightness, sky_scale);

        if current.texture.is_none() || failed {
            cloud.colour.w = 0.0;
        }

        if (current.cloud != cloud || failed)
            && let Some(mut current) = materials.get_mut(&material.0)
        {
            if failed {
                current.texture = None;
            }

            current.cloud = cloud;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(layer: u8, texture: Option<&str>) -> CloudLayer {
        CloudLayer {
            layer,
            texture: texture.map(str::to_owned),
            speed: [Some(168), Some(114)],
            colors: [
                [layer, 0, 0],
                [layer, 10, 0],
                [layer, 20, 0],
                [layer, 30, 0],
            ]
            .map(Some),
            alphas: [0.5, 1.0, 1.4, 0.0].map(Some),
        }
    }

    fn weather(count: Option<i32>, disabled: u32, clouds: Vec<CloudLayer>) -> Weather {
        Weather {
            clouds,
            disabled_cloud_layers: Some(disabled),
            cloud_layer_count: count,
            ..Default::default()
        }
    }

    #[test]
    fn a_disabled_or_untextured_layer_is_not_shown() {
        let clouds = vec![
            layer(0, Some("Sky\\A.dds")),
            layer(1, None),
            layer(2, Some("Sky\\C.dds")),
            layer(3, Some("..\\escape.dds")),
        ];
        let (looks, refused) = cloud_looks(&weather(Some(29), 0b100, clouds));
        assert_eq!(looks.len(), 1);
        assert_eq!(looks[0].layer, 0);
        assert_eq!(looks[0].texture, "textures/sky/a.ktx2");
        assert_eq!(refused, [3]);
    }

    #[test]
    fn a_layer_past_the_count_takes_the_values_of_layer_zero() {
        let clouds = vec![
            layer(0, None),
            layer(3, Some("a.dds")),
            layer(4, Some("b.dds")),
        ];
        let (looks, _) = cloud_looks(&weather(Some(4), 0, clouds));
        assert_eq!(looks[0].colours[1], [3, 10, 0]);
        assert_eq!(
            looks[1].colours[1],
            [0, 10, 0],
            "layer 4 of 4 reads layer 0"
        );
        assert!(
            looks[1].texture.ends_with("b.ktx2"),
            "its texture stays its own"
        );
    }

    #[test]
    fn a_weather_without_layers_takes_the_compiled_fallback() {
        let (looks, _) = cloud_looks(&weather(Some(0), 0, vec![layer(0, Some("a.dds"))]));
        assert_eq!(looks[0].colours, FALLBACK_COLOURS);
        assert_eq!(looks[0].alphas, [1.0; 4]);
        assert_eq!(looks[0].velocity, SCROLL_RATE * Vec2::splat(speed(0x33)));
    }

    #[test]
    fn the_alpha_is_mixed_by_time_of_day_and_not_limited() {
        let (looks, _) = cloud_looks(&weather(Some(29), 0, vec![layer(0, Some("a.dds"))]));
        assert_eq!(looks[0].colour_at([0.0, 0.0, 1.0, 0.0]).w, 1.4);
        assert!((looks[0].colour_at([0.0, 0.5, 0.5, 0.0]).w - 1.2).abs() < 1.0e-6);
    }

    /// Two layers of the clear-noon capture: the offsets of layer 0 (bytes 168, 114) and layer 3
    /// (172, 127) come from one elapsed time. That time is worked out from layer 0, so this checks
    /// the directions and ratios, but not [`SCROLL_RATE`] or that retail counts in seconds.
    #[test]
    fn scroll_offsets_match_the_retail_capture() {
        assert_eq!(speed(127), 0.0);
        let seconds = 0.045_69 / (SCROLL_RATE * speed(168));
        assert!((SCROLL_RATE * speed(114) * seconds + 0.014_49).abs() < 2.0e-5);
        assert!((SCROLL_RATE * speed(172) * seconds - 0.050_15).abs() < 2.0e-5);
    }

    #[test]
    fn the_retail_uniform_is_the_captured_noon_pixel() {
        let (looks, _) = cloud_looks(&weather(Some(29), 0, vec![layer(0, Some("a.dds"))]));
        let uniform = cloud_uniform(
            &looks[0],
            [0.0, 1.0, 0.0, 0.0],
            LayerScroll::default(),
            1.0,
            Some(0.05),
        );
        // Retail binds k = 0.83333 and k x SkyScale = 0.04167 for `SkyrimClear` at noon.
        assert!((uniform.params.z - 0.833_33).abs() < 1.0e-5);
        assert!((uniform.params.w - 0.041_67).abs() < 1.0e-5);
    }

    /// The dome adds `k x SkyScale` whatever the player's brightness is, so the clouds must too: at
    /// brightness 0 they would turn black over a dome that still has light.
    #[test]
    fn the_players_brightness_scales_the_colour_and_not_the_added_light() {
        let (looks, _) = cloud_looks(&weather(Some(29), 0, vec![layer(0, Some("a.dds"))]));
        for brightness in [0.0, 0.5, 2.0] {
            let uniform = cloud_uniform(
                &looks[0],
                [0.0, 1.0, 0.0, 0.0],
                LayerScroll::default(),
                brightness,
                Some(0.05),
            );
            assert!((uniform.params.w - 0.041_67).abs() < 1.0e-5, "{brightness}");
            assert!((uniform.params.z - 0.833_33 * brightness).abs() < 1.0e-4);
        }
    }

    /// The scene picks its image space in `PostUpdate`. The clouds must read it after the dome does,
    /// or they draw one frame of the old scene's light over the new dome.
    #[test]
    fn the_clouds_use_the_image_space_of_the_same_frame_as_the_dome() {
        use crate::{retail_hdr::RetailImageSpace, sky::SkyPlugin, visual_profile::VisualProfile};
        #[derive(Resource)]
        struct Selected(f32);
        let mut app = cloud_app(vec![shape(0)], vec![layer(0, Some("a.dds"))]);
        app.add_plugins((
            bevy::mesh::MeshPlugin,
            TransformPlugin,
            bevy::camera::visibility::VisibilityPlugin,
            SkyPlugin,
        ))
        .insert_resource(VisualProfile::Skyrim)
        .insert_resource(GameClock {
            hour: 12.0,
            timescale: 0.0,
        })
        .init_resource::<RetailImageSpace>()
        .init_resource::<CloudScroll>()
        .insert_resource(Selected(0.05))
        .add_systems(
            PostUpdate,
            (
                (|selected: Res<Selected>, mut scene: ResMut<RetailImageSpace>| {
                    scene.block.sky_scale = selected.0;
                })
                .before(crate::sky::SkyApplied),
                drive_clouds.after(crate::sky::SkyApplied),
            ),
        );
        let camera = app.world_mut().spawn_empty().id();
        app.world_mut().spawn(SkyDome { camera });
        let added_light = |app: &mut App| {
            let material = app
                .world_mut()
                .query::<&MeshMaterial3d<CloudMaterial>>()
                .single(app.world())
                .unwrap()
                .0
                .clone();
            let materials = app.world().resource::<Assets<CloudMaterial>>();
            materials.get(&material).unwrap().cloud.params.w
        };
        app.update();
        for sky_scale in [0.05, 0.25] {
            app.insert_resource(Selected(sky_scale));
            app.update();
            let expected = crate::retail_lighting::OUTPUT_SCALE * sky_scale;
            assert!(
                (added_light(&mut app) - expected).abs() < 1.0e-6,
                "{sky_scale}"
            );
        }
    }

    /// One texture is missing and one never finishes loading here: only the failed one is dropped.
    #[test]
    fn a_failed_texture_hides_its_layer_and_leaves_the_others() {
        let mut app = cloud_app(
            vec![shape(0), shape(1)],
            vec![layer(0, Some("absent.dds")), layer(1, Some("b.dds"))],
        );
        app.insert_resource(SkyPalette::default())
            .insert_resource(GameClock {
                hour: 12.0,
                timescale: 0.0,
            })
            .init_resource::<CloudScroll>()
            .add_systems(PostUpdate, drive_clouds);
        let camera = app.world_mut().spawn_empty().id();
        app.world_mut().spawn(SkyDome { camera });
        app.world_mut().run_schedule(Update);
        // A handle the server does not load has no load state, like an image still on its way.
        let pending = app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .reserve_handle();
        let materials: Vec<_> = app
            .world_mut()
            .query::<(&CloudShape, &MeshMaterial3d<CloudMaterial>)>()
            .iter(app.world())
            .map(|(shape, material)| (shape.0.layer, material.0.clone()))
            .collect();
        let of = |wanted: u8| {
            materials
                .iter()
                .find(|(layer, _)| *layer == wanted)
                .map(|(_, material)| material.clone())
                .unwrap()
        };
        let (missing, waiting) = (of(0), of(1));
        app.world_mut()
            .resource_mut::<Assets<CloudMaterial>>()
            .get_mut(&waiting)
            .unwrap()
            .texture = Some(pending.clone());

        let read = |app: &App, material: &Handle<CloudMaterial>| {
            let materials = app.world().resource::<Assets<CloudMaterial>>();
            let material = materials.get(material).unwrap();
            (material.texture.clone(), material.cloud.colour.w)
        };
        for _ in 0..2_000 {
            app.update();
            if read(&app, &missing).0.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(read(&app, &missing), (None, 0.0));
        assert_eq!(read(&app, &waiting), (Some(pending), 1.0));
    }

    fn readiness(app: &mut App) -> bool {
        app.world_mut()
            .run_system_cached(read_cloud_readiness)
            .unwrap();
        app.world().resource::<CloudReadiness>().pending
    }

    #[test]
    fn a_shot_waits_for_the_model_the_layers_and_the_textures() {
        let mut app = cloud_app(vec![shape(0)], vec![layer(0, Some("absent.dds"))]);
        app.init_resource::<CloudReadiness>();
        let camera = app.world_mut().spawn_empty().id();
        app.world_mut().spawn(SkyDome { camera });

        app.insert_resource(CloudModel::Loading(Handle::default()));
        assert!(readiness(&mut app), "the model is loading");
        app.insert_resource(CloudModel::Unavailable);
        assert!(!readiness(&mut app), "a failed model is final");
        app.insert_resource(CloudModel::Ready(vec![shape(0)]));
        assert!(readiness(&mut app), "the dome has no layers yet");

        app.update();
        // The file does not exist, so the texture ends as a failure, which is final too.
        for _ in 0..2_000 {
            if !readiness(&mut app) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
            app.update();
        }
        assert!(!readiness(&mut app), "a failed texture is final");

        app.insert_resource(source_with(Vec::new()));
        app.insert_resource(CloudModel::Unloaded);
        assert!(
            !readiness(&mut app),
            "a weather without clouds waits for nothing"
        );
    }

    /// Transparent draws sort by distance plus bias. A cloud vertex mean lies within the mesh
    /// radius of the camera, so each layer must stay clear of its neighbours by more than that.
    #[test]
    fn layers_sort_in_order_between_the_dome_and_the_scene() {
        let mut previous = DOME_SORT_BIAS + crate::sky::DOME_RADIUS;
        for layer in 0..MAX_LAYERS {
            let bias = layer_sort_bias(layer);
            assert!(bias - 10_000.0 > previous, "layer {layer}");
            previous = bias + 10_000.0;
        }
        assert!(
            previous < -1.0e6,
            "a scene draw at 1,000,000 units still sorts after"
        );
    }

    /// Absent, unreadable and out of range are three different things to report.
    #[test]
    fn a_layer_tag_tells_absent_from_invalid() {
        let tag = |value: &str| {
            layer_tag(Some(&format!(
                r#"{{"openSkyrim":{{"skyChildIndex":{value}}}}}"#
            )))
        };
        assert_eq!(tag("28"), Ok(LayerTag::Layer(28)));
        assert_eq!(tag("32"), Ok(LayerTag::PastLimit(32)));
        assert_eq!(tag("70000"), Ok(LayerTag::PastLimit(70_000)));
        for invalid in ["-1", "1.5", "\"3\"", "null"] {
            assert!(tag(invalid).is_err(), "{invalid}");
        }
        assert_eq!(layer_tag(None), Ok(LayerTag::Absent));
        assert_eq!(layer_tag(Some("{}")), Ok(LayerTag::Absent));
        assert!(layer_tag(Some("not json")).is_err());
    }

    /// A model whose root is moved and doubled in size, with one child per entry of `shapes`: its
    /// extras and whether its mesh has vertex colours.
    fn read_shapes(shapes: &[(Option<&str>, bool)]) -> Result<Vec<LayerShape>, String> {
        use bevy::{
            asset::RenderAssetUsages,
            gltf::{GltfExtras, GltfPrimitive},
            mesh::PrimitiveTopology,
        };
        let mut nodes = Assets::<GltfNode>::default();
        let mut gltf_meshes = Assets::<GltfMesh>::default();
        let mut meshes = Assets::<Mesh>::default();
        let mut children = Vec::new();
        for (index, &(extras, coloured)) in shapes.iter().enumerate() {
            let mut mesh = Mesh::new(
                PrimitiveTopology::TriangleList,
                RenderAssetUsages::default(),
            )
            .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, vec![[0.0; 3]; 3])
            .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, vec![[0.0; 2]; 3]);
            if coloured {
                mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, vec![[1.0; 4]; 3]);
            }
            let mesh = gltf_meshes.add(GltfMesh {
                index,
                name: format!("shape {index}"),
                primitives: vec![GltfPrimitive {
                    index: 0,
                    parent_mesh_index: index,
                    name: String::new(),
                    mesh: meshes.add(mesh),
                    material: None,
                    extras: extras.map(|value| GltfExtras {
                        value: value.to_owned(),
                    }),
                    material_extras: None,
                }],
                extras: None,
            });
            children.push(nodes.add(node(
                index,
                Vec::new(),
                Some(mesh),
                Transform::from_xyz(1.0, 0.0, 0.0),
            )));
        }
        let root = Transform::from_xyz(0.0, 5.0, 0.0).with_scale(Vec3::splat(2.0));
        let root = nodes.add(node(shapes.len(), children.clone(), None, root));
        // The root goes last, so its transform only counts if parents really are read first.
        children.push(root);
        let gltf = Gltf {
            scenes: Vec::new(),
            named_scenes: Default::default(),
            meshes: Vec::new(),
            named_meshes: Default::default(),
            materials: Vec::new(),
            named_materials: Default::default(),
            nodes: children,
            named_nodes: Default::default(),
            skins: Vec::new(),
            named_skins: Default::default(),
            default_scene: None,
            animations: Vec::new(),
            named_animations: Default::default(),
            source: None,
        };
        layer_shapes(&gltf, &nodes, &gltf_meshes, &meshes)
    }

    fn node(
        index: usize,
        children: Vec<Handle<GltfNode>>,
        mesh: Option<Handle<GltfMesh>>,
        transform: Transform,
    ) -> GltfNode {
        GltfNode {
            index,
            name: format!("node {index}"),
            children,
            mesh,
            skin: None,
            transform,
            is_animation_root: false,
            extras: None,
        }
    }

    #[test]
    fn the_model_gives_its_numbered_shapes_in_layer_order() {
        let shapes = read_shapes(&[
            (Some(r#"{"openSkyrim":{"skyChildIndex":7}}"#), true),
            (Some(r#"{"openSkyrim":{"skyChildIndex":2}}"#), true),
            (None, true),
            (Some(r#"{"openSkyrim":{"skyChildIndex":32}}"#), true),
            (Some(r#"{"openSkyrim":{"skyChildIndex":"3"}}"#), true),
            (Some(r#"{"openSkyrim":{"skyChildIndex":4}}"#), false),
        ])
        .unwrap();
        let layers: Vec<_> = shapes.iter().map(|shape| shape.layer).collect();
        assert_eq!(layers, [2, 7], "every other shape is skipped by itself");
        for shape in &shapes {
            assert_eq!(shape.transform.translation, Vec3::new(2.0, 5.0, 0.0));
            assert_eq!(shape.transform.scale, Vec3::splat(2.0));
        }
        assert_ne!(shapes[0].mesh, shapes[1].mesh);
    }

    /// That's what a pack from before the layer numbers looks like.
    #[test]
    fn a_model_without_layer_numbers_is_an_error() {
        let error = read_shapes(&[(None, true), (Some("{}"), true)]).unwrap_err();
        assert!(error.contains("convert the game data again"), "{error}");
    }

    #[test]
    fn a_node_order_puts_parents_first_and_refuses_what_it_cannot_reach() {
        // Node 2 is the root of 0 and 1; node 3 is a root of its own.
        let order = parents_first(&[vec![], vec![], vec![0, 1], vec![]]).unwrap();
        assert_eq!(order.len(), 4);
        let at = |node| order.iter().position(|(other, _)| *other == node).unwrap();
        assert!(at(2) < at(0) && at(2) < at(1));
        assert!(order.contains(&(0, Some(2))) && order.contains(&(3, None)));

        let cycle = [vec![], vec![2], vec![1]];
        assert!(parents_first(&cycle).is_err(), "1 and 2 hold each other");
        assert!(
            parents_first(&[vec![2], vec![2], vec![]]).is_err(),
            "two parents"
        );
        assert!(parents_first(&[vec![7]]).is_err(), "a missing child");
        assert!(parents_first(&[vec![0]]).is_err(), "its own child");
    }

    #[test]
    fn a_layer_that_changes_speed_goes_on_from_where_it_is() {
        let look = |x: u8| {
            let mut cloud = layer(0, Some("a.dds"));
            cloud.speed = [Some(x), Some(127)];
            cloud_looks(&weather(Some(29), 0, vec![cloud])).0
        };
        // Clouds repeat, so 0.99 and -0.01 are the same place.
        let at = |scroll: &CloudScroll, clock: f64, x: f64| {
            let gap = scroll.layer(0).offset(clock).x - x;
            assert!((gap - gap.round()).abs() < 1.0e-6, "{gap} at {clock}");
        };
        let mut scroll = CloudScroll::default();
        scroll.advance(&look(254), 100.0, 1000.0);
        at(&scroll, 100.0, 0.0);
        at(&scroll, 110.0, 0.1);
        scroll.advance(&look(0), 110.0, 1000.0);
        at(&scroll, 110.0, 0.1);
        at(&scroll, 114.0, 0.06);
        scroll.advance(&[], 114.0, 1000.0);
        at(&scroll, 200.0, 0.06);
    }

    #[test]
    fn the_clouds_do_not_jump_when_the_shader_clock_wraps() {
        let looks = cloud_looks(&weather(Some(29), 0, vec![layer(0, Some("a.dds"))])).0;
        let mut scroll = CloudScroll::default();
        scroll.advance(&looks, 0.0, 1000.0);
        scroll.advance(&looks, 999.0, 1000.0);
        let before = scroll.layer(0).offset(1003.0);
        scroll.advance(&looks, 3.0, 1000.0);
        let gap = scroll.layer(0).offset(3.0) - before;
        assert!((gap - gap.round()).abs().max_element() < 1.0e-6, "{gap}");
    }

    /// The point of scrolling in the shader: nothing for Bevy to prepare again.
    #[test]
    fn a_scrolling_layer_keeps_the_same_uniform() {
        let looks = cloud_looks(&weather(Some(29), 0, vec![layer(0, Some("a.dds"))])).0;
        let mut scroll = CloudScroll::default();
        scroll.advance(&looks, 5.0, 1000.0);
        let first = scroll.layer(0);
        assert_ne!(first.velocity, Vec2::ZERO);
        scroll.advance(&looks, 5.1, 1000.0);
        assert_eq!(scroll.layer(0), first);
    }

    #[test]
    fn a_capture_keeps_the_clouds_still() {
        let looks = cloud_looks(&weather(Some(29), 0, vec![layer(0, Some("a.dds"))])).0;
        let mut scroll = CloudScroll {
            frozen: true,
            ..default()
        };
        scroll.advance(&looks, 5.0, 1000.0);
        assert_eq!(scroll.layer(0), LayerScroll::default());
    }

    fn cloud_app(shapes: Vec<LayerShape>, clouds: Vec<CloudLayer>) -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Image>()
            .init_asset::<CloudMaterial>()
            .insert_resource(CloudModel::Ready(shapes))
            .insert_resource(source_with(clouds))
            .add_systems(Update, build_cloud_layers);
        app
    }

    fn source_with(clouds: Vec<CloudLayer>) -> SceneGradeSource {
        let mut source = SceneGradeSource::default();
        source.weather = Some(WeatherSky::for_cloud_tests(
            cloud_looks(&weather(Some(29), 0, clouds)).0,
        ));
        source
    }

    fn shape(layer: u8) -> LayerShape {
        LayerShape {
            layer,
            mesh: Handle::default(),
            transform: Transform::IDENTITY,
        }
    }

    /// The drawn layers of every dome, with their dome.
    fn drawn(app: &mut App) -> Vec<(Entity, u8)> {
        let mut drawn: Vec<_> = app
            .world_mut()
            .query::<(&ChildOf, &CloudShape)>()
            .iter(app.world())
            .map(|(parent, shape)| (parent.parent(), shape.0.layer))
            .collect();
        drawn.sort();
        drawn
    }

    #[test]
    fn a_weather_change_replaces_the_layers_of_a_built_dome() {
        let clouds = |first: &str| vec![layer(0, Some(first)), layer(1, Some("b.dds"))];
        let mut app = cloud_app(vec![shape(0), shape(1), shape(2)], clouds("a.dds"));
        let camera = app.world_mut().spawn_empty().id();
        let dome = app.world_mut().spawn(SkyDome { camera }).id();
        app.update();
        assert_eq!(drawn(&mut app), [(dome, 0), (dome, 1)]);
        app.update();
        assert_eq!(
            drawn(&mut app).len(),
            2,
            "the same weather builds nothing new"
        );

        app.insert_resource(source_with(vec![
            layer(0, Some("changed.dds")),
            layer(2, Some("c.dds")),
        ]));
        app.update();
        assert_eq!(drawn(&mut app), [(dome, 0), (dome, 2)]);
        let textures: Vec<_> = app
            .world_mut()
            .query::<&CloudShape>()
            .iter(app.world())
            .map(|shape| shape.0.texture.clone())
            .collect();
        assert!(textures.contains(&"textures/changed.ktx2".to_owned()));
    }

    /// The reflection camera would draw them in the wrong place.
    #[test]
    fn the_player_sees_the_clouds_and_the_water_reflection_does_not() {
        use crate::render::{MAIN_VIEW_LAYERS, REFLECTION_VIEW_LAYERS};
        let mut app = cloud_app(vec![shape(0)], vec![layer(0, Some("a.dds"))]);
        let camera = app.world_mut().spawn_empty().id();
        app.world_mut().spawn(SkyDome { camera });
        app.update();
        let layers = app
            .world_mut()
            .query_filtered::<&RenderLayers, With<CloudShape>>()
            .single(app.world())
            .unwrap();
        assert!(layers.intersects(&RenderLayers::from_layers(MAIN_VIEW_LAYERS)));
        assert!(!layers.intersects(&RenderLayers::from_layers(REFLECTION_VIEW_LAYERS)));
    }

    #[test]
    fn a_layer_split_into_two_shapes_draws_both() {
        let mut app = cloud_app(
            vec![shape(0), shape(0)],
            vec![layer(0, Some("a.dds")), layer(5, Some("b.dds"))],
        );
        let camera = app.world_mut().spawn_empty().id();
        let dome = app.world_mut().spawn(SkyDome { camera }).id();
        app.update();
        assert_eq!(
            drawn(&mut app),
            [(dome, 0), (dome, 0)],
            "layer 5 has no shape"
        );
    }
}
