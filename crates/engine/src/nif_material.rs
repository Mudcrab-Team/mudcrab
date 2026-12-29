//! Native construction of converted NIF materials using Bevy's glTF extension hooks.
use crate::{
    nif_depth::{NifDepthExtension, NifDepthMaterial, NifDepthState, depth_material},
    skin_material::{
        FacegenMaps, SkinTintSurface, SkyrimSkinDepthMaterial, SkyrimSkinImages,
        SkyrimSkinMaterial, facegen_texture_indices, gltf_sampler, hair_material, is_skin_tint,
        load_linear_twin, nif_hair_tint, skin_material, specular_color_texture_index,
    },
    texture_fallback::{FallbackKind, record},
};
use ::gltf::material::AlphaMode as GltfAlphaMode;
use bevy::{
    asset::{AssetPath, LoadContext, embedded_asset},
    gltf::{
        DefaultGltfImageSampler, GltfAssetLabel, GltfLoaderSettings, GltfMaterial,
        extensions::{ErasedGltfExtensionHandler, GltfExtensionHandler, GltfExtensionHandlers},
        gltf,
    },
    image::{ImageLoaderSettings, ImageSampler, ImageSamplerDescriptor},
    light::NotShadowCaster,
    pbr::{ExtendedMaterial, MaterialExtension},
    prelude::*,
    render::render_resource::{AsBindGroup, ShaderType},
    shader::{ShaderRef, load_shader_library},
};
use shared::material_values::{MATERIAL_VALUES_FILE, MaterialValuesFile};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    convert::Infallible,
    path::Path,
    sync::{Arc, Mutex},
};

/// The retail inputs of a lighting material under `skyrim`.
mod retail;
mod retail_environment;
pub(crate) mod technique;
pub(crate) use retail::{EMPTY_BASE_TEXEL, EMPTY_HEIGHT_TEXEL, texel_image};
use technique::{Technique, technique};

/// Register after `DefaultPlugins`; applies converter-tagged native material semantics.
pub struct NifMaterialPlugin;

impl Plugin for NifMaterialPlugin {
    fn build(&self, app: &mut App) {
        // `EffectPaletteMaterialPlugin` must run first when both plugins are present:
        // Bevy 0.19's MaterialPlugin::build calls init_asset unconditionally.
        // Keep this plugin's registrations conditional so it can also support headless
        // NIF loading without replacing stores initialized by the rendering plugin.
        app.init_resource::<MissingNifAlphaData>();
        init_asset_if_missing::<EffectPaletteImage>(app);
        init_asset_if_missing::<EffectPaletteMaterial>(app);
        init_asset_if_missing::<EffectPaletteDepthMaterial>(app);
        if !app.is_plugin_added::<MaterialPlugin<NifDepthMaterial>>() {
            app.add_plugins(MaterialPlugin::<NifDepthMaterial>::default());
        }
        crate::skin_material::build(app);
        app.register_type::<NifSourceMaterial>()
            .register_type::<crate::object_materials::ObjectGeometryIndex>()
            .register_type::<NifNativeMaterialSource>()
            .register_type::<EffectPaletteDepthSource>()
            .register_type::<ExternalEmittance>()
            .register_type::<SkinTintSurface>();
    }

    fn finish(&self, app: &mut App) {
        // GltfPlugin creates this resource in its own `finish`. Capture its shared descriptor
        // only after that lifecycle hook has run so native linear twins inherit the configured
        // defaults instead of silently falling back to Bevy's linear sampler.
        let default_sampler = app
            .world()
            .get_resource::<DefaultGltfImageSampler>()
            .map(DefaultGltfImageSampler::get_internal);
        let profile = app
            .world()
            .get_resource::<crate::visual_profile::VisualProfile>()
            .copied()
            .unwrap_or_default();
        let missing_alpha = app.world().resource::<MissingNifAlphaData>().clone();
        let raw_colour_texels = !profile.decodes_colour_srgb();
        let material_values = app
            .world()
            .get_resource::<crate::config::EngineConfig>()
            .filter(|_| raw_colour_texels)
            .and_then(|config| load_material_values(&config.assets_dir));
        if raw_colour_texels {
            retail_environment::build(app);
        }
        app.world_mut()
            .resource_mut::<GltfExtensionHandlers>()
            .0
            .write_blocking()
            .push(Box::new(NativeMaterialHandler {
                default_sampler,
                missing_alpha,
                raw_colour_texels,
                material_values,
                ..default()
            }));
    }
}

fn init_asset_if_missing<A: Asset>(app: &mut App) {
    if !app.world().contains_resource::<Assets<A>>() {
        app.init_asset::<A>();
    }
}

/// Registers the effect palette material and its shader. Add before [`NifMaterialPlugin`]
/// when both are used: Bevy 0.19's `MaterialPlugin` replaces an existing asset store.
/// Separate from [`NifMaterialPlugin`] so headless material-handler tests need no renderer.
pub struct EffectPaletteMaterialPlugin;

impl Plugin for EffectPaletteMaterialPlugin {
    fn build(&self, app: &mut App) {
        load_shader_library!(app, "shaders/effect_palette_functions.wgsl");
        embedded_asset!(app, "shaders/effect_palette.wgsl");
        embedded_asset!(app, "shaders/effect_palette_prepass.wgsl");
        init_asset_if_missing::<EffectPaletteImage>(app);
        if !app.is_plugin_added::<MaterialPlugin<EffectPaletteMaterial>>() {
            app.add_plugins(MaterialPlugin::<EffectPaletteMaterial>::default());
        }
        if !app.is_plugin_added::<MaterialPlugin<EffectPaletteDepthMaterial>>() {
            app.add_plugins(MaterialPlugin::<EffectPaletteDepthMaterial>::default());
        }
    }
}

/// A converted effect surface coloured through its greyscale palette.
pub type EffectPaletteMaterial = ExtendedMaterial<StandardMaterial, EffectPalette>;

/// An effect palette surface that also has an authored depth override: the depth extension
/// wraps the palette material and keeps its shaders, as [`NifDepthMaterial`] does for standard
/// surfaces.
pub type EffectPaletteDepthMaterial = ExtendedMaterial<EffectPaletteMaterial, NifDepthExtension>;

/// The palette material an [`EffectPaletteDepthMaterial`] wraps, kept for scene validation and
/// readiness checks, which only know the palette material.
#[derive(Component, Clone, Reflect)]
#[reflect(Component)]
pub(crate) struct EffectPaletteDepthSource(pub Handle<EffectPaletteMaterial>);

/// The palette half of an [`EffectPaletteMaterial`]; the standard half carries the source
/// texture, base colour, UV transform and blending as for every other converted material.
#[derive(Asset, AsBindGroup, Reflect, Debug, Clone)]
#[bind_group_data(EffectPaletteKey)]
pub struct EffectPalette {
    #[uniform(100)]
    settings: EffectPaletteSettings,
    #[texture(101)]
    #[sampler(102)]
    #[dependency]
    palette: Option<Handle<Image>>,
    /// The source texture (the palette index) holds authored bytes rather than an sRGB-decoded
    /// colour, so the shader must not encode it again before indexing the palette.
    raw_colour_texels: bool,
    // Keep the labeled dependency alive while this material is alive. The loader
    // scope records the edge; ExtendedMaterial does not visit its fields.
    #[dependency]
    image_holder: Option<Handle<EffectPaletteImage>>,
}

/// The part of an [`EffectPalette`] its pipelines specialise on.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
pub struct EffectPaletteKey {
    raw_colour_texels: bool,
}

impl From<&EffectPalette> for EffectPaletteKey {
    fn from(extension: &EffectPalette) -> Self {
        Self {
            raw_colour_texels: extension.raw_colour_texels,
        }
    }
}

#[derive(ShaderType, Reflect, Debug, Clone, Copy, PartialEq)]
struct EffectPaletteSettings {
    /// x = 1 when the palette gives the colour, y = 1 when it gives the alpha,
    /// z = the shader's base colour scale. w unused.
    lookup: Vec4,
}

impl EffectPalette {
    /// `color` and `alpha` say which channels the palette supplies; `scale` is the shader's base
    /// colour scale.
    pub fn new(
        palette: Handle<Image>,
        color: bool,
        alpha: bool,
        scale: f32,
        raw_colour_texels: bool,
    ) -> Self {
        Self {
            settings: EffectPaletteSettings {
                lookup: Vec4::new(
                    f32::from(u8::from(color)),
                    f32::from(u8::from(alpha)),
                    scale,
                    0.0,
                ),
            },
            palette: Some(palette),
            raw_colour_texels,
            image_holder: None,
        }
    }

    pub fn palette(&self) -> Option<&Handle<Image>> {
        self.palette.as_ref()
    }

    /// Checks the palette texture against a flat 2D filterable float binding. On mismatch, logs
    /// once, unbinds the palette, and turns off the palette lookup flags so the shader falls back
    /// to the unpaletted source colour and alpha.
    pub(crate) fn sanitize_palette(&mut self, images: &Assets<Image>, model: &str) -> bool {
        let ok = crate::texture_binding::sanitize_slot(
            &mut self.palette,
            images,
            model,
            "effect.palette",
            crate::texture_binding::TextureSlotExpectation::FLAT_2D_FLOAT,
        );
        if !ok {
            self.settings.lookup.x = 0.0;
            self.settings.lookup.y = 0.0;
        }
        ok
    }

    #[cfg(test)]
    pub(crate) fn lookup_flags(&self) -> (f32, f32) {
        (self.settings.lookup.x, self.settings.lookup.y)
    }
}

impl MaterialExtension for EffectPalette {
    fn fragment_shader() -> ShaderRef {
        "embedded://engine/shaders/effect_palette.wgsl".into()
    }

    fn prepass_fragment_shader() -> ShaderRef {
        "embedded://engine/shaders/effect_palette_prepass.wgsl".into()
    }

    fn specialize(
        _pipeline: &bevy::pbr::MaterialExtensionPipeline,
        descriptor: &mut bevy::render::render_resource::RenderPipelineDescriptor,
        _layout: &bevy::render::mesh::MeshVertexBufferLayoutRef,
        key: bevy::pbr::MaterialExtensionKey<Self>,
    ) -> Result<(), bevy::render::render_resource::SpecializedMeshPipelineError> {
        if key.bind_group_data.raw_colour_texels {
            crate::raw_texel::specialize_raw_colour_texels(descriptor);
        }
        Ok(())
    }
}

/// An effect palette's image, held under a label of its own. `ExtendedMaterial` reports none of
/// its fields' handles to the asset system, so the palette material depends on this holder
/// instead: a scene then counts as loaded only once its palettes are.
#[derive(Asset, TypePath)]
struct EffectPaletteImage {
    #[dependency]
    image: Handle<Image>,
}

/// `BSEffectShaderProperty` flags 1 bits 4 and 5 (`Greyscale_To_PaletteColor` and
/// `Greyscale_To_PaletteAlpha`). The same bits mean other things on lighting shaders.
const EFFECT_PALETTE_COLOR: u64 = 1 << 4;
const EFFECT_PALETTE_ALPHA: u64 = 1 << 5;

/// What an effect material reads from its palette: the glTF texture index of the palette and
/// which channels it supplies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PaletteLookup {
    texture: usize,
    color: bool,
    alpha: bool,
}

/// The glTF texture indices of every `"semantic": "greyscale"` slot in
/// `OPEN_SKYRIM_material.textureSlots`.
fn greyscale_texture_indices<'a>(
    material: &'a gltf::Material<'_>,
) -> impl Iterator<Item = usize> + 'a {
    material
        .extensions()
        .and_then(|extensions| extensions.get("OPEN_SKYRIM_material"))
        .and_then(|extension| extension.get("textureSlots"))
        .and_then(|slots| slots.as_array())
        .into_iter()
        .flatten()
        .filter(|slot| slot.get("semantic").and_then(|value| value.as_str()) == Some("greyscale"))
        .filter_map(|slot| {
            let Ok(index) = usize::try_from(slot.get("texture")?.as_u64()?) else {
                return None;
            };
            Some(index)
        })
}

fn percent_decode(input: &str) -> Option<Cow<'_, str>> {
    if !input.contains('%') {
        return Some(Cow::Borrowed(input));
    }
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = bytes.get(index + 1..index + 3)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            output.push(value);
            index += 3;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    let Ok(decoded) = String::from_utf8(output) else {
        return None;
    };
    Some(Cow::Owned(decoded))
}

/// The palette lookup of a converted effect material, if its flags enable one and the converter
/// published the palette as the `greyscale` slot of `OPEN_SKYRIM_material`.
fn palette_lookup(material: &gltf::Material<'_>) -> Option<PaletteLookup> {
    let extension = material.extensions()?.get("OPEN_SKYRIM_material")?;
    if extension.get("shaderFamily")?.as_str()? != "effect" {
        return None;
    }
    let flags = extension.get("shaderFlags1")?.as_u64()?;
    let color = flags & EFFECT_PALETTE_COLOR != 0;
    let alpha = flags & EFFECT_PALETTE_ALPHA != 0;
    if !color && !alpha {
        return None;
    }
    let texture = greyscale_texture_indices(material).next()?;
    Some(PaletteLookup {
        texture,
        color,
        alpha,
    })
}

/// The effect shader's base colour scale. The converter publishes it as emission:
/// `emissiveFactor × emissiveStrength` is the base colour times the scale, so dividing by the
/// base colour's brightest channel recovers it. A black base colour publishes no emission, and
/// the scale then cannot be recovered; 1 stands in.
fn base_color_scale(material: &StandardMaterial) -> f32 {
    let base = material.base_color.to_linear();
    let peak = base.red.max(base.green).max(base.blue);
    let emissive = material.emissive;
    let scale = emissive.red.max(emissive.green).max(emissive.blue) / peak;
    if peak > 0.0 && scale.is_finite() {
        scale
    } else {
        1.0
    }
}

fn effect_palette_material(
    lookup: PaletteLookup,
    base: StandardMaterial,
    palette: Handle<Image>,
    raw_colour_texels: bool,
) -> EffectPaletteMaterial {
    let scale = base_color_scale(&base);
    EffectPaletteMaterial {
        base,
        extension: EffectPalette::new(
            palette,
            lookup.color,
            lookup.alpha,
            scale,
            raw_colour_texels,
        ),
    }
}

/// Retags a still-sRGB palette texture on `material` to its raw-texel UNORM twin, returning
/// whether it changed.
pub fn retag_effect_palette_to_raw_texels(
    material: &EffectPaletteMaterial,
    images: &mut Assets<Image>,
) -> bool {
    material
        .extension
        .palette()
        .is_some_and(|palette| crate::raw_texel::retag_to_raw_texels(images, palette))
}

/// The stand-ins a primitive may render with, as (kind, slot) pairs. They are candidates: a
/// placed reference's texture swap (`object_materials`) can supply the missing image or hide the
/// shape, and this load-time hook cannot see that.
///
/// A lighting material with no base-colour image draws its flat colour. Skin and face tint
/// materials are exempt: the actor systems supply their images at runtime. A primitive with a
/// textured material and no `TEXCOORD_0` skips that texture's sample (Bevy 0.19) and draws the
/// base colour.
fn texture_fallbacks(
    material: &gltf::Material<'_>,
    has_uvs: bool,
) -> Vec<(FallbackKind, &'static str)> {
    let mut found = Vec::new();
    let has_base_color = material
        .pbr_metallic_roughness()
        .base_color_texture()
        .is_some();
    let tinted_by_actor = native_tag(material, "lightingShaderType", "skin_tint")
        || native_tag(material, "lightingShaderType", "face_tint");
    if native_tag(material, "shaderFamily", "lighting") && !has_base_color && !tinted_by_actor {
        found.push((FallbackKind::UntexturedMaterial, "base_color"));
    }
    if !has_uvs && (has_base_color || material.normal_texture().is_some()) {
        found.push((
            FallbackKind::PrimitiveWithoutUvs,
            if has_base_color {
                "base_color"
            } else {
                "normal"
            },
        ));
    }
    found
}

/// Logs each fallback candidate of a primitive once per model, with the model path and the slot.
fn record_texture_fallbacks(
    context: &LoadContext<'_>,
    primitive: &gltf::Primitive<'_>,
    mesh: &gltf::Mesh<'_>,
    material: &gltf::Material<'_>,
) {
    let has_uvs = primitive.get(&::gltf::Semantic::TexCoords(0)).is_some();
    let found = texture_fallbacks(material, has_uvs);
    if found.is_empty() {
        return;
    }
    let path = context.path().to_string();
    let shape = mesh.name().or_else(|| material.name()).unwrap_or("unnamed");
    for (kind, slot) in found {
        record(kind, &path, &format!("{slot} ({shape})"));
    }
}

/// Counts distinct legacy meshes encountered during one streamed pack run.
#[derive(Clone, Default, Resource)]
pub(crate) struct MissingNifAlphaData(Arc<Mutex<HashSet<(AssetPath<'static>, usize)>>>);

impl MissingNifAlphaData {
    fn record(&self, path: &AssetPath<'_>, mesh: usize) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((path.clone_owned(), mesh));
    }

    fn count(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    pub(crate) fn report(&self) {
        let count = self.count();
        if count != 0 {
            warn!(
                "loaded {count} NIF meshes without alpha property metadata; re-export the meshes"
            );
        }
    }
}

/// Per load, Bevy clones the registered handler, so `textures` holds this glTF's images by
/// glTF texture index: Bevy reports every texture before any material. A slot Bevy never
/// reported holds a default handle, which spawn validation reports as not loaded.
#[derive(Clone, Default)]
struct NativeMaterialHandler {
    textures: Vec<Handle<Image>>,
    /// The sampler `bevy_gltf` loaded each texture with, by glTF texture index.
    samplers: HashMap<usize, ImageSamplerDescriptor>,
    /// `bevy_gltf`'s default sampler, which its loader starts every texture's sampler from.
    default_sampler: Option<Arc<Mutex<ImageSamplerDescriptor>>>,
    // Scene hooks use a child LoadContext, which cannot read the parent's material assets.
    // Bevy clones a handler per glTF load, so this cache also isolates concurrent loads.
    depth_states: HashMap<String, NifDepthState>,
    reported_alpha_meshes: HashSet<usize>,
    missing_alpha: MissingNifAlphaData,
    /// Materials given a `"{label}/skin"` [`SkyrimSkinMaterial`], or with a depth state a
    /// `"{label}/skin-depth"` [`SkyrimSkinDepthMaterial`].
    skin_labels: HashSet<String>,
    /// The profile reads colour textures as authored bytes, so the materials built here must tell
    /// their shaders not to undo an sRGB decode that never happened.
    raw_colour_texels: bool,
    /// The pack's material values sidecar, read once under `skyrim`.
    material_values: Option<Arc<MaterialValuesFile>>,
    /// The images of empty texture slots, added to this load when a surface first needs one.
    empty_slots: HashMap<[u8; 4], Handle<Image>>,
    /// Whether this load has logged a surface that the material values file does not cover.
    reported_missing_values: bool,
    /// Preloaded raw-texel handles for external palette/greyscale textures under `skyrim`, kept
    /// alive until bevy_gltf reuses them while loading the glTF textures.
    raw_palette_handles: Vec<Handle<Image>>,
}

/// What to log for a lit surface without NIF material values.
#[derive(Debug, PartialEq, Eq)]
enum MissingValues {
    /// The pack has no material values file: one line for the whole run.
    NoFile,
    /// The file has no entry for this mesh: one line for the mesh.
    NoEntry,
    /// This mesh is already logged.
    Logged,
}

fn missing_values(has_file: bool, mesh_logged: &mut bool) -> MissingValues {
    if !has_file {
        MissingValues::NoFile
    } else if std::mem::replace(mesh_logged, true) {
        MissingValues::Logged
    } else {
        MissingValues::NoEntry
    }
}

/// The sidecar at the root of the pack in `assets`, when the pack has one.
fn load_material_values(assets: &Path) -> Option<Arc<MaterialValuesFile>> {
    let path = assets.join(MATERIAL_VALUES_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn!("cannot read {}: {error}", path.display());
            return None;
        }
    };
    match MaterialValuesFile::parse(&bytes) {
        Ok(file) => {
            info!(
                "read the material values of {} meshes from {MATERIAL_VALUES_FILE}",
                file.meshes.len()
            );
            Some(Arc::new(file))
        }
        Err(error) => {
            warn!("ignoring {}: {error:#}", path.display());
            None
        }
    }
}

impl NativeMaterialHandler {
    fn report_alpha_data(
        &mut self,
        path: &AssetPath<'_>,
        mesh_index: usize,
        material: &gltf::Material<'_>,
    ) -> bool {
        match alpha_data_status(material) {
            AlphaDataStatus::Missing => self.missing_alpha.record(path, mesh_index),
            AlphaDataStatus::Invalid if self.reported_alpha_meshes.insert(mesh_index) => {
                warn!(
                    "invalid NIF alpha blend data or shader flags in {path} mesh {mesh_index}; re-export the mesh"
                );
                return true;
            }
            _ => {}
        }
        false
    }

    /// The linear twin of glTF texture `index`, loaded with that texture's sampler.
    fn linear_texture(&self, context: &mut LoadContext<'_>, index: usize) -> Option<Handle<Image>> {
        let sampler = self
            .samplers
            .get(&index)
            .cloned()
            .unwrap_or_else(ImageSamplerDescriptor::linear);
        load_linear_twin(context, self.textures.get(index)?, sampler)
    }

    /// Whether the surface can take the inputs of technique `wanted`. Under `skyrim` one
    /// technique draws a surface, selected by its property flags and not by the shader type the
    /// NIF names (SPEC-1 section 9.1, [near-lighting.md](../../../docs/specs/engine/near-lighting.md)).
    /// `mudcrab` and a pack without flag words follow the shader type alone.
    fn technique_allows(&self, material: &gltf::Material<'_>, wanted: Technique) -> bool {
        !self.raw_colour_texels
            || native_depth_flags(material)
                .is_none_or(|(flags_1, flags_2)| technique(flags_1, flags_2) == wanted)
    }

    /// The one-texel image an empty slot samples, stored bytes with no decode.
    fn empty_slot(&mut self, context: &mut LoadContext<'_>, texel: [u8; 4]) -> Handle<Image> {
        self.empty_slots
            .entry(texel)
            .or_insert_with(|| {
                let [red, green, blue, alpha] = texel;
                context.add_labeled_asset(
                    format!("mudcrab/empty_slot_{red}_{green}_{blue}_{alpha}"),
                    retail::texel_image(texel),
                )
            })
            .clone()
    }

    fn palette(&self, material: &gltf::Material<'_>) -> Option<(PaletteLookup, Handle<Image>)> {
        let lookup = palette_lookup(material)?;
        Some((lookup, self.textures.get(lookup.texture)?.clone()))
    }

    fn default_sampler(&self) -> ImageSamplerDescriptor {
        self.default_sampler
            .as_ref()
            .and_then(|sampler| sampler.lock().ok().map(|sampler| sampler.clone()))
            .unwrap_or_else(ImageSamplerDescriptor::linear)
    }

    /// Adds `"{label}/skin"`, a [`SkyrimSkinMaterial`] over `base`, and `"{label}/skin_images"`,
    /// the holder its images load under. The `_s` mask is the linear twin of the sRGB texture the
    /// converter published as the specular colour texture; a FaceGen head's tint and detail maps
    /// are the linear twins of its `facegen_tint` and `detail` slots.
    fn add_skin_material(
        &mut self,
        context: &mut LoadContext<'_>,
        source: &gltf::Material<'_>,
        label: &str,
        base: StandardMaterial,
        model_space_normal: Handle<Image>,
        specular_srgb: Option<Handle<Image>>,
    ) {
        let sampler = specular_color_texture_index(source)
            .and_then(|index| self.samplers.get(&index).cloned())
            .unwrap_or_else(ImageSamplerDescriptor::linear);
        let shader_flags_1 = native_depth_flags(source).map_or(0, |(flags_1, _)| flags_1);
        let holder = format!("{label}/skin_images");
        let face = self.technique_allows(source, Technique::Face);
        let mut specular = None;
        let mut facegen = None;
        let Ok(_) = context.labeled_asset_scope(holder.clone(), |scope| {
            specular = specular_srgb
                .as_ref()
                .and_then(|srgb| load_linear_twin(scope, srgb, sampler));
            let maps = facegen_texture_indices(source).filter(|_| face);
            facegen = maps.and_then(|(tint, detail)| {
                Some(FacegenMaps {
                    tint: self.linear_texture(scope, tint)?,
                    detail: self.linear_texture(scope, detail)?,
                })
            });
            Ok::<_, Infallible>(SkyrimSkinImages::new(
                model_space_normal.clone(),
                specular.clone(),
                facegen.as_ref(),
            ))
        });
        let mut material = skin_material(
            base,
            model_space_normal,
            specular,
            facegen,
            // NIF's shader-tail skin colour can be white default data. Only the NPC's own
            // QNAM enables SKIN_TINT; actor_skin_tone derives that material per actor.
            None,
            shader_flags_1,
            self.raw_colour_texels,
        );
        if let Some(state) = self.depth_states.get(label).copied() {
            let Ok(_) = context.labeled_asset_scope(format!("{label}/skin-depth"), |scope| {
                material.extension.images =
                    Some(scope.get_label_handle::<SkyrimSkinImages>(holder));
                Ok::<_, Infallible>(depth_material(material, state))
            });
        } else {
            let Ok(_) = context.labeled_asset_scope(format!("{label}/skin"), |scope| {
                material.extension.images =
                    Some(scope.get_label_handle::<SkyrimSkinImages>(holder));
                Ok::<_, Infallible>(material)
            });
        }
        self.skin_labels.insert(label.to_owned());
    }

    /// Whether this profile draws a material through a native one: always the converter-tagged
    /// cases, and under `skyrim` every lighting material, which takes the retail surface.
    fn needs_native(&self, material: &gltf::Material<'_>) -> bool {
        let alpha_mode = match material.alpha_mode() {
            GltfAlphaMode::Blend => AlphaMode::Blend,
            _ => AlphaMode::Opaque,
        };
        needs_native_material(material)
            || (self.raw_colour_texels
                && (retail::is_lighting(material)
                    || self.depth_state(material, alpha_mode).is_some()))
    }

    /// The authored depth and blend state this profile draws a material with. Under `skyrim` the
    /// blend pair is retail's.
    fn depth_state(
        &self,
        material: &gltf::Material<'_>,
        alpha_mode: AlphaMode,
    ) -> Option<NifDepthState> {
        if !self.raw_colour_texels {
            return native_depth_state(material, alpha_mode);
        }
        let (flags_1, flags_2) = native_depth_flags(material)?;
        // SPEC-2 §4.2: with blending disabled, fractional property alpha selects mode 1.
        // Older packs without alpha metadata use glTF BLEND as their fallback.
        let unpaired_blend = material.pbr_metallic_roughness().base_color_factor()[3] < 1.0
            || (matches!(alpha_mode, AlphaMode::Blend) && alpha_property_extra(material).is_none());
        let state = NifDepthState::retail_from_material(
            flags_1,
            flags_2,
            alpha_mode,
            unpaired_blend,
            authored_blend_factors(material),
        )?;
        if !retail::is_lighting(material) {
            return Some(state);
        }
        // SPEC-2 §1 stage 1 and §3: keep the stock cutout prepass and its alpha test.
        if state.alpha_mask && state.depth_write && !state.decal {
            return None;
        }
        Some(state.retail_first_stage(alpha_mode))
    }
}

/// The stock hook records this dependency before our hook replaces its render binding.
/// Keep its strong handle in the scene so scene-only loads remain fully loaded.
#[derive(Component, Clone, Reflect)]
#[reflect(Component)]
pub(crate) struct NifSourceMaterial(pub Handle<StandardMaterial>);

/// The native base material behind an extended material that wraps a `StandardMaterial`
/// ([`NifDepthMaterial`], [`SkyrimSkinMaterial`]), retained for scene validation and collision
/// classification.
#[derive(Component, Clone, Reflect)]
#[reflect(Component)]
pub(crate) struct NifNativeMaterialSource(pub Handle<StandardMaterial>);

/// `SLSF1_External_Emittance` (`vendor/project-wormhole-nif/src/nif_flags.rs`, bit 29).
const SLSF1_EXTERNAL_EMITTANCE: u64 = 1 << 29;

/// Marks a primitive whose NIF shader takes its emission colour from outside the model: from the
/// placing reference's `XEMI` light or region (`crate::emittance`). Reflected so the marker is
/// cloned with the scene into every world instance.
#[derive(Component, Clone, Copy, Default, Reflect)]
#[reflect(Component, Default)]
pub struct ExternalEmittance;

/// Whether the converter published `SLSF1_External_Emittance` in the material's
/// `extras.openSkyrim.shaderFlags1`.
fn has_external_emittance(material: &gltf::Material<'_>) -> bool {
    material
        .extras()
        .as_ref()
        .and_then(|extras| serde_json::from_str::<serde_json::Value>(extras.get()).ok())
        .and_then(|extras| extras["openSkyrim"]["shaderFlags1"].as_u64())
        .is_some_and(|flags| flags & SLSF1_EXTERNAL_EMITTANCE != 0)
}

fn native_tag(material: &gltf::Material<'_>, name: &str, value: &str) -> bool {
    material
        .extras()
        .as_ref()
        .and_then(|extras| serde_json::from_str::<serde_json::Value>(extras.get()).ok())
        .is_some_and(|extras| extras["openSkyrim"][name].as_str() == Some(value))
}

fn has_normal_alpha_mask(material: &gltf::Material<'_>) -> bool {
    native_tag(material, "specularMask", "normal_alpha")
}

/// `_msn` maps hold model-space normals with swizzled channels. The stock `StandardMaterial` can
/// only decode tangent-space maps, so binding one there shades garbage.
fn has_model_space_normals(material: &gltf::Material<'_>) -> bool {
    native_tag(material, "normalConvention", "model_space")
}

/// Default lighting shaders add their own emittance to diffuse lighting before multiplying
/// by the surface colour. glTF emission is additive instead. For the no-glow case, the stock
/// emissive texture binding can supply that diffuse modulation without changing the authored
/// tint or multiplier. Own_Emit does not make slot 2 a glow map.
///
/// Shader reference: Community Shaders e5ae2d0082469f92ac08dda89d230dc2d9328ba0,
/// package/Shaders/Lighting.hlsl:2632-2657,2815-2821 (non-TRUE_PBR path).
/// Glow-map, effect and specialised lighting shaders need their own evaluation; do not infer
/// this path from a missing/pruned emissive texture alone.
fn has_diffuse_modulated_emittance(material: &gltf::Material<'_>) -> bool {
    const OWN_EMIT: u32 = 1 << 22;
    const GLOW_MAP: u32 = 1 << 6;
    native_tag(material, "shaderFamily", "lighting")
        && native_tag(material, "lightingShaderType", "default")
        && native_depth_flags(material)
            .is_some_and(|(flags_1, flags_2)| flags_1 & OWN_EMIT != 0 && flags_2 & GLOW_MAP == 0)
        && material.emissive_texture().is_none()
}

fn native_uv_transform(material: &gltf::Material<'_>) -> Option<bevy::math::Affine2> {
    let extras: serde_json::Value = serde_json::from_str(material.extras().as_ref()?.get()).ok()?;
    let transform = extras.pointer("/openSkyrim/uvTransform")?;
    let offset: [f32; 2] = serde_json::from_value(transform.get("offset")?.clone()).ok()?;
    let scale: [f32; 2] = serde_json::from_value(transform.get("scale")?.clone()).ok()?;
    if !offset.into_iter().chain(scale).all(f32::is_finite) {
        return None;
    }
    Some(bevy::math::Affine2::from_scale_angle_translation(
        scale.into(),
        0.0,
        offset.into(),
    ))
}

fn needs_native_material(material: &gltf::Material<'_>) -> bool {
    let alpha_mode = match material.alpha_mode() {
        GltfAlphaMode::Opaque => AlphaMode::Opaque,
        GltfAlphaMode::Mask => AlphaMode::Mask(material.alpha_cutoff().unwrap_or(0.5)),
        GltfAlphaMode::Blend => AlphaMode::Blend,
    };
    has_normal_alpha_mask(material)
        || native_tag(material, "normalConvention", "directx")
        || has_model_space_normals(material)
        || has_diffuse_modulated_emittance(material)
        || nif_hair_tint(material).is_some()
        || native_uv_transform(material).is_some()
        || native_depth_state(material, alpha_mode).is_some()
}

fn native_depth_flags(material: &gltf::Material<'_>) -> Option<(u32, u32)> {
    let extras: serde_json::Value = serde_json::from_str(material.extras().as_ref()?.get()).ok()?;
    let tag = extras.get("openSkyrim")?;
    let flags_1 = u32::try_from(tag.get("shaderFlags1")?.as_u64()?).ok()?;
    let flags_2 = u32::try_from(tag.get("shaderFlags2")?.as_u64()?).ok()?;
    Some((flags_1, flags_2))
}

fn alpha_property_extra(material: &gltf::Material<'_>) -> Option<serde_json::Value> {
    // silent-ok: glTF provides validated raw JSON. The mesh hook reports missing native data.
    let extras: serde_json::Value = serde_json::from_str(material.extras().as_ref()?.get()).ok()?;
    extras.get("openSkyrim")?.get("alphaProperty").cloned()
}

fn authored_blend_factors(material: &gltf::Material<'_>) -> Option<[u8; 2]> {
    // silent-ok: the mesh hook reports invalid alpha metadata once per mesh.
    let property: shared::nif_alpha::NifAlphaProperty =
        serde_json::from_value(alpha_property_extra(material)?).ok()?;
    let factors = [property.source_factor, property.destination_factor];
    (property.blend_enabled && crate::nif_depth::valid_blend_factors(factors)).then_some(factors)
}

enum AlphaDataStatus {
    Current,
    Missing,
    Invalid,
}

fn alpha_data_status(material: &gltf::Material<'_>) -> AlphaDataStatus {
    let valid_flags = native_depth_flags(material).is_some();
    let Some(value) = alpha_property_extra(material) else {
        return if valid_flags {
            AlphaDataStatus::Missing
        } else {
            AlphaDataStatus::Current
        };
    };
    if !valid_flags {
        return AlphaDataStatus::Invalid;
    }
    if value.is_null() {
        return AlphaDataStatus::Current;
    }
    match serde_json::from_value::<shared::nif_alpha::NifAlphaProperty>(value) {
        Ok(property)
            if !property.blend_enabled
                || crate::nif_depth::valid_blend_factors([
                    property.source_factor,
                    property.destination_factor,
                ]) =>
        {
            AlphaDataStatus::Current
        }
        _ => AlphaDataStatus::Invalid,
    }
}

fn is_additive_emittance_decal(source: &gltf::Material<'_>, state: NifDepthState) -> bool {
    state.decal
        && state.blend_factors == Some(crate::nif_depth::SOURCE_ALPHA_ADDITIVE)
        && native_tag(source, "shaderFamily", "effect")
        && has_external_emittance(source)
}

fn native_depth_state(
    material: &gltf::Material<'_>,
    alpha_mode: AlphaMode,
) -> Option<NifDepthState> {
    let (flags_1, flags_2) = native_depth_flags(material)?;
    NifDepthState::from_material(
        flags_1,
        flags_2,
        alpha_mode,
        authored_blend_factors(material),
    )
}

fn native_material(
    source: &gltf::Material<'_>,
    loaded: &StandardMaterial,
) -> Option<StandardMaterial> {
    if !needs_native_material(source) {
        return None;
    }
    let mut material = loaded.clone();
    if has_diffuse_modulated_emittance(source) && material.emissive_texture.is_none() {
        let tint = material.base_color.to_linear();
        material.emissive.red *= tint.red;
        material.emissive.green *= tint.green;
        material.emissive.blue *= tint.blue;
        material.emissive_texture = material.base_color_texture.clone();
        material.emissive_channel = material.base_color_channel.clone();
    }
    if has_normal_alpha_mask(source) && material.specular_texture.is_some() {
        // Bevy 0.19 multiplies sampled mask alpha by 0.5 in pbr_fragment.wgsl.
        // Compensate only on this fresh native material, leaving valid glTF factors
        // and generic glTF assets unchanged. No mask (including pruning) means no doubling.
        material.reflectance *= 2.0;
    }
    if native_tag(source, "normalConvention", "directx") && material.normal_map_texture.is_some() {
        // Skyrim normal Y follows increasing texture V. Bevy's generated
        // bitangent uses the opposite orientation. Keep source RGB/alpha intact.
        material.flip_normal_map_y = true;
    }
    if has_model_space_normals(source) {
        // Bevy would decode the map as tangent-space. This is the base of the skin material
        // (`crate::skin_material`), which decodes it; on its own (authored depth states) the
        // surface shades with the interpolated vertex normal.
        material.normal_map_texture = None;
    }
    if let Some(transform) = native_uv_transform(source) {
        // NIF transforms every texture use, even with no diffuse texture from
        // which Bevy's stock glTF loader could recover the common transform.
        material.uv_transform = transform;
    }
    Some(material)
}

impl GltfExtensionHandler for NativeMaterialHandler {
    fn dyn_clone(&self) -> Box<dyn ErasedGltfExtensionHandler> {
        Box::new(self.clone())
    }

    fn on_root(
        &mut self,
        context: &mut LoadContext<'_>,
        gltf: &gltf::Gltf,
        settings: &GltfLoaderSettings,
    ) {
        if !self.raw_colour_texels {
            return;
        }
        let mut seen = HashSet::new();
        let mut indices = Vec::new();
        for material in gltf.materials() {
            if let Some(lookup) = palette_lookup(&material)
                && seen.insert(lookup.texture)
            {
                indices.push(lookup.texture);
            }
            for index in greyscale_texture_indices(&material) {
                if seen.insert(index) {
                    indices.push(index);
                }
            }
        }
        if indices.is_empty() {
            return;
        }
        let textures: Vec<gltf::Texture<'_>> = gltf.textures().collect();
        let default_sampler = settings
            .default_sampler
            .clone()
            .unwrap_or_else(|| self.default_sampler());
        let render_asset_usages = settings.load_materials;
        for index in indices {
            let Some(texture) = textures.get(index) else {
                continue;
            };
            let ::gltf::image::Source::Uri { uri, .. } = texture.source().source() else {
                continue;
            };
            let Some(decoded) = percent_decode(uri) else {
                continue;
            };
            if decoded.starts_with("data:") {
                continue;
            }
            let Ok(path) = context.path().resolve_embed_str(&decoded) else {
                continue;
            };
            let sampler_descriptor = if settings.override_sampler {
                default_sampler.clone()
            } else {
                gltf_sampler(texture, &default_sampler)
            };
            let handle = context
                .load_builder()
                .with_settings(move |image_settings: &mut ImageLoaderSettings| {
                    image_settings.is_srgb = false;
                    image_settings.sampler = ImageSampler::Descriptor(sampler_descriptor.clone());
                    image_settings.asset_usage = render_asset_usages;
                })
                .load::<Image>(path);
            self.raw_palette_handles.push(handle);
        }
    }

    fn on_texture(&mut self, texture: &gltf::Texture<'_>, handle: Handle<Image>) {
        let index = texture.index();
        if self.textures.len() <= index {
            self.textures.resize(index + 1, Handle::default());
        }
        self.textures[index] = handle;
        let default_sampler = self.default_sampler();
        self.samplers
            .insert(index, gltf_sampler(texture, &default_sampler));
    }

    fn on_material(
        &mut self,
        context: &mut LoadContext<'_>,
        source: &gltf::Material<'_>,
        _handle: Handle<GltfMaterial>,
        _loaded: &GltfMaterial,
        label: &str,
    ) {
        let palette = self.palette(source);
        if !self.needs_native(source) && palette.is_none() {
            return;
        }
        // Reuse Bevy's fully constructed standard material instead of duplicating
        // its field conversion. This handler registers after the stock PBR handler. A copy, so
        // the load context is free for the assets this handler adds.
        let standard = context
            .get_labeled(format!("{label}/std"))
            .and_then(|asset| asset.get::<StandardMaterial>())
            .expect("NifMaterialPlugin requires the stock PBR glTF handler before it")
            .clone();
        let mut material = native_material(source, &standard).unwrap_or_else(|| standard.clone());
        // The raw colour space belongs to the `skyrim` profile, and so does the retail surface.
        if self.raw_colour_texels && retail::is_lighting(source) {
            let values = retail::material_values(
                source,
                self.material_values.as_deref(),
                &context.path().path().to_string_lossy(),
            );
            if values.is_none() {
                match missing_values(
                    self.material_values.is_some(),
                    &mut self.reported_missing_values,
                ) {
                    // An older pack publishes no values and has no sidecar.
                    MissingValues::NoFile => warn_once!(
                        "no NIF material values for {}: lit surfaces without them keep the \
                         clamped glTF specular and draw no reflection (`converter \
                         derive-material-values` writes them for an existing pack)",
                        context.path().path().display()
                    ),
                    // A derived file has no entry for a composed actor mesh, for example.
                    MissingValues::NoEntry => warn!(
                        "the material values file has no entry for a lit surface of {}: it keeps \
                         the clamped glTF specular and draws no reflection",
                        context.path().path().display()
                    ),
                    MissingValues::Logged => {}
                }
            }
            retail::apply(source, &standard, values, &self.textures, &mut material);
            if retail::empty_base_slot(source, &material) {
                material.base_color_texture =
                    Some(self.empty_slot(context, retail::EMPTY_BASE_TEXEL));
            }
            if retail::empty_height_slot(source, &material) {
                material.depth_map = Some(self.empty_slot(context, retail::EMPTY_HEIGHT_TEXEL));
            }
        }
        let mut depth = self.depth_state(source, material.alpha_mode);
        if let Some(state) = depth
            && !state.first_stage
            && state.retail_blend_mode == Some(1)
            && material.alpha_mode == AlphaMode::Opaque
        {
            // The sorted pass already owns the pipeline mode. Keep the fragment alpha available.
            material.alpha_mode = AlphaMode::Blend;
        }
        if palette.is_none()
            && let Some(state) = depth.as_mut()
            && !has_model_space_normals(source)
            && is_additive_emittance_decal(source, *state)
            && material.base_color_texture.is_some()
        {
            state.uses_effect_emittance = true;
            // Sample the source colour and alpha without lighting the overlay as a solid wall.
            // STAND-IN(#984): Use the packed emission as the source multiplier and skip
            // surface fog until the retail effect's tint and fog evaluation are traced.
            let alpha = material.base_color.to_linear().alpha;
            material.base_color = Color::LinearRgba(LinearRgba {
                alpha,
                ..material.emissive
            });
            material.unlit = true;
            material.fog_enabled = false;
        }
        if let Some(state) = depth {
            self.depth_states.insert(label.to_owned(), state);
        }
        // The skin shader decodes the model-space normal and FaceGen maps.
        if palette.is_none()
            && has_model_space_normals(source)
            && let Some(model_space_normal) = standard.normal_map_texture.clone()
        {
            let specular_srgb = standard.specular_tint_texture.clone();
            self.add_skin_material(
                context,
                source,
                label,
                material.clone(),
                model_space_normal,
                specular_srgb,
            );
            context.add_labeled_asset(format!("{label}/nif"), material);
            return;
        }
        match palette {
            Some((lookup, image)) => {
                if self.raw_colour_texels {
                    let texture_label = GltfAssetLabel::Texture(lookup.texture).to_string();
                    if let Some(labeled) = context
                        .get_labeled(&texture_label)
                        .and_then(|asset| asset.get::<Image>())
                        && let Some(twin) =
                            crate::raw_texel::unorm_twin(labeled.texture_descriptor.format)
                    {
                        let mut raw = labeled.clone();
                        raw.texture_descriptor.format = twin;
                        context.add_labeled_asset(texture_label, raw);
                    }
                }
                let holder = format!("{label}/nif_palette_image");
                let image_holder = context.add_labeled_asset(
                    holder.clone(),
                    EffectPaletteImage {
                        image: image.clone(),
                    },
                );
                let mut material =
                    effect_palette_material(lookup, material, image, self.raw_colour_texels);
                material.extension.image_holder = Some(image_holder);
                if let Some(state) = depth {
                    let depth_material = depth_material(material.clone(), state);
                    let Ok(_) = context.labeled_asset_scope(
                        format!("{label}/nif_palette_depth"),
                        |scope| {
                            scope.get_label_handle::<EffectPaletteImage>(holder.clone());
                            Ok::<_, Infallible>(depth_material)
                        },
                    );
                }
                let Ok(_) = context.labeled_asset_scope(format!("{label}/nif_palette"), |scope| {
                    scope.get_label_handle::<EffectPaletteImage>(holder);
                    Ok::<_, Infallible>(material)
                });
            }
            None => {
                let hair_tint = nif_hair_tint(source).filter(|_| {
                    !has_model_space_normals(source)
                        && self.technique_allows(source, Technique::Hair)
                });
                if let Some(state) = depth {
                    if let Some(tint) = hair_tint {
                        // Retail brows and hairlines are authored decals.
                        self.skin_labels.insert(label.to_owned());
                        context.add_labeled_asset(
                            format!("{label}/skin-depth"),
                            depth_material(
                                retail::hair_decal(
                                    source,
                                    hair_material(material.clone(), tint, self.raw_colour_texels),
                                ),
                                state,
                            ),
                        );
                    } else {
                        context.add_labeled_asset(
                            format!("{label}/nif-depth"),
                            depth_material(material.clone(), state),
                        );
                    }
                } else if let Some(tint) = hair_tint {
                    self.skin_labels.insert(label.to_owned());
                    context.add_labeled_asset(
                        format!("{label}/skin"),
                        hair_material(material.clone(), tint, self.raw_colour_texels),
                    );
                }
                context.add_labeled_asset(format!("{label}/nif"), material);
            }
        }
    }

    fn on_spawn_mesh_and_material(
        &mut self,
        context: &mut LoadContext<'_>,
        primitive: &gltf::Primitive<'_>,
        mesh: &gltf::Mesh<'_>,
        material: &gltf::Material<'_>,
        entity: &mut EntityWorldMut,
        label: &str,
    ) {
        record_texture_fallbacks(context, primitive, mesh, material);
        self.report_alpha_data(context.path(), mesh.index(), material);
        let palette = self.palette(material).is_some();
        if let Some(state) = self.depth_states.get(label)
            && !palette
            && !has_model_space_normals(material)
            && is_additive_emittance_decal(material, *state)
            && !material
                .pbr_metallic_roughness()
                .base_color_texture()
                .is_some_and(|texture| {
                    primitive
                        .get(&::gltf::Semantic::TexCoords(texture.tex_coord()))
                        .is_some()
                })
        {
            error!(
                "additive effect with external emittance needs a source texture and UVs: {}",
                context.path()
            );
            // An untextured effect keeps its normal material. Hide only when the
            // texture-dependent tint was applied but the primitive cannot sample it.
            if state.uses_effect_emittance {
                entity.insert(Visibility::Hidden);
            }
        }
        if let Some(shape) = crate::object_materials::ObjectGeometryIndex::from_primitive(primitive)
        {
            entity.insert(shape);
        }
        if has_external_emittance(material) {
            entity.insert(ExternalEmittance);
        }
        // A refraction surface has no retail `Lighting` pass (SPEC-1 section 9.2). Its own
        // frame effect is not drawn.
        if self.raw_colour_texels && retail::refracts(material) {
            entity.insert(Visibility::Hidden);
        }
        if palette || self.needs_native(material) {
            let source = entity
                .get::<MeshMaterial3d<StandardMaterial>>()
                .expect("NifMaterialPlugin requires the stock PBR glTF handler before it")
                .0
                .clone();
            entity.insert(NifSourceMaterial(source));
            if palette {
                // A mesh draws once per material component, so the standard one has to go.
                entity.remove::<MeshMaterial3d<StandardMaterial>>();
                let palette = context
                    .get_label_handle::<EffectPaletteMaterial>(format!("{label}/nif_palette"));
                if let Some(state) = self.depth_states.get(label).copied() {
                    entity.insert((
                        EffectPaletteDepthSource(palette),
                        MeshMaterial3d(context.get_label_handle::<EffectPaletteDepthMaterial>(
                            format!("{label}/nif_palette_depth"),
                        )),
                    ));
                    if state.excludes_shadow() {
                        entity.insert(NotShadowCaster);
                    }
                } else {
                    entity.insert(MeshMaterial3d(palette));
                }
            } else if let Some(state) = self.depth_states.get(label).copied() {
                let base = context.get_label_handle::<StandardMaterial>(format!("{label}/nif"));
                entity.remove::<MeshMaterial3d<StandardMaterial>>();
                entity.insert(NifNativeMaterialSource(base));
                if self.skin_labels.contains(label) {
                    entity.insert(MeshMaterial3d(
                        context.get_label_handle::<SkyrimSkinDepthMaterial>(format!(
                            "{label}/skin-depth"
                        )),
                    ));
                    if is_skin_tint(material)
                        && self.technique_allows(material, Technique::FaceTint)
                    {
                        entity.insert(SkinTintSurface);
                    }
                } else {
                    entity.insert(MeshMaterial3d(
                        context.get_label_handle::<NifDepthMaterial>(format!("{label}/nif-depth")),
                    ));
                }
                if state.excludes_shadow() {
                    entity.insert(NotShadowCaster);
                }
            } else if self.skin_labels.contains(label) {
                let base = context.get_label_handle::<StandardMaterial>(format!("{label}/nif"));
                entity.remove::<MeshMaterial3d<StandardMaterial>>();
                entity.insert((
                    NifNativeMaterialSource(base),
                    MeshMaterial3d(
                        context.get_label_handle::<SkyrimSkinMaterial>(format!("{label}/skin")),
                    ),
                ));
                if is_skin_tint(material) && self.technique_allows(material, Technique::FaceTint) {
                    entity.insert(SkinTintSurface);
                }
            } else {
                entity.insert(MeshMaterial3d(
                    context.get_label_handle::<StandardMaterial>(format!("{label}/nif")),
                ));
            }
        }
    }
}

#[cfg(test)]
#[path = "nif_material/palette_shader_check.rs"]
mod palette_shader_check;

#[cfg(test)]
#[path = "nif_material/pass_audit.rs"]
mod pass_audit;

#[cfg(test)]
#[path = "nif_material/skin_load_tests.rs"]
pub(crate) mod skin_load_tests;

#[cfg(test)]
#[path = "nif_material/skin_shader_check.rs"]
mod skin_shader_check;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nif_depth::{CAST_SHADOWS, DECAL, DEPTH_TEST, DEPTH_WRITE, DYNAMIC_DECAL};
    use bevy::{pbr::Material, shader::ShaderRef};

    fn assert_asset_server_accepts_typed_asset<A: Asset>(app: &App, path: &'static str) {
        let asset_server = app.world().resource::<AssetServer>();
        let handle = asset_server.load::<A>(path);
        assert_eq!(asset_server.get_path(handle.id()), Some(path.into()));
    }

    /// One line for a pack without the file, and one for each mesh that the file leaves out.
    #[test]
    fn a_surface_without_material_values_is_logged_once_per_mesh() {
        let mut logged = false;
        assert_eq!(missing_values(false, &mut logged), MissingValues::NoFile);
        assert_eq!(missing_values(true, &mut logged), MissingValues::NoEntry);
        assert_eq!(missing_values(true, &mut logged), MissingValues::Logged);
        // Bevy clones the handler for each glTF load, so the next mesh logs again.
        assert_eq!(missing_values(true, &mut false), MissingValues::NoEntry);
    }

    #[test]
    fn raw_colour_texels_reaches_the_palette_pipeline() {
        let raw = EffectPalette::new(Handle::default(), true, true, 1.0, true);
        assert!(EffectPaletteKey::from(&raw).raw_colour_texels);
        let decoded = EffectPalette::new(Handle::default(), true, true, 1.0, false);
        assert!(!EffectPaletteKey::from(&decoded).raw_colour_texels);
    }

    #[test]
    fn nif_plugin_registers_palette_asset_types_without_a_renderer() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_resource::<GltfExtensionHandlers>()
            .add_plugins(NifMaterialPlugin);
        // Finish without a GltfPlugin: the native handler keeps its linear-sampler fallback.
        app.finish();

        assert!(
            app.world()
                .contains_resource::<Assets<EffectPaletteImage>>()
        );
        assert!(
            app.world()
                .contains_resource::<Assets<EffectPaletteMaterial>>()
        );
        assert!(
            app.world()
                .contains_resource::<Assets<EffectPaletteDepthMaterial>>()
        );
        assert_asset_server_accepts_typed_asset::<EffectPaletteImage>(
            &app,
            "palette-registration-image-probe.no-loader",
        );
        assert_asset_server_accepts_typed_asset::<EffectPaletteMaterial>(
            &app,
            "palette-registration-material-probe.no-loader",
        );
        assert_asset_server_accepts_typed_asset::<EffectPaletteDepthMaterial>(
            &app,
            "palette-registration-depth-probe.no-loader",
        );

        let image = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteImage>>()
            .add(EffectPaletteImage {
                image: Handle::default(),
            });
        let palette = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteMaterial>>()
            .add(effect_palette_material(
                PaletteLookup {
                    texture: 0,
                    color: true,
                    alpha: true,
                },
                StandardMaterial::default(),
                Handle::default(),
                false,
            ));
        let palette_asset = app
            .world()
            .resource::<Assets<EffectPaletteMaterial>>()
            .get(&palette)
            .unwrap()
            .clone();
        let wrapped = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteDepthMaterial>>()
            .add(depth_material(
                palette_asset,
                NifDepthState::from_flags(DEPTH_TEST | DECAL, 0, AlphaMode::Opaque).unwrap(),
            ));

        assert!(
            app.world()
                .resource::<Assets<EffectPaletteImage>>()
                .get(&image)
                .is_some()
        );
        assert!(
            app.world()
                .resource::<Assets<EffectPaletteMaterial>>()
                .get(&palette)
                .is_some()
        );
        assert!(
            app.world()
                .resource::<Assets<EffectPaletteDepthMaterial>>()
                .get(&wrapped)
                .is_some()
        );
    }

    #[test]
    fn nif_plugin_keeps_preinitialized_palette_assets_and_handles() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_resource::<GltfExtensionHandlers>()
            .init_asset::<EffectPaletteImage>()
            .init_asset::<EffectPaletteMaterial>()
            .init_asset::<EffectPaletteDepthMaterial>();

        let image = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteImage>>()
            .add(EffectPaletteImage {
                image: Handle::default(),
            });
        let palette = effect_palette_material(
            PaletteLookup {
                texture: 0,
                color: true,
                alpha: false,
            },
            StandardMaterial::default(),
            Handle::default(),
            false,
        );
        let material = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteMaterial>>()
            .add(palette.clone());
        let wrapped = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteDepthMaterial>>()
            .add(depth_material(
                palette,
                NifDepthState::from_flags(DEPTH_TEST | DECAL, 0, AlphaMode::Opaque).unwrap(),
            ));

        app.add_plugins(NifMaterialPlugin);

        assert!(
            app.world()
                .resource::<Assets<EffectPaletteImage>>()
                .get(&image)
                .is_some()
        );
        assert!(
            app.world()
                .resource::<Assets<EffectPaletteMaterial>>()
                .get(&material)
                .is_some()
        );
        assert!(
            app.world()
                .resource::<Assets<EffectPaletteDepthMaterial>>()
                .get(&wrapped)
                .is_some()
        );
    }

    #[test]
    fn rendering_plugin_order_keeps_palette_asset_stores_and_handles() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Shader>()
            .init_resource::<GltfExtensionHandlers>()
            .add_plugins(EffectPaletteMaterialPlugin);

        let palette = effect_palette_material(
            PaletteLookup {
                texture: 0,
                color: true,
                alpha: true,
            },
            StandardMaterial::default(),
            Handle::default(),
            false,
        );
        let image = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteImage>>()
            .add(EffectPaletteImage {
                image: Handle::default(),
            });
        let material = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteMaterial>>()
            .add(palette.clone());
        let wrapped = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteDepthMaterial>>()
            .add(depth_material(
                palette,
                NifDepthState::from_flags(DEPTH_TEST | DECAL, 0, AlphaMode::Opaque).unwrap(),
            ));

        app.add_plugins(NifMaterialPlugin);

        assert!(
            app.world()
                .resource::<Assets<EffectPaletteImage>>()
                .get(&image)
                .is_some()
        );
        assert!(
            app.world()
                .resource::<Assets<EffectPaletteMaterial>>()
                .get(&material)
                .is_some()
        );
        assert!(
            app.world()
                .resource::<Assets<EffectPaletteDepthMaterial>>()
                .get(&wrapped)
                .is_some()
        );
        assert!(app.is_plugin_added::<MaterialPlugin<EffectPaletteMaterial>>());
        assert!(app.is_plugin_added::<MaterialPlugin<EffectPaletteDepthMaterial>>());
    }

    #[test]
    fn native_depth_reads_authored_shadow_flag_for_decals_and_depth_overrides() {
        for flags in [
            0,
            DEPTH_TEST,
            DEPTH_TEST | DECAL,
            DEPTH_TEST | DYNAMIC_DECAL,
        ] {
            for casts in [false, true] {
                let document = gltf::Gltf::from_slice(
                    &serde_json::to_vec(&serde_json::json!({
                        "asset":{"version":"2.0"},"materials":[{
                            "extras":{"openSkyrim":{
                                "shaderFlags1":flags | if casts { CAST_SHADOWS } else { 0 },
                                "shaderFlags2":0
                            }}
                        }]
                    }))
                    .unwrap(),
                )
                .unwrap();
                let source = document.materials().next().unwrap();
                let state = native_depth_state(&source, AlphaMode::Opaque).unwrap();
                assert_eq!(state.cast_shadows, casts);
                assert_eq!(state.excludes_shadow(), !casts);
            }
        }
    }

    #[test]
    fn missing_native_alpha_data_is_counted_across_mesh_loads() {
        let old = first_material(serde_json::json!({
            "alphaMode": "BLEND",
            "extras": {"openSkyrim": {"shaderFlags1": DEPTH_TEST, "shaderFlags2": 0}}
        }));
        let current = first_material(serde_json::json!({
            "extras": {"openSkyrim": {
                "shaderFlags1": DEPTH_TEST, "shaderFlags2": 0, "alphaProperty": null
            }}
        }));
        let generic = first_material(serde_json::json!({"alphaMode": "BLEND"}));
        let old = old.materials().next().unwrap();
        let current = current.materials().next().unwrap();
        let generic = generic.materials().next().unwrap();
        let path = AssetPath::from("meshes/fixture.glb");
        let mut handler = NativeMaterialHandler::default();

        assert!(!handler.report_alpha_data(&path, 0, &generic));
        assert!(!handler.report_alpha_data(&path, 0, &current));
        assert!(!handler.report_alpha_data(&path, 0, &old));
        assert!(!handler.report_alpha_data(&path, 0, &old));
        let mut another_load = handler.clone();
        assert!(!another_load.report_alpha_data(&path, 0, &old));
        assert!(!another_load.report_alpha_data(&path, 1, &old));
        let another_path = AssetPath::from("meshes/other.glb");
        assert!(!another_load.report_alpha_data(&another_path, 0, &old));
        assert_eq!(handler.missing_alpha.count(), 3);
        assert!(handler.reported_alpha_meshes.is_empty());
        assert_eq!(authored_blend_factors(&old), None);
    }

    #[test]
    fn explicit_null_alpha_data_still_requires_valid_shader_flags() {
        for flags in [
            serde_json::json!({}),
            serde_json::json!({"shaderFlags2": "invalid"}),
        ] {
            let mut flags = flags;
            flags["shaderFlags1"] = serde_json::json!(DEPTH_TEST);
            flags["alphaProperty"] = serde_json::Value::Null;
            let document = first_material(serde_json::json!({"extras": {"openSkyrim": flags}}));
            let material = document.materials().next().unwrap();
            let path = AssetPath::from("meshes/fixture.glb");
            let mut handler = NativeMaterialHandler::default();
            assert!(handler.report_alpha_data(&path, 0, &material));
            assert!(!handler.report_alpha_data(&path, 0, &material));
            assert_eq!(handler.missing_alpha.count(), 0);
        }
    }

    #[test]
    fn invalid_blend_factors_and_missing_shader_flags_are_reported() {
        use serde_json::json;
        let path = AssetPath::from("meshes/fixture.glb");
        for (source, destination, flags, reported) in [
            (10, 8, json!(0), false),
            (10, 10, json!(0), true),
            (11, 0, json!(0), true),
            (6, 0, json!("invalid"), true),
            (6, 0, serde_json::Value::Null, true),
        ] {
            let mut extras = json!({
                "shaderFlags1": DEPTH_TEST | DECAL,
                "alphaProperty": {
                    "blendEnabled": true, "sourceFactor": source, "destinationFactor": destination,
                    "testEnabled": false, "testFunction": 4, "threshold": 128
                }
            });
            if !flags.is_null() {
                extras["shaderFlags2"] = flags;
            }
            let document = first_material(json!({"extras": {"openSkyrim": extras}}));
            let material = document.materials().next().unwrap();
            let mut handler = NativeMaterialHandler::default();
            assert_eq!(handler.report_alpha_data(&path, 0, &material), reported);
            assert!(!handler.report_alpha_data(&path, 0, &material));
            let state = native_depth_state(&material, AlphaMode::Blend);
            assert_eq!(state.is_some(), native_depth_flags(&material).is_some());
            assert_eq!(
                state.and_then(|state| state.blend_factors),
                (!reported).then_some([10, 8])
            );
        }
    }

    #[test]
    fn ordinary_blend_without_depth_write_keeps_loaded_material() {
        for decal in [0, DECAL, DYNAMIC_DECAL] {
            let document = gltf::Gltf::from_slice(
                &serde_json::to_vec(&serde_json::json!({
                    "asset":{"version":"2.0"},"materials":[{
                        "alphaMode":"BLEND",
                        "extras":{"openSkyrim":{
                            "shaderFlags1":DEPTH_TEST | decal,"shaderFlags2":0
                        }}
                    }]
                }))
                .unwrap(),
            )
            .unwrap();
            let source = document.materials().next().unwrap();
            let loaded = StandardMaterial {
                alpha_mode: AlphaMode::Blend,
                ..default()
            };
            assert_eq!(needs_native_material(&source), decal != 0);
            assert_eq!(native_material(&source, &loaded).is_some(), decal != 0);
            assert_eq!(
                native_depth_state(&source, loaded.alpha_mode).is_some(),
                decal != 0
            );
        }
    }

    #[test]
    fn native_depth_requires_both_valid_flags_and_keeps_generic_gltf_unchanged() {
        for tag in [
            serde_json::json!({}),
            serde_json::json!({"shaderFlags1":DEPTH_TEST}),
            serde_json::json!({"shaderFlags1":-1,"shaderFlags2":0}),
            serde_json::json!({"shaderFlags1":4294967296_u64,"shaderFlags2":0}),
            serde_json::json!({"shaderFlags1":"0","shaderFlags2":0}),
            serde_json::json!({"shaderFlags1":DEPTH_TEST,"shaderFlags2":DEPTH_WRITE}),
        ] {
            let document = gltf::Gltf::from_slice(
                &serde_json::to_vec(&serde_json::json!({
                    "asset":{"version":"2.0"},"materials":[{"extras":{"openSkyrim":tag}}]
                }))
                .unwrap(),
            )
            .unwrap();
            let source = document.materials().next().unwrap();
            assert!(native_material(&source, &StandardMaterial::default()).is_none());
            assert!(native_depth_state(&source, AlphaMode::Opaque).is_none());
        }
    }

    #[test]
    fn depth_scene_clone_retains_one_render_binding_and_base_dependency() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_resource::<GltfExtensionHandlers>()
            .init_asset::<StandardMaterial>()
            .add_plugins(NifMaterialPlugin)
            .register_type::<MeshMaterial3d<NifDepthMaterial>>()
            .register_type::<NotShadowCaster>();
        let source = app
            .world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .add(StandardMaterial::default());
        let state = NifDepthState::from_flags(DEPTH_TEST | DECAL, 0, AlphaMode::Mask(0.5)).unwrap();
        let material = app
            .world_mut()
            .resource_mut::<Assets<NifDepthMaterial>>()
            .add(depth_material(StandardMaterial::default(), state));
        let mut world = World::new();
        world.spawn((
            NifSourceMaterial(source.clone()),
            NifNativeMaterialSource(source.clone()),
            MeshMaterial3d(material.clone()),
            NotShadowCaster,
        ));
        let mut cloned = WorldAsset::new(world)
            .clone_with(
                app.world()
                    .resource::<bevy::ecs::reflect::AppTypeRegistry>(),
            )
            .unwrap();
        let mut query = cloned.world.query::<(
            &NifNativeMaterialSource,
            &MeshMaterial3d<NifDepthMaterial>,
            Option<&MeshMaterial3d<StandardMaterial>>,
            Option<&NotShadowCaster>,
        )>();
        let (base, rendered, standard, no_shadow) = query.single(&cloned.world).unwrap();
        assert_eq!(base.0, source);
        assert_eq!(rendered.0, material);
        assert!(standard.is_none());
        assert!(no_shadow.is_some());
    }

    #[test]
    fn v15_native_uv_transform_works_without_a_diffuse_texture() {
        let document = gltf::Gltf::from_slice(
            br#"{"asset":{"version":"2.0"},"materials":[{
            "extras":{"openSkyrim":{"uvTransform":{"offset":[0.25,-0.5],"scale":[2,-3]}}}
        }]}"#,
        )
        .unwrap();
        let source = document.materials().next().unwrap();
        let loaded = StandardMaterial::default();
        let native = native_material(&source, &loaded).unwrap();
        assert_eq!(
            native.uv_transform.transform_point2(Vec2::new(0.5, 0.5)),
            Vec2::new(1.25, -2.0)
        );
        assert_eq!(loaded.uv_transform, bevy::math::Affine2::IDENTITY);
    }

    #[test]
    fn v13_native_normal_convention_is_scoped_and_preserves_mask() {
        for convention in [None, Some("directx"), Some("model_space")] {
            let document = gltf::Gltf::from_slice(
                serde_json::to_string(&serde_json::json!({
                    "asset":{"version":"2.0"}, "materials":[{
                        "extras":{"openSkyrim":{"normalConvention":convention}}
                    }]
                }))
                .unwrap()
                .as_bytes(),
            )
            .unwrap();
            let source = document.materials().next().unwrap();
            let loaded = StandardMaterial {
                normal_map_texture: Some(Handle::default()),
                specular_texture: Some(Handle::default()),
                reflectance: 0.4,
                ..default()
            };
            let native = native_material(&source, &loaded);
            match convention {
                Some("directx") => {
                    let native =
                        native.expect("tagged tangent normals require native construction");
                    assert!(native.flip_normal_map_y);
                    assert_eq!(native.reflectance, loaded.reflectance);
                    assert_eq!(native.specular_texture, loaded.specular_texture);
                    assert_eq!(native.normal_map_texture, loaded.normal_map_texture);
                }
                Some("model_space") => {
                    let native = native.expect("model-space normals require native construction");
                    assert!(native.normal_map_texture.is_none());
                    assert!(!native.flip_normal_map_y);
                    assert_eq!(native.reflectance, loaded.reflectance);
                    assert_eq!(native.specular_texture, loaded.specular_texture);
                }
                _ => assert!(native.is_none()),
            }
            assert!(loaded.normal_map_texture.is_some());
            assert!(!loaded.flip_normal_map_y);
        }
    }

    #[test]
    fn model_space_normals_drop_only_the_normal_map() {
        let document = gltf::Gltf::from_slice(
            serde_json::to_string(&serde_json::json!({
                "asset":{"version":"2.0"}, "materials":[{
                    "alphaMode":"MASK", "alphaCutoff":0.25,
                    "extras":{"openSkyrim":{
                        "normalConvention":"model_space",
                        "uvTransform":{"offset":[0.5,0.0],"scale":[2,1]}
                    }}
                }]
            }))
            .unwrap()
            .as_bytes(),
        )
        .unwrap();
        let source = document.materials().next().unwrap();
        assert!(needs_native_material(&source));
        let loaded = StandardMaterial {
            base_color: Color::srgb(0.8, 0.6, 0.5),
            base_color_texture: Some(Handle::default()),
            normal_map_texture: Some(Handle::default()),
            specular_texture: Some(Handle::default()),
            alpha_mode: AlphaMode::Mask(0.25),
            perceptual_roughness: 0.7,
            reflectance: 0.3,
            ..default()
        };
        let native = native_material(&source, &loaded).unwrap();
        assert!(native.normal_map_texture.is_none());
        assert_eq!(native.base_color, loaded.base_color);
        assert_eq!(native.base_color_texture, loaded.base_color_texture);
        assert_eq!(native.specular_texture, loaded.specular_texture);
        assert_eq!(native.alpha_mode, loaded.alpha_mode);
        assert_eq!(native.perceptual_roughness, loaded.perceptual_roughness);
        assert_eq!(native.reflectance, loaded.reflectance);
        assert_eq!(
            native.uv_transform.transform_point2(Vec2::ZERO),
            Vec2::new(0.5, 0.0)
        );
    }

    #[test]
    fn v12_scene_cloning_retains_source_and_native_material_handles() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_resource::<GltfExtensionHandlers>()
            .add_plugins(NifMaterialPlugin)
            .register_type::<MeshMaterial3d<StandardMaterial>>();
        let mut assets = Assets::<StandardMaterial>::default();
        let source = assets.add(StandardMaterial::default());
        let native = assets.add(StandardMaterial::default());
        let mut world = World::new();
        world.spawn((
            NifSourceMaterial(source.clone()),
            MeshMaterial3d(native.clone()),
        ));
        let mut cloned = WorldAsset::new(world)
            .clone_with(
                app.world()
                    .resource::<bevy::ecs::reflect::AppTypeRegistry>(),
            )
            .unwrap();
        let mut query = cloned
            .world
            .query::<(&NifSourceMaterial, &MeshMaterial3d<StandardMaterial>)>();
        let (retained, rendered) = query.single(&cloned.world).unwrap();
        assert_eq!(retained.0, source);
        assert_eq!(rendered.0, native);
    }

    /// An effect palette decal, like `dlc01/effects/icechunk01.nif`: the palette lookup and the
    /// authored depth override both apply, and the wrapper keeps the palette and its blending.
    #[test]
    fn palette_decal_keeps_its_palette_under_the_depth_override() {
        let document = first_material(serde_json::json!({
            "alphaMode": "MASK",
            "extensions": {"OPEN_SKYRIM_material": {
                "shaderFamily": "effect", "shaderFlags1": DEPTH_TEST | DECAL | 0x30,
                "textureSlots": [{"semantic": "greyscale", "slot": 1, "texture": 0}]
            }},
            "extras": {"openSkyrim": {"shaderFlags1": DEPTH_TEST | DECAL | 0x30, "shaderFlags2": 0}}
        }));
        let source = document.materials().next().unwrap();
        let lookup = palette_lookup(&source).unwrap();
        let state = native_depth_state(&source, AlphaMode::Mask(0.5)).unwrap();
        assert!(state.decal && state.alpha_mask && !state.depth_write);
        let mut images = Assets::<Image>::default();
        let palette = images.add(Image::default());
        let base = StandardMaterial {
            alpha_mode: AlphaMode::Mask(0.5),
            ..default()
        };
        let wrapped = depth_material(
            effect_palette_material(lookup, base, palette.clone(), false),
            state,
        );
        assert_eq!(wrapped.extension.state, state);
        assert_eq!(wrapped.base.extension.palette(), Some(&palette));
        assert_eq!(wrapped.base.base.alpha_mode, AlphaMode::Mask(0.5));
        assert_eq!(bevy::pbr::Material::alpha_mode(&wrapped), AlphaMode::Blend);
    }

    /// The Whiterun wall-top cap: a lit decal with an alpha test and no depth-write flag. Under
    /// `skyrim` it draws before the fog composite (SPEC-1 section 9.3); under `mudcrab` it keeps
    /// the sorted draw.
    #[test]
    fn only_skyrim_draws_a_lit_cutout_decal_in_the_first_stage() {
        let document = |family: &str| {
            first_material(serde_json::json!({
                "alphaMode": "MASK",
                "extras": {"openSkyrim": {"shaderFamily": family,
                    "shaderFlags1": DEPTH_TEST | DECAL, "shaderFlags2": 0}}
            }))
        };
        let skyrim = NativeMaterialHandler {
            raw_colour_texels: true,
            ..default()
        };
        let mudcrab = NativeMaterialHandler::default();
        let mode = AlphaMode::Mask(0.5);
        let lighting = document("lighting");
        let source = lighting.materials().next().unwrap();
        let state = skyrim.depth_state(&source, mode).unwrap();
        assert!(state.first_stage && state.depth_write);
        let state = mudcrab.depth_state(&source, mode).unwrap();
        assert!(!state.first_stage && !state.depth_write);
        // An effect surface keeps the sorted draw: its retail stage is not a lit decal's.
        let effect = document("effect");
        let source = effect.materials().next().unwrap();
        assert!(!skyrim.depth_state(&source, mode).unwrap().first_stage);
    }

    #[test]
    fn skyrim_sorted_material_uses_property_alpha_when_blending_is_disabled() {
        let skyrim = NativeMaterialHandler {
            raw_colour_texels: true,
            ..default()
        };
        let mudcrab = NativeMaterialHandler::default();
        for (alpha, expected) in [(0.0, 1), (0.5, 1), (0.999, 1), (1.0, 0)] {
            for (gltf_mode, mode) in [
                ("OPAQUE", AlphaMode::Opaque),
                ("MASK", AlphaMode::Mask(0.5)),
                ("BLEND", AlphaMode::Blend),
            ] {
                let doc = first_material(serde_json::json!({
                    "alphaMode": gltf_mode,
                    "pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, alpha]},
                    "extras": {"openSkyrim": {
                        "shaderFamily": "lighting",
                        "shaderFlags1": 0,
                        "shaderFlags2": 0,
                        "alphaProperty": shared::nif_alpha::NifAlphaProperty::from_nif(0, 0)
                    }}
                }));
                let material = doc.materials().next().unwrap();
                let state = skyrim.depth_state(&material, mode).unwrap();
                assert!(!state.first_stage);
                assert_eq!(state.retail_blend_mode, Some(expected));
                assert_eq!(
                    mudcrab
                        .depth_state(&material, mode)
                        .unwrap()
                        .retail_blend_mode,
                    None
                );
            }
        }
    }

    #[test]
    fn skyrim_blended_lighting_cutouts_blend_with_alpha_test_while_unblended_keep_stock_prepass() {
        let skyrim = NativeMaterialHandler {
            raw_colour_texels: true,
            ..default()
        };
        let blend_and_test = 1 | (6 << 1) | (7 << 5) | (1 << 9);
        let test_only = 1 << 9;
        for (gltf_mode, stock_mode, alpha, flags, flags_1, flags_2, expect_first, expect_blend) in [
            (
                "OPAQUE",
                AlphaMode::Opaque,
                0.5,
                0,
                DEPTH_TEST,
                DEPTH_WRITE,
                false,
                true,
            ),
            (
                "MASK",
                AlphaMode::Mask(0.5),
                1.0,
                blend_and_test,
                DEPTH_TEST,
                DEPTH_WRITE,
                false,
                true,
            ),
            (
                "MASK",
                AlphaMode::Mask(0.5),
                1.0,
                blend_and_test,
                DEPTH_TEST | CAST_SHADOWS,
                DEPTH_WRITE,
                false,
                true,
            ),
            (
                "MASK",
                AlphaMode::Mask(0.5),
                1.0,
                blend_and_test,
                DEPTH_TEST | DECAL,
                0,
                true,
                true,
            ),
            (
                "MASK",
                AlphaMode::Mask(0.5),
                1.0,
                test_only,
                DEPTH_TEST,
                DEPTH_WRITE,
                true,
                false,
            ),
            (
                "MASK",
                AlphaMode::Mask(0.5),
                1.0,
                test_only,
                DEPTH_TEST | DECAL,
                0,
                true,
                false,
            ),
        ] {
            let doc = first_material(serde_json::json!({
                "alphaMode": gltf_mode,
                "pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, alpha]},
                "extras": {"openSkyrim": {
                    "shaderFamily": "lighting",
                    "shaderFlags1": flags_1,
                    "shaderFlags2": flags_2,
                    "alphaProperty": shared::nif_alpha::NifAlphaProperty::from_nif(flags, 128)
                }}
            }));
            let material = doc.materials().next().unwrap();
            let stock = StandardMaterial {
                alpha_mode: stock_mode,
                base_color: Color::linear_rgba(1.0, 1.0, 1.0, alpha),
                ..default()
            };
            let mut loaded = stock.clone();
            retail::apply(&material, &stock, None, &[], &mut loaded);
            let state = skyrim.depth_state(&material, loaded.alpha_mode);
            if !expect_blend && flags_2 == DEPTH_WRITE {
                // Unblended depth-writing cutout keeps the stock alpha-mask prepass.
                assert_eq!(state, native_depth_state(&material, loaded.alpha_mode));
                assert!(state.is_none());
                assert!(matches!(loaded.alpha_mode, AlphaMode::Mask(_)));
                continue;
            }
            let state = state.unwrap();
            assert_eq!(state.first_stage, expect_first);
            if expect_blend {
                assert_eq!(loaded.alpha_mode, AlphaMode::Blend);
                assert_eq!(state.retail_blend_mode, Some(1));
                assert!(!state.depth_write);
                if matches!(stock_mode, AlphaMode::Mask(_)) {
                    assert!(loaded.retail_surface.unwrap().alpha_reference.is_some());
                }
            } else {
                // Unblended decal draws in stage 1 and writes depth.
                assert_eq!(state.retail_blend_mode, Some(0));
                assert!(state.depth_write);
                assert!(state.alpha_mask);
            }
        }
    }

    #[test]
    fn depth_wrapped_palette_scene_clone_retains_the_palette_source() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_resource::<GltfExtensionHandlers>()
            .init_asset::<StandardMaterial>()
            .init_asset::<EffectPaletteMaterial>()
            .init_asset::<EffectPaletteDepthMaterial>()
            .add_plugins(NifMaterialPlugin)
            .register_type::<MeshMaterial3d<EffectPaletteDepthMaterial>>()
            .register_type::<NotShadowCaster>();
        let palette = EffectPaletteMaterial {
            base: StandardMaterial::default(),
            extension: EffectPalette::new(Handle::default(), true, true, 1.0, false),
        };
        let state = NifDepthState::from_flags(DEPTH_TEST | DECAL, 0, AlphaMode::Opaque).unwrap();
        let wrapped = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteDepthMaterial>>()
            .add(depth_material(palette.clone(), state));
        let palette = app
            .world_mut()
            .resource_mut::<Assets<EffectPaletteMaterial>>()
            .add(palette);
        let mut world = World::new();
        world.spawn((
            EffectPaletteDepthSource(palette.clone()),
            MeshMaterial3d(wrapped.clone()),
            NotShadowCaster,
        ));
        let mut cloned = WorldAsset::new(world)
            .clone_with(
                app.world()
                    .resource::<bevy::ecs::reflect::AppTypeRegistry>(),
            )
            .unwrap();
        let mut query = cloned.world.query::<(
            &EffectPaletteDepthSource,
            &MeshMaterial3d<EffectPaletteDepthMaterial>,
            Option<&MeshMaterial3d<EffectPaletteMaterial>>,
            Option<&NotShadowCaster>,
        )>();
        let (source, rendered, unwrapped, no_shadow) = query.single(&cloned.world).unwrap();
        assert_eq!(source.0, palette);
        assert_eq!(rendered.0, wrapped);
        // One material component per mesh: the palette itself must not also draw.
        assert!(unwrapped.is_none());
        assert!(no_shadow.is_some());
    }

    #[test]
    fn texture_fallbacks_name_untextured_lighting_and_uv_less_textured_primitives() {
        fn kinds(material: serde_json::Value, has_uvs: bool) -> Vec<FallbackKind> {
            let gltf = gltf::Gltf::from_slice(
                serde_json::to_string(&serde_json::json!({
                    "asset": {"version": "2.0"},
                    "images": [{"uri": "a.ktx2"}],
                    "textures": [{"source": 0}],
                    "materials": [material]
                }))
                .unwrap()
                .as_bytes(),
            )
            .unwrap();
            let material = gltf.materials().next().expect("one material");
            texture_fallbacks(&material, has_uvs)
                .into_iter()
                .map(|(kind, _)| kind)
                .collect()
        }
        let lighting = |shader_type: &str| {
            serde_json::json!({
                "extras": {"openSkyrim": {"shaderFamily": "lighting", "lightingShaderType": shader_type}}
            })
        };
        // No base-colour image on a default lighting material: flat colour.
        assert_eq!(
            kinds(lighting("default"), true),
            vec![FallbackKind::UntexturedMaterial]
        );
        // Skin tint is filled in by the actor systems, so it is not a miss.
        assert!(kinds(lighting("skin_tint"), true).is_empty());
        // An effect material is not a lighting material.
        assert!(
            kinds(
                serde_json::json!({"extras": {"openSkyrim": {"shaderFamily": "effect"}}}),
                true
            )
            .is_empty()
        );
        // A textured material on a primitive with no UVs skips its texture sample.
        let mut textured = lighting("default");
        textured["pbrMetallicRoughness"] = serde_json::json!({"baseColorTexture": {"index": 0}});
        assert_eq!(
            kinds(textured.clone(), false),
            vec![FallbackKind::PrimitiveWithoutUvs]
        );
        assert!(kinds(textured, true).is_empty());
    }

    fn first_material(material: serde_json::Value) -> gltf::Gltf {
        gltf::Gltf::from_slice(
            serde_json::to_string(&serde_json::json!({
                "asset": {"version": "2.0"}, "materials": [material]
            }))
            .unwrap()
            .as_bytes(),
        )
        .unwrap()
    }

    /// SPEC-1 section 9.1: the property flags select the technique, whatever shader type the NIF
    /// names. Hair is flag 18, face tint flag 21 and face flag 10; hair is the highest of them.
    #[test]
    fn the_skyrim_profile_selects_the_skin_inputs_by_property_flags() {
        let skyrim = NativeMaterialHandler {
            raw_colour_texels: true,
            ..default()
        };
        let mudcrab = NativeMaterialHandler::default();
        let allowed = |handler: &NativeMaterialHandler, flags: u32, wanted| {
            let document = first_material(serde_json::json!({"extras":{"openSkyrim":{
                "shaderFamily":"lighting", "shaderFlags1": flags, "shaderFlags2": 0
            }}}));
            handler.technique_allows(&document.materials().next().unwrap(), wanted)
        };
        let (face, hair, tint) = (1 << 10, 1 << 18, 1 << 21);
        for (flags, selected) in [
            (face, Technique::Face),
            (hair, Technique::Hair),
            (tint, Technique::FaceTint),
            (hair | tint, Technique::Hair),
            (tint | face, Technique::FaceTint),
        ] {
            for wanted in [Technique::Face, Technique::Hair, Technique::FaceTint] {
                assert_eq!(
                    allowed(&skyrim, flags, wanted),
                    wanted == selected,
                    "flags {flags:#x}, {wanted:?}"
                );
                assert!(allowed(&mudcrab, flags, wanted));
            }
        }
        // A pack without flag words follows the shader type.
        let document = first_material(serde_json::json!({}));
        let bare = document.materials().next().unwrap();
        assert!(skyrim.technique_allows(&bare, Technique::Hair));
    }

    #[test]
    fn own_emittance_uses_diffuse_colour_without_mutating_the_loaded_material() {
        let document = first_material(serde_json::json!({"extras":{"openSkyrim":{
            "shaderFamily":"lighting", "lightingShaderType":"default",
            "shaderFlags1": 1 << 22, "shaderFlags2": 0
        }}}));
        let source = document.materials().next().unwrap();
        for multiple in [0.0, 0.25, 1.0, 4.0] {
            for textured in [false, true] {
                let loaded = StandardMaterial {
                    base_color: Color::linear_rgb(0.2, 0.4, 0.8),
                    base_color_texture: textured.then(Handle::default),
                    base_color_channel: bevy::mesh::UvChannel::Uv1,
                    emissive: LinearRgba::new(0.5 * multiple, 0.4 * multiple, 0.2 * multiple, 1.0),
                    alpha_mode: AlphaMode::Mask(0.5),
                    ..default()
                };
                for _ in 0..2 {
                    let native = native_material(&source, &loaded).unwrap();
                    let expected = [0.1 * multiple, 0.16 * multiple, 0.16 * multiple];
                    for (actual, expected) in
                        native.emissive.to_f32_array()[..3].iter().zip(expected)
                    {
                        assert!((actual - expected).abs() < 1e-6);
                    }
                    assert_eq!(native.emissive.alpha, loaded.emissive.alpha);
                    assert_eq!(native.emissive_texture, loaded.base_color_texture);
                    assert_eq!(native.emissive_channel, loaded.base_color_channel);
                    assert_eq!(native.alpha_mode, loaded.alpha_mode);
                    assert_eq!(native.base_color_texture, loaded.base_color_texture);
                }
                assert!(loaded.emissive_texture.is_none());
                assert_eq!(loaded.emissive.red, 0.5 * multiple);
            }
        }
        let loaded = StandardMaterial {
            emissive: LinearRgba::rgb(2.0, 1.0, 0.5),
            emissive_texture: Some(Handle::default()),
            ..default()
        };
        let native = native_material(&source, &loaded).unwrap();
        assert_eq!(native.emissive, loaded.emissive);
        assert_eq!(native.emissive_texture, loaded.emissive_texture);
    }

    #[test]
    fn diffuse_emittance_requires_default_lighting_own_emit_and_no_glow_flag() {
        for (family, shader, flags_1, flags_2, expected) in [
            ("lighting", "default", 1 << 22, 0, true),
            ("lighting", "default", 0, 0, false),
            // A pruned glow texture must not silently switch to diffuse emission.
            ("lighting", "default", 1 << 22, 1 << 6, false),
            ("lighting", "glow", 1 << 22, 0, false),
            ("lighting", "skin_tint", 1 << 22, 0, false),
            ("effect", "default", 1 << 22, 0, false),
            ("", "", 1 << 22, 0, false),
        ] {
            let document = first_material(serde_json::json!({"extras":{"openSkyrim":{
                "shaderFamily":family, "lightingShaderType":shader,
                "shaderFlags1":flags_1, "shaderFlags2":flags_2
            }}}));
            assert_eq!(
                has_diffuse_modulated_emittance(&document.materials().next().unwrap()),
                expected
            );
        }
        assert!(!has_diffuse_modulated_emittance(
            &first_material(serde_json::json!({}))
                .materials()
                .next()
                .unwrap()
        ));
    }

    /// The forge's `Flames` (both palette channels) and `JetBoost` (palette colour only) from
    /// `furniture\blacksmithforgemarker.nif`, as the converter publishes them.
    #[test]
    fn palette_lookup_reads_effect_flags_and_the_greyscale_slot() {
        let effect = |flags: u64, family: &str, slots: serde_json::Value| {
            serde_json::json!({"extensions": {"OPEN_SKYRIM_material": {
                "shaderFamily": family, "shaderFlags1": flags, "textureSlots": slots
            }}})
        };
        let greyscale = serde_json::json!([{"semantic": "greyscale", "slot": 1, "texture": 2}]);
        for (material, expected) in [
            (
                effect(0xC000_0078, "effect", greyscale.clone()),
                Some(PaletteLookup {
                    texture: 2,
                    color: true,
                    alpha: true,
                }),
            ),
            (
                effect(0x8000_0058, "effect", greyscale.clone()),
                Some(PaletteLookup {
                    texture: 2,
                    color: true,
                    alpha: false,
                }),
            ),
            (
                effect(0xC000_0028, "effect", greyscale.clone()),
                Some(PaletteLookup {
                    texture: 2,
                    color: false,
                    alpha: true,
                }),
            ),
            // The forge glow: an effect with no palette flag.
            (effect(0xC000_0008, "effect", greyscale.clone()), None),
            (effect(0, "effect", greyscale.clone()), None),
            // Bits 4 and 5 mean other things on a lighting shader.
            (effect(0xC000_0078, "lighting", greyscale), None),
            (
                effect(
                    0xC000_0078,
                    "effect",
                    serde_json::json!([{"semantic": "detail", "slot": 1, "texture": 2}]),
                ),
                None,
            ),
            (serde_json::json!({}), None),
        ] {
            let document = first_material(material.clone());
            let source = document.materials().next().unwrap();
            assert_eq!(palette_lookup(&source), expected, "{material}");
        }
    }

    #[test]
    fn authored_depth_wrapper_keeps_palette_shadow_fragment_shader() {
        let shader = <EffectPaletteDepthMaterial as Material>::prepass_fragment_shader();
        assert!(matches!(
            shader,
            ShaderRef::Path(path)
                if path == bevy::asset::AssetPath::from("embedded://engine/shaders/effect_palette_prepass.wgsl")
        ));
    }

    #[test]
    fn handler_hands_out_the_palette_by_gltf_texture_index() {
        let document = gltf::Gltf::from_slice(
            serde_json::to_string(&serde_json::json!({
                "asset": {"version": "2.0"},
                "images": [{"uri": "a.ktx2"}, {"uri": "b.ktx2"}, {"uri": "c.ktx2"}],
                "textures": [{"source": 0}, {"source": 1}, {"source": 2}],
                "materials": [{"extensions": {"OPEN_SKYRIM_material": {
                    "shaderFamily": "effect", "shaderFlags1": 0x10,
                    "textureSlots": [{"semantic": "greyscale", "slot": 1, "texture": 2}]
                }}}]
            }))
            .unwrap()
            .as_bytes(),
        )
        .unwrap();
        let mut images = Assets::<Image>::default();
        let handles: Vec<_> = (0..3).map(|_| images.add(Image::default())).collect();
        // Reported out of order, the palette still resolves by its own index.
        let mut handler = NativeMaterialHandler::default();
        for index in [2, 0, 1] {
            let texture = document.textures().nth(index).unwrap();
            GltfExtensionHandler::on_texture(&mut handler, &texture, handles[index].clone());
        }
        let source = document.materials().next().unwrap();
        let (lookup, palette) = handler.palette(&source).unwrap();
        assert!(lookup.color && !lookup.alpha);
        assert_eq!(palette, handles[2]);
        // A slot below a reported texture that Bevy never reported stays unloadable.
        let mut sparse = NativeMaterialHandler::default();
        GltfExtensionHandler::on_texture(
            &mut sparse,
            &document.textures().nth(2).unwrap(),
            handles[2].clone(),
        );
        assert_eq!(sparse.textures[0], Handle::default());
        let empty = NativeMaterialHandler::default();
        assert!(empty.palette(&source).is_none());
    }

    #[test]
    fn base_color_scale_is_recovered_from_the_published_emission() {
        for (base, scale) in [
            (LinearRgba::rgb(1.0, 1.0, 1.0), 1.6),
            (LinearRgba::rgb(0.706, 0.706, 0.706), 1.5),
            (LinearRgba::rgb(1.0, 0.56, 0.24), 0.856),
        ] {
            let material = StandardMaterial {
                base_color: base.into(),
                emissive: base * scale,
                ..default()
            };
            assert!((base_color_scale(&material) - scale).abs() < 1e-5);
        }
        let black = StandardMaterial {
            base_color: Color::BLACK,
            emissive: LinearRgba::BLACK,
            ..default()
        };
        assert_eq!(base_color_scale(&black), 1.0);
    }

    /// The flags are those of `architecture\farmhouse\inn01.nif`: its window, then its walls.
    #[test]
    fn external_emittance_needs_bit_29_of_shader_flags_1() {
        for (extras, expected) in [
            (
                serde_json::json!({"openSkyrim": {"shaderFlags1": 0xA240_0301u32}}),
                true,
            ),
            (
                serde_json::json!({"openSkyrim": {"shaderFlags1": 0x8240_0301u32}}),
                false,
            ),
            (
                serde_json::json!({"openSkyrim": {"shaderFlags2": 0x2000_0000u32}}),
                false,
            ),
            (serde_json::json!({}), false),
        ] {
            let document = gltf::Gltf::from_slice(
                serde_json::to_string(&serde_json::json!({
                    "asset": {"version": "2.0"}, "materials": [{"extras": extras}]
                }))
                .unwrap()
                .as_bytes(),
            )
            .unwrap();
            let material = document.materials().next().unwrap();
            assert_eq!(has_external_emittance(&material), expected, "{extras}");
        }
    }

    #[test]
    fn scene_cloning_retains_the_external_emittance_marker() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_resource::<GltfExtensionHandlers>()
            .init_asset::<StandardMaterial>()
            .add_plugins(NifMaterialPlugin);
        let mut world = World::new();
        world.spawn(ExternalEmittance);
        let mut cloned = WorldAsset::new(world)
            .clone_with(
                app.world()
                    .resource::<bevy::ecs::reflect::AppTypeRegistry>(),
            )
            .unwrap();
        let mut query = cloned.world.query::<&ExternalEmittance>();
        assert!(query.single(&cloned.world).is_ok());
    }

    #[test]
    fn v10_native_compensation_requires_tag_and_loaded_mask_and_does_not_compound() {
        for tagged in [false, true] {
            let document = gltf::Gltf::from_slice(serde_json::to_string(&serde_json::json!({
                "asset":{"version":"2.0"},"materials":[{
                    "extras":if tagged { serde_json::json!({"openSkyrim":{"specularMask":"normal_alpha"}}) }
                             else { serde_json::json!({}) }
                }]
            })).unwrap().as_bytes()).unwrap();
            let source = document.materials().next().unwrap();
            for mask in [false, true] {
                let loaded = StandardMaterial {
                    reflectance: 0.4,
                    specular_texture: mask.then(Handle::default),
                    ..default()
                };
                for _ in 0..2 {
                    let material = native_material(&source, &loaded);
                    if tagged {
                        assert!(
                            (material.unwrap().reflectance - if mask { 0.8 } else { 0.4 }).abs()
                                < 1e-6
                        );
                    } else {
                        assert!(material.is_none());
                    }
                    assert_eq!(loaded.reflectance, 0.4);
                }
            }
        }
    }
}
