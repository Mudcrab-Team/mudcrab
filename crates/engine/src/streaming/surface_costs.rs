//! Resource identities for generated full-detail terrain and water surfaces.

use super::quadrant_layers;
use crate::{
    render::{TerrainMaterial, WaterMaterial},
    streaming_preparation::{PreparationDemand, PreparationKey},
    world::{
        cache::TerrainSnapshot,
        components::{TerrainPatch, WaterSurface},
        database::AssetCatalog,
        water::FlatWater,
    },
};
use bevy::{
    asset::{AssetId, VisitAssetDependencies},
    prelude::*,
};
use shared::streaming_costs::canonical_resource_key;
use std::{any::TypeId, collections::HashSet};

/// Follow the same layer selection and water-height conditions as `spawn_cell`.
/// The caller performs strict terrain validation before committing these loads.
/// The caller sets `terrain.land_hide_flags` from the cell payload. A hidden quadrant
/// binds no landscape textures, so it reserves none. Water does not use the mask.
pub(crate) fn surface_resource_paths(
    terrain: Option<&TerrainSnapshot>,
    water: bool,
    catalog: &AssetCatalog,
) -> Vec<String> {
    let Some(terrain) = terrain else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for quadrant in 0..4 {
        if terrain.is_quadrant_hidden(quadrant) {
            continue;
        }
        let Ok(layers) = quadrant_layers(terrain, quadrant) else {
            continue;
        };
        for layer in layers {
            // Match the material: zero bases load the pack's default pair; zero overlays
            // and nonzero layers without a diffuse keep their slots without requesting images.
            if layer.texture_form_id == 0 && !layer.is_base {
                continue;
            }
            let Some(diffuse) = catalog.landscape_diffuse(layer.texture_form_id) else {
                // A missing diffuse must not reserve an orphan normal that is never loaded.
                continue;
            };
            paths.push(diffuse);
            paths.extend(catalog.landscape_normal(layer.texture_form_id));
        }
    }
    if water
        && let Some(surface) = FlatWater::from_terrain(terrain)
        && let Some(water_type) = surface.water_type_form_id
    {
        paths.extend(catalog.water_flow(water_type));
    }
    let mut paths: Vec<_> = paths
        .into_iter()
        // Preserve an unrecognized path for the runtime's unknown-cost fallback.
        // Dropping it would hide a load that spawn_cell still performs.
        .map(|path| canonical_resource_key(path).unwrap_or_else(|_| path.to_owned()))
        .collect();
    paths.sort_unstable();
    paths.dedup();
    paths
}

/// Observe only generated surface descendants. Placed models below the cell
/// have their own scene reservations and must not be counted again here.
pub(crate) fn collect_surface_demand(world: &mut World, root: Entity) -> PreparationDemand {
    let mut demand = PreparationDemand {
        key: PreparationKey::Cell(root),
        meshes: Vec::new(),
        images: Vec::new(),
        materials: Vec::new(),
    };
    let mut stack = vec![(root, false)];
    let mut visited = HashSet::new();
    while let Some((entity, parent_is_surface)) = stack.pop() {
        if !visited.insert(entity) {
            continue;
        }
        let Ok(entity) = world.get_entity(entity) else {
            continue;
        };
        let is_surface = parent_is_surface
            || entity.contains::<TerrainPatch>()
            || entity.contains::<WaterSurface>();
        if is_surface {
            if let Some(mesh) = entity.get::<Mesh3d>() {
                demand.meshes.push(mesh.0.id());
            }
            if let Some(material) = entity.get::<MeshMaterial3d<TerrainMaterial>>() {
                demand.materials.push(material.0.id().into());
                if let Some(material) = world
                    .get_resource::<Assets<TerrainMaterial>>()
                    .and_then(|materials| materials.get(&material.0))
                {
                    append_images(&material.base, &mut demand.images);
                    demand.images.extend(material.extension.image_ids());
                }
            }
            if let Some(material) = entity.get::<MeshMaterial3d<WaterMaterial>>() {
                demand.materials.push(material.0.id().into());
                if let Some(material) = world
                    .get_resource::<Assets<WaterMaterial>>()
                    .and_then(|materials| materials.get(&material.0))
                {
                    append_images(&material.base, &mut demand.images);
                    // Excludes the renderer's shared reflection target.
                    demand.images.extend(material.extension.image_ids());
                }
            }
            // Before CPU readiness these profiles also retain the exact IDs.
            // The material accessors remain authoritative after the profiles go.
            if let Some(pending) = entity.get::<super::PendingTerrainProfile>() {
                demand.images.extend(pending.images.iter().map(Handle::id));
                demand.images.extend(pending.normals.iter().map(Handle::id));
            }
            if let Some(pending) = entity.get::<super::PendingWaterProfile>() {
                demand
                    .images
                    .extend(pending.flow_normal.iter().map(Handle::id));
            }
        }
        if let Some(children) = entity.get::<Children>() {
            stack.extend(children.iter().map(|child| (child, is_surface)));
        }
    }
    demand.meshes.sort_unstable();
    demand.meshes.dedup();
    demand.images.sort_unstable();
    demand.images.dedup();
    demand.materials.sort_unstable();
    demand.materials.dedup();
    demand
}

fn append_images(material: &StandardMaterial, images: &mut Vec<AssetId<Image>>) {
    material.visit_dependencies(&mut |dependency| {
        if dependency.type_id() == TypeId::of::<Image>() {
            images.push(dependency.typed_debug_checked());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        render::{TerrainExtension, WaterExtension},
        world::cache::TerrainLayerSnapshot,
    };
    use rusqlite::Connection;

    fn catalog() -> (tempfile::TempDir, AssetCatalog) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("world.sqlite");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE landscape_textures(id INTEGER PRIMARY KEY,texture_set_id INTEGER);\
             CREATE TABLE texture_sets(id INTEGER PRIMARY KEY,diffuse_path TEXT,normal_path TEXT);\
             CREATE TABLE waters(id INTEGER PRIMARY KEY,flow_normal_path TEXT);
                 CREATE TABLE terrain_default_texture(id INTEGER PRIMARY KEY,diffuse_path TEXT,normal_path TEXT);
                 INSERT INTO terrain_default_texture VALUES(0,'textures/landscape/dirt02.ktx2','textures/landscape/dirt02_n.ktx2');\
             INSERT INTO texture_sets VALUES(1,'Textures\\Shared.dds','Textures\\Shared_n.dds');\
             INSERT INTO landscape_textures VALUES(10,1);\
             INSERT INTO waters VALUES(20,'Textures\\Water_n.dds');",
            )
            .unwrap();
        (directory, AssetCatalog::open(&path).unwrap())
    }

    fn terrain() -> TerrainSnapshot {
        TerrainSnapshot {
            cell_id: 1,
            width: 33,
            height: 33,
            heights: vec![0.0; 33 * 33],
            normals: vec![0; 33 * 33 * 3],
            vertex_colors: vec![],
            layers: (0..4)
                .map(|quadrant| TerrainLayerSnapshot {
                    texture_form_id: 10,
                    quadrant,
                    layer: 0,
                    is_base: true,
                    weights: vec![],
                })
                .collect(),
            water_height: Some(0.0),
            water_type_form_id: Some(20),
            land_hide_flags: 0,
        }
    }

    #[test]
    fn surface_paths_include_shared_normal_and_water_dependencies_once() {
        let (_directory, catalog) = catalog();
        let terrain = terrain();
        assert_eq!(
            surface_resource_paths(Some(&terrain), true, &catalog),
            vec![
                "textures/shared.ktx2",
                "textures/shared_n.ktx2",
                "textures/water_n.ktx2",
            ]
        );
        assert_eq!(
            surface_resource_paths(Some(&terrain), false, &catalog).len(),
            2
        );
        assert!(surface_resource_paths(None, true, &catalog).is_empty());
    }

    #[test]
    fn zero_overlay_reserves_nothing_while_a_valid_overlay_keeps_its_textures() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("world.sqlite");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE landscape_textures(id INTEGER PRIMARY KEY,texture_set_id INTEGER);\
             CREATE TABLE texture_sets(id INTEGER PRIMARY KEY,diffuse_path TEXT,normal_path TEXT);\
             CREATE TABLE waters(id INTEGER PRIMARY KEY,flow_normal_path TEXT);
                 CREATE TABLE terrain_default_texture(id INTEGER PRIMARY KEY,diffuse_path TEXT,normal_path TEXT);
                 INSERT INTO terrain_default_texture VALUES(0,'textures/landscape/dirt02.ktx2','textures/landscape/dirt02_n.ktx2');\
             INSERT INTO texture_sets VALUES(1,'Textures\\Zero_must_not_load.dds',NULL);\
             INSERT INTO texture_sets VALUES(2,'Textures\\Shared.dds','Textures\\Shared_n.dds');\
             INSERT INTO landscape_textures VALUES(0,1);\
             INSERT INTO landscape_textures VALUES(10,2);",
            )
            .unwrap();
        drop(connection);
        let catalog = AssetCatalog::open(&path).unwrap();
        // A zero overlay must not request either the default base pair or the poison row.
        assert!(catalog.landscape_diffuse(0).is_some());
        let mut terrain = terrain();
        for quadrant in 0..4 {
            terrain.layers.push(TerrainLayerSnapshot {
                texture_form_id: 0,
                quadrant,
                layer: 1,
                is_base: false,
                weights: vec![(0, 0.5)],
            });
            terrain.layers.push(TerrainLayerSnapshot {
                texture_form_id: 10,
                quadrant,
                layer: 2,
                is_base: false,
                weights: vec![(18, 0.75)],
            });
        }
        assert_eq!(
            surface_resource_paths(Some(&terrain), false, &catalog),
            vec!["textures/shared.ktx2", "textures/shared_n.ktx2"]
        );
    }

    /// Reservation follows white and custom metadata, including the actual material's image set.
    #[test]
    fn configured_default_reservations_match_material_images() {
        let (directory, _) = catalog();
        let path = directory.path().join("world.sqlite");
        let connection = Connection::open(&path).unwrap();
        let mut terrain = terrain();
        terrain.layers.clear();
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, bevy::asset::AssetPlugin::default()))
            .init_asset::<Image>();
        let server = app.world().resource::<AssetServer>();
        for (diffuse, normal) in [
            (None, None),
            (Some("terrain/custom.ktx2"), Some("terrain/custom_n.ktx2")),
            (Some("terrain/custom.ktx2"), None),
        ] {
            connection
                .execute(
                    "UPDATE terrain_default_texture SET diffuse_path=?1,normal_path=?2",
                    rusqlite::params![diffuse, normal],
                )
                .unwrap();
            let catalog = AssetCatalog::open(&path).unwrap();
            let (_, images) =
                TerrainExtension::from_quadrant(&terrain, 0, &catalog, server, true).unwrap();
            let mut loaded: Vec<_> = images
                .color
                .iter()
                .chain(&images.normal)
                .map(|image| image.path().unwrap().path().to_string_lossy().into_owned())
                .collect();
            loaded.sort();
            assert_eq!(
                surface_resource_paths(Some(&terrain), false, &catalog),
                loaded
            );
        }
    }

    /// Missing nonzero diffuse images beside a null base reserve only the configured default.
    #[test]
    fn missing_nonzero_diffuse_beside_null_base_reserves_only_default_images() {
        let (directory, _) = catalog();
        let path = directory.path().join("world.sqlite");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "INSERT INTO texture_sets VALUES(3,NULL,'textures/orphan.dds');
                 INSERT INTO landscape_textures VALUES(2116,3);",
            )
            .unwrap();
        let catalog = AssetCatalog::open(&path).unwrap();
        assert!(catalog.landscape_diffuse(2116).is_none());
        assert!(catalog.landscape_normal(2116).is_some());
        let mut terrain = terrain();
        terrain.normals = [0, 0, 127].repeat(33 * 33);
        terrain.layers.clear();
        terrain.layers.push(TerrainLayerSnapshot {
            texture_form_id: 0,
            quadrant: 0,
            layer: 0,
            is_base: true,
            weights: vec![],
        });
        terrain.layers.push(TerrainLayerSnapshot {
            texture_form_id: 2116,
            quadrant: 0,
            layer: 4,
            is_base: false,
            weights: vec![(18, 0.75)],
        });
        super::super::validate_terrain_snapshot(&terrain, &catalog)
            .expect("a missing diffuse must not reject a valid cell");
        assert_eq!(super::super::quadrant_layers(&terrain, 0).unwrap().len(), 2);
        assert_eq!(
            super::super::quadrant_overlay_weights(&terrain, 0).unwrap()[0][18],
            0.75
        );
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, bevy::asset::AssetPlugin::default()))
            .init_asset::<Image>();
        let (_, images) = TerrainExtension::from_quadrant(
            &terrain,
            0,
            &catalog,
            app.world().resource::<AssetServer>(),
            true,
        )
        .unwrap();
        assert_eq!(images.color.len(), 1);
        assert_eq!(images.normal.len(), 1);
        let mut loaded: Vec<_> = images
            .color
            .iter()
            .chain(&images.normal)
            .map(|image| image.path().unwrap().path().to_string_lossy().into_owned())
            .collect();
        loaded.sort();
        let expected = vec![
            "textures/landscape/dirt02.ktx2",
            "textures/landscape/dirt02_n.ktx2",
        ];
        assert_eq!(loaded, expected);
        assert_eq!(
            surface_resource_paths(Some(&terrain), false, &catalog),
            expected
        );
    }

    /// Default images are charged even when a quadrant has no stored texture layers.
    #[test]
    fn null_base_default_images_are_reserved_once() {
        let (_directory, catalog) = catalog();
        let mut terrain = terrain();
        terrain.layers.clear();
        assert_eq!(
            surface_resource_paths(Some(&terrain), false, &catalog),
            vec![
                "textures/landscape/dirt02.ktx2",
                "textures/landscape/dirt02_n.ktx2"
            ]
        );
        terrain.layers.push(TerrainLayerSnapshot {
            texture_form_id: 0,
            quadrant: 0,
            layer: 0,
            is_base: true,
            weights: vec![],
        });
        assert_eq!(
            surface_resource_paths(Some(&terrain), false, &catalog),
            vec![
                "textures/landscape/dirt02.ktx2",
                "textures/landscape/dirt02_n.ktx2"
            ]
        );
    }

    #[test]
    fn hidden_quadrants_reserve_no_landscape_textures_and_keep_water() {
        let (directory, _) = catalog();
        let path = directory.path().join("world.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "INSERT INTO texture_sets VALUES(2,'Textures\\Hidden.dds','Textures\\Hidden_n.dds');
                 INSERT INTO landscape_textures VALUES(11,2);",
            )
            .unwrap();
        let catalog = AssetCatalog::open(&path).unwrap();
        let mut terrain = terrain();
        // Quadrant 2 alone uses the second texture set.
        terrain.layers[2].texture_form_id = 11;
        assert_eq!(
            surface_resource_paths(Some(&terrain), false, &catalog),
            vec![
                "textures/hidden.ktx2",
                "textures/hidden_n.ktx2",
                "textures/shared.ktx2",
                "textures/shared_n.ktx2",
            ]
        );

        terrain.land_hide_flags = 0x04;
        assert_eq!(
            surface_resource_paths(Some(&terrain), false, &catalog),
            vec!["textures/shared.ktx2", "textures/shared_n.ktx2"],
            "hidden quadrant 2 must not reserve its textures"
        );

        terrain.land_hide_flags = 0x0F;
        assert!(
            surface_resource_paths(Some(&terrain), false, &catalog).is_empty(),
            "a fully hidden cell must reserve no landscape textures"
        );
        assert_eq!(
            surface_resource_paths(Some(&terrain), true, &catalog),
            vec!["textures/water_n.ktx2"],
            "the hide mask must not change the water reservation"
        );
    }

    #[test]
    fn invalid_or_absent_water_height_has_no_flow_texture_reservation() {
        let (_directory, catalog) = catalog();
        for water_height in [
            None,
            Some(f32::NAN),
            Some(f32::INFINITY),
            Some(2_147_483_648.0),
            Some(f32::MAX),
        ] {
            let mut terrain = terrain();
            terrain.water_height = water_height;
            assert_eq!(
                surface_resource_paths(Some(&terrain), true, &catalog).len(),
                2,
                "water_height {water_height:?} must not reserve a flow texture"
            );
        }
        // Heights between the old 1e7 engine limit and 2^31 are valid converter heights:
        // they reserve the flow texture like any other flat water.
        for water_height in [10_000_000.0, 1.0e8, -1.0e8, -2_147_483_648.0] {
            let mut terrain = terrain();
            terrain.water_height = Some(water_height);
            assert_eq!(
                surface_resource_paths(Some(&terrain), true, &catalog).len(),
                3,
                "water_height {water_height} must reserve a flow texture"
            );
        }
    }

    #[test]
    fn surface_watch_ignores_placed_models_and_persistent_reflection_texture() {
        let mut world = World::new();
        world.init_resource::<Assets<Mesh>>();
        world.init_resource::<Assets<Image>>();
        world.init_resource::<Assets<TerrainMaterial>>();
        world.init_resource::<Assets<WaterMaterial>>();
        let surface_mesh = world.resource_mut::<Assets<Mesh>>().add(Cuboid::default());
        let placed_mesh = world.resource_mut::<Assets<Mesh>>().add(Cuboid::default());
        let diffuse = world.resource_mut::<Assets<Image>>().add(Image::default());
        let normal = world.resource_mut::<Assets<Image>>().add(Image::default());
        let reflection = world.resource_mut::<Assets<Image>>().add(Image::default());
        let terrain_material =
            world
                .resource_mut::<Assets<TerrainMaterial>>()
                .add(TerrainMaterial {
                    base: StandardMaterial::default(),
                    extension: TerrainExtension::fixture(
                        &terrain(),
                        0,
                        std::array::from_fn(|_| diffuse.clone()),
                    )
                    .unwrap(),
                });
        let water_material = world
            .resource_mut::<Assets<WaterMaterial>>()
            .add(WaterMaterial {
                base: StandardMaterial::default(),
                extension: WaterExtension::with_reflection(
                    reflection.clone(),
                    Some(normal.clone()),
                ),
            });
        let root = world.spawn_empty().id();
        world.spawn((
            TerrainPatch,
            Mesh3d(surface_mesh.clone()),
            MeshMaterial3d(terrain_material.clone()),
            ChildOf(root),
        ));
        world.spawn((
            WaterSurface,
            Mesh3d(surface_mesh.clone()),
            MeshMaterial3d(water_material.clone()),
            ChildOf(root),
        ));
        world.spawn((Mesh3d(placed_mesh), ChildOf(root)));
        let demand = collect_surface_demand(&mut world, root);
        assert_eq!(demand.meshes, vec![surface_mesh.id()]);
        assert_eq!(demand.images.len(), 2);
        assert!(demand.images.contains(&diffuse.id()));
        assert!(demand.images.contains(&normal.id()));
        assert!(!demand.images.contains(&reflection.id()));
        assert!(demand.materials.contains(&terrain_material.id().into()));
        assert!(demand.materials.contains(&water_material.id().into()));
    }
}
