//! The objectives of quests on the screen: the text of an objective, and the notice that appears when
//! a script shows, completes or fails one. See `docs/specs/engine/quests.md`.

use std::collections::VecDeque;

use bevy::prelude::*;
use condition_rules::{FormId, GameState};

use crate::conditions::{EngineFacts, Fields};

/// How long a notice stays. This engine's own choice, as is the place on the screen.
const NOTICE_SECONDS: f32 = 6.0;
const FADE_SECONDS: f32 = 1.0;
/// How many notices are on the screen at once. The others wait.
const SHOWN: usize = 4;
/// What stands for a name or a number that is not known (Creation Kit wiki, Text Replacement,
/// revision 24702, for an empty alias).
const NO_TEXT: &str = "[...]";

const TEXT: Color = Color::srgb(0.9, 0.92, 0.95);
const TEXT_MUTED: Color = Color::srgb(0.58, 0.63, 0.7);
const PANEL: Color = Color::srgba(0.03, 0.035, 0.045, 0.82);

/// What a script did to an objective.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectiveChange {
    Shown,
    Completed,
    Failed,
}

/// The words for an objective.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectiveText {
    /// The name of the quest. Many quests that only work in the background have none.
    pub quest: Option<String>,
    pub objective: String,
}

/// An objective of a quest changed. The notice shows it.
#[derive(Message, Clone, Debug)]
pub struct ObjectiveNotice {
    change: ObjectiveChange,
    text: ObjectiveText,
}

impl ObjectiveNotice {
    pub fn new(change: ObjectiveChange, text: ObjectiveText) -> Self {
        Self { change, text }
    }
}

/// The words for an objective, with the names and numbers of this moment. `None` when the quest has no
/// such objective, or one without a text.
pub fn objective_text(facts: &EngineFacts<'_>, quest: u32, number: i64) -> Option<ObjectiveText> {
    let fields = facts.fields(quest, "QUST")?;
    let words = objective_words(&fields, number)?;
    Some(ObjectiveText {
        quest: name(&fields),
        objective: replace_tags(&words, |tag, parameter| match tag {
            "alias" => alias_name(facts, &fields, quest, parameter),
            "global" => global_text(facts, &fields, parameter),
            _ => None,
        }),
    })
}

/// `NNAM` holds the text of the `QOBJ` before it.
fn objective_words(fields: &Fields, number: i64) -> Option<String> {
    let mut in_objective = false;
    for (tag, data) in fields.tagged() {
        match tag {
            b"QOBJ" => {
                in_objective = data
                    .first_chunk::<2>()
                    .is_some_and(|found| i64::from(u16::from_le_bytes(*found)) == number);
            }
            b"NNAM" if in_objective => return text(data),
            _ => {}
        }
    }
    None
}

fn name(fields: &Fields) -> Option<String> {
    fields.find(b"FULL").and_then(text)
}

/// The text of a subrecord. `None` for an empty one.
fn text(data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(data);
    let text = text.trim_end_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Put text in the place of every `<Tag=Parameter>`. A tag that `find` does not know, with a subtag
/// for example, becomes [`NO_TEXT`].
fn replace_tags(words: &str, find: impl Fn(&str, &str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = words;
    while let Some((before, after)) = rest.split_once('<') {
        let Some((tag, behind)) = after.split_once('>') else {
            break;
        };
        out.push_str(before);
        let found = tag
            .split_once('=')
            .and_then(|(tag, parameter)| find(&tag.to_ascii_lowercase(), parameter));
        match found {
            Some(found) => out.push_str(&found),
            None => out.push_str(NO_TEXT),
        }
        rest = behind;
    }
    out.push_str(rest);
    out
}

/// The name of what fills an alias of a quest.
fn alias_name(facts: &EngineFacts<'_>, quest: &Fields, id: u32, alias: &str) -> Option<String> {
    let mut fields = quest.tagged();
    let (number, is_location) = loop {
        let (tag, data) = fields.next()?;
        if !matches!(tag, b"ALST" | b"ALLS") {
            continue;
        }
        let number = i32::from_le_bytes(*data.first_chunk::<4>()?);
        // The name of an alias follows its number.
        let (_, name) = fields
            .by_ref()
            .find(|(tag, _)| matches!(*tag, b"ALID" | b"ALED"))?;
        if text(name).is_some_and(|name| name.eq_ignore_ascii_case(alias)) {
            break (number, tag == b"ALLS");
        }
    };
    let display = fields
        .take_while(|(tag, _)| *tag != b"ALED")
        .find(|(tag, _)| *tag == b"ALDN");
    if is_location {
        let location = facts.alias_location(FormId(id), number)??;
        return name(&facts.fields(location.0, "LCTN")?);
    }
    let reference = facts.alias_reference(FormId(id), number)??;
    // Creation Kit wiki, Quest Alias Tab (revision 26283): the title of a message can replace the name
    // of the reference in the alias.
    if let Some((_, message)) = display {
        let message = u32::from_le_bytes(*message.first_chunk::<4>()?);
        return name(&facts.fields(message, "MESG")?).filter(|name| !name.contains('<'));
    }
    name(&facts.name_fields(reference)?)
}

/// The value of a global in the list of the quest (`QTGL`). Whether the game rounds a fraction is
/// unverified.
fn global_text(facts: &EngineFacts<'_>, quest: &Fields, name: &str) -> Option<String> {
    let global = quest.all(b"QTGL").find_map(|data| {
        let global = u32::from_le_bytes(*data.first_chunk::<4>()?);
        let id = text(facts.fields(global, "GLOB")?.find(b"EDID")?)?;
        id.eq_ignore_ascii_case(name).then_some(global)
    })?;
    Some(facts.global_value(FormId(global))?.to_string())
}

/// The notices on the screen and the ones that wait, with the seconds that each one still has.
#[derive(Resource, Default)]
struct Notices(VecDeque<(ObjectiveNotice, f32)>);

/// The box with the notices.
#[derive(Component)]
struct NoticePanel;

/// Shows a notice for each [`ObjectiveNotice`].
pub struct ObjectivesPlugin;

impl Plugin for ObjectivesPlugin {
    fn build(&self, app: &mut App) {
        app.add_message::<ObjectiveNotice>()
            .init_resource::<Notices>()
            .add_systems(Startup, spawn_panel)
            .add_systems(Update, (take_notices, draw_notices).chain());
    }
}

fn spawn_panel(mut commands: Commands) {
    commands.spawn((
        NoticePanel,
        Node {
            position_type: PositionType::Absolute,
            flex_direction: FlexDirection::Column,
            left: Val::Percent(3.0),
            top: Val::Percent(5.0),
            max_width: Val::Percent(36.0),
            row_gap: Val::Px(8.0),
            ..default()
        },
        GlobalZIndex(19),
    ));
}

/// Add the new notices and drop the ones whose time is over.
fn take_notices(
    mut new: MessageReader<ObjectiveNotice>,
    mut notices: ResMut<Notices>,
    time: Res<Time>,
) {
    if !notices.0.is_empty() {
        for (_, left) in notices.0.iter_mut().take(SHOWN) {
            *left -= time.delta_secs();
        }
        notices.0.retain(|(_, left)| *left > 0.0);
    }
    for notice in new.read() {
        notices.0.push_back((notice.clone(), NOTICE_SECONDS));
    }
}

fn draw_notices(
    mut commands: Commands,
    notices: Res<Notices>,
    panel: Single<Entity, With<NoticePanel>>,
) {
    if !notices.is_changed() {
        return;
    }
    commands.entity(*panel).despawn_children();
    commands.entity(*panel).with_children(|parent| {
        for (notice, left) in notices.0.iter().take(SHOWN) {
            let faded = |color: Color| {
                color.with_alpha(color.alpha() * (left / FADE_SECONDS).clamp(0.0, 1.0))
            };
            let line = |text: String, size: f32, color: Color| {
                (
                    Text::new(text),
                    TextFont::from_font_size(size),
                    TextColor(faded(color)),
                )
            };
            let (lead, color) = match notice.change {
                ObjectiveChange::Shown => ("", TEXT),
                ObjectiveChange::Completed => ("Completed: ", TEXT_MUTED),
                ObjectiveChange::Failed => ("Failed: ", TEXT_MUTED),
            };
            let node = Node {
                flex_direction: FlexDirection::Column,
                padding: UiRect::axes(Val::Px(16.0), Val::Px(10.0)),
                row_gap: Val::Px(3.0),
                ..default()
            };
            parent
                .spawn((node, BackgroundColor(faded(PANEL))))
                .with_children(|parent| {
                    if let Some(quest) = &notice.text.quest {
                        parent.spawn(line(quest.clone(), 14.0, TEXT_MUTED));
                    }
                    parent.spawn(line(
                        format!("{lead}{}", notice.text.objective),
                        18.0,
                        color,
                    ));
                });
        }
    });
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn tags_get_their_text() {
        let find = |tag: &str, parameter: &str| match (tag, parameter) {
            ("alias", "Friend") => Some("Test Person".to_owned()),
            ("global", "Count") => Some("3".to_owned()),
            _ => None,
        };
        let replaced = |words| replace_tags(words, find);
        assert_eq!(
            replaced("Bring <Global=Count> stones to <Alias=Friend>"),
            "Bring 3 stones to Test Person"
        );
        assert_eq!(replaced("Ask <Alias=Nobody>"), "Ask [...]");
        assert_eq!(replaced("Ask <Alias.Race=Friend> now"), "Ask [...] now");
        assert_eq!(replaced("A < B"), "A < B");
        assert_eq!(replaced("Plain"), "Plain");
    }

    #[test]
    #[ignore = "needs a converted pack; set MUDCRAB_CONDITION_PACK"]
    fn measure_the_texts_of_a_real_pack() {
        let pack = std::env::var_os("MUDCRAB_CONDITION_PACK").expect("MUDCRAB_CONDITION_PACK");
        let connection = rusqlite::Connection::open(pack).unwrap();
        let facts = EngineFacts::new(&connection, None, None);
        let mut statement = connection
            .prepare("SELECT form_id FROM records WHERE record_type = 'QUST'")
            .unwrap();
        let quests = statement.query_map([], |row| row.get::<_, u32>(0)).unwrap();
        let (mut whole, mut open, mut without) = (0, 0, 0);
        for quest in quests.map(Result::unwrap) {
            let Some(fields) = facts.fields(quest, "QUST") else {
                continue;
            };
            for data in fields.all(b"QOBJ") {
                let number = i64::from(u16::from_le_bytes([data[0], data[1]]));
                match objective_text(&facts, quest, number) {
                    Some(text) if text.objective.contains(NO_TEXT) => open += 1,
                    Some(_) => whole += 1,
                    None => without += 1,
                }
            }
        }
        println!("texts: whole {whole}, with an unknown name {open}, none {without}");
    }

    #[test]
    fn notices_wait_for_a_place_and_go_away() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, ObjectivesPlugin));
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::from_secs(4),
        ));
        let mut time = app.world_mut().resource_mut::<Time<Virtual>>();
        time.set_max_delta(Duration::from_secs(10));
        app.update();
        for number in 0..=SHOWN {
            app.world_mut().write_message(ObjectiveNotice {
                change: ObjectiveChange::Shown,
                text: ObjectiveText {
                    quest: (number == 0).then(|| "Test Quest".to_owned()),
                    objective: format!("Objective {number}"),
                },
            });
        }
        let words = |app: &mut App| {
            app.update();
            let mut texts = app.world_mut().query::<&Text>();
            texts
                .iter(app.world())
                .map(|text| text.0.clone())
                .collect::<Vec<_>>()
        };
        let first = words(&mut app);
        assert_eq!(first.len(), SHOWN + 1);
        assert!(first.contains(&"Test Quest".to_owned()));
        assert!(!first.contains(&format!("Objective {SHOWN}")));
        assert_eq!(words(&mut app).len(), SHOWN + 1);
        // The time of the last one starts when it has a place.
        assert_eq!(words(&mut app), [format!("Objective {SHOWN}")]);
        assert_eq!(words(&mut app).len(), 1);
        assert_eq!(words(&mut app), Vec::<String>::new());
    }
}
