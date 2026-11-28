//! Single source of truth for the interior room holding the streaming camera (#1115).
//!
//! Interior room lighting (SPEC-1), point-light fade, and image-space room selection (SPEC-2) all
//! read [`CameraRoom`], which [`select_camera_room`] computes once per frame in
//! [`super::interior::EnvironmentSet`].
//!
//! The selection uses the cell's portal graph ([`RoomCullingState::rooms_at`]) at retail's room
//! point: the camera position plus its near distance along the view direction (`RF-ROOM-002`).
//! When multiple rooms hold that point, [`keep_or_first`] retains the previous frame's room
//! (`RF-LIGHT-CPU-026`). When a cell has no usable portal graph, the same lookup point and
//! hysteresis fall back to the cell's `room_bounds` boxes.

use super::{EnvironmentCatalog, RoomBound, interior::SceneEnvironment};
use crate::{
    room_culling::{InteriorRoot, PointRooms, Room, RoomCullingNear, RoomCullingState},
    world::components::{CellRef, StreamingCamera},
};
use bevy::prelude::*;

/// Resolution state of [`CameraRoom`] for the current frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum CameraRoomState {
    /// Outside an interior cell.
    #[default]
    Exterior,
    /// Inside an interior cell whose portal graph is still loading. Consumers apply the cell's
    /// own defaults and do not record the cell as settled, so the first graph answer applies
    /// without a room-crossing blend.
    Pending { cell_id: u32 },
    /// Inside an interior cell with a settled room choice for this frame (from the portal graph,
    /// or from the `room_bounds` box fallback when no usable graph exists).
    Resolved { cell_id: u32, room_id: Option<u32> },
}

/// The interior room the streaming camera is in for the current frame.
///
/// Computed once per frame by [`select_camera_room`]. Downstream systems read [`Self::room_id`],
/// [`Self::settled_cell`], and [`Self::is_pending`] instead of testing room boxes or querying the
/// portal graph themselves.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct CameraRoom {
    state: CameraRoomState,
}

impl CameraRoom {
    pub(crate) const fn exterior() -> Self {
        Self {
            state: CameraRoomState::Exterior,
        }
    }

    pub(crate) const fn pending(cell_id: u32) -> Self {
        Self {
            state: CameraRoomState::Pending { cell_id },
        }
    }

    pub(crate) const fn resolved(cell_id: u32, room_id: Option<u32>) -> Self {
        Self {
            state: CameraRoomState::Resolved { cell_id, room_id },
        }
    }

    /// The active interior cell id, whether its portal graph is pending or settled.
    #[cfg(test)]
    pub(crate) const fn cell_id(&self) -> Option<u32> {
        match self.state {
            CameraRoomState::Exterior => None,
            CameraRoomState::Pending { cell_id } | CameraRoomState::Resolved { cell_id, .. } => {
                Some(cell_id)
            }
        }
    }

    /// The interior cell id once its room choice is settled, or `None` outside an interior or
    /// while the portal graph is pending.
    pub(crate) const fn settled_cell(&self) -> Option<u32> {
        match self.state {
            CameraRoomState::Resolved { cell_id, .. } => Some(cell_id),
            CameraRoomState::Exterior | CameraRoomState::Pending { .. } => None,
        }
    }

    /// The `room_bounds.ref_id` of the room holding the camera, or `None` when outside every
    /// room, outside an interior, or while the portal graph is pending.
    pub(crate) const fn room_id(&self) -> Option<u32> {
        match self.state {
            CameraRoomState::Resolved { room_id, .. } => room_id,
            CameraRoomState::Exterior | CameraRoomState::Pending { .. } => None,
        }
    }

    /// `true` while the active interior cell's portal graph is still loading.
    #[cfg(test)]
    pub(crate) const fn is_pending(&self) -> bool {
        matches!(self.state, CameraRoomState::Pending { .. })
    }
}

/// The room a point is in, out of the rooms that hold it, in table order.
///
/// `RF-LIGHT-CPU-026`: retail first re-tests the room it already has, and only when the point has
/// left that room takes the first room in order that holds it. `last` is the room of the previous
/// frame in the same cell, so a point inside two overlapping rooms stays in the first one entered.
pub(crate) fn keep_or_first(holding: &[u32], last: Option<u32>) -> Option<u32> {
    last.filter(|id| holding.contains(id))
        .or_else(|| holding.first().copied())
}

fn room_box_contains(bound: &RoomBound, point: Vec3) -> bool {
    Room::from_creation(bound.ref_id, bound.position, bound.rotation, bound.half).contains(point)
}

/// The camera that chooses the current interior room, with its near lookup distance.
type CameraRoomQuery<'w, 's> =
    Query<'w, 's, (&'static Transform, Option<&'static RoomCullingNear>), With<StreamingCamera>>;

/// Selects the streaming camera's current interior room once per frame.
///
/// Runs after `select_environment` and before both `select_retail_image_space` and
/// `apply_interior_lighting` inside [`super::interior::EnvironmentSet`].
pub(crate) fn select_camera_room(
    scene: Res<SceneEnvironment>,
    catalog: Res<EnvironmentCatalog>,
    cameras: CameraRoomQuery,
    graphs: Option<Res<RoomCullingState>>,
    roots: Query<&GlobalTransform, InteriorRoot>,
    cell_roots: Query<(&CellRef, &GlobalTransform), InteriorRoot>,
    mut camera_room: ResMut<CameraRoom>,
) {
    let Some(cell_id) = scene.interior.as_ref().map(|interior| interior.cell_id) else {
        camera_room.set_if_neq(CameraRoom::exterior());
        return;
    };
    let point = cameras.iter().next().map(|(transform, near)| {
        near.map_or(transform.translation, |near| {
            near.world_point(&GlobalTransform::from(*transform))
        })
    });
    let found = match (point, graphs) {
        (Some(point), Some(graphs)) => graphs.rooms_at(cell_id, point, &roots),
        _ => PointRooms::Unavailable,
    };
    let last = (camera_room.settled_cell() == Some(cell_id))
        .then(|| camera_room.room_id())
        .flatten();
    let next = match found {
        PointRooms::Pending => CameraRoom::pending(cell_id),
        PointRooms::Holding(holding) => {
            CameraRoom::resolved(cell_id, keep_or_first(&holding, last))
        }
        PointRooms::Unavailable => {
            let room_id = point.and_then(|point| {
                let local = cell_roots
                    .iter()
                    .find_map(|(cell, root)| (cell.0 == cell_id).then_some(root))
                    .map_or(point, |root| {
                        root.affine().inverse().transform_point3(point)
                    });
                let holding: Vec<u32> = catalog
                    .room_bounds(cell_id)
                    .iter()
                    .filter(|bound| room_box_contains(bound, local))
                    .map(|bound| bound.ref_id)
                    .collect();
                keep_or_first(&holding, last)
            });
            CameraRoom::resolved(cell_id, room_id)
        }
    };
    camera_room.set_if_neq(next);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        color_pipeline::SceneGradeSource,
        retail_hdr::RetailImageSpace,
        room_culling::{Portal, PortalSide, RoomGraph, load_room_graph},
        streaming::{ActiveSpace, creation_to_bevy},
        visual_profile::VisualProfile,
        world::{
            components::StreamedCellRoot,
            environment::interior::{InteriorEnvironmentPlugin, InteriorFog, WorldSun},
        },
    };
    use bevy::time::TimeUpdateStrategy;
    use regex::Regex;
    use rusqlite::Connection;
    use std::{
        path::{Path, PathBuf},
        time::Duration,
    };

    const CELL: u32 = 225_758;
    const CELL_IMGS: u32 = 0x1000;
    const ROOM_A: u32 = 100;
    const ROOM_B: u32 = 200;
    const LGTM_A: u32 = 301;
    const LGTM_B: u32 = 302;
    const IMGS_A: u32 = 0x2001;
    const IMGS_B: u32 = 0x2002;
    const CELL_DIR: [u8; 3] = [44, 47, 48];
    const ROOM_A_DIR: [u8; 3] = [10, 20, 30];
    const ROOM_B_DIR: [u8; 3] = [200, 150, 100];

    fn room_database(room_sql: &str) -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS room_bounds (
                     ref_id INTEGER PRIMARY KEY, cell_id INTEGER NOT NULL,
                     pos_x REAL NOT NULL, pos_y REAL NOT NULL, pos_z REAL NOT NULL,
                     rot_x REAL NOT NULL, rot_y REAL NOT NULL, rot_z REAL NOT NULL,
                     half_x REAL NOT NULL, half_y REAL NOT NULL, half_z REAL NOT NULL,
                     lighting_template_id INTEGER, image_space_id INTEGER,
                     flags INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO cell_environment(cell_id,data_flags,image_space_id)
                 VALUES(225758,129,4096);
                 INSERT INTO image_spaces(
                     id,eye_adaptation_speed,bloom_blur_radius,bloom_threshold,bloom_scale,
                     receive_bloom_threshold,white,sunlight_scale,sky_scale,
                     eye_adaptation_strength,saturation,brightness,contrast,
                     tint_amount,tint_r,tint_g,tint_b)
                 VALUES
                   (4096,3.0,7.0,0.6,0.5,0.15,0.15,1.0,1.5,3.0,0.9,1.0,1.1,0.0,0.0,0.0,0.0),
                   (8193,3.0,7.0,0.6,0.5,0.15,0.25,1.2,1.5,3.0,0.9,2.0,1.1,0.0,0.0,0.0,0.0),
                   (8194,3.0,7.0,0.6,0.5,0.15,0.35,1.4,1.5,3.0,0.9,3.0,1.1,0.0,0.0,0.0,0.0);
                 INSERT INTO cell_lighting(cell_id,lighting_template_id,xcll_size,
                    ambient_r,ambient_g,ambient_b,directional_r,directional_g,directional_b,
                    fog_near_r,fog_near_g,fog_near_b,fog_near,fog_far,
                    directional_rotation_xy,directional_rotation_z,directional_fade,
                    fog_clip_distance,fog_power,
                    dalc_x_pos_r,dalc_x_pos_g,dalc_x_pos_b,dalc_x_neg_r,dalc_x_neg_g,dalc_x_neg_b,
                    dalc_y_pos_r,dalc_y_pos_g,dalc_y_pos_b,dalc_y_neg_r,dalc_y_neg_g,dalc_y_neg_b,
                    dalc_z_pos_r,dalc_z_pos_g,dalc_z_pos_b,dalc_z_neg_r,dalc_z_neg_g,dalc_z_neg_b,
                    fog_far_r,fog_far_g,fog_far_b,fog_max,light_fade_begin,light_fade_end,
                    inherit_flags)
                 VALUES(225758,NULL,92,66,60,40,44,47,48,75,99,97,100.0,12000.0,270,240,0.0,12000.0,
                    1.0,72,60,41,59,60,38,66,62,40,66,57,40,31,28,18,105,96,65,
                    75,99,97,1.0,0.0,0.0,0);
                 INSERT INTO lighting_templates(id,editor_id,data_size,
                    ambient_r,ambient_g,ambient_b,directional_r,directional_g,directional_b,
                    fog_near_r,fog_near_g,fog_near_b,fog_near,fog_far,
                    directional_rotation_xy,directional_rotation_z,fog_power,fog_max,
                    fog_far_r,fog_far_g,fog_far_b,
                    subrecord_dalc_x_pos_r,subrecord_dalc_x_pos_g,subrecord_dalc_x_pos_b,
                    subrecord_dalc_x_neg_r,subrecord_dalc_x_neg_g,subrecord_dalc_x_neg_b,
                    subrecord_dalc_y_pos_r,subrecord_dalc_y_pos_g,subrecord_dalc_y_pos_b,
                    subrecord_dalc_y_neg_r,subrecord_dalc_y_neg_g,subrecord_dalc_y_neg_b,
                    subrecord_dalc_z_pos_r,subrecord_dalc_z_pos_g,subrecord_dalc_z_pos_b,
                    subrecord_dalc_z_neg_r,subrecord_dalc_z_neg_g,subrecord_dalc_z_neg_b)
                 VALUES
                   (301,'RoomA',92,0,0,0,10,20,30,1,2,3,50.0,2000.0,0,0,1.0,1.0,1,2,3,
                    10,10,10,10,10,10,10,10,10,10,10,10,10,10,10,10,10,10),
                   (302,'RoomB',92,0,0,0,200,150,100,4,5,6,50.0,3000.0,0,0,1.0,1.0,4,5,6,
                    20,20,20,20,20,20,20,20,20,20,20,20,20,20,20,20,20,20);",
            )
            .unwrap();
        connection.execute_batch(room_sql).unwrap();
        let _ = (CELL_IMGS, LGTM_A, LGTM_B, IMGS_A, IMGS_B);
        connection
    }

    fn test_app(catalog: EnvironmentCatalog, dt_secs: f32) -> (App, Entity) {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(
                dt_secs,
            )))
            .insert_resource(catalog)
            .insert_resource(ActiveSpace {
                interior: Some(CELL),
                ..default()
            })
            .insert_resource(VisualProfile::Skyrim)
            .insert_resource(SceneGradeSource::default().with_weather(VisualProfile::Skyrim, None))
            .add_plugins(InteriorEnvironmentPlugin);
        let sun = app
            .world_mut()
            .spawn((DirectionalLight::default(), WorldSun, Transform::default()))
            .id();
        (app, sun)
    }

    fn retail_rgb(bytes: [u8; 3]) -> Color {
        Color::linear_rgb(
            f32::from(bytes[0]) / 255.0,
            f32::from(bytes[1]) / 255.0,
            f32::from(bytes[2]) / 255.0,
        )
    }

    fn sun_color(app: &App, sun: Entity) -> Color {
        app.world().get::<DirectionalLight>(sun).unwrap().color
    }

    fn image_space_brightness(app: &App) -> f32 {
        app.world().resource::<RetailImageSpace>().block.brightness
    }

    /// Near a portal, the camera eye is inside Room A while the near lookup point
    /// (`eye + forward * 15`, RF-ROOM-002) lies inside Room B. Both interior lighting and
    /// image-space selection read [`CameraRoom`], so both pick Room B when facing the portal and
    /// Room A when turned away at the exact same eye position.
    #[test]
    fn near_portal_camera_gives_the_same_room_to_lighting_and_image_space() {
        let conn = room_database(
            "INSERT INTO room_bounds(ref_id,cell_id,pos_x,pos_y,pos_z,rot_x,rot_y,rot_z,
                half_x,half_y,half_z,lighting_template_id,image_space_id)
             VALUES
               (100,225758,-50,0,0,0,0,0,50,50,50,301,8193),
               (200,225758, 50,0,0,0,0,0,50,50,50,302,8194);",
        );
        let catalog = EnvironmentCatalog::from_connection(&conn);
        let (mut app, sun) = test_app(catalog, 4.0);

        let room_a = Room::from_creation(ROOM_A, [-50.0, 0.0, 0.0], [0.0; 3], [50.0; 3]);
        let room_b = Room::from_creation(ROOM_B, [50.0, 0.0, 0.0], [0.0; 3], [50.0; 3]);
        let portal = Portal::from_creation(
            500,
            [0.0, 0.0, 0.0],
            [0.0, 0.0, std::f32::consts::FRAC_PI_2],
            [40.0, 40.0],
            [PortalSide::Room(0), PortalSide::Room(1)],
        );
        let graph = RoomGraph {
            rooms: vec![room_a, room_b],
            portals: vec![portal],
            ..default()
        };
        let root = app
            .world_mut()
            .spawn((StreamedCellRoot, CellRef(CELL), GlobalTransform::IDENTITY))
            .id();
        let mut culling = RoomCullingState::unread();
        culling.insert_graph(CELL, root, graph);
        app.insert_resource(culling);

        // Eye is 5 Creation units inside Room A (x = -5), facing +X across the x = 0 portal:
        // eye is in Room A, but eye + 15 * forward = (+10, 0, 0) is inside Room B.
        let eye = creation_to_bevy(Vec3::new(-5.0, 0.0, 0.0));
        let camera = app
            .world_mut()
            .spawn((
                StreamingCamera,
                RoomCullingNear::SKYRIM,
                Transform::from_translation(eye).looking_at(eye + Vec3::X * 100.0, Vec3::Y),
            ))
            .id();

        app.update();
        assert_eq!(app.world().resource::<CameraRoom>().room_id(), Some(ROOM_B));
        assert_eq!(sun_color(&app, sun), retail_rgb(ROOM_B_DIR));
        assert_eq!(
            app.world().resource::<InteriorFog>().0.unwrap().near_color,
            [4, 5, 6]
        );
        assert_eq!(image_space_brightness(&app), 3.0);

        // Turn 180 degrees at the same eye: the near point is now at x = -20 (inside Room A).
        // `Time<Virtual>` caps each frame's delta at 0.25 s, so 12 frames finish the 3 s IMGS fade.
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .look_at(eye - Vec3::X * 100.0, Vec3::Y);
        for _ in 0..12 {
            app.update();
        }
        assert_eq!(app.world().resource::<CameraRoom>().room_id(), Some(ROOM_A));
        assert_eq!(sun_color(&app, sun), retail_rgb(ROOM_A_DIR));
        assert_eq!(
            app.world().resource::<InteriorFog>().0.unwrap().near_color,
            [1, 2, 3]
        );
        assert_eq!(image_space_brightness(&app), 2.0);
    }

    /// While the portal graph is pending, both lighting and image space apply the cell's own
    /// defaults; when the graph arrives, both snap immediately to the starting room without a
    /// false 3-second room fade.
    #[test]
    fn pending_portal_graph_uses_cell_defaults_and_snaps_both_systems_when_loaded() {
        let conn = room_database(
            "INSERT INTO room_bounds(ref_id,cell_id,pos_x,pos_y,pos_z,rot_x,rot_y,rot_z,
                half_x,half_y,half_z,lighting_template_id,image_space_id)
             VALUES(200,225758,50,0,0,0,0,0,50,50,50,302,8194);",
        );
        let catalog = EnvironmentCatalog::from_connection(&conn);
        // Tiny frame step (0.05 s << 3.0 s) proves the image space snaps instead of fading.
        let (mut app, sun) = test_app(catalog, 0.05);
        app.insert_resource(RoomCullingState::unread());
        let root = app
            .world_mut()
            .spawn((StreamedCellRoot, CellRef(CELL), GlobalTransform::IDENTITY))
            .id();
        app.world_mut().spawn((
            StreamingCamera,
            RoomCullingNear::SKYRIM,
            Transform::from_translation(creation_to_bevy(Vec3::new(50.0, 0.0, 0.0))),
        ));

        app.update();
        let state = *app.world().resource::<CameraRoom>();
        assert!(state.is_pending());
        assert_eq!(state.cell_id(), Some(CELL));
        assert_eq!(state.settled_cell(), None);
        assert_eq!(state.room_id(), None);
        assert_eq!(sun_color(&app, sun), retail_rgb(CELL_DIR));
        assert_eq!(image_space_brightness(&app), 1.0);

        app.world_mut()
            .resource_mut::<RoomCullingState>()
            .insert_graph(
                CELL,
                root,
                RoomGraph {
                    rooms: vec![Room::from_creation(
                        ROOM_B,
                        [50.0, 0.0, 0.0],
                        [0.0; 3],
                        [50.0; 3],
                    )],
                    ..default()
                },
            );
        app.update();
        let state = *app.world().resource::<CameraRoom>();
        assert!(!state.is_pending());
        assert_eq!(state.settled_cell(), Some(CELL));
        assert_eq!(state.room_id(), Some(ROOM_B));
        assert_eq!(sun_color(&app, sun), retail_rgb(ROOM_B_DIR));
        assert_eq!(
            image_space_brightness(&app),
            3.0,
            "first settled graph answer snaps without blending from the cell block"
        );
    }

    /// Overlapping rooms retain the previously occupied room (`RF-LIGHT-CPU-026`) for both
    /// lighting and image space, whether backed by the portal graph or the box fallback.
    #[test]
    fn overlapping_rooms_keep_the_previous_room_for_both_systems() {
        for with_graph in [true, false] {
            let conn = room_database(
                "INSERT INTO room_bounds(ref_id,cell_id,pos_x,pos_y,pos_z,rot_x,rot_y,rot_z,
                    half_x,half_y,half_z,lighting_template_id,image_space_id)
                 VALUES
                   (100,225758,-20,0,0,0,0,0,40,40,40,301,8193),
                   (200,225758, 20,0,0,0,0,0,40,40,40,302,8194);",
            );
            let catalog = EnvironmentCatalog::from_connection(&conn);
            let (mut app, sun) = test_app(catalog, 4.0);
            if with_graph {
                let root = app
                    .world_mut()
                    .spawn((StreamedCellRoot, CellRef(CELL), GlobalTransform::IDENTITY))
                    .id();
                let mut culling = RoomCullingState::unread();
                culling.insert_graph(
                    CELL,
                    root,
                    RoomGraph {
                        rooms: vec![
                            Room::from_creation(ROOM_A, [-20.0, 0.0, 0.0], [0.0; 3], [40.0; 3]),
                            Room::from_creation(ROOM_B, [20.0, 0.0, 0.0], [0.0; 3], [40.0; 3]),
                        ],
                        ..default()
                    },
                );
                app.insert_resource(culling);
            }
            // Start inside Room B only (x = 50).
            let camera = app
                .world_mut()
                .spawn((
                    StreamingCamera,
                    Transform::from_translation(creation_to_bevy(Vec3::new(50.0, 0.0, 0.0))),
                ))
                .id();
            app.update();
            assert_eq!(app.world().resource::<CameraRoom>().room_id(), Some(ROOM_B));
            assert_eq!(sun_color(&app, sun), retail_rgb(ROOM_B_DIR));
            assert_eq!(image_space_brightness(&app), 3.0);

            // Move into the overlap x = 0: both systems must keep Room B instead of jumping to A.
            app.world_mut()
                .get_mut::<Transform>(camera)
                .unwrap()
                .translation = Vec3::ZERO;
            app.update();
            assert_eq!(
                app.world().resource::<CameraRoom>().room_id(),
                Some(ROOM_B),
                "with_graph={with_graph}"
            );
            assert_eq!(sun_color(&app, sun), retail_rgb(ROOM_B_DIR));
            assert_eq!(image_space_brightness(&app), 3.0);

            // Leave Room B into Room A only (x = -50), then finish the 3 s IMGS fade (12 * 0.25 s).
            app.world_mut()
                .get_mut::<Transform>(camera)
                .unwrap()
                .translation = creation_to_bevy(Vec3::new(-50.0, 0.0, 0.0));
            for _ in 0..12 {
                app.update();
            }
            assert_eq!(app.world().resource::<CameraRoom>().room_id(), Some(ROOM_A));
            assert_eq!(sun_color(&app, sun), retail_rgb(ROOM_A_DIR));
            assert_eq!(image_space_brightness(&app), 2.0);

            // Re-enter the overlap from Room A: now both systems keep Room A.
            app.world_mut()
                .get_mut::<Transform>(camera)
                .unwrap()
                .translation = Vec3::ZERO;
            app.update();
            assert_eq!(app.world().resource::<CameraRoom>().room_id(), Some(ROOM_A));
            assert_eq!(sun_color(&app, sun), retail_rgb(ROOM_A_DIR));
            assert_eq!(image_space_brightness(&app), 2.0);
        }
    }

    /// Without a portal graph, the box fallback tests all `room_bounds` rows in `ref_id` order
    /// (not only templated rooms). An untemplated room with an image space holds the camera for
    /// both systems: image space takes that room's IMGS, while lighting falls back to the cell.
    #[test]
    fn box_fallback_handles_image_space_only_rooms_and_untemplated_overlap() {
        let conn = room_database(
            "INSERT INTO room_bounds(ref_id,cell_id,pos_x,pos_y,pos_z,rot_x,rot_y,rot_z,
                half_x,half_y,half_z,lighting_template_id,image_space_id)
             VALUES
               (100,225758,0,0,0,0,0,0,40,40,40,NULL,8193),
               (200,225758,0,0,0,0,0,0,40,40,40,302,8194);",
        );
        let catalog = EnvironmentCatalog::from_connection(&conn);
        let (mut app, sun) = test_app(catalog, 4.0);
        app.world_mut()
            .spawn((StreamingCamera, Transform::from_translation(Vec3::ZERO)));
        app.update();
        assert_eq!(app.world().resource::<CameraRoom>().room_id(), Some(ROOM_A));
        assert_eq!(
            sun_color(&app, sun),
            retail_rgb(CELL_DIR),
            "room 100 has no lighting template, so cell lighting applies"
        );
        assert_eq!(
            image_space_brightness(&app),
            2.0,
            "room 100 supplies its own image space"
        );
    }

    /// An authored `XLRM` room group answers as its master room in the portal graph. Inside a
    /// slave room box, both lighting and image space take the master room's records.
    #[test]
    fn authored_room_group_gives_master_room_to_both_systems() {
        let conn = room_database(
            "CREATE TABLE IF NOT EXISTS room_portals (
                 ref_id INTEGER PRIMARY KEY, cell_id INTEGER NOT NULL,
                 pos_x REAL NOT NULL, pos_y REAL NOT NULL, pos_z REAL NOT NULL,
                 rot_x REAL NOT NULL, rot_y REAL NOT NULL, rot_z REAL NOT NULL,
                 half_x REAL NOT NULL, half_z REAL NOT NULL,
                 room_a INTEGER, room_b INTEGER,
                 unbounded_a INTEGER NOT NULL DEFAULT 0,
                 unbounded_b INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS room_links (
                 room_ref INTEGER NOT NULL, linked_ref INTEGER NOT NULL,
                 link_index INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (room_ref, linked_ref));
             CREATE TABLE IF NOT EXISTS reference_rooms (
                 reference_id INTEGER NOT NULL, room_ref INTEGER NOT NULL,
                 contained INTEGER NOT NULL,
                 PRIMARY KEY (reference_id, room_ref)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS room_graph_stats (
                 name TEXT PRIMARY KEY, value INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS room_reference_rules (
                 reference_id INTEGER, cell_id INTEGER, assignment TEXT, target_ref INTEGER);
             CREATE TABLE IF NOT EXISTS room_model_bounds (
                 base_form_id INTEGER, center_x REAL, center_y REAL, center_z REAL, radius REAL);
             CREATE TABLE IF NOT EXISTS room_graph_cells (cell_id INTEGER, complete INTEGER);
             INSERT OR REPLACE INTO room_graph_stats VALUES
               ('visibility_version',2),('assignment_version',1);
             INSERT OR REPLACE INTO room_graph_cells VALUES(225758,1);
             INSERT INTO room_bounds(ref_id,cell_id,pos_x,pos_y,pos_z,rot_x,rot_y,rot_z,
                half_x,half_y,half_z,lighting_template_id,image_space_id,flags)
             VALUES
               (100,225758,  0,0,0,0,0,0,40,40,40,301,8193,256),
               (200,225758,200,0,0,0,0,0,40,40,40,302,8194,0);
             INSERT INTO room_links(room_ref,linked_ref,link_index)
             VALUES(100,200,0),(200,100,0);",
        );
        let graph = load_room_graph(&conn, CELL).unwrap();
        let catalog = EnvironmentCatalog::from_connection(&conn);
        let (mut app, sun) = test_app(catalog, 4.0);
        let root = app
            .world_mut()
            .spawn((StreamedCellRoot, CellRef(CELL), GlobalTransform::IDENTITY))
            .id();
        let mut culling = RoomCullingState::unread();
        culling.insert_graph(CELL, root, graph);
        app.insert_resource(culling);

        // Camera is inside slave Room B's disjoint box (x = 200), outside master Room A's box.
        app.world_mut().spawn((
            StreamingCamera,
            RoomCullingNear::SKYRIM,
            Transform::from_translation(creation_to_bevy(Vec3::new(200.0, 0.0, 0.0))),
        ));
        app.update();
        assert_eq!(app.world().resource::<CameraRoom>().room_id(), Some(ROOM_A));
        assert_eq!(sun_color(&app, sun), retail_rgb(ROOM_A_DIR));
        assert_eq!(image_space_brightness(&app), 2.0);
    }

    // ----- single camera-room selector guard ------------------------------------------------

    #[derive(Debug, PartialEq, Eq)]
    struct GuardFinding {
        file: String,
        line: usize,
        rule: &'static str,
        text: String,
    }

    struct SelectorRule {
        name: &'static str,
        pattern: &'static str,
        allowed_files: &'static [&'static str],
    }

    const SELECTOR_RULES: &[SelectorRule] = &[
        SelectorRule {
            name: "rooms_at",
            pattern: r"\brooms_at\s*\(",
            allowed_files: &["room_culling.rs", "world/environment/camera_room.rs"],
        },
        SelectorRule {
            name: "rooms_containing",
            pattern: r"\brooms_containing\s*\(",
            allowed_files: &["room_culling.rs", "room_culling/occluder_data.rs"],
        },
        SelectorRule {
            name: "room_bounds_access",
            pattern: r"\.room_bounds\s*\(",
            allowed_files: &[
                "world/environment.rs",
                "world/environment/interior.rs",
                "world/environment/camera_room.rs",
            ],
        },
        SelectorRule {
            name: "room_from_creation",
            pattern: r"\bRoom::from_creation\s*\(",
            allowed_files: &[
                "room_culling.rs",
                "room_culling/occlusion.rs",
                "world/environment/camera_room.rs",
            ],
        },
        SelectorRule {
            name: "room_culling_near",
            pattern: r"\bRoomCullingNear\b",
            allowed_files: &[
                "room_culling.rs",
                "app.rs",
                "world/environment/camera_room.rs",
            ],
        },
        SelectorRule {
            name: "legacy_room_selector",
            pattern: r"(?:\.(?:room_at|active_render)\s*\(|\bfn\s+(?:room_at|active_render)\b|\bRoomBound::contains\b)",
            allowed_files: &[],
        },
    ];

    /// Scans the non-test production section of one source file against [`SELECTOR_RULES`].
    fn scan_source(relative_path: &str, source: &str) -> (Vec<GuardFinding>, usize) {
        let production = source
            .find("#[cfg(test)]\nmod ")
            .or_else(|| source.find("#[cfg(test)]\r\nmod "))
            .map_or(source, |end| &source[..end]);
        let compiled: Vec<(&SelectorRule, Regex)> = SELECTOR_RULES
            .iter()
            .map(|rule| (rule, Regex::new(rule.pattern).unwrap()))
            .collect();
        let mut findings = Vec::new();
        let mut allowed_hits = 0;
        for (index, line) in production.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            for (rule, regex) in &compiled {
                if !regex.is_match(code) {
                    continue;
                }
                if rule.allowed_files.contains(&relative_path) {
                    allowed_hits += 1;
                } else {
                    findings.push(GuardFinding {
                        file: relative_path.to_owned(),
                        line: index + 1,
                        rule: rule.name,
                        text: line.trim().to_owned(),
                    });
                }
            }
        }
        (findings, allowed_hits)
    }

    fn collect_engine_sources(directory: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_engine_sources(&path, out);
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy();
            if path.extension().is_some_and(|ext| ext == "rs")
                && !name.ends_with("_tests.rs")
                && !name.ends_with("_fixture.rs")
                && name != "tests.rs"
            {
                out.push(path);
            }
        }
    }

    /// Guard (#1115): only `world/environment/camera_room.rs` may select the streaming camera's
    /// room. Any second room selector elsewhere in production engine code fails this test.
    #[test]
    fn only_camera_room_selects_the_cameras_room() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_engine_sources(&root, &mut files);
        assert!(files.len() > 50, "the scan found {} files", files.len());
        let mut findings = Vec::new();
        let mut camera_room_hits = 0;
        for file in &files {
            let relative = file
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let source = std::fs::read_to_string(file).unwrap();
            let (file_findings, allowed) = scan_source(&relative, &source);
            if relative == "world/environment/camera_room.rs" {
                camera_room_hits += allowed;
            }
            findings.extend(file_findings);
        }
        assert!(
            findings.is_empty(),
            "unexpected camera-room selector outside world/environment/camera_room.rs:\n{}",
            findings
                .iter()
                .map(|finding| format!(
                    "{}:{} [{}]: {}",
                    finding.file, finding.line, finding.rule, finding.text
                ))
                .collect::<Vec<_>>()
                .join("\n")
        );
        // `camera_room.rs` uses `rooms_at`, `room_bounds`, `Room::from_creation`, and
        // `RoomCullingNear`; requiring those hits ensures a broken pattern cannot silence the guard.
        assert!(
            camera_room_hits >= 4,
            "expected at least 4 allowed selector hits in camera_room.rs, got {camera_room_hits}"
        );
    }

    #[test]
    fn the_single_selector_guard_catches_a_second_room_selector() {
        for (path, snippet, expected_rule) in [
            (
                "retail_hdr.rs",
                "let room = catalog.room_bounds(cell).iter().find(|r| r.contains(pos));",
                "room_bounds_access",
            ),
            (
                "retail_image_space.rs",
                "let found = graphs.rooms_at(cell_id, point, &roots);",
                "rooms_at",
            ),
            (
                "world/environment/interior.rs",
                "let room = scene.room_at(point, last);",
                "legacy_room_selector",
            ),
            (
                "light_dynamics.rs",
                "let render = scene.active_render(Some(camera));",
                "legacy_room_selector",
            ),
            (
                "retail_hdr.rs",
                "let near_point = near.world_point(&GlobalTransform::from(*transform)); // RoomCullingNear\nlet _: Option<&RoomCullingNear> = near;",
                "room_culling_near",
            ),
            (
                "sky.rs",
                "let rooms = graph.rooms_containing(point);",
                "rooms_containing",
            ),
        ] {
            let (findings, _) = scan_source(path, snippet);
            assert!(
                findings.iter().any(|finding| finding.rule == expected_rule),
                "{path} snippet should trigger {expected_rule}, got {findings:?}"
            );
        }
        // Comments and unit tests are ignored.
        let (findings, _) = scan_source(
            "retail_hdr.rs",
            "// Previously called catalog.room_bounds(cell) here.\n\
             #[cfg(test)]\n\
             mod tests {\n\
                 fn t() { let _ = graphs.rooms_at(1, Vec3::ZERO, &roots); }\n\
             }\n",
        );
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }
}
