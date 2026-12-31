//! Shared dimension and format-class validation for every material texture binding (#1116).
//!
//! Metal faults the GPU (and wgpu fails bind-group validation) when a texture view whose
//! dimension, layer count, sample count, or format sample type does not match the shader slot is
//! bound to a material. Every material texture binding in the engine checks loaded images through
//! [`check_image`] (main world) or [`check_gpu_image`] (render world) before binding.
//!
//! On mismatch, [`report_mismatch`] logs once per `(model, slot, texture)` and the caller keeps
//! the slot's existing fallback without inventing data. [`TextureBindingPlugin`] also runs a
//! pre-extraction pass in [`Last`] across every registered material store so no asynchronously
//! loaded model texture can reach `ExtractSchedule` with an incompatible dimension or format
//! class.

use crate::{
    clouds::CloudMaterial,
    nif_depth::NifDepthMaterial,
    nif_material::{EffectPaletteDepthMaterial, EffectPaletteMaterial},
    render::{TerrainMaterial, WaterMaterial},
    skin_material::{
        SkyrimSkinDepthMaterial, SkyrimSkinExtension, SkyrimSkinFlags, SkyrimSkinMaterial,
    },
    streaming::lod_object_material::ObjectMaterial,
    terrain_lod_noise::NoisyTerrainLodMaterial,
    terrain_merge::material::MergedTerrainMaterial,
};
use bevy::{
    asset::{AssetId, Assets, Handle},
    image::Image,
    pbr::StandardMaterial,
    prelude::*,
    render::{
        render_resource::{
            TextureAspect, TextureDescriptor, TextureDimension, TextureFormat, TextureSampleType,
            TextureViewDescriptor, TextureViewDimension,
        },
        texture::GpuImage,
    },
};
use std::{
    collections::HashSet,
    fmt,
    sync::{Mutex, OnceLock},
};

/// Expected GPU texture dimension for a material binding slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExpectedDimension {
    /// A flat single-layer 2D texture (`texture_2d<f32>`).
    D2,
    /// A square six-face cube map (`texture_cube<f32>`).
    Cube,
    /// A 2D texture array (`texture_2d_array<f32>`), optionally checking an exact layer count.
    D2Array { layers: Option<u32> },
}

impl ExpectedDimension {
    pub const fn label(self) -> &'static str {
        match self {
            Self::D2 => "2D",
            Self::Cube => "cube",
            Self::D2Array { .. } => "2D array",
        }
    }
}

/// Expected texture format class for a material binding slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExpectedFormatClass {
    /// Filterable floating-point or normalized format in sRGB colour space (`is_srgb() == true`).
    FilterableSrgb,
    /// Filterable floating-point or normalized format in linear/raw space (`is_srgb() == false`).
    FilterableLinear,
    /// Any filterable floating-point or normalized format (either sRGB or linear).
    FilterableFloat,
    /// Any float-sampled format, filterable or unfilterable (for `filterable = false` slots).
    UnfilterableFloat,
}

impl ExpectedFormatClass {
    /// Returns [`Self::FilterableSrgb`] when `srgb` is true and [`Self::FilterableLinear`]
    /// otherwise.
    pub const fn for_colour(srgb: bool) -> Self {
        if srgb {
            Self::FilterableSrgb
        } else {
            Self::FilterableLinear
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::FilterableSrgb => "filterable sRGB float",
            Self::FilterableLinear => "filterable linear float",
            Self::FilterableFloat => "filterable float",
            Self::UnfilterableFloat => "float (filterable or unfilterable)",
        }
    }
}

/// Dimension and format-class requirements for one material texture slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextureSlotExpectation {
    pub dimension: ExpectedDimension,
    pub format: ExpectedFormatClass,
}

impl TextureSlotExpectation {
    pub const FLAT_2D_LINEAR: Self = Self {
        dimension: ExpectedDimension::D2,
        format: ExpectedFormatClass::FilterableLinear,
    };

    pub const FLAT_2D_SRGB: Self = Self {
        dimension: ExpectedDimension::D2,
        format: ExpectedFormatClass::FilterableSrgb,
    };

    pub const FLAT_2D_FLOAT: Self = Self {
        dimension: ExpectedDimension::D2,
        format: ExpectedFormatClass::FilterableFloat,
    };

    pub const FLAT_2D_UNFILTERABLE_FLOAT: Self = Self {
        dimension: ExpectedDimension::D2,
        format: ExpectedFormatClass::UnfilterableFloat,
    };

    pub const CUBE_LINEAR: Self = Self {
        dimension: ExpectedDimension::Cube,
        format: ExpectedFormatClass::FilterableLinear,
    };

    pub const CUBE_FLOAT: Self = Self {
        dimension: ExpectedDimension::Cube,
        format: ExpectedFormatClass::FilterableFloat,
    };

    pub const fn flat_2d_colour(srgb: bool) -> Self {
        Self {
            dimension: ExpectedDimension::D2,
            format: ExpectedFormatClass::for_colour(srgb),
        }
    }

    pub const fn d2_array(layers: Option<u32>, format: ExpectedFormatClass) -> Self {
        Self {
            dimension: ExpectedDimension::D2Array { layers },
            format,
        }
    }
}

/// Specific reason a loaded texture cannot be bound to a material slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextureSlotMismatch {
    InvalidExtent {
        width: u32,
        height: u32,
        depth_or_array_layers: u32,
        mip_level_count: u32,
    },
    Multisampled {
        sample_count: u32,
    },
    InvalidViewRange {
        detail: &'static str,
    },
    Dimension {
        expected: ExpectedDimension,
        texture_dimension: TextureDimension,
        view_dimension: Option<TextureViewDimension>,
        width: u32,
        height: u32,
        depth_or_array_layers: u32,
        view_layers: u32,
    },
    FormatClass {
        expected: ExpectedFormatClass,
        format: TextureFormat,
        sample_type: Option<TextureSampleType>,
    },
}

impl TextureSlotMismatch {
    /// True when the texture has a compatible GPU sample type and dimension, differing only in
    /// sRGB vs linear colour space.
    pub fn is_colour_space_only(&self) -> bool {
        matches!(
            self,
            Self::FormatClass {
                expected: ExpectedFormatClass::FilterableSrgb
                    | ExpectedFormatClass::FilterableLinear,
                sample_type: Some(TextureSampleType::Float { filterable: true }),
                ..
            }
        )
    }
}

impl fmt::Display for TextureSlotMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidExtent {
                width,
                height,
                depth_or_array_layers,
                mip_level_count,
            } => write!(
                f,
                "invalid extent {width}x{height}x{depth_or_array_layers} with {mip_level_count} mip level(s)"
            ),
            Self::Multisampled { sample_count } => {
                write!(
                    f,
                    "multisampled texture (sample_count={sample_count}) cannot bind to a single-sample slot"
                )
            }
            Self::InvalidViewRange { detail } => write!(f, "invalid texture view range: {detail}"),
            Self::Dimension {
                expected,
                texture_dimension,
                view_dimension,
                width,
                height,
                depth_or_array_layers,
                view_layers,
            } => write!(
                f,
                "expected {} texture, got {:?} (view {:?}, {}x{}, layers {}, view layers {})",
                expected.label(),
                texture_dimension,
                view_dimension,
                width,
                height,
                depth_or_array_layers,
                view_layers
            ),
            Self::FormatClass {
                expected,
                format,
                sample_type,
            } => write!(
                f,
                "expected {} format, got {:?} (sample_type {:?})",
                expected.label(),
                format,
                sample_type
            ),
        }
    }
}

/// Checks raw wgpu texture and view descriptors against `expected`.
///
/// This is the single shared check behind [`check_image`] and [`check_gpu_image`].
pub fn check_texture_descriptors(
    descriptor: &TextureDescriptor,
    view: Option<&TextureViewDescriptor>,
    expected: TextureSlotExpectation,
) -> Result<(), TextureSlotMismatch> {
    let size = descriptor.size;
    if size.width == 0
        || size.height == 0
        || size.depth_or_array_layers == 0
        || descriptor.mip_level_count == 0
    {
        return Err(TextureSlotMismatch::InvalidExtent {
            width: size.width,
            height: size.height,
            depth_or_array_layers: size.depth_or_array_layers,
            mip_level_count: descriptor.mip_level_count,
        });
    }
    if descriptor.sample_count != 1 {
        return Err(TextureSlotMismatch::Multisampled {
            sample_count: descriptor.sample_count,
        });
    }

    let base_array_layer;
    let view_layers;
    if let Some(view) = view {
        if view.base_mip_level >= descriptor.mip_level_count {
            return Err(TextureSlotMismatch::InvalidViewRange {
                detail: "base_mip_level out of range",
            });
        }
        if let Some(count) = view.mip_level_count
            && (count == 0
                || view
                    .base_mip_level
                    .checked_add(count)
                    .is_none_or(|end| end > descriptor.mip_level_count))
        {
            return Err(TextureSlotMismatch::InvalidViewRange {
                detail: "mip_level_count out of range",
            });
        }
        if view.base_array_layer >= size.depth_or_array_layers {
            return Err(TextureSlotMismatch::InvalidViewRange {
                detail: "base_array_layer out of range",
            });
        }
        let remaining_layers = size.depth_or_array_layers - view.base_array_layer;
        if let Some(count) = view.array_layer_count {
            if count == 0 || count > remaining_layers {
                return Err(TextureSlotMismatch::InvalidViewRange {
                    detail: "array_layer_count out of range",
                });
            }
            view_layers = count;
        } else {
            view_layers = remaining_layers;
        }
        base_array_layer = view.base_array_layer;
    } else {
        base_array_layer = 0;
        view_layers = size.depth_or_array_layers;
    }

    let view_dimension = view.and_then(|v| v.dimension);
    let dim_ok = match expected.dimension {
        ExpectedDimension::D2 => {
            descriptor.dimension == TextureDimension::D2
                && size.depth_or_array_layers == 1
                && base_array_layer == 0
                && view_layers == 1
                && view_dimension.is_none_or(|dim| dim == TextureViewDimension::D2)
        }
        ExpectedDimension::Cube => {
            descriptor.dimension == TextureDimension::D2
                && size.depth_or_array_layers == 6
                && size.width == size.height
                && base_array_layer == 0
                && view_layers == 6
                && view_dimension == Some(TextureViewDimension::Cube)
        }
        ExpectedDimension::D2Array { layers } => {
            descriptor.dimension == TextureDimension::D2
                && view_dimension == Some(TextureViewDimension::D2Array)
                && layers.is_none_or(|wanted| {
                    size.depth_or_array_layers == wanted && view_layers == wanted
                })
        }
    };
    if !dim_ok {
        return Err(TextureSlotMismatch::Dimension {
            expected: expected.dimension,
            texture_dimension: descriptor.dimension,
            view_dimension,
            width: size.width,
            height: size.height,
            depth_or_array_layers: size.depth_or_array_layers,
            view_layers,
        });
    }

    let effective_format = view.and_then(|v| v.format).unwrap_or(descriptor.format);
    let aspect = view.map_or(TextureAspect::All, |v| v.aspect);
    let sample_type = effective_format.sample_type(Some(aspect), None);
    let format_ok = match expected.format {
        ExpectedFormatClass::FilterableSrgb => {
            sample_type == Some(TextureSampleType::Float { filterable: true })
                && effective_format.is_srgb()
        }
        ExpectedFormatClass::FilterableLinear => {
            sample_type == Some(TextureSampleType::Float { filterable: true })
                && !effective_format.is_srgb()
        }
        ExpectedFormatClass::FilterableFloat => {
            sample_type == Some(TextureSampleType::Float { filterable: true })
        }
        ExpectedFormatClass::UnfilterableFloat => {
            matches!(sample_type, Some(TextureSampleType::Float { .. }))
        }
    };
    if !format_ok {
        return Err(TextureSlotMismatch::FormatClass {
            expected: expected.format,
            format: effective_format,
            sample_type,
        });
    }

    Ok(())
}

/// Checks a main-world [`Image`] against `expected`.
pub fn check_image(
    image: &Image,
    expected: TextureSlotExpectation,
) -> Result<(), TextureSlotMismatch> {
    check_texture_descriptors(
        &image.texture_descriptor,
        image.texture_view_descriptor.as_ref(),
        expected,
    )
}

/// Checks a render-world [`GpuImage`] against `expected`.
pub fn check_gpu_image(
    image: &GpuImage,
    expected: TextureSlotExpectation,
) -> Result<(), TextureSlotMismatch> {
    check_texture_descriptors(
        &image.texture_descriptor,
        image.texture_view_descriptor.as_ref(),
        expected,
    )
}

/// Whether `image` is a flat single-layer 2D image with a filterable float format.
pub fn is_flat_2d_image(image: &Image) -> bool {
    check_image(image, TextureSlotExpectation::FLAT_2D_FLOAT).is_ok()
}

/// Returns a displayable path for a texture handle, falling back to its asset ID when unlabeled.
pub fn texture_path_label(handle: &Handle<Image>) -> String {
    match handle.path() {
        Some(path) => path.to_string(),
        None => format!("{:?}", handle.id()),
    }
}

/// Deduplicates mismatch warnings by `(model, slot, texture)`.
#[derive(Default)]
pub struct MismatchReporter {
    seen: HashSet<(String, String, String)>,
}

impl MismatchReporter {
    /// Records `(model, slot, texture)` and logs a warning the first time it is seen.
    /// Returns `true` when this call emitted the warning.
    pub fn record(
        &mut self,
        model: &str,
        slot: &str,
        texture: &str,
        mismatch: &TextureSlotMismatch,
    ) -> bool {
        let key = (model.to_owned(), slot.to_owned(), texture.to_owned());
        if !self.seen.insert(key) {
            return false;
        }
        warn!(
            model = model,
            slot = slot,
            texture = texture,
            reason = %mismatch,
            "rejected texture for material slot; keeping slot fallback"
        );
        true
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

fn global_reporter() -> &'static Mutex<MismatchReporter> {
    static REPORTER: OnceLock<Mutex<MismatchReporter>> = OnceLock::new();
    REPORTER.get_or_init(Mutex::default)
}

/// Logs a slot mismatch once per `(model, slot, texture)` for the process lifetime.
/// Returns `true` when this call emitted the warning.
pub fn report_mismatch(
    model: &str,
    slot: &str,
    texture: &str,
    mismatch: &TextureSlotMismatch,
) -> bool {
    let Ok(mut reporter) = global_reporter().lock() else {
        return false;
    };
    reporter.record(model, slot, texture, mismatch)
}

/// Checks one optional image handle against `expected`. If the image is loaded and mismatched,
/// logs once and returns `false` so the caller can clear the slot to its fallback.
/// Returns `true` when the handle is absent, still loading, or valid.
fn check_optional_slot(
    slot_handle: &mut Option<Handle<Image>>,
    images: &Assets<Image>,
    model: &str,
    slot: &str,
    expected: TextureSlotExpectation,
) -> bool {
    let Some(handle) = slot_handle.as_ref() else {
        return true;
    };
    let Some(image) = images.get(handle) else {
        return true;
    };
    match check_image(image, expected) {
        Ok(()) => true,
        Err(mismatch) => {
            let texture = texture_path_label(handle);
            report_mismatch(model, slot, &texture, &mismatch);
            *slot_handle = None;
            false
        }
    }
}

/// Sanitizes every texture slot on a [`StandardMaterial`] for GPU-safe binding (`D2`,
/// `FilterableFloat`). Clears mismatched slots to `None` (the slot's existing fallback) and logs
/// once per `(model, slot, texture)`. Returns how many slots were cleared.
pub fn sanitize_standard_material(
    material: &mut StandardMaterial,
    images: &Assets<Image>,
    model: &str,
) -> usize {
    let slots: [(&str, &mut Option<Handle<Image>>); 8] = [
        ("base_color", &mut material.base_color_texture),
        ("emissive", &mut material.emissive_texture),
        (
            "metallic_roughness",
            &mut material.metallic_roughness_texture,
        ),
        ("normal_map", &mut material.normal_map_texture),
        ("occlusion", &mut material.occlusion_texture),
        ("specular", &mut material.specular_texture),
        ("specular_tint", &mut material.specular_tint_texture),
        ("depth_map", &mut material.depth_map),
    ];
    let mut cleared = 0;
    for (slot, handle) in slots {
        if !check_optional_slot(
            handle,
            images,
            model,
            slot,
            TextureSlotExpectation::FLAT_2D_FLOAT,
        ) {
            cleared += 1;
        }
    }
    cleared
}

/// Sanitizes a [`SkyrimSkinExtension`]'s four 2D linear slots and clears the corresponding shader
/// flag bits when a slot falls back to `None`.
pub fn sanitize_skin_extension(
    extension: &mut SkyrimSkinExtension,
    images: &Assets<Image>,
    model: &str,
) -> usize {
    let mut cleared = 0;
    if !check_optional_slot(
        &mut extension.model_space_normal,
        images,
        model,
        "skin.model_space_normal",
        TextureSlotExpectation::FLAT_2D_LINEAR,
    ) {
        extension.settings.flags &= !SkyrimSkinFlags::MODEL_SPACE_NORMALS;
        cleared += 1;
    }
    if !check_optional_slot(
        &mut extension.specular,
        images,
        model,
        "skin.specular",
        TextureSlotExpectation::FLAT_2D_LINEAR,
    ) {
        extension.settings.flags &= !SkyrimSkinFlags::SPECULAR_MAP;
        cleared += 1;
    }
    let tint_ok = check_optional_slot(
        &mut extension.facegen_tint,
        images,
        model,
        "skin.facegen_tint",
        TextureSlotExpectation::FLAT_2D_LINEAR,
    );
    let detail_ok = check_optional_slot(
        &mut extension.facegen_detail,
        images,
        model,
        "skin.facegen_detail",
        TextureSlotExpectation::FLAT_2D_LINEAR,
    );
    if !tint_ok {
        cleared += 1;
    }
    if !detail_ok {
        cleared += 1;
    }
    if !tint_ok || !detail_ok {
        extension.facegen_tint = None;
        extension.facegen_detail = None;
        extension.settings.flags &= !SkyrimSkinFlags::FACEGEN;
    }
    cleared
}

/// Sanitizes an [`EffectPaletteMaterial`] (standard base + palette slot).
pub fn sanitize_effect_palette_material(
    material: &mut EffectPaletteMaterial,
    images: &Assets<Image>,
    model: &str,
) -> usize {
    let mut cleared = sanitize_standard_material(&mut material.base, images, model);
    if !material.extension.sanitize_palette(images, model) {
        cleared += 1;
    }
    cleared
}

/// Sanitizes a [`TerrainMaterial`] (standard base + quadrant layers, normals, and seam blend).
pub fn sanitize_terrain_material(
    material: &mut TerrainMaterial,
    images: &Assets<Image>,
    model: &str,
) -> usize {
    let mut cleared = sanitize_standard_material(&mut material.base, images, model);
    cleared += material.extension.sanitize_textures(images, model);
    cleared
}

/// Sanitizes a [`MergedTerrainMaterial`] (standard base + 2D array classes and seam blend).
pub fn sanitize_merged_terrain_material(
    material: &mut MergedTerrainMaterial,
    images: &Assets<Image>,
    model: &str,
) -> usize {
    let mut cleared = sanitize_standard_material(&mut material.base, images, model);
    cleared += material.extension.sanitize_textures(images, model);
    cleared
}

/// Sanitizes a [`WaterMaterial`] (standard base + reflection, normals, bed depth, and flow maps).
pub fn sanitize_water_material(
    material: &mut WaterMaterial,
    images: &Assets<Image>,
    model: &str,
) -> usize {
    let mut cleared = sanitize_standard_material(&mut material.base, images, model);
    cleared += material.extension.sanitize_textures(images, model);
    cleared
}

/// Sanitizes a [`NoisyTerrainLodMaterial`] (standard base + land noise texture).
pub(crate) fn sanitize_noisy_terrain_lod_material(
    material: &mut NoisyTerrainLodMaterial,
    images: &Assets<Image>,
    model: &str,
) -> usize {
    let mut cleared = sanitize_standard_material(&mut material.base, images, model);
    if !check_optional_slot(
        &mut material.extension.image,
        images,
        model,
        "terrain_lod.land_noise",
        TextureSlotExpectation::FLAT_2D_LINEAR,
    ) {
        material.extension.settings.flags.x = 0.0;
        cleared += 1;
    }
    cleared
}

/// Sanitizes an [`ObjectMaterial`] (standard base + object LOD normal atlas).
pub(crate) fn sanitize_object_lod_material(
    material: &mut ObjectMaterial,
    images: &Assets<Image>,
    model: &str,
) -> usize {
    let mut cleared = sanitize_standard_material(&mut material.base, images, model);
    if !material.extension.sanitize_normal(images, model) {
        cleared += 1;
    }
    cleared
}

fn sanitize_cloud_material(
    material: &mut CloudMaterial,
    images: &Assets<Image>,
    model: &str,
) -> usize {
    material.sanitize_texture(|texture| {
        check_optional_slot(
            texture,
            images,
            model,
            "clouds.layer",
            TextureSlotExpectation::FLAT_2D_LINEAR,
        )
    })
}

/// Helper used by material extensions that keep their texture fields private.
pub(crate) fn sanitize_slot(
    slot_handle: &mut Option<Handle<Image>>,
    images: &Assets<Image>,
    model: &str,
    slot: &str,
    expected: TextureSlotExpectation,
) -> bool {
    check_optional_slot(slot_handle, images, model, slot, expected)
}

/// Pre-extraction sanitization systems for every material store in the engine.
///
/// Runs in [`Last`] before `ExtractSchedule` so no material asset can reach the render world with
/// a loaded image whose dimension or format class would fault the GPU.
pub struct TextureBindingPlugin;

impl Plugin for TextureBindingPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            Last,
            (
                sanitize_store::<StandardMaterial, _>(
                    "StandardMaterial",
                    sanitize_standard_material,
                )
                .run_if(
                    resource_exists::<Assets<Image>>
                        .and_then(resource_exists::<Assets<StandardMaterial>>),
                ),
                sanitize_store::<NifDepthMaterial, _>("NifDepthMaterial", |mat, images, model| {
                    sanitize_standard_material(&mut mat.base, images, model)
                })
                .run_if(
                    resource_exists::<Assets<Image>>
                        .and_then(resource_exists::<Assets<NifDepthMaterial>>),
                ),
                sanitize_store::<EffectPaletteMaterial, _>(
                    "EffectPaletteMaterial",
                    sanitize_effect_palette_material,
                )
                .run_if(
                    resource_exists::<Assets<Image>>
                        .and_then(resource_exists::<Assets<EffectPaletteMaterial>>),
                ),
                sanitize_store::<EffectPaletteDepthMaterial, _>(
                    "EffectPaletteDepthMaterial",
                    |mat, images, model| {
                        sanitize_effect_palette_material(&mut mat.base, images, model)
                    },
                )
                .run_if(
                    resource_exists::<Assets<Image>>
                        .and_then(resource_exists::<Assets<EffectPaletteDepthMaterial>>),
                ),
                sanitize_store::<SkyrimSkinMaterial, _>(
                    "SkyrimSkinMaterial",
                    |mat, images, model| {
                        sanitize_standard_material(&mut mat.base, images, model)
                            + sanitize_skin_extension(&mut mat.extension, images, model)
                    },
                )
                .run_if(
                    resource_exists::<Assets<Image>>
                        .and_then(resource_exists::<Assets<SkyrimSkinMaterial>>),
                ),
                sanitize_store::<SkyrimSkinDepthMaterial, _>(
                    "SkyrimSkinDepthMaterial",
                    |mat, images, model| {
                        sanitize_standard_material(&mut mat.base.base, images, model)
                            + sanitize_skin_extension(&mut mat.base.extension, images, model)
                    },
                )
                .run_if(
                    resource_exists::<Assets<Image>>
                        .and_then(resource_exists::<Assets<SkyrimSkinDepthMaterial>>),
                ),
                sanitize_store::<TerrainMaterial, _>("TerrainMaterial", sanitize_terrain_material)
                    .run_if(
                        resource_exists::<Assets<Image>>
                            .and_then(resource_exists::<Assets<TerrainMaterial>>),
                    ),
                sanitize_store::<MergedTerrainMaterial, _>(
                    "MergedTerrainMaterial",
                    sanitize_merged_terrain_material,
                )
                .run_if(
                    resource_exists::<Assets<Image>>
                        .and_then(resource_exists::<Assets<MergedTerrainMaterial>>),
                ),
                sanitize_store::<WaterMaterial, _>("WaterMaterial", sanitize_water_material)
                    .run_if(
                        resource_exists::<Assets<Image>>
                            .and_then(resource_exists::<Assets<WaterMaterial>>),
                    ),
                sanitize_store::<NoisyTerrainLodMaterial, _>(
                    "NoisyTerrainLodMaterial",
                    sanitize_noisy_terrain_lod_material,
                )
                .run_if(
                    resource_exists::<Assets<Image>>
                        .and_then(resource_exists::<Assets<NoisyTerrainLodMaterial>>),
                ),
                sanitize_store::<ObjectMaterial, _>("ObjectMaterial", sanitize_object_lod_material)
                    .run_if(
                        resource_exists::<Assets<Image>>
                            .and_then(resource_exists::<Assets<ObjectMaterial>>),
                    ),
                crate::grass_render::sanitize_grass_primitives
                    .run_if(resource_exists::<Assets<Image>>),
            ),
        )
        .add_systems(
            Last,
            sanitize_store::<CloudMaterial, _>("CloudMaterial", sanitize_cloud_material).run_if(
                resource_exists::<Assets<Image>>.and_then(resource_exists::<Assets<CloudMaterial>>),
            ),
        );
    }
}

/// Checks whether a material handle needs a mutable borrow before touching `Assets<M>`, avoiding
/// spurious `AssetEvent::Modified` writes on valid materials.
#[allow(clippy::type_complexity)]
fn sanitize_store<M: Asset, F>(
    kind: &'static str,
    sanitize: F,
) -> impl FnMut(
    Res<Assets<Image>>,
    ResMut<Assets<M>>,
    MessageReader<AssetEvent<Image>>,
    MessageReader<AssetEvent<M>>,
    Option<Res<AssetServer>>,
) + 'static
where
    F: Fn(&mut M, &Assets<Image>, &str) -> usize + Copy + 'static,
{
    move |images, mut materials, mut image_events, mut material_events, server| {
        let images_changed = image_events.read().any(|event| {
            matches!(
                event,
                AssetEvent::Added { .. }
                    | AssetEvent::Modified { .. }
                    | AssetEvent::LoadedWithDependencies { .. }
            )
        });
        let changed_materials: Vec<AssetId<M>> = material_events
            .read()
            .filter_map(|event| match event {
                AssetEvent::Added { id }
                | AssetEvent::Modified { id }
                | AssetEvent::LoadedWithDependencies { id } => Some(*id),
                _ => None,
            })
            .collect();
        if !images_changed && changed_materials.is_empty() {
            return;
        }
        let ids: Vec<AssetId<M>> = if images_changed {
            materials.ids().collect()
        } else {
            changed_materials
        };
        for id in ids {
            // Check immutably first via `get_mut_untracked` or only mutate when a slot fails:
            // `Assets::get_mut` marks the asset modified even if unchanged, so we only trigger
            // change notification when `sanitize` actually clears at least one slot.
            let label = server
                .as_ref()
                .and_then(|server| server.get_path(id))
                .map(|path| path.to_string())
                .unwrap_or_else(|| format!("{kind}({id:?})"));
            let Some(material) = materials.get_mut_untracked(id) else {
                continue;
            };
            if sanitize(material, &images, &label) > 0 {
                // Re-borrow through `get_mut` so Bevy emits `AssetEvent::Modified` and rebuilds
                // the bind group with the fallback texture.
                let _ = materials.get_mut(id);
            }
        }
    }
}

#[cfg(test)]
mod tests;
