//! The player HUD: a crosshair, and a prompt naming where the looked-at door leads.
//!
//! STAND-IN(#569): plain Bevy crosshair and door prompt; retail draws its HUD from `hudmenu.swf`
//! (layout and wording unverified).

use crate::{
    door_crossing::{DoorCrossing, DoorCrossingSet, DoorTarget},
    doors::LoadDoor,
    physics::CursorCapture,
    settings::RenderingSettings,
};
use bevy::{prelude::*, ui::UiSystems};

/// Side of the square crosshair dot, in logical pixels.
const CROSSHAIR_SIZE: f32 = 4.0;

pub struct HudPlugin;

impl Plugin for HudPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Startup, spawn_hud).add_systems(
            PostUpdate,
            // After this frame's door target, before the UI measures the text.
            update_hud.after(DoorCrossingSet).before(UiSystems::Content),
        );
    }
}

/// The full-screen node holding the HUD.
#[derive(Component)]
struct HudRoot;

/// The text under the crosshair.
#[derive(Component)]
struct DoorPrompt;

fn spawn_hud(mut commands: Commands) {
    commands
        .spawn((
            HudRoot,
            Node {
                width: percent(100),
                height: percent(100),
                position_type: PositionType::Absolute,
                align_items: AlignItems::Center,
                justify_content: JustifyContent::Center,
                ..default()
            },
            Visibility::Hidden,
        ))
        .with_children(|root| {
            root.spawn((
                Node {
                    width: px(CROSSHAIR_SIZE),
                    height: px(CROSSHAIR_SIZE),
                    ..default()
                },
                BackgroundColor(Color::srgba(1.0, 1.0, 1.0, 0.8)),
            ));
            root.spawn((
                DoorPrompt,
                Text::default(),
                TextFont {
                    font_size: 22.0.into(),
                    ..default()
                },
                TextLayout::justify(Justify::Center),
                TextShadow::default(),
                // Below the centre, so it never covers what the player is aiming at.
                Node {
                    position_type: PositionType::Absolute,
                    top: percent(56),
                    ..default()
                },
            ));
        });
}

/// What the prompt says for a door. An automatic door needs no key, so it gets none.
fn prompt_text(door: &LoadDoor) -> String {
    if door.is_automatic() {
        return String::new();
    }
    match door.destination_name() {
        Some(name) => format!("E  Open\n{name}"),
        None => "E  Open".to_owned(),
    }
}

/// Show the HUD while the player has control, and fill the prompt from the door target.
fn update_hud(
    capture: Res<CursorCapture>,
    crossing: Res<DoorCrossing>,
    target: Res<DoorTarget>,
    settings: Option<Res<RenderingSettings>>,
    doors: Query<&LoadDoor>,
    mut root: Query<&mut Visibility, With<HudRoot>>,
    mut prompt: Query<&mut Text, With<DoorPrompt>>,
) {
    let enabled = settings.is_none_or(|settings| settings.hud_enabled());
    let visible = enabled && *capture == CursorCapture::Captured && !crossing.is_active();
    for mut visibility in &mut root {
        visibility.set_if_neq(if visible {
            Visibility::Inherited
        } else {
            Visibility::Hidden
        });
    }
    let text = match target.door().map(|entity| doors.get(entity)) {
        Some(Ok(door)) => prompt_text(door),
        _ => String::new(),
    };
    for mut current in &mut prompt {
        if current.0 != text {
            current.0.clone_from(&text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doors::{DoorDestination, DoorFlags};

    fn door(name: Option<&str>, flags: Option<u8>) -> LoadDoor {
        LoadDoor {
            ref_id: 1,
            destination: DoorDestination {
                destination_ref_id: 2,
                interior_cell_id: Some(3),
                worldspace_id: None,
                arrival_position: [0.0; 3],
                arrival_rotation: [0.0; 3],
            },
            flags: flags.map(DoorFlags),
            destination_name: name.map(str::to_owned),
        }
    }

    #[test]
    fn the_prompt_names_the_destination_and_skips_automatic_doors() {
        assert_eq!(
            prompt_text(&door(Some("Riverwood Trader"), None)),
            "E  Open\nRiverwood Trader"
        );
        assert_eq!(prompt_text(&door(None, None)), "E  Open");
        assert_eq!(prompt_text(&door(Some(""), None)), "E  Open");
        assert_eq!(prompt_text(&door(Some("Skyrim"), Some(0x02))), "");
        // Hidden (`FNAM` 0x04) doors still activate, so they keep their prompt.
        assert_eq!(prompt_text(&door(None, Some(0x04))), "E  Open");
    }

    fn shown(app: &mut App) -> (Visibility, String) {
        app.update();
        let world = app.world_mut();
        let visibility = *world
            .query_filtered::<&Visibility, With<HudRoot>>()
            .single(world)
            .unwrap();
        let text = world
            .query_filtered::<&Text, With<DoorPrompt>>()
            .single(world)
            .unwrap()
            .0
            .clone();
        (visibility, text)
    }

    #[test]
    fn the_hud_follows_the_target_the_cursor_and_the_setting() {
        let mut app = App::new();
        app.init_resource::<DoorTarget>()
            .init_resource::<DoorCrossing>()
            .init_resource::<RenderingSettings>()
            .insert_resource(CursorCapture::Captured)
            .add_plugins(HudPlugin);
        let entity = app.world_mut().spawn(door(Some("Skyrim"), None)).id();
        assert_eq!(shown(&mut app), (Visibility::Inherited, String::new()));

        app.insert_resource(DoorTarget::for_test(entity));
        assert_eq!(shown(&mut app).1, "E  Open\nSkyrim");

        app.world_mut().resource_mut::<RenderingSettings>().hud = false;
        assert_eq!(shown(&mut app).0, Visibility::Hidden);
        app.world_mut().resource_mut::<RenderingSettings>().hud = true;

        app.insert_resource(CursorCapture::Released);
        assert_eq!(shown(&mut app).0, Visibility::Hidden);
        app.insert_resource(CursorCapture::Captured);

        app.insert_resource(DoorTarget::default());
        assert_eq!(shown(&mut app), (Visibility::Inherited, String::new()));
    }
}
