//! Nearest-first GPU upload ordering for extracted meshes and images without modifying Bevy.

use super::{
    PendingModel, PendingTerrainProfile, PendingWaterProfile, RenderOrigin,
    admission::SceneAdmission,
    priority::DemandPriority,
    requests::{CameraMotionState, SceneRequest, priority_view_from_parts},
};
use crate::{
    config::EngineConfig,
    nif_depth::NifDepthMaterial,
    skin_material::{SkyrimSkinDepthMaterial, SkyrimSkinMaterial},
    streaming_preparation::{PreparationKey, scene_demand, scene_dependencies_available},
    world::components::{CELL_SIZE, StreamingCamera},
};
use bevy::{
    asset::AssetId,
    ecs::system::SystemParam,
    math::DVec3,
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp,
        mesh::RenderMesh,
        render_asset::{AssetExtractionSystems, ExtractedAssets},
        texture::GpuImage,
    },
    world_serialization::{WorldAsset, WorldAssetRoot},
};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
};

pub(super) fn build(app: &mut App) {
    if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
        render_app.add_systems(
            ExtractSchedule,
            prioritize_extracted_uploads.after(AssetExtractionSystems),
        );
    }
}

#[derive(Default)]
struct SceneAssetIndex {
    meshes: Vec<AssetId<Mesh>>,
    images: Vec<AssetId<Image>>,
}

#[derive(Clone, Copy)]
enum UploadRank {
    Global(usize),
    Live(DemandPriority, usize),
    Orphan(usize),
}

impl UploadRank {
    fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Global(left), Self::Global(right)) => left.cmp(right),
            (Self::Global(_), _) => Ordering::Less,
            (_, Self::Global(_)) => Ordering::Greater,
            (Self::Live(left_prio, left_idx), Self::Live(right_prio, right_idx)) => left_prio
                .compare(right_prio)
                .then_with(|| left_idx.cmp(right_idx)),
            (Self::Live(_, _), Self::Orphan(_)) => Ordering::Less,
            (Self::Orphan(_), Self::Live(_, _)) => Ordering::Greater,
            (Self::Orphan(left), Self::Orphan(right)) => left.cmp(right),
        }
    }
}

type UploadCameraQuery = Query<
    'static,
    'static,
    (&'static Transform, Option<&'static Projection>),
    With<StreamingCamera>,
>;
type UploadRequestQuery = Query<
    'static,
    'static,
    (
        &'static SceneRequest,
        Option<&'static WorldAssetRoot>,
        Option<&'static PendingModel>,
    ),
>;
type UploadUnrequestedQuery = Query<
    'static,
    'static,
    (
        &'static GlobalTransform,
        Option<&'static PendingModel>,
        Option<&'static WorldAssetRoot>,
    ),
    Without<SceneRequest>,
>;
type UploadMeshEntityQuery = Query<
    'static,
    'static,
    (
        &'static Mesh3d,
        &'static GlobalTransform,
        Option<&'static MeshMaterial3d<StandardMaterial>>,
    ),
>;

#[derive(SystemParam)]
struct UploadMainWorldInputs<'w, 's> {
    config: Extract<'w, 's, Option<Res<'static, EngineConfig>>>,
    cameras: Extract<'w, 's, UploadCameraQuery>,
    origin: Extract<'w, 's, Option<Res<'static, RenderOrigin>>>,
    motion: Extract<'w, 's, Option<Res<'static, CameraMotionState>>>,
    admission: Extract<'w, 's, Option<Res<'static, SceneAdmission>>>,
    world_assets: Extract<'w, 's, Option<Res<'static, Assets<WorldAsset>>>>,
    std_materials: Extract<'w, 's, Option<Res<'static, Assets<StandardMaterial>>>>,
    depth_materials: Extract<'w, 's, Option<Res<'static, Assets<NifDepthMaterial>>>>,
    skin_materials: Extract<'w, 's, Option<Res<'static, Assets<SkyrimSkinMaterial>>>>,
    skin_depth_materials: Extract<'w, 's, Option<Res<'static, Assets<SkyrimSkinDepthMaterial>>>>,
    requests: Extract<'w, 's, UploadRequestQuery>,
    unrequested_models: Extract<'w, 's, UploadUnrequestedQuery>,
    mesh_entities: Extract<'w, 's, UploadMeshEntityQuery>,
    terrain_profiles: Extract<
        'w,
        's,
        Query<'static, 'static, (&'static PendingTerrainProfile, &'static GlobalTransform)>,
    >,
    water_profiles: Extract<
        'w,
        's,
        Query<'static, 'static, (&'static PendingWaterProfile, &'static GlobalTransform)>,
    >,
}

fn world_pos_from_global(global: &GlobalTransform, origin: IVec2) -> DVec3 {
    global.translation().as_dvec3()
        + DVec3::new(
            f64::from(origin.x) * f64::from(CELL_SIZE),
            0.0,
            -f64::from(origin.y) * f64::from(CELL_SIZE),
        )
}

fn update_best_priority<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, DemandPriority>,
    key: K,
    candidate: DemandPriority,
) {
    match map.get_mut(&key) {
        Some(existing) if existing.compare(&candidate).is_le() => {}
        Some(existing) => *existing = candidate,
        None => {
            map.insert(key, candidate);
        }
    }
}

fn ensure_scene_index<'a>(
    scene_cache: &'a mut HashMap<AssetId<WorldAsset>, SceneAssetIndex>,
    scene_id: AssetId<WorldAsset>,
    inputs: &UploadMainWorldInputs,
) -> Option<&'a SceneAssetIndex> {
    let world_assets = inputs.world_assets.as_deref()?;
    let std_materials = inputs.std_materials.as_deref()?;
    if !scene_cache.contains_key(&scene_id)
        && let Some(scene) = world_assets.get(scene_id)
        && scene_dependencies_available(
            scene,
            std_materials,
            inputs.depth_materials.as_deref(),
            inputs.skin_materials.as_deref(),
            inputs.skin_depth_materials.as_deref(),
        )
    {
        let demand = scene_demand(
            PreparationKey::Scene(scene_id),
            scene,
            std_materials,
            inputs.depth_materials.as_deref(),
            inputs.skin_materials.as_deref(),
            inputs.skin_depth_materials.as_deref(),
        );
        scene_cache.insert(
            scene_id,
            SceneAssetIndex {
                meshes: demand.meshes,
                images: demand.images,
            },
        );
    }
    scene_cache.get(&scene_id)
}

fn prioritize_extracted_uploads(
    extracted_meshes: Option<ResMut<ExtractedAssets<RenderMesh>>>,
    extracted_images: Option<ResMut<ExtractedAssets<GpuImage>>>,
    inputs: UploadMainWorldInputs,
    mut scene_cache: Local<HashMap<AssetId<WorldAsset>, SceneAssetIndex>>,
) {
    let mesh_count = extracted_meshes.as_ref().map_or(0, |m| m.extracted.len());
    let image_count = extracted_images.as_ref().map_or(0, |i| i.extracted.len());
    if mesh_count <= 1 && image_count <= 1 {
        return;
    }
    let Some(config) = inputs.config.as_deref() else {
        return;
    };
    if !config.prioritize_streaming {
        return;
    }
    let Ok((camera, projection)) = inputs.cameras.single() else {
        return;
    };
    let origin = inputs.origin.as_deref().map_or(IVec2::ZERO, |o| o.0);
    let velocity = inputs.motion.as_deref().map_or(DVec3::ZERO, |m| m.velocity);
    let view = priority_view_from_parts(
        camera,
        projection,
        origin,
        velocity,
        config.camera_fov_degrees(),
    );
    if !view.is_valid() {
        return;
    }

    let wanted_meshes: HashSet<AssetId<Mesh>> = extracted_meshes
        .as_ref()
        .map(|m| m.extracted.iter().map(|(id, _)| *id).collect())
        .unwrap_or_default();
    let wanted_images: HashSet<AssetId<Image>> = extracted_images
        .as_ref()
        .map(|i| i.extracted.iter().map(|(id, _)| *id).collect())
        .unwrap_or_default();

    let mut scene_priorities: HashMap<AssetId<WorldAsset>, DemandPriority> = HashMap::new();
    for (request, root, pending) in &inputs.requests {
        let Some(scene_id) = request
            .handle
            .as_ref()
            .map(Handle::id)
            .or_else(|| root.map(|r| r.0.id()))
            .or_else(|| pending.map(|p| p.handle.id()))
        else {
            continue;
        };
        let rank = DemandPriority::new(
            view,
            request.center,
            request.radius,
            request.collision_candidate,
            request.sequence,
        )
        .with_coarse_terrain(request.coarse_terrain);
        update_best_priority(&mut scene_priorities, scene_id, rank);
    }
    for (global, pending, root) in &inputs.unrequested_models {
        let Some(scene_id) = root
            .map(|r| r.0.id())
            .or_else(|| pending.map(|p| p.handle.id()))
        else {
            continue;
        };
        let seq = pending.map_or(u64::MAX, |p| p.sequence);
        let rank = DemandPriority::new(
            view,
            world_pos_from_global(global, origin),
            None,
            false,
            seq,
        );
        update_best_priority(&mut scene_priorities, scene_id, rank);
    }

    let mut mesh_priorities: HashMap<AssetId<Mesh>, DemandPriority> = HashMap::new();
    let mut image_priorities: HashMap<AssetId<Image>, DemandPriority> = HashMap::new();
    let mut orphan_meshes: HashSet<AssetId<Mesh>> = HashSet::new();
    let mut orphan_images: HashSet<AssetId<Image>> = HashSet::new();

    if inputs.world_assets.is_some() && inputs.std_materials.is_some() {
        for (scene_id, rank) in &scene_priorities {
            let Some(index) = ensure_scene_index(&mut scene_cache, *scene_id, &inputs) else {
                continue;
            };
            for &mesh_id in &index.meshes {
                if wanted_meshes.contains(&mesh_id) {
                    update_best_priority(&mut mesh_priorities, mesh_id, *rank);
                }
            }
            for &image_id in &index.images {
                if wanted_images.contains(&image_id) {
                    update_best_priority(&mut image_priorities, image_id, *rank);
                }
            }
        }

        if let Some(admission) = inputs.admission.as_deref() {
            for (_, handle) in admission.jobs() {
                let scene_id = handle.id();
                if scene_priorities.contains_key(&scene_id) {
                    continue;
                }
                if let Some(index) = ensure_scene_index(&mut scene_cache, scene_id, &inputs) {
                    for &mesh_id in &index.meshes {
                        if wanted_meshes.contains(&mesh_id) {
                            orphan_meshes.insert(mesh_id);
                        }
                    }
                    for &image_id in &index.images {
                        if wanted_images.contains(&image_id) {
                            orphan_images.insert(image_id);
                        }
                    }
                }
            }
        }
    }

    if mesh_priorities.len() < wanted_meshes.len() || image_priorities.len() < wanted_images.len() {
        let std_materials = inputs.std_materials.as_deref();
        for (mesh3d, global, material) in &inputs.mesh_entities {
            let mesh_hit = wanted_meshes.contains(&mesh3d.0.id());
            let mat = material.and_then(|m| std_materials.and_then(|mats| mats.get(&m.0)));
            if !mesh_hit && mat.is_none() {
                continue;
            }
            let rank =
                DemandPriority::new(view, world_pos_from_global(global, origin), None, false, 0);
            if mesh_hit {
                update_best_priority(&mut mesh_priorities, mesh3d.0.id(), rank);
            }
            if let Some(mat) = mat {
                for handle in [
                    mat.base_color_texture.as_ref(),
                    mat.normal_map_texture.as_ref(),
                    mat.metallic_roughness_texture.as_ref(),
                    mat.emissive_texture.as_ref(),
                    mat.occlusion_texture.as_ref(),
                ]
                .into_iter()
                .flatten()
                {
                    let img_id = handle.id();
                    if wanted_images.contains(&img_id) {
                        update_best_priority(&mut image_priorities, img_id, rank);
                    }
                }
            }
        }
        for (terrain, global) in &inputs.terrain_profiles {
            let any_hit = terrain
                .images
                .iter()
                .chain(terrain.normals.iter())
                .any(|h| wanted_images.contains(&h.id()));
            if !any_hit {
                continue;
            }
            let rank =
                DemandPriority::new(view, world_pos_from_global(global, origin), None, false, 0);
            for h in terrain.images.iter().chain(terrain.normals.iter()) {
                if wanted_images.contains(&h.id()) {
                    update_best_priority(&mut image_priorities, h.id(), rank);
                }
            }
        }
        for (water, global) in &inputs.water_profiles {
            let rank =
                DemandPriority::new(view, world_pos_from_global(global, origin), None, false, 0);
            for h in water
                .flow_normal
                .iter()
                .chain(water.flow.iter().map(|(_, h)| h))
                .chain(water.flow_neighbours.iter().flatten())
                .chain(water.noise.iter())
            {
                if wanted_images.contains(&h.id()) {
                    update_best_priority(&mut image_priorities, h.id(), rank);
                }
            }
        }
    }

    if mesh_count > 1
        && let Some(mut meshes) = extracted_meshes
    {
        sort_extracted(&mut meshes.extracted, |id, idx| {
            if let Some(&prio) = mesh_priorities.get(&id) {
                UploadRank::Live(prio, idx)
            } else if orphan_meshes.contains(&id) {
                UploadRank::Orphan(idx)
            } else {
                UploadRank::Global(idx)
            }
        });
    }
    if image_count > 1
        && let Some(mut images) = extracted_images
    {
        sort_extracted(&mut images.extracted, |id, idx| {
            if let Some(&prio) = image_priorities.get(&id) {
                UploadRank::Live(prio, idx)
            } else if orphan_images.contains(&id) {
                UploadRank::Orphan(idx)
            } else {
                UploadRank::Global(idx)
            }
        });
    }
}

fn sort_extracted<A, T>(
    items: &mut Vec<(AssetId<A>, T)>,
    rank: impl Fn(AssetId<A>, usize) -> UploadRank,
) where
    A: Asset,
{
    let mut order: Vec<(UploadRank, usize)> = items
        .iter()
        .enumerate()
        .map(|(idx, (id, _))| (rank(*id, idx), idx))
        .collect();
    order.sort_unstable_by(|(left, _), (right, _)| left.compare(right));
    let mut slots: Vec<Option<(AssetId<A>, T)>> = items.drain(..).map(Some).collect();
    for (_, idx) in order {
        if let Some(item) = slots[idx].take() {
            items.push(item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{
        asset::RenderAssetUsages,
        mesh::{Indices, PrimitiveTopology},
        render::{
            MainWorld,
            render_resource::{Extent3d, TextureDimension, TextureFormat},
        },
    };

    fn test_mesh(vertex_count: usize) -> Mesh {
        let mut mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        );
        mesh.insert_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![[0.0, 0.0, 0.0]; vertex_count],
        );
        mesh.insert_indices(Indices::U32(vec![0, 1, 2]));
        mesh
    }

    fn test_image() -> Image {
        Image::new_fill(
            Extent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            &[255, 255, 255, 255],
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::default(),
        )
    }

    #[test]
    fn extracted_uploads_are_ordered_nearest_first_before_prepare() {
        let mut main_world = World::new();
        main_world.insert_resource(EngineConfig {
            prioritize_streaming: true,
            ..default()
        });
        main_world.insert_resource(RenderOrigin(IVec2::ZERO));
        main_world.init_resource::<CameraMotionState>();
        main_world.init_resource::<Assets<Mesh>>();
        main_world.init_resource::<Assets<Image>>();
        main_world.init_resource::<Assets<StandardMaterial>>();
        main_world.init_resource::<Assets<WorldAsset>>();
        main_world.spawn((
            StreamingCamera,
            Transform::from_xyz(0.0, 0.0, 0.0),
            GlobalTransform::IDENTITY,
        ));

        let far_mesh = main_world.resource::<Assets<Mesh>>().reserve_handle();
        let near_mesh = main_world.resource::<Assets<Mesh>>().reserve_handle();
        let far_image = main_world.resource::<Assets<Image>>().reserve_handle();
        let near_image = main_world.resource::<Assets<Image>>().reserve_handle();
        let far_material =
            main_world
                .resource_mut::<Assets<StandardMaterial>>()
                .add(StandardMaterial {
                    base_color_texture: Some(far_image.clone()),
                    ..default()
                });
        let near_material =
            main_world
                .resource_mut::<Assets<StandardMaterial>>()
                .add(StandardMaterial {
                    base_color_texture: Some(near_image.clone()),
                    ..default()
                });
        let far_scene = main_world.resource::<Assets<WorldAsset>>().reserve_handle();
        let near_scene = main_world.resource::<Assets<WorldAsset>>().reserve_handle();

        {
            let mut scenes = main_world.resource_mut::<Assets<WorldAsset>>();
            let mut far_world = World::new();
            far_world.spawn((Mesh3d(far_mesh.clone()), MeshMaterial3d(far_material)));
            let _ = scenes.insert(far_scene.id(), WorldAsset::new(far_world));

            let mut near_world = World::new();
            near_world.spawn((Mesh3d(near_mesh.clone()), MeshMaterial3d(near_material)));
            let _ = scenes.insert(near_scene.id(), WorldAsset::new(near_world));
        }

        main_world.spawn((
            SceneRequest {
                path: "far.glb".into(),
                cell: None,
                coarse_terrain: false,
                retry_cleanup: None,
                content_identity: None,
                sequence: 0,
                center: DVec3::new(0.0, 0.0, -30_000.0),
                radius: Some(10.0),
                collision_candidate: false,
                handle: Some(far_scene.clone()),
                started: std::time::Instant::now(),
                allow_retry: false,
            },
            WorldAssetRoot(far_scene),
        ));
        main_world.spawn((
            SceneRequest {
                path: "near.glb".into(),
                cell: None,
                coarse_terrain: false,
                retry_cleanup: None,
                content_identity: None,
                sequence: 1,
                center: DVec3::new(0.0, 0.0, -500.0),
                radius: Some(10.0),
                collision_candidate: false,
                handle: Some(near_scene.clone()),
                started: std::time::Instant::now(),
                allow_retry: false,
            },
            WorldAssetRoot(near_scene),
        ));

        let mut render_app = App::new();
        let mut wrapped_main = MainWorld::default();
        *wrapped_main = main_world;
        render_app.insert_resource(wrapped_main);
        let mut extracted_meshes = ExtractedAssets::<RenderMesh>::default();
        // Far mesh extracted BEFORE near mesh.
        extracted_meshes
            .extracted
            .push((far_mesh.id(), test_mesh(64)));
        extracted_meshes
            .extracted
            .push((near_mesh.id(), test_mesh(64)));
        render_app.insert_resource(extracted_meshes);

        let mut extracted_images = ExtractedAssets::<GpuImage>::default();
        extracted_images
            .extracted
            .push((far_image.id(), test_image()));
        extracted_images
            .extracted
            .push((near_image.id(), test_image()));
        render_app.insert_resource(extracted_images);

        render_app.add_systems(ExtractSchedule, prioritize_extracted_uploads);
        render_app.world_mut().run_schedule(ExtractSchedule);

        let ordered_mesh_ids: Vec<_> = render_app
            .world()
            .resource::<ExtractedAssets<RenderMesh>>()
            .extracted
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(ordered_mesh_ids, vec![near_mesh.id(), far_mesh.id()]);

        let ordered_image_ids: Vec<_> = render_app
            .world()
            .resource::<ExtractedAssets<GpuImage>>()
            .extracted
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(ordered_image_ids, vec![near_image.id(), far_image.id()]);
    }
}
