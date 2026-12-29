//! SPEC-2 render regressions. Read back the offscreen camera after the production passes.
use super::*;
use crate::{
    nif_depth::{
        DECAL, DEPTH_TEST, DEPTH_WRITE, NifDepthExtension, NifDepthMaterial, NifDepthState,
    },
    terrain_merge::{
        TerrainMergePlugin,
        material::{MergedTerrainExtension, MergedTerrainMaterial},
        mesh::{TERRAIN_SLOT_IDS, TERRAIN_SLOT_WEIGHTS},
    },
};
use bevy::{
    core_pipeline::prepass::DepthPrepass,
    mesh::VertexAttributeValues,
    pbr::{MaterialExtension, MaterialPlugin},
    render::storage::ShaderBuffer,
};

#[test]
#[ignore = "needs a GPU adapter; run with MUDCRAB_RETAIL_PIXEL=1 and --ignored"]
fn retail_pixel_spec2_merged_terrain_fog_uses_the_visible_depth() {
    let mut app = app_with(|app| {
        app.add_plugins(TerrainMergePlugin::new(None));
    });
    assert!(!MergedTerrainExtension::enable_prepass());
    let terrain = spawn_surface(&mut app, false, AlphaMode::Opaque);
    let mesh = app.world().get::<Mesh3d>(terrain).unwrap().0.clone();
    {
        let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
        let mut mesh = meshes.get_mut(&mesh).unwrap();
        for group in 0..2 {
            mesh.insert_attribute(
                TERRAIN_SLOT_IDS[group],
                VertexAttributeValues::Uint16x4(vec![[0; 4]; 4]),
            );
            mesh.insert_attribute(
                TERRAIN_SLOT_WEIGHTS[group],
                VertexAttributeValues::Unorm8x4(vec![[0; 4]; 4]),
            );
        }
    }
    let mut texture = Image::new_fill(
        Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        &[255; 4],
        TextureFormat::Rgba8Unorm,
        RenderAssetUsages::default(),
    );
    texture.texture_view_descriptor = Some(bevy::render::render_resource::TextureViewDescriptor {
        dimension: Some(bevy::render::render_resource::TextureViewDimension::D2Array),
        ..default()
    });
    let texture = app.world_mut().resource_mut::<Assets<Image>>().add(texture);
    let entries = app
        .world_mut()
        .resource_mut::<Assets<ShaderBuffer>>()
        .add(ShaderBuffer::new(
            &[0, 0, 0, 0, 255, 255, 255, 255],
            RenderAssetUsages::RENDER_WORLD,
        ));
    let material = app
        .world_mut()
        .resource_mut::<Assets<MergedTerrainMaterial>>()
        .add(MergedTerrainMaterial {
            base: StandardMaterial {
                unlit: true,
                cull_mode: None,
                ..default()
            },
            extension: MergedTerrainExtension::new(&[texture], &[], entries).unwrap(),
        });
    app.world_mut()
        .entity_mut(terrain)
        .remove::<MeshMaterial3d<StandardMaterial>>()
        .insert(MeshMaterial3d(material));

    let target = target(&mut app);
    let camera = spawn_camera(&mut app, &target, overhead(500.0));
    app.world_mut().entity_mut(camera).insert((
        DepthPrepass,
        RetailFogPass::new(RetailFogParams {
            near: 250.0,
            far: 1000.0,
            power: 1.0,
            max: 1.0,
            near_rgb: [1.0, 0.0, 0.0],
            far_rgb: [1.0, 0.0, 0.0],
        }),
    ));
    let hill = read_pixel(&mut app, &target, 12);
    assert!(
        hill.y > 0.25 && hill.x - hill.y > 0.15,
        "fogged terrain: {hill}"
    );
    let behind = spawn_surface(&mut app, false, AlphaMode::Opaque);
    app.world_mut()
        .entity_mut(behind)
        .insert(Transform::from_xyz(0.0, -600.0, 0.0));
    close(
        read_pixel(&mut app, &target, 12),
        hill.to_array(),
        "hill over prepass object",
    );
}

#[test]
#[ignore = "needs a GPU adapter; run with MUDCRAB_RETAIL_PIXEL=1 and --ignored"]
fn retail_pixel_spec2_sorted_cutout_keeps_alpha_test_and_fogs_like_blend() {
    let mut app = app_with(|app| {
        app.add_plugins(MaterialPlugin::<NifDepthMaterial>::default());
    });
    let surface = spawn_surface(&mut app, false, AlphaMode::Blend);
    spawn_sun(&mut app, [255, 255, 255], 1.0, Vec3::Z);
    let stock = app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(surface)
        .unwrap()
        .0
        .clone();
    let mut cutout = {
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        let mut blend = materials.get_mut(&stock).unwrap();
        blend.base_color = Color::linear_rgba(1.0, 1.0, 1.0, 0.5);
        blend.clone()
    };

    let target = target(&mut app);
    let camera = spawn_camera(&mut app, &target, overhead(500.0));
    app.world_mut().entity_mut(camera).insert(DistanceFog {
        color: Color::linear_rgba(1.0, 0.0, 0.0, 1.0),
        falloff: FogFalloff::PowerRampBlended {
            start: 100.0,
            end: 400.0,
            power: 1.0,
            near_color: Color::linear_rgb(1.0, 0.0, 0.0),
        },
        ..default()
    });
    let fogged_blend = read_pixel(&mut app, &target, 12);
    assert!(
        fogged_blend.x > 0.25 && fogged_blend.y < 0.01,
        "fogged blend: {fogged_blend}"
    );

    cutout.alpha_mode = AlphaMode::Mask(0.25);
    let state =
        NifDepthState::retail_from_material(DEPTH_TEST, 0, cutout.alpha_mode, false, Some([6, 7]))
            .unwrap()
            .retail_first_stage(cutout.alpha_mode);
    assert!(!state.first_stage);
    let material = app
        .world_mut()
        .resource_mut::<Assets<NifDepthMaterial>>()
        .add(NifDepthMaterial {
            base: cutout,
            extension: NifDepthExtension { state },
        });
    app.world_mut()
        .entity_mut(surface)
        .remove::<MeshMaterial3d<StandardMaterial>>()
        .insert(MeshMaterial3d(material.clone()));
    close(
        read_pixel(&mut app, &target, 12),
        fogged_blend.to_array(),
        "sorted cutout passes",
    );

    app.world_mut()
        .resource_mut::<Assets<NifDepthMaterial>>()
        .get_mut(&material)
        .unwrap()
        .base
        .alpha_mode = AlphaMode::Mask(0.75);
    close(
        read_pixel(&mut app, &target, 12),
        [0.0; 3],
        "sorted cutout discards",
    );
}

#[test]
#[ignore = "needs a GPU adapter; run with MUDCRAB_RETAIL_PIXEL=1 and --ignored"]
fn retail_pixel_spec2_first_stage_blended_decals_composite_once() {
    let mut app = app_with(|app| {
        app.add_plugins(MaterialPlugin::<NifDepthMaterial>::default())
            .insert_resource(GlobalAmbientLight::NONE);
    });
    spawn_sun(&mut app, [255, 255, 255], 1.0, Vec3::Z);

    let quad = {
        let half = 200.0;
        let mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        )
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [-half, 0.0, half],
                [half, 0.0, half],
                [half, 0.0, -half],
                [-half, 0.0, -half],
            ],
        )
        .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0, 1.0, 0.0]; 4])
        .with_inserted_indices(Indices::U32(vec![0, 1, 2, 0, 2, 3]));
        app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh)
    };

    // Opaque grey receiver at y = 0: stage-1 L = (0.5, 0.5, 0.5).
    let receiver_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::linear_rgba(0.5, 0.5, 0.5, 1.0),
            cull_mode: None,
            retail_surface: Some(RetailSurface::default()),
            ..default()
        });
    app.world_mut().spawn((
        Mesh3d(quad.clone()),
        MeshMaterial3d(receiver_mat),
        Transform::IDENTITY,
    ));

    let target = target(&mut app);
    let camera = spawn_camera(&mut app, &target, overhead(500.0));
    let fog_rgb = [0.2, 0.4, 0.9];
    app.world_mut().entity_mut(camera).insert((
        DepthPrepass,
        RetailFogPass::new(RetailFogParams {
            near: 100.0,
            far: 900.0,
            power: 1.0,
            max: 1.0,
            near_rgb: fog_rgb,
            far_rgb: fog_rgb,
        }),
        DistanceFog {
            color: Color::linear_rgba(fog_rgb[0], fog_rgb[1], fog_rgb[2], 1.0),
            falloff: FogFalloff::PowerRampBlended {
                start: 100.0,
                end: 900.0,
                power: 1.0,
                near_color: Color::linear_rgb(fog_rgb[0], fog_rgb[1], fog_rgb[2]),
            },
            ..default()
        },
    ));
    let receiver_only = read_pixel(&mut app, &target, 12);
    assert!(
        receiver_only.x < 0.6 && receiver_only.z > receiver_only.x + 0.15,
        "expected fogged grey receiver, got {receiver_only}"
    );

    // 1) Multiplicative blended decal (4, 1) with white base color L = 1.0:
    //    In stage 1 (T = 0), Dst * 1.0 = Dst, so the fogged pixel must match `receiver_only`.
    let mul_state = NifDepthState::retail_from_material(
        DEPTH_TEST | DECAL,
        DEPTH_WRITE,
        AlphaMode::Blend,
        false,
        Some([4, 1]),
    )
    .unwrap()
    .retail_first_stage(AlphaMode::Blend);
    assert!(mul_state.first_stage && !mul_state.depth_write);
    let mul_mat = app
        .world_mut()
        .resource_mut::<Assets<NifDepthMaterial>>()
        .add(NifDepthMaterial {
            base: StandardMaterial {
                base_color: Color::linear_rgba(1.0, 1.0, 1.0, 1.0),
                alpha_mode: AlphaMode::Blend,
                cull_mode: None,
                retail_surface: Some(RetailSurface::default()),
                ..default()
            },
            extension: NifDepthExtension { state: mul_state },
        });
    let decal_entity = app
        .world_mut()
        .spawn((
            Mesh3d(quad),
            MeshMaterial3d(mul_mat),
            Transform::from_xyz(0.0, 0.05, 0.0),
        ))
        .id();
    close(
        read_pixel(&mut app, &target, 12),
        receiver_only.to_array(),
        "multiplicative white decal in stage 1 leaves receiver unchanged",
    );

    // 2) Additive blended decal (6, 0) with warm color [0.4, 0.2, 0.0], alpha 0.5:
    //    In stage 1 (T = 0), stage-1 color becomes [0.5 + 0.2, 0.5 + 0.1, 0.5 + 0.0] = [0.7, 0.6, 0.5],
    //    and the composite fogs the sum once (blue channel stays identical to `receiver_only.z`!).
    let add_state = NifDepthState::retail_from_material(
        DEPTH_TEST | DECAL,
        0,
        AlphaMode::Blend,
        false,
        Some([6, 0]),
    )
    .unwrap()
    .retail_first_stage(AlphaMode::Blend);
    assert!(add_state.first_stage && !add_state.depth_write);
    let add_mat = app
        .world_mut()
        .resource_mut::<Assets<NifDepthMaterial>>()
        .add(NifDepthMaterial {
            base: StandardMaterial {
                base_color: Color::linear_rgba(0.4, 0.2, 0.0, 0.5),
                alpha_mode: AlphaMode::Blend,
                cull_mode: None,
                retail_surface: Some(RetailSurface::default()),
                ..default()
            },
            extension: NifDepthExtension { state: add_state },
        });
    app.world_mut()
        .entity_mut(decal_entity)
        .insert(MeshMaterial3d(add_mat));
    let additive_pixel = read_pixel(&mut app, &target, 12);
    // Blue channel added 0 in stage 1, so after single composite it must equal `receiver_only.z`
    // (a stage-2 sorted draw would have added a second fog term into blue!).
    assert!(
        (additive_pixel.z - receiver_only.z).abs() < 2.0e-3,
        "additive decal blue must not double-fog: {additive_pixel} vs {receiver_only}"
    );
    assert!(
        additive_pixel.x > receiver_only.x + 0.05 && additive_pixel.y > receiver_only.y + 0.02,
        "additive decal must brighten red/green: {additive_pixel} vs {receiver_only}"
    );
}

#[test]
#[ignore = "needs a GPU adapter; run with MUDCRAB_RETAIL_PIXEL=1 and --ignored"]
fn retail_pixel_spec2_blended_cutout_blends_above_cutoff_and_discards_below() {
    let mut app = app_with(|app| {
        app.add_plugins(MaterialPlugin::<NifDepthMaterial>::default())
            .insert_resource(GlobalAmbientLight::NONE);
    });
    spawn_sun(&mut app, [255, 255, 255], 1.0, Vec3::Z);
    // Blue background plane at y = 0.
    let back = spawn_surface(&mut app, false, AlphaMode::Opaque);
    let back_mat = app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(back)
        .unwrap()
        .0
        .clone();
    {
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        materials.get_mut(&back_mat).unwrap().base_color = Color::linear_rgba(0.0, 0.0, 0.8, 1.0);
    }

    let target = target(&mut app);
    let _camera = spawn_camera(&mut app, &target, overhead(500.0));
    let background = read_pixel(&mut app, &target, 12);

    let overlay = spawn_surface(&mut app, false, AlphaMode::Blend);
    app.world_mut()
        .entity_mut(overlay)
        .insert(Transform::from_xyz(0.0, 0.05, 0.0));
    app.world_mut()
        .entity_mut(overlay)
        .remove::<MeshMaterial3d<StandardMaterial>>();

    for (flags_1, expect_first_stage, label) in [
        (DEPTH_TEST | DECAL, true, "blended cutout decal"),
        (
            DEPTH_TEST,
            false,
            "blended cutout non-decal with DEPTH_WRITE",
        ),
    ] {
        let state = NifDepthState::retail_from_material(
            flags_1,
            DEPTH_WRITE,
            AlphaMode::Blend,
            false,
            Some([6, 7]),
        )
        .unwrap()
        .retail_first_stage(AlphaMode::Blend);
        assert_eq!(state.first_stage, expect_first_stage, "{label}");
        assert!(!state.depth_write, "{label}");

        // Above cutoff (0.5 >= 0.25): blends red over blue -> both red and blue visible.
        let mat_handle = app
            .world_mut()
            .resource_mut::<Assets<NifDepthMaterial>>()
            .add(NifDepthMaterial {
                base: StandardMaterial {
                    base_color: Color::linear_rgba(0.8, 0.0, 0.0, 0.5),
                    alpha_mode: AlphaMode::Blend,
                    cull_mode: None,
                    retail_surface: Some(RetailSurface {
                        alpha_reference: Some(0.25),
                        ..default()
                    }),
                    ..default()
                },
                extension: NifDepthExtension { state },
            });
        app.world_mut()
            .entity_mut(overlay)
            .insert(MeshMaterial3d(mat_handle.clone()));
        let blended = read_pixel(&mut app, &target, 12);
        let expected_red = if expect_first_stage {
            0.4
        } else {
            0.4 * crate::retail_lighting::OUTPUT_SCALE
        };
        close(
            blended,
            [expected_red, 0.0, 0.5 * background.z],
            &format!("{label} above cutoff blends"),
        );

        // Below cutoff (0.1 < 0.25): discards -> exact background color.
        app.world_mut()
            .resource_mut::<Assets<NifDepthMaterial>>()
            .get_mut(&mat_handle)
            .unwrap()
            .base
            .base_color = Color::linear_rgba(0.8, 0.0, 0.0, 0.1);
        close(
            read_pixel(&mut app, &target, 12),
            background.to_array(),
            &format!("{label} below cutoff discards"),
        );
    }
}
