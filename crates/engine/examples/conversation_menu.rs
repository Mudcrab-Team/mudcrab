//! Native preview of a conversation with an actor of a converted pack, without the world.
//!
//! `cargo run -p engine --example conversation_menu -- <assets folder> <actor reference, hex>`
//!
//! The actor stands in front of the camera as a box, and E speaks to it. With
//! `MUDCRAB_UI_PREVIEW_DIR` set, the example presses the keys itself, saves a picture of the
//! greeting, of the answer to the first topic and of the farewell, and exits. A made-up objective shows
//! the notices of quests.

use bevy::{
    input::{
        ButtonState,
        keyboard::{Key, KeyboardInput},
    },
    prelude::*,
    render::view::screenshot::{Screenshot, save_to_disk},
    window::PrimaryWindow,
};
use engine::{
    actors::{Actor, ActorResolution, ActorSex},
    config::EngineConfig,
    conversation::ConversationPlugin,
    objectives::{ObjectiveChange, ObjectiveNotice, ObjectiveText, ObjectivesPlugin},
    physics::CursorCapture,
    world::components::{FormId, StreamingCamera},
};

/// The keys of the preview, when each one is pressed in seconds, and the picture before it.
const KEYS: [(f32, KeyCode, Option<&str>); 3] = [
    (1.0, KeyCode::KeyE, None),
    (6.0, KeyCode::KeyE, Some("greeting.png")),
    (9.0, KeyCode::Tab, Some("answer.png")),
];
const LAST_PICTURE: f32 = 11.0;

#[derive(Resource)]
struct Preview {
    folder: Option<std::path::PathBuf>,
    done: usize,
    /// When the picture before the next key was taken.
    pictured: Option<f32>,
}

fn main() {
    let usage = "usage: conversation_menu <assets folder> <actor reference, hex>";
    let mut arguments = std::env::args().skip(1);
    let pack = arguments.next().expect(usage);
    let actor = arguments.next().expect(usage);
    let actor = u32::from_str_radix(&actor, 16).expect(usage);
    let folder: Option<std::path::PathBuf> =
        std::env::var_os("MUDCRAB_UI_PREVIEW_DIR").map(Into::into);
    if let Some(folder) = &folder {
        std::fs::create_dir_all(folder).expect("create the folder for the pictures");
    }
    App::new()
        .add_plugins(DefaultPlugins)
        .insert_resource(EngineConfig {
            assets_dir: pack.into(),
            ..default()
        })
        .insert_resource(CursorCapture::Captured)
        .insert_resource(Preview {
            folder,
            done: 0,
            pictured: None,
        })
        .add_plugins((ConversationPlugin, ObjectivesPlugin))
        .add_systems(Startup, show_objectives)
        .add_systems(
            Startup,
            move |mut commands: Commands,
                  mut meshes: ResMut<Assets<Mesh>>,
                  mut materials: ResMut<Assets<StandardMaterial>>| {
                commands.spawn((
                    Camera3d::default(),
                    StreamingCamera,
                    Transform::from_xyz(0.0, 110.0, 0.0),
                ));
                commands.spawn((DirectionalLight::default(), Transform::default()));
                let feet = Transform::from_xyz(0.0, 0.0, -150.0);
                commands.spawn((
                    Actor::new(0, 0, ActorSex::Female, ActorResolution::BodyHead),
                    FormId(actor),
                    feet,
                    Visibility::default(),
                    children![(
                        Mesh3d(meshes.add(Cuboid::new(40.0, 128.0, 25.0))),
                        MeshMaterial3d(materials.add(Color::srgb(0.4, 0.3, 0.2))),
                        Transform::from_xyz(0.0, 64.0, 0.0),
                    )],
                ));
            },
        )
        .add_systems(Update, press_keys)
        .run();
}

fn show_objectives(mut notices: MessageWriter<ObjectiveNotice>) {
    for (change, objective) in [
        (ObjectiveChange::Shown, "Speak to the person in the box"),
        (ObjectiveChange::Completed, "Start the example"),
    ] {
        let text = ObjectiveText {
            quest: Some("An Example Quest".into()),
            objective: objective.into(),
        };
        notices.write(ObjectiveNotice::new(change, text));
    }
}

fn press_keys(
    time: Res<Time<Real>>,
    mut preview: ResMut<Preview>,
    mut commands: Commands,
    mut keys: MessageWriter<KeyboardInput>,
    windows: Query<Entity, With<PrimaryWindow>>,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(folder) = preview.folder.clone() else {
        return;
    };
    let Ok(window) = windows.single() else {
        return;
    };
    let mut picture = |name: &str| {
        commands
            .spawn(Screenshot::primary_window())
            .observe(save_to_disk(folder.join(name)));
    };
    let now = time.elapsed_secs();
    let Some((at, key_code, name)) = KEYS.get(preview.done) else {
        if now > LAST_PICTURE && preview.done == KEYS.len() {
            picture("farewell.png");
            preview.done += 1;
        } else if now > LAST_PICTURE + 2.0 {
            exit.write(AppExit::Success);
        }
        return;
    };
    // The picture needs a moment before the key changes the screen.
    if let Some(name) = name
        && preview.pictured.is_none()
    {
        if now > at - 0.5 {
            picture(name);
            preview.pictured = Some(now);
        }
        return;
    }
    if now > *at && preview.pictured.is_none_or(|taken| now > taken + 0.4) {
        let mut key = |state| {
            keys.write(KeyboardInput {
                key_code: *key_code,
                logical_key: Key::Unidentified(bevy::input::keyboard::NativeKey::Unidentified),
                state,
                text: None,
                repeat: false,
                window,
            });
        };
        key(ButtonState::Pressed);
        key(ButtonState::Released);
        preview.done += 1;
        preview.pictured = None;
    }
}
