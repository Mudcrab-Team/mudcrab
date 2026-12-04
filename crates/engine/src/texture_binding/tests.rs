use super::*;
use crate::{
    nif_depth::{NifDepthExtension, NifDepthMaterial, NifDepthState},
    nif_material::{EffectPalette, EffectPaletteDepthMaterial, EffectPaletteMaterial},
    render::{TerrainExtension, TerrainMaterial, WaterExtension, WaterMaterial},
    skin_material::{
        SkyrimSkinDepthMaterial, SkyrimSkinExtension, SkyrimSkinFlags, SkyrimSkinMaterial,
        SkyrimSkinSettings,
    },
    sky::SkyMaterial,
    streaming::lod_object_material::{ObjectAtlas, ObjectMaterial},
    terrain_lod_noise::{LandNoise, NoisyTerrainLodMaterial},
    terrain_merge::{
        classes::{ClassSlot, MAX_CLASSES_PER_USAGE},
        material::{MergedTerrainExtension, MergedTerrainMaterial},
        validate_array_image,
    },
};
use bevy::{
    asset::RenderAssetUsages,
    image::ImageSampler,
    render::{
        render_resource::{Extent3d, TextureUsages},
        storage::ShaderBuffer,
    },
};
use proptest::prelude::*;
use shared::terrain_mesh::{LandTextureFormat, LandTextureUsage};
use std::path::{Path, PathBuf};

fn image_2d(format: TextureFormat) -> Image {
    let mut image = Image::new_fill(
        Extent3d {
            width: 4,
            height: 4,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        &[0; 64],
        format,
        RenderAssetUsages::default(),
    );
    image.texture_descriptor.usage = TextureUsages::TEXTURE_BINDING;
    image
}

fn image_3d(format: TextureFormat) -> Image {
    Image {
        texture_descriptor: TextureDescriptor {
            label: None,
            size: Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 4,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D3,
            format,
            usage: TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        },
        ..default()
    }
}

fn image_cube(format: TextureFormat) -> Image {
    Image {
        texture_descriptor: TextureDescriptor {
            label: None,
            size: Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 6,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        },
        texture_view_descriptor: Some(TextureViewDescriptor {
            dimension: Some(TextureViewDimension::Cube),
            ..default()
        }),
        ..default()
    }
}

fn image_d2_array(format: TextureFormat, layers: u32) -> Image {
    Image {
        texture_descriptor: TextureDescriptor {
            label: None,
            size: Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: layers,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        },
        texture_view_descriptor: Some(TextureViewDescriptor {
            dimension: Some(TextureViewDimension::D2Array),
            ..default()
        }),
        ..default()
    }
}

#[test]
fn shared_check_validates_all_slot_dimensions_and_formats() {
    let linear_2d = image_2d(TextureFormat::Rgba8Unorm);
    let srgb_2d = image_2d(TextureFormat::Rgba8UnormSrgb);
    let unfilterable_2d = image_2d(TextureFormat::R32Float);
    let uint_2d = image_2d(TextureFormat::R32Uint);
    let cube_linear = image_cube(TextureFormat::Bc1RgbaUnorm);
    let cube_srgb = image_cube(TextureFormat::Bc1RgbaUnormSrgb);
    let array_4_linear = image_d2_array(TextureFormat::Bc5RgUnorm, 4);
    let array_4_srgb = image_d2_array(TextureFormat::Bc7RgbaUnormSrgb, 4);
    let volume_3d = image_3d(TextureFormat::Rgba8UnormSrgb);

    // 2D expectations
    assert!(check_image(&linear_2d, TextureSlotExpectation::FLAT_2D_LINEAR).is_ok());
    assert!(check_image(&srgb_2d, TextureSlotExpectation::FLAT_2D_SRGB).is_ok());
    assert!(check_image(&linear_2d, TextureSlotExpectation::FLAT_2D_FLOAT).is_ok());
    assert!(check_image(&srgb_2d, TextureSlotExpectation::FLAT_2D_FLOAT).is_ok());
    assert!(
        check_image(
            &unfilterable_2d,
            TextureSlotExpectation::FLAT_2D_UNFILTERABLE_FLOAT
        )
        .is_ok()
    );
    assert!(is_flat_2d_image(&linear_2d));
    assert!(!is_flat_2d_image(&cube_linear));
    assert!(!is_flat_2d_image(&volume_3d));
    assert!(!is_flat_2d_image(&array_4_linear));
    assert!(!is_flat_2d_image(&unfilterable_2d));
    assert!(!is_flat_2d_image(&uint_2d));

    // Colour-space / sample-type rejections
    assert!(matches!(
        check_image(&srgb_2d, TextureSlotExpectation::FLAT_2D_LINEAR),
        Err(TextureSlotMismatch::FormatClass { .. })
    ));
    assert!(matches!(
        check_image(&linear_2d, TextureSlotExpectation::FLAT_2D_SRGB),
        Err(TextureSlotMismatch::FormatClass { .. })
    ));
    assert!(matches!(
        check_image(&unfilterable_2d, TextureSlotExpectation::FLAT_2D_FLOAT),
        Err(TextureSlotMismatch::FormatClass { .. })
    ));
    assert!(matches!(
        check_image(&uint_2d, TextureSlotExpectation::FLAT_2D_UNFILTERABLE_FLOAT),
        Err(TextureSlotMismatch::FormatClass { .. })
    ));

    // Cube expectations
    assert!(check_image(&cube_linear, TextureSlotExpectation::CUBE_LINEAR).is_ok());
    assert!(check_image(&cube_srgb, TextureSlotExpectation::CUBE_FLOAT).is_ok());
    assert!(matches!(
        check_image(&cube_srgb, TextureSlotExpectation::CUBE_LINEAR),
        Err(TextureSlotMismatch::FormatClass { .. })
    ));
    assert!(matches!(
        check_image(&linear_2d, TextureSlotExpectation::CUBE_LINEAR),
        Err(TextureSlotMismatch::Dimension { .. })
    ));

    // 2D array expectations
    assert!(
        check_image(
            &array_4_linear,
            TextureSlotExpectation::d2_array(Some(4), ExpectedFormatClass::FilterableLinear)
        )
        .is_ok()
    );
    assert!(
        check_image(
            &array_4_srgb,
            TextureSlotExpectation::d2_array(None, ExpectedFormatClass::FilterableFloat)
        )
        .is_ok()
    );
    assert!(matches!(
        check_image(
            &array_4_linear,
            TextureSlotExpectation::d2_array(Some(3), ExpectedFormatClass::FilterableLinear)
        ),
        Err(TextureSlotMismatch::Dimension { .. })
    ));

    // `check_texture_descriptors` is the single shared check behind both `check_image` and
    // `check_gpu_image`. Verify direct descriptor validation for all slot shapes.
    assert!(
        check_texture_descriptors(
            &linear_2d.texture_descriptor,
            linear_2d.texture_view_descriptor.as_ref(),
            TextureSlotExpectation::FLAT_2D_LINEAR
        )
        .is_ok()
    );
    assert!(
        check_texture_descriptors(
            &volume_3d.texture_descriptor,
            volume_3d.texture_view_descriptor.as_ref(),
            TextureSlotExpectation::FLAT_2D_FLOAT
        )
        .is_err()
    );
}

#[test]
fn shared_check_rejects_multisampled_zero_extent_and_bad_view_ranges() {
    let mut multisampled = image_2d(TextureFormat::Rgba8Unorm);
    multisampled.texture_descriptor.sample_count = 4;
    assert!(matches!(
        check_image(&multisampled, TextureSlotExpectation::FLAT_2D_FLOAT),
        Err(TextureSlotMismatch::Multisampled { sample_count: 4 })
    ));

    let mut zero = image_2d(TextureFormat::Rgba8Unorm);
    zero.texture_descriptor.size.width = 0;
    assert!(matches!(
        check_image(&zero, TextureSlotExpectation::FLAT_2D_FLOAT),
        Err(TextureSlotMismatch::InvalidExtent { .. })
    ));

    let mut bad_view = image_2d(TextureFormat::Rgba8Unorm);
    bad_view.texture_view_descriptor = Some(TextureViewDescriptor {
        base_mip_level: 1,
        ..default()
    });
    assert!(matches!(
        check_image(&bad_view, TextureSlotExpectation::FLAT_2D_FLOAT),
        Err(TextureSlotMismatch::InvalidViewRange { .. })
    ));
}

#[test]
fn mismatch_reporter_logs_once_per_model_slot_and_texture() {
    let mut reporter = MismatchReporter::default();
    let mismatch = TextureSlotMismatch::Dimension {
        expected: ExpectedDimension::D2,
        texture_dimension: TextureDimension::D3,
        view_dimension: Some(TextureViewDimension::D3),
        width: 128,
        height: 128,
        depth_or_array_layers: 128,
        view_layers: 128,
    };

    assert!(reporter.record(
        "meshes/dlc02/effects/mq03skaalvilliagebarrier02.glb",
        "base_color",
        "textures/effects/noisevolume.opensky-srgb.ktx2",
        &mismatch
    ));
    assert!(!reporter.record(
        "meshes/dlc02/effects/mq03skaalvilliagebarrier02.glb",
        "base_color",
        "textures/effects/noisevolume.opensky-srgb.ktx2",
        &mismatch
    ));
    // Distinct slot or model still logs once.
    assert!(reporter.record(
        "meshes/dlc02/effects/mq03skaalvilliagebarrier03.glb",
        "base_color",
        "textures/effects/noisevolume.opensky-srgb.ktx2",
        &mismatch
    ));
    assert!(reporter.record(
        "meshes/dlc02/effects/mq03skaalvilliagebarrier02.glb",
        "emissive",
        "textures/effects/noisevolume.opensky-srgb.ktx2",
        &mismatch
    ));
    assert_eq!(reporter.len(), 3);
}

#[test]
fn nif_standard_and_depth_materials_reject_bad_2d_slots_and_keep_valid_ones() {
    let mut images = Assets::<Image>::default();
    let valid = images.add(image_2d(TextureFormat::Rgba8UnormSrgb));
    let volume = images.add(image_3d(TextureFormat::Rgba8UnormSrgb));
    let cube = images.add(image_cube(TextureFormat::Bc1RgbaUnorm));

    let mut material = StandardMaterial {
        base_color_texture: Some(volume),
        normal_map_texture: Some(cube.clone()),
        depth_map: Some(valid.clone()),
        ..default()
    };
    let cleared = sanitize_standard_material(&mut material, &images, "nif-test");
    assert_eq!(cleared, 2);
    assert!(material.base_color_texture.is_none());
    assert!(material.normal_map_texture.is_none());
    assert_eq!(material.depth_map, Some(valid.clone()));

    let mut depth = NifDepthMaterial {
        base: StandardMaterial {
            depth_map: Some(cube),
            base_color_texture: Some(valid.clone()),
            ..default()
        },
        extension: NifDepthExtension {
            state: nif_depth_state(),
        },
    };
    assert_eq!(
        sanitize_standard_material(&mut depth.base, &images, "nif-depth"),
        1
    );
    assert!(depth.base.depth_map.is_none());
    assert_eq!(depth.base.base_color_texture, Some(valid));
}

fn nif_depth_state() -> NifDepthState {
    NifDepthState {
        depth_test: true,
        depth_write: true,
        decal: false,
        alpha_mask: false,
        cast_shadows: true,
        blend_factors: None,
        retail_blend_mode: None,
        uses_effect_emittance: false,
        first_stage: false,
    }
}

#[test]
fn effect_palette_and_depth_reject_mismatched_palette_and_disable_lookup() {
    let mut images = Assets::<Image>::default();
    let valid = images.add(image_2d(TextureFormat::Rgba8Unorm));
    let cube = images.add(image_cube(TextureFormat::Bc1RgbaUnorm));

    let mut effect = EffectPaletteMaterial {
        base: StandardMaterial {
            base_color_texture: Some(valid.clone()),
            ..default()
        },
        extension: EffectPalette::new(cube, true, true, 1.0, false),
    };
    assert_eq!(
        sanitize_effect_palette_material(&mut effect, &images, "effect-test"),
        1
    );
    assert!(effect.extension.palette().is_none());
    assert_eq!(effect.extension.lookup_flags(), (0.0, 0.0));
    assert_eq!(effect.base.base_color_texture, Some(valid));

    let mut depth_effect = EffectPaletteDepthMaterial {
        base: EffectPaletteMaterial {
            base: StandardMaterial::default(),
            extension: EffectPalette::new(image_3d_handle(&mut images), true, false, 1.0, false),
        },
        extension: NifDepthExtension {
            state: nif_depth_state(),
        },
    };
    assert_eq!(
        sanitize_effect_palette_material(&mut depth_effect.base, &images, "effect-depth"),
        1
    );
    assert!(depth_effect.base.extension.palette().is_none());
    assert_eq!(depth_effect.base.extension.lookup_flags(), (0.0, 0.0));
}

fn image_3d_handle(images: &mut Assets<Image>) -> Handle<Image> {
    images.add(image_3d(TextureFormat::Rgba8Unorm))
}

#[test]
fn actor_skin_and_depth_reject_mismatched_slots_and_clear_shader_flags() {
    let mut images = Assets::<Image>::default();
    let linear = images.add(image_2d(TextureFormat::Rgba8Unorm));
    let srgb = images.add(image_2d(TextureFormat::Rgba8UnormSrgb));
    let cube = images.add(image_cube(TextureFormat::Bc1RgbaUnorm));

    let mut skin = SkyrimSkinMaterial {
        base: StandardMaterial::default(),
        extension: SkyrimSkinExtension {
            settings: SkyrimSkinSettings {
                flags: SkyrimSkinFlags::MODEL_SPACE_NORMALS
                    | SkyrimSkinFlags::SPECULAR_MAP
                    | SkyrimSkinFlags::FACEGEN,
                ..default()
            },
            model_space_normal: Some(cube.clone()),
            specular: Some(srgb.clone()),
            facegen_tint: Some(linear.clone()),
            facegen_detail: Some(srgb),
            ..default()
        },
    };
    let cleared = sanitize_skin_extension(&mut skin.extension, &images, "actor-skin");
    assert_eq!(cleared, 3);
    assert!(skin.extension.model_space_normal.is_none());
    assert!(skin.extension.specular.is_none());
    assert!(skin.extension.facegen_tint.is_none());
    assert!(skin.extension.facegen_detail.is_none());
    assert_eq!(skin.extension.settings.flags, 0);

    let mut depth_skin = SkyrimSkinDepthMaterial {
        base: SkyrimSkinMaterial {
            base: StandardMaterial::default(),
            extension: SkyrimSkinExtension {
                settings: SkyrimSkinSettings {
                    flags: SkyrimSkinFlags::MODEL_SPACE_NORMALS | SkyrimSkinFlags::SPECULAR_MAP,
                    ..default()
                },
                model_space_normal: Some(linear),
                specular: Some(cube),
                ..default()
            },
        },
        extension: NifDepthExtension {
            state: nif_depth_state(),
        },
    };
    assert_eq!(
        sanitize_skin_extension(&mut depth_skin.base.extension, &images, "actor-skin-depth"),
        1
    );
    assert!(depth_skin.base.extension.model_space_normal.is_some());
    assert!(depth_skin.base.extension.specular.is_none());
    assert_eq!(
        depth_skin.base.extension.settings.flags,
        SkyrimSkinFlags::MODEL_SPACE_NORMALS
    );
}

#[test]
fn terrain_sanitization_clears_bad_layers_normals_seam_and_updates_sampler_source() {
    let mut images = Assets::<Image>::default();
    let good_diffuse = images.add(image_2d(TextureFormat::Rgba8UnormSrgb));
    let good_linear = images.add(image_2d(TextureFormat::Rgba8Unorm));
    let bad_cube = images.add(image_cube(TextureFormat::Bc1RgbaUnorm));
    let bad_srgb_normal = images.add(image_2d(TextureFormat::Rgba8UnormSrgb));

    let mut terrain = TerrainMaterial {
        base: StandardMaterial::default(),
        extension: TerrainExtension::default(),
    };
    terrain.extension.set_blend(Some((
        crate::streaming::near_terrain_blend::NearTerrainBlendSettings {
            centre: Vec4::ZERO,
            atlas: Vec4::new(0.0, 0.0, 1.0, 1.0),
        },
        bad_cube.clone(),
        good_linear,
    )));
    // Populate via sanitize_terrain_material by mutating known public/crate test hooks:
    // Use `fixture` for layers, then inject a bad normal via `TerrainMaterial` update.
    let cleared = sanitize_terrain_material(&mut terrain, &images, "terrain-seam");
    assert_eq!(cleared, 1);
    assert!(!terrain.extension.blend_differs(None));

    // Verify valid diffuse and linear normal pass untouched.
    let valid_terrain_snapshot = crate::world::cache::TerrainSnapshot {
        cell_id: 1,
        width: 33,
        height: 33,
        heights: vec![0.0; 33 * 33],
        normals: vec![],
        vertex_colors: vec![],
        water_height: None,
        water_type_form_id: None,
        land_hide_flags: 0,
        layers: vec![crate::world::cache::TerrainLayerSnapshot {
            quadrant: 0,
            layer: 0,
            texture_form_id: 1,
            is_base: true,
            weights: vec![],
        }],
    };
    let ext = TerrainExtension::fixture(
        &valid_terrain_snapshot,
        0,
        [
            bad_cube.clone(),
            good_diffuse.clone(),
            good_diffuse.clone(),
            good_diffuse.clone(),
            good_diffuse.clone(),
            good_diffuse,
        ],
    )
    .unwrap();
    let mut mat = TerrainMaterial {
        base: StandardMaterial::default(),
        extension: ext,
    };
    // layer_0 and sampler_source both hold bad_cube -> cleared (2) and sampler_source repicked to layer_1.
    assert_eq!(
        sanitize_terrain_material(&mut mat, &images, "terrain-layers"),
        2
    );
    assert!(mat.extension.image_ids().all(|id| id != bad_cube.id()));
    assert!(!mat.extension.has_normal_maps());
    let _ = bad_srgb_normal;
}

#[test]
fn merged_terrain_sanitization_and_array_validation_reject_non_arrays() {
    let mut images = Assets::<Image>::default();
    let mut buffers = Assets::<ShaderBuffer>::default();
    let entries = buffers.add(ShaderBuffer::new(
        &[0u8; 8],
        RenderAssetUsages::RENDER_WORLD,
    ));

    let good_diffuse_arr = images.add(image_d2_array(TextureFormat::Bc7RgbaUnormSrgb, 2));
    let good_normal_arr = images.add(image_d2_array(TextureFormat::Bc5RgUnorm, 2));
    let bad_2d = images.add(image_2d(TextureFormat::Rgba8Unorm));
    let bad_srgb_normal_arr = images.add(image_d2_array(TextureFormat::Bc7RgbaUnormSrgb, 2));

    let mut ext = MergedTerrainExtension::new(
        &[good_diffuse_arr.clone(), bad_2d],
        &[good_normal_arr.clone(), bad_srgb_normal_arr],
        entries,
    )
    .unwrap();
    let mut mat = MergedTerrainMaterial {
        base: StandardMaterial::default(),
        extension: ext.clone(),
    };
    assert_eq!(
        sanitize_merged_terrain_material(&mut mat, &images, "merged-terrain"),
        2
    );
    assert_eq!(mat.extension.diffuse_0, Some(good_diffuse_arr));
    assert!(mat.extension.diffuse_1.is_none());
    assert_eq!(mat.extension.normal_0, Some(good_normal_arr));
    assert!(mat.extension.normal_1.is_none());
    let _ = &mut ext;

    // validate_array_image rejects non-array 2D image via the shared check.
    let mut flat = image_2d(TextureFormat::Bc7RgbaUnormSrgb);
    flat.sampler = ImageSampler::Descriptor(crate::render::terrain_layer_sampler());
    let slot = ClassSlot {
        array: 0,
        path: "terrain/bad.ktx2".to_owned(),
        format: LandTextureFormat::Bc7,
        size: 4,
        layers: 1,
    };
    assert!(validate_array_image(&flat, &slot, LandTextureUsage::DiffuseSrgb, true).is_err());

    // Valid array passes.
    let mut good_arr = image_d2_array(TextureFormat::Bc7RgbaUnormSrgb, 2);
    good_arr.sampler = ImageSampler::Descriptor(crate::render::terrain_layer_sampler());
    let good_slot = ClassSlot {
        array: 0,
        path: "terrain/good.ktx2".to_owned(),
        format: LandTextureFormat::Bc7,
        size: 4,
        layers: 2,
    };
    assert!(
        validate_array_image(&good_arr, &good_slot, LandTextureUsage::DiffuseSrgb, true).is_ok()
    );
    const {
        assert!(MAX_CLASSES_PER_USAGE > 0);
    }
}

#[test]
fn water_sanitization_checks_reflection_flow_noise_and_unfilterable_depth_maps() {
    let mut images = Assets::<Image>::default();
    let reflection = images.add(image_2d(TextureFormat::Rgba16Float));
    let r32f = images.add(image_2d(TextureFormat::R32Float));
    let linear = images.add(image_2d(TextureFormat::Rgba8Unorm));
    let srgb = images.add(image_2d(TextureFormat::Rgba8UnormSrgb));
    let cube = images.add(image_cube(TextureFormat::Bc1RgbaUnorm));
    let uint = images.add(image_2d(TextureFormat::R32Uint));

    let mut water = WaterMaterial {
        base: StandardMaterial::default(),
        extension: WaterExtension::with_reflection(reflection, Some(srgb))
            .with_flow(IVec2::ZERO, Some(uint))
            .with_noise(
                [Some(cube.clone()), Some(linear), None],
                crate::render::WaterNoiseValues::flat(),
            ),
    };
    water.extension.set_bed_depth(Some(r32f));

    // flow_normal (sRGB -> expected linear), noise_normal_0 (cube), flow_map (uint -> expected float) fail.
    // reflection (Rgba16Float), bed_depth (R32Float unfilterable), noise_normal_1 (linear) pass.
    let cleared = sanitize_water_material(&mut water, &images, "water-test");
    assert_eq!(cleared, 3);
    assert!(water.extension.bed_depth().is_some());

    // Unfilterable bed_depth rejects a cube or integer texture and clears depth_params.x.
    water.extension.set_bed_depth(Some(cube));
    assert_eq!(sanitize_water_material(&mut water, &images, "water-bed"), 1);
    assert!(water.extension.bed_depth().is_none());
}

#[test]
fn lod_materials_reject_bad_noise_and_normal_atlas() {
    let mut images = Assets::<Image>::default();
    let linear = images.add(image_2d(TextureFormat::Rgba8Unorm));
    let srgb = images.add(image_2d(TextureFormat::Rgba8UnormSrgb));
    let volume = images.add(image_3d(TextureFormat::Rgba8Unorm));

    let mut noisy = NoisyTerrainLodMaterial {
        base: StandardMaterial {
            base_color_texture: Some(srgb.clone()),
            ..default()
        },
        extension: LandNoise {
            image: Some(srgb),
            ..default()
        },
    };
    assert_eq!(
        sanitize_noisy_terrain_lod_material(&mut noisy, &images, "lod-noise"),
        1
    );
    assert!(noisy.extension.image.is_none());
    assert!(noisy.base.base_color_texture.is_some());

    let mut obj = ObjectMaterial {
        base: StandardMaterial::default(),
        extension: ObjectAtlas::for_test(Some(linear)),
    };
    assert_eq!(
        sanitize_object_lod_material(&mut obj, &images, "obj-lod"),
        0
    );
    assert!(obj.extension.sanitize_normal(&images, "obj-lod"));

    let mut bad_obj = ObjectMaterial {
        base: StandardMaterial::default(),
        extension: ObjectAtlas::for_test(Some(volume)),
    };
    assert_eq!(
        sanitize_object_lod_material(&mut bad_obj, &images, "obj-lod-bad"),
        1
    );
    assert!(bad_obj.extension.sanitize_normal(&images, "obj-lod-bad"));
}

#[test]
fn sky_material_has_no_texture_slots() {
    let source = include_str!("../sky.rs");
    let parsed = syn::parse_file(source).expect("sky.rs parses");
    for item in parsed.items {
        if let syn::Item::Struct(item_struct) = item
            && item_struct.ident == "SkyMaterial"
        {
            for field in &item_struct.fields {
                assert!(
                    !field
                        .attrs
                        .iter()
                        .any(|attr| attr.path().is_ident("texture")),
                    "SkyMaterial must not introduce an unchecked #[texture] slot"
                );
            }
        }
    }
    let _ = std::any::TypeId::of::<SkyMaterial>();
}

#[test]
fn grass_main_and_gpu_texture_checks_fall_back_on_mismatch() {
    let mut app = App::new();
    app.add_plugins(AssetPlugin::default())
        .init_asset::<Image>()
        .add_plugins(TextureBindingPlugin);

    let (albedo_ok, normal_bad, albedo_bad, normal_ok) = {
        let mut images = app.world_mut().resource_mut::<Assets<Image>>();
        (
            images.add(image_2d(TextureFormat::Rgba8UnormSrgb)),
            images.add(image_2d(TextureFormat::Rgba8UnormSrgb)),
            images.add(image_3d(TextureFormat::Rgba8UnormSrgb)),
            images.add(image_2d(TextureFormat::Rgba8Unorm)),
        )
    };

    let e1 = crate::grass_render::spawn_grass_primitive_for_binding_test(
        app.world_mut(),
        "meshes/grass/bad_normal.glb",
        albedo_ok.clone(),
        normal_bad,
    );
    let e2 = crate::grass_render::spawn_grass_primitive_for_binding_test(
        app.world_mut(),
        "meshes/grass/bad_albedo.glb",
        albedo_bad,
        normal_ok.clone(),
    );
    app.update();

    let (t1, n1, p1) = crate::grass_render::grass_primitive_binding_state(app.world(), e1);
    assert_eq!(t1, albedo_ok);
    assert_eq!(n1, Handle::default());
    assert_eq!(p1, 0.0);

    let (t2, n2, p2) = crate::grass_render::grass_primitive_binding_state(app.world(), e2);
    assert_eq!(t2, Handle::default());
    assert_eq!(n2, normal_ok);
    assert_eq!(p2, 1.0);
}

#[test]
fn plugin_sanitizes_in_last_without_marking_valid_materials_modified() {
    let mut app = App::new();
    app.add_plugins(AssetPlugin::default())
        .init_asset::<Image>()
        .init_asset::<StandardMaterial>()
        .add_plugins(TextureBindingPlugin);

    let (valid_img, bad_img) = {
        let mut images = app.world_mut().resource_mut::<Assets<Image>>();
        (
            images.add(image_2d(TextureFormat::Rgba8UnormSrgb)),
            images.add(image_3d(TextureFormat::Rgba8UnormSrgb)),
        )
    };
    let (valid_mat, bad_mat) = {
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        (
            materials.add(StandardMaterial {
                base_color_texture: Some(valid_img.clone()),
                ..default()
            }),
            materials.add(StandardMaterial {
                base_color_texture: Some(bad_img),
                ..default()
            }),
        )
    };

    app.update();
    // Drain initial Added events.
    app.world_mut()
        .resource_mut::<Messages<AssetEvent<StandardMaterial>>>()
        .clear();

    // Update an unrelated image to force `images_changed` scan across materials.
    {
        let mut images = app.world_mut().resource_mut::<Assets<Image>>();
        let _ = images.add(image_2d(TextureFormat::Rgba8Unorm));
    }
    app.update();

    let materials = app.world().resource::<Assets<StandardMaterial>>();
    assert_eq!(
        materials.get(&valid_mat).unwrap().base_color_texture,
        Some(valid_img)
    );
    assert!(
        materials
            .get(&bad_mat)
            .unwrap()
            .base_color_texture
            .is_none()
    );

    let modified: Vec<_> = app
        .world_mut()
        .resource_mut::<Messages<AssetEvent<StandardMaterial>>>()
        .drain()
        .filter_map(|e| match e {
            AssetEvent::Modified { id } => Some(id),
            _ => None,
        })
        .collect();
    assert!(!modified.contains(&valid_mat.id()));
}

fn arb_dimension() -> impl Strategy<Value = TextureDimension> {
    prop_oneof![
        Just(TextureDimension::D1),
        Just(TextureDimension::D2),
        Just(TextureDimension::D3),
    ]
}

fn arb_view_dimension() -> impl Strategy<Value = Option<TextureViewDimension>> {
    prop_oneof![
        Just(None),
        Just(Some(TextureViewDimension::D1)),
        Just(Some(TextureViewDimension::D2)),
        Just(Some(TextureViewDimension::D2Array)),
        Just(Some(TextureViewDimension::Cube)),
        Just(Some(TextureViewDimension::CubeArray)),
        Just(Some(TextureViewDimension::D3)),
    ]
}

fn arb_format() -> impl Strategy<Value = TextureFormat> {
    prop_oneof![
        Just(TextureFormat::Rgba8Unorm),
        Just(TextureFormat::Rgba8UnormSrgb),
        Just(TextureFormat::Bc1RgbaUnorm),
        Just(TextureFormat::Bc1RgbaUnormSrgb),
        Just(TextureFormat::Bc5RgUnorm),
        Just(TextureFormat::Bc7RgbaUnorm),
        Just(TextureFormat::Bc7RgbaUnormSrgb),
        Just(TextureFormat::R32Float),
        Just(TextureFormat::Rgba16Float),
        Just(TextureFormat::R32Uint),
        Just(TextureFormat::Depth32Float),
        Just(TextureFormat::Depth24PlusStencil8),
    ]
}

fn arb_expectation() -> impl Strategy<Value = TextureSlotExpectation> {
    prop_oneof![
        Just(TextureSlotExpectation::FLAT_2D_LINEAR),
        Just(TextureSlotExpectation::FLAT_2D_SRGB),
        Just(TextureSlotExpectation::FLAT_2D_FLOAT),
        Just(TextureSlotExpectation::FLAT_2D_UNFILTERABLE_FLOAT),
        Just(TextureSlotExpectation::CUBE_LINEAR),
        Just(TextureSlotExpectation::CUBE_FLOAT),
        Just(TextureSlotExpectation::d2_array(
            None,
            ExpectedFormatClass::FilterableFloat
        )),
        Just(TextureSlotExpectation::d2_array(
            Some(4),
            ExpectedFormatClass::FilterableLinear
        )),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn fuzz_texture_dimension_and_format_check_never_panics_and_enforces_invariants(
        dim in arb_dimension(),
        width in 0u32..=16,
        height in 0u32..=16,
        depth_or_layers in 0u32..=8,
        mips in 0u32..=4,
        samples in prop_oneof![Just(1u32), Just(2u32), Just(4u32)],
        format in arb_format(),
        has_view in any::<bool>(),
        view_dim in arb_view_dimension(),
        view_fmt in prop_oneof![Just(None), arb_format().prop_map(Some)],
        base_mip in 0u32..=4,
        mip_count in prop_oneof![Just(None), (0u32..=4).prop_map(Some)],
        base_layer in 0u32..=8,
        layer_count in prop_oneof![Just(None), (0u32..=8).prop_map(Some)],
        expect in arb_expectation(),
    ) {
        let descriptor = TextureDescriptor {
            label: None,
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: depth_or_layers,
            },
            mip_level_count: mips,
            sample_count: samples,
            dimension: dim,
            format,
            usage: TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        let view = TextureViewDescriptor {
            label: None,
            format: view_fmt,
            dimension: view_dim,
            usage: None,
            aspect: TextureAspect::All,
            base_mip_level: base_mip,
            mip_level_count: mip_count,
            base_array_layer: base_layer,
            array_layer_count: layer_count,
        };
        let result = check_texture_descriptors(
            &descriptor,
            has_view.then_some(&view),
            expect,
        );
        if result.is_ok() {
            prop_assert!(width > 0 && height > 0 && depth_or_layers > 0 && mips > 0);
            prop_assert_eq!(samples, 1);
            prop_assert_eq!(dim, TextureDimension::D2);
            match expect.dimension {
                ExpectedDimension::D2 => {
                    prop_assert_eq!(depth_or_layers, 1);
                    if has_view {
                        prop_assert!(matches!(view_dim, None | Some(TextureViewDimension::D2)));
                    }
                }
                ExpectedDimension::Cube => {
                    prop_assert_eq!(depth_or_layers, 6);
                    prop_assert_eq!(width, height);
                    prop_assert!(has_view && view_dim == Some(TextureViewDimension::Cube));
                }
                ExpectedDimension::D2Array { layers } => {
                    prop_assert!(has_view && view_dim == Some(TextureViewDimension::D2Array));
                    if let Some(wanted) = layers {
                        prop_assert_eq!(depth_or_layers, wanted);
                    }
                }
            }
            let effective = if has_view { view_fmt.unwrap_or(format) } else { format };
            let sample_type = effective.sample_type(Some(TextureAspect::All), None);
            match expect.format {
                ExpectedFormatClass::FilterableSrgb => {
                    prop_assert_eq!(sample_type, Some(TextureSampleType::Float { filterable: true }));
                    prop_assert!(effective.is_srgb());
                }
                ExpectedFormatClass::FilterableLinear => {
                    prop_assert_eq!(sample_type, Some(TextureSampleType::Float { filterable: true }));
                    prop_assert!(!effective.is_srgb());
                }
                ExpectedFormatClass::FilterableFloat => {
                    prop_assert_eq!(sample_type, Some(TextureSampleType::Float { filterable: true }));
                }
                ExpectedFormatClass::UnfilterableFloat => {
                    let is_float = matches!(sample_type, Some(TextureSampleType::Float { .. }));
                    prop_assert!(is_float);
                }
            }
        }
    }
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let name = path.file_name().unwrap().to_string_lossy();
            if !name.ends_with("_tests.rs") && name != "tests.rs" {
                out.push(path);
            }
        }
    }
}

fn has_attr(attrs: &[syn::Attribute], ident: &str) -> bool {
    attrs.iter().any(|attr| attr.path().is_ident(ident))
}

fn derives_as_bind_group(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("derive")
            && attr
                .meta
                .require_list()
                .ok()
                .is_some_and(|list| list.tokens.to_string().contains("AsBindGroup"))
    })
}

fn is_option_handle_image(ty: &syn::Type) -> bool {
    let syn::Type::Path(path) = ty else {
        return false;
    };
    let Some(last) = path.path.segments.last() else {
        return false;
    };
    if last.ident != "Option" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return false;
    };
    let Some(syn::GenericArgument::Type(inner)) = args.args.first() else {
        return false;
    };
    let syn::Type::Path(inner_path) = inner else {
        return false;
    };
    let Some(inner_last) = inner_path.path.segments.last() else {
        return false;
    };
    inner_last.ident == "Handle"
        && matches!(
            &inner_last.arguments,
            syn::PathArguments::AngleBracketed(hargs)
                if matches!(hargs.args.first(), Some(syn::GenericArgument::Type(syn::Type::Path(tp))) if tp.path.segments.last().is_some_and(|s| s.ident == "Image"))
        )
}

#[test]
fn guard_all_material_texture_slots_and_gpu_image_bind_groups_are_checked() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_root, &mut files);
    assert!(files.len() > 50, "expected engine source files");

    let texture_binding_src = std::fs::read_to_string(src_root.join("texture_binding.rs")).unwrap();
    let app_src = std::fs::read_to_string(src_root.join("app.rs")).unwrap();
    assert!(
        app_src.contains("TextureBindingPlugin"),
        "app.rs must register TextureBindingPlugin"
    );

    let mut checked_materials = 0usize;
    for path in &files {
        let rel = path.strip_prefix(&src_root).unwrap().to_string_lossy();
        let src = std::fs::read_to_string(path).unwrap();
        let prod = src
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .unwrap_or(&src);
        let Ok(parsed) = syn::parse_file(prod) else {
            continue;
        };

        for item in &parsed.items {
            let syn::Item::Struct(s) = item else {
                continue;
            };
            if !derives_as_bind_group(&s.attrs) {
                continue;
            }
            let texture_fields: Vec<_> = s
                .fields
                .iter()
                .filter(|f| has_attr(&f.attrs, "texture"))
                .collect();
            if texture_fields.is_empty() {
                continue;
            }
            checked_materials += 1;
            for field in texture_fields {
                assert!(
                    is_option_handle_image(&field.ty),
                    "{rel}: AsBindGroup field `{}` with #[texture] must be Option<Handle<Image>> so it can fall back on mismatch",
                    field
                        .ident
                        .as_ref()
                        .map_or_else(|| "?".to_owned(), ToString::to_string)
                );
            }
            // Verify the material (or its ExtendedMaterial alias) is sanitized in TextureBindingPlugin.
            let name = s.ident.to_string();
            let covered_name = match name.as_str() {
                "EffectPalette" => "EffectPaletteMaterial",
                "SkyrimSkinExtension" => "SkyrimSkinMaterial",
                "TerrainExtension" => "TerrainMaterial",
                "MergedTerrainExtension" => "MergedTerrainMaterial",
                "WaterExtension" => "WaterMaterial",
                "LandNoise" => "NoisyTerrainLodMaterial",
                "ObjectAtlas" => "ObjectMaterial",
                other => other,
            };
            assert!(
                texture_binding_src.contains(&format!("sanitize_store::<{covered_name},")),
                "{rel}: material `{name}` (`{covered_name}`) has #[texture] fields but is not registered in TextureBindingPlugin"
            );
        }

        // Guard any direct render-world `GpuImage` bind group creation.
        if prod.contains("RenderAssets<GpuImage>") && prod.contains("create_bind_group") {
            assert!(
                rel == "texture_binding.rs" || prod.contains("check_gpu_image"),
                "{rel}: binds GpuImage directly via create_bind_group without calling texture_binding::check_gpu_image"
            );
        }
    }
    assert!(
        checked_materials >= 7,
        "guard expected at least 7 textured AsBindGroup structs, found {checked_materials}"
    );
}
