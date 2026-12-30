//! The player speaks to an actor: E at a person, a greeting, topics to choose and a farewell.
//!
//! The answers need thousands of condition lists, so a thread of their own works them out from the
//! state at the moment of the question, and the game goes on meanwhile. The lines are shown as text
//! and not spoken. See `docs/specs/engine/dialogue.md`.

use std::path::PathBuf;

use bevy::input::InputSystems;
use bevy::prelude::*;
use bevy_rapier3d::prelude::*;
use condition_rules::FormId as Form;
use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};

use crate::actors::Actor;
use crate::conditions::{FactSources, Moment, pack_directory};
use crate::console::ConsoleState;
use crate::dialogue::{Dialogue, Step};
use crate::dialogue_memory::DialogueMemory;
use crate::door_crossing::{
    DOOR_BLOCKER_SLACK, DOOR_REACH, DoorCrossing, no_door_crossing, ray_hits_door,
};
use crate::line_scripts::LineSaid;
use crate::physics::{PlayerBody, PlayerInput};
use crate::settings_ui::SettingsMenuState;
use crate::world::components::{ExpectedModelBounds, FormId, StreamingCamera};

/// The box around an actor that the player aims at, in game units from its feet. A person is about
/// 128 high. This engine's own choice, for creatures of another size as well.
const PERSON_MIN: Vec3 = Vec3::new(-30.0, 0.0, -30.0);
const PERSON_MAX: Vec3 = Vec3::new(30.0, 135.0, 30.0);
/// How many topics fit on the screen.
const SHOWN_CHOICES: usize = 9;
/// How long the last words of a conversation stay on the screen, because nothing speaks them.
const LAST_WORDS_SECONDS: f32 = 3.0;
const SECONDS_PER_LETTER: f32 = 0.05;

const TEXT: Color = Color::srgb(0.9, 0.92, 0.95);
const TEXT_MUTED: Color = Color::srgb(0.58, 0.63, 0.7);
const PANEL: Color = Color::srgba(0.03, 0.035, 0.045, 0.82);
const CHOSEN: Color = Color::srgba(0.28, 0.38, 0.5, 0.6);

/// What the player does in a conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ask {
    Start,
    Say(u32),
    /// Go on after the scripts of a line, with the lines since the last choice.
    GoOn(u32, Vec<u32>),
    /// Leave, maybe from choices with a topic for that.
    Leave(Option<u32>),
    /// Go on after the scripts of a line that the actor said when the player left.
    LeaveOn(u32, Vec<u32>),
}

struct Question {
    number: u64,
    speaker: Form,
    ask: Ask,
    pack: PathBuf,
    moment: Moment,
}

/// What came back from the thread.
struct Reply {
    number: u64,
    speaker: u32,
    answer: Result<Told, String>,
}

/// What an actor told.
struct Told {
    /// The name of the actor, when it is known.
    name: Option<String>,
    step: Step,
    /// What all actors said, with this step.
    memory: DialogueMemory,
}

/// The thread that works out the answers. It starts with the first question and ends with the game.
#[derive(Resource, Default)]
struct Worker(Option<(Sender<Question>, Receiver<Reply>)>);

impl Worker {
    fn ask(&mut self, question: Question) -> Result<(), String> {
        if self.0.is_none() {
            let (questions, to_answer) = unbounded();
            let (answers, replies) = unbounded();
            std::thread::Builder::new()
                .name("dialogue".into())
                .spawn(move || work(&to_answer, &answers))
                .map_err(|error| format!("cannot start the dialogue thread: {error}"))?;
            self.0 = Some((questions, replies));
        }
        let sent = match &self.0 {
            Some((questions, _)) => questions.send(question).is_ok(),
            None => false,
        };
        sent.then_some(()).ok_or_else(|| self.stopped())
    }

    fn reply(&mut self) -> Option<Result<Reply, String>> {
        match self.0.as_ref()?.1.try_recv() {
            Ok(reply) => Some(Ok(reply)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(self.stopped())),
        }
    }

    /// The next question starts a new thread.
    fn stopped(&mut self) -> String {
        self.0 = None;
        "the dialogue thread stopped".into()
    }
}

fn work(questions: &Receiver<Question>, answers: &Sender<Reply>) {
    let mut opened: Option<(PathBuf, FactSources)> = None;
    for question in questions {
        let (number, speaker) = (question.number, question.speaker.0);
        // The same pack stays open, with everything that was read from it.
        if opened
            .as_ref()
            .is_none_or(|(pack, _)| *pack != question.pack)
        {
            opened = match FactSources::open(&question.pack) {
                Ok(sources) => Some((question.pack.clone(), sources)),
                Err(error) => {
                    let answer = Err(error);
                    let reply = Reply {
                        number,
                        speaker,
                        answer,
                    };
                    if answers.send(reply).is_err() {
                        return;
                    }
                    continue;
                }
            };
        }
        let Some((_, sources)) = &opened else {
            continue;
        };
        let answer = answer(sources, question);
        let reply = Reply {
            number,
            speaker,
            answer,
        };
        if answers.send(reply).is_err() {
            return;
        }
    }
}

fn answer(sources: &FactSources, question: Question) -> Result<Told, String> {
    let dialogue = Dialogue::new(sources.facts(&question.moment), question.speaker);
    let name = dialogue.name()?;
    let mut step = match question.ask {
        Ask::Start => dialogue.start(),
        Ask::Say(topic) => dialogue.say(topic),
        Ask::GoOn(line, told) => dialogue.go_on(line, told),
        Ask::Leave(walk_away) => dialogue.leave(walk_away),
        Ask::LeaveOn(line, told) => dialogue.go_on_leaving(line, told),
    }?;
    step.notes.extend(dialogue.take_faults());
    Ok(Told {
        name,
        step,
        memory: dialogue.memory(),
    })
}

/// A conversation that takes the input of the player.
#[derive(Debug)]
struct Talk {
    entity: Entity,
    speaker: u32,
    name: Option<String>,
    said: Vec<String>,
    /// The next words belong to the same answer.
    goes_on: bool,
    /// `None` while the answer is worked out.
    choices: Option<Vec<(u32, String)>>,
    /// Whether the actor has already spoken in this conversation.
    spoke: bool,
    walk_away: Option<u32>,
    /// The place of the marked choice.
    marked: usize,
    /// The place of the first choice on the screen.
    first: usize,
}

/// What an actor says after the player left. The player already has the control back.
#[derive(Debug)]
struct Farewell {
    speaker: u32,
    /// `None` while the answer is worked out.
    ask: Option<Ask>,
    /// The number of the question.
    number: u64,
    said: Vec<String>,
}

/// The last words of an actor, after the player has the control back.
#[derive(Debug)]
struct LastWords {
    name: Option<String>,
    said: Vec<String>,
    seconds: f32,
}

impl LastWords {
    fn new(name: Option<String>, said: Vec<String>) -> Option<Self> {
        let letters = said.iter().flat_map(|text| text.chars()).count();
        // silent-ok: more letters than that would only stay for long.
        let letters = u16::try_from(letters).unwrap_or(u16::MAX);
        (letters > 0).then(|| Self {
            name,
            said,
            seconds: LAST_WORDS_SECONDS + SECONDS_PER_LETTER * f32::from(letters),
        })
    }
}

/// The conversation of the player.
#[derive(Resource, Debug, Default)]
pub struct Conversation {
    talk: Option<Talk>,
    /// The keys of the frame that ends the conversation must not reach the game.
    closing: bool,
    /// The next question, until the thread gets it.
    question: Option<(u32, Ask)>,
    /// What it changes counts for the next question, so that one waits for it.
    farewell: Option<Farewell>,
    /// The number of the last question. Replies to others are too late.
    asked: u64,
    last_words: Option<LastWords>,
}

impl Conversation {
    /// The reference of the actor that speaks with the player.
    pub fn speaker(&self) -> Option<u32> {
        self.talk.as_ref().map(|talk| talk.speaker)
    }

    /// Whether the conversation takes the input of the player.
    pub fn blocks_gameplay(&self) -> bool {
        self.talk.is_some() || self.closing
    }

    fn start(&mut self, entity: Entity, speaker: u32) {
        self.last_words = None;
        self.question = Some((speaker, Ask::Start));
        self.talk = Some(Talk {
            entity,
            speaker,
            name: None,
            said: Vec::new(),
            goes_on: false,
            choices: None,
            spoke: false,
            walk_away: None,
            marked: 0,
            first: 0,
        });
    }

    fn mark(&mut self, change: isize) {
        if let Some(talk) = &mut self.talk
            && let Some(choices) = &talk.choices
        {
            let last = choices.len().saturating_sub(1);
            talk.marked = talk.marked.saturating_add_signed(change).min(last);
            // The list only moves when the marked choice would leave the screen.
            let first = (talk.marked + 1).saturating_sub(SHOWN_CHOICES);
            talk.first = talk.first.clamp(first, talk.marked);
        }
    }

    fn choose(&mut self) {
        if let Some(talk) = &mut self.talk
            && let Some(choices) = &talk.choices
            && let Some((topic, _)) = choices.get(talk.marked)
        {
            self.question = Some((talk.speaker, Ask::Say(*topic)));
            talk.choices = None;
        }
    }

    fn leave(&mut self) {
        // Who leaves before the first words gets no farewell.
        if let Some(talk) = self.close().filter(|talk| talk.spoke) {
            self.farewell = Some(Farewell {
                speaker: talk.speaker,
                ask: Some(Ask::Leave(talk.walk_away)),
                number: 0,
                said: Vec::new(),
            });
        }
    }

    /// Give the control back without a farewell.
    fn close(&mut self) -> Option<Talk> {
        let talk = self.talk.take()?;
        self.question = None;
        self.asked += 1;
        self.closing = true;
        Some(talk)
    }

    /// Whether the thread has a farewell with this number to answer.
    fn awaits_farewell(&self, number: u64) -> bool {
        let farewell = self.farewell.as_ref();
        farewell.is_some_and(|farewell| farewell.ask.is_none() && farewell.number == number)
    }

    fn receive_farewell(&mut self, name: Option<String>, step: Step) {
        let Some(mut farewell) = self.farewell.take() else {
            return;
        };
        farewell.said.extend(step.said);
        // The words of the next conversation come first on the screen.
        if self.talk.is_none() {
            self.last_words = LastWords::new(name, farewell.said.clone());
        }
        if let Some(line) = step.goes_on {
            farewell.ask = Some(Ask::LeaveOn(line, step.told));
            self.farewell = Some(farewell);
        }
    }

    fn receive(&mut self, name: Option<String>, mut step: Step) {
        if let Some(talk) = &mut self.talk
            && talk.goes_on
        {
            let before = std::mem::take(&mut talk.said);
            step.said.splice(0..0, before);
        }
        if step.ends {
            if self.talk.take().is_some() {
                self.closing = true;
            }
            self.last_words = LastWords::new(name, step.said);
        } else if let Some(talk) = &mut self.talk {
            talk.name = name;
            talk.said = step.said;
            talk.goes_on = step.goes_on.is_some();
            // The scripts of the line come first.
            talk.choices = step.goes_on.is_none().then_some(step.choices);
            talk.spoke = true;
            let told = step.told;
            self.question = step
                .goes_on
                .map(|line| (talk.speaker, Ask::GoOn(line, told)));
            talk.walk_away = step.walk_away;
            talk.marked = 0;
            talk.first = 0;
        }
    }
}

/// The keys of a conversation, before those of the menus.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConversationInputSet;

/// Where the answers arrive, with the scripts of the lines.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConversationReplySet;

/// Where E starts a conversation. What else E does comes after it.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConversationStartSet;

pub struct ConversationPlugin;

impl Plugin for ConversationPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Conversation>()
            .init_resource::<Worker>()
            .init_resource::<DialogueMemory>()
            .add_message::<CursorMoved>()
            .add_message::<LineSaid>()
            .add_systems(Startup, spawn_panel)
            .add_systems(
                PreUpdate,
                conversation_keys
                    .after(InputSystems)
                    .in_set(ConversationInputSet),
            )
            .add_systems(
                Update,
                (
                    start_conversation.in_set(ConversationStartSet),
                    end_without_speaker,
                    click_choices,
                    send_question,
                    receive_replies.in_set(ConversationReplySet),
                    fade_last_words,
                    draw_panel.run_if(resource_changed::<Conversation>),
                )
                    .chain(),
            );
    }
}

/// Whether the console or the settings have the keys and the mouse.
fn others_have_input(console: Option<&ConsoleState>, menu: Option<&SettingsMenuState>) -> bool {
    console.is_some_and(ConsoleState::has_keys)
        || menu.is_some_and(SettingsMenuState::blocks_gameplay)
}

fn conversation_keys(
    keys: Res<ButtonInput<KeyCode>>,
    mut conversation: ResMut<Conversation>,
    mut input: PlayerInput,
    console: Option<Res<ConsoleState>>,
    menu: Option<Res<SettingsMenuState>>,
) {
    // An open console keeps the cursor and the keys until it closes.
    if others_have_input(console.as_deref(), menu.as_deref()) {
        // The player freed the cursor after the conversation ended.
        if conversation.closing && console.is_some_and(|console| console.frees_cursor()) {
            conversation.closing = false;
        }
        return;
    }
    if conversation.closing {
        conversation.closing = false;
        input.give_back();
    }
    if conversation.talk.is_none() {
        return;
    }
    if keys.any_just_pressed([KeyCode::Escape, KeyCode::Tab]) {
        conversation.leave();
    } else if keys.any_just_pressed([KeyCode::KeyE, KeyCode::Enter, KeyCode::NumpadEnter]) {
        conversation.choose();
    } else if keys.any_just_pressed([KeyCode::ArrowUp, KeyCode::KeyW]) {
        conversation.mark(-1);
    } else if keys.any_just_pressed([KeyCode::ArrowDown, KeyCode::KeyS]) {
        conversation.mark(1);
    }
}

type ActorFields = (
    Entity,
    &'static FormId,
    &'static GlobalTransform,
    Option<&'static InheritedVisibility>,
);

type Panel<'w, 's, This, Other> =
    Query<'w, 's, (Entity, &'static mut Node), (With<This>, Without<Other>)>;

/// E at a person: the same camera ray as for doors, and nothing solid in between.
fn start_conversation(
    (keys, time): (Res<ButtonInput<KeyCode>>, Res<Time<Virtual>>),
    mut input: PlayerInput,
    mut conversation: ResMut<Conversation>,
    crossing: Option<Res<DoorCrossing>>,
    camera: Query<&Transform, With<StreamingCamera>>,
    actors: Query<ActorFields, With<Actor>>,
    (physics, player): (ReadRapierContext, Query<Entity, With<PlayerBody>>),
) {
    if !keys.just_pressed(KeyCode::KeyE)
        || !input.moves_player()
        || time.is_paused()
        || !no_door_crossing(crossing)
    {
        return;
    }
    let Ok(view) = camera.single() else {
        return;
    };
    let direction = view.forward().as_vec3();
    let Some(person) = ExpectedModelBounds::new(PERSON_MIN, PERSON_MAX) else {
        return;
    };
    let nearest = actors
        .iter()
        .filter(|(.., visible)| visible.is_none_or(|visible| visible.get()))
        .filter_map(|(entity, form, place, _)| {
            let distance = ray_hits_door(view.translation, direction, place, &person, DOOR_REACH)?;
            Some((entity, form.0, distance))
        })
        .min_by(|one, other| one.2.total_cmp(&other.2));
    let Some((entity, speaker, distance)) = nearest else {
        return;
    };
    // Without a physics world nothing can be in between.
    if let Ok(physics) = physics.single() {
        let filter = match player.single() {
            Ok(player) => QueryFilter::default().exclude_rigid_body(player),
            Err(_) => QueryFilter::default(),
        };
        let solid = physics.cast_ray(view.translation, direction, DOOR_REACH, true, filter);
        if solid.is_some_and(|(_, solid)| solid < distance - DOOR_BLOCKER_SLACK) {
            return;
        }
    }
    conversation.start(entity, speaker);
    input.take();
}

/// The cell of the speaker can go away, for example by a console command.
fn end_without_speaker(
    mut conversation: ResMut<Conversation>,
    mut memory: ResMut<DialogueMemory>,
    actors: Query<(), With<Actor>>,
) {
    let speaker = conversation.talk.as_ref().map(|talk| talk.entity);
    if speaker.is_some_and(|speaker| !actors.contains(speaker))
        && let Some(talk) = conversation.close().filter(|talk| talk.spoke)
    {
        memory.end_conversation(talk.speaker);
    }
}

/// Hand the question to the thread, with the state of the game as it is now.
fn send_question(world: &mut World) {
    let conversation = world.resource::<Conversation>();
    let waits = match &conversation.farewell {
        Some(farewell) => farewell.ask.is_some(),
        None => conversation.question.is_some(),
    };
    if !waits {
        return;
    }
    let mut conversation = world.resource_mut::<Conversation>();
    conversation.asked += 1;
    let number = conversation.asked;
    let question = match &mut conversation.farewell {
        Some(farewell) => {
            farewell.number = number;
            farewell.ask.take().map(|ask| (farewell.speaker, ask))
        }
        None => conversation.question.take(),
    };
    let Some((speaker, ask)) = question else {
        return;
    };
    let sent = pack_directory(world).and_then(|pack| {
        let question = Question {
            number,
            speaker: Form(speaker),
            ask,
            pack,
            moment: Moment::now(world),
        };
        world.resource_mut::<Worker>().ask(question)
    });
    if let Err(error) = sent {
        world.resource_scope(|world, mut memory: Mut<DialogueMemory>| {
            let mut conversation = world.resource_mut::<Conversation>();
            fail(&mut conversation, &mut memory, &error);
        });
    }
}

/// Without an answer the farewell or the conversation is over. What the actor said before counts.
fn fail(conversation: &mut Conversation, memory: &mut DialogueMemory, error: &str) {
    if let Some(farewell) = conversation.farewell.take() {
        warn!(target: "dialogue", "no farewell: {error}");
        memory.end_conversation(farewell.speaker);
        return;
    }
    warn!(target: "dialogue", "no conversation: {error}");
    if let Some(talk) = conversation.talk.as_ref().filter(|talk| talk.spoke) {
        memory.end_conversation(talk.speaker);
    }
    let ends = Step {
        ends: true,
        ..Step::default()
    };
    conversation.receive(None, ends);
}

fn receive_replies(
    mut worker: ResMut<Worker>,
    mut conversation: ResMut<Conversation>,
    mut memory: ResMut<DialogueMemory>,
    mut scripts: MessageWriter<LineSaid>,
) {
    while let Some(reply) = worker.reply() {
        let number = reply.as_ref().map_or(0, |reply| reply.number);
        let is_farewell = conversation.awaits_farewell(number);
        match reply {
            Ok(reply) if !is_farewell && reply.number != conversation.asked => {}
            Ok(Reply {
                answer: Ok(mut told),
                speaker,
                ..
            }) => {
                for note in &told.step.notes {
                    info!(target: "dialogue", "not certain: {note}");
                }
                *memory = told.memory;
                let said = std::mem::take(&mut told.step.scripts).into_iter();
                scripts.write_batch(said.map(|script| LineSaid::new(speaker, script)));
                if is_farewell {
                    conversation.receive_farewell(told.name, told.step);
                } else {
                    conversation.receive(told.name, told.step);
                }
            }
            Ok(Reply {
                answer: Err(error), ..
            })
            | Err(error) => fail(&mut conversation, &mut memory, &error),
        }
    }
}

fn fade_last_words(mut conversation: ResMut<Conversation>, time: Res<Time>) {
    let Some(words) = &mut conversation.bypass_change_detection().last_words else {
        return;
    };
    words.seconds -= time.delta_secs();
    if words.seconds <= 0.0 {
        conversation.last_words = None;
    }
}

/// The text of the speaker at the bottom.
#[derive(Component)]
struct WordsPanel;

/// The list of topics on the right.
#[derive(Component)]
struct ChoicesPanel;

/// The place of a topic in the list.
#[derive(Component, Clone, Copy)]
struct ChoiceButton(usize);

fn spawn_panel(mut commands: Commands) {
    let panel = |node: Node| {
        (
            Node {
                position_type: PositionType::Absolute,
                flex_direction: FlexDirection::Column,
                display: Display::None,
                ..node
            },
            BackgroundColor(PANEL),
            GlobalZIndex(20),
        )
    };
    commands.spawn((
        WordsPanel,
        panel(Node {
            left: Val::Percent(20.0),
            width: Val::Percent(60.0),
            bottom: Val::Percent(6.0),
            align_items: AlignItems::Center,
            padding: UiRect::axes(Val::Px(24.0), Val::Px(14.0)),
            row_gap: Val::Px(6.0),
            ..default()
        }),
    ));
    commands.spawn((
        ChoicesPanel,
        panel(Node {
            left: Val::Percent(58.0),
            width: Val::Percent(34.0),
            top: Val::Percent(26.0),
            padding: UiRect::all(Val::Px(10.0)),
            row_gap: Val::Px(2.0),
            ..default()
        }),
    ));
}

fn label(text: impl Into<String>, size: f32, color: Color) -> impl Bundle {
    (
        Text::new(text),
        TextFont::from_font_size(size),
        TextColor(color),
    )
}

fn draw_panel(
    mut commands: Commands,
    conversation: Res<Conversation>,
    mut words: Panel<WordsPanel, ChoicesPanel>,
    mut list: Panel<ChoicesPanel, WordsPanel>,
) {
    let (Ok((words, mut words_node)), Ok((list, mut list_node))) =
        (words.single_mut(), list.single_mut())
    else {
        return;
    };
    let display = |shown: bool| if shown { Display::Flex } else { Display::None };
    let speech = match (&conversation.talk, &conversation.last_words) {
        (Some(talk), _) => Some((&talk.name, &talk.said, talk.choices.is_none())),
        (None, Some(last)) => Some((&last.name, &last.said, false)),
        (None, None) => None,
    };
    let has_words = speech.is_some_and(|(_, said, waits)| waits || !said.is_empty());
    words_node.display = display(has_words);
    commands.entity(words).despawn_children();
    if let Some((name, said, waits)) = speech {
        commands.entity(words).with_children(|parent| {
            if let Some(name) = name {
                parent.spawn(label(name, 16.0, TEXT_MUTED));
            }
            let text = if waits { "...".into() } else { said.join(" ") };
            parent.spawn((
                label(text, 20.0, TEXT),
                TextLayout::justify(Justify::Center),
            ));
        });
    }

    let choices = conversation.talk.as_ref().and_then(|talk| {
        let choices = talk.choices.as_ref()?;
        Some((choices, talk.first, talk.marked))
    });
    list_node.display = display(choices.is_some());
    commands.entity(list).despawn_children();
    if let Some((choices, first, marked)) = choices {
        commands.entity(list).with_children(|parent| {
            if first > 0 {
                parent.spawn(label(format!("{first} more above"), 13.0, TEXT_MUTED));
            }
            let part = choices.iter().enumerate().skip(first);
            for (at, (_, prompt)) in part.take(SHOWN_CHOICES) {
                let color = if at == marked { CHOSEN } else { Color::NONE };
                parent
                    .spawn((
                        Button,
                        ChoiceButton(at),
                        Node {
                            padding: UiRect::axes(Val::Px(12.0), Val::Px(7.0)),
                            ..default()
                        },
                        BackgroundColor(color),
                    ))
                    .with_children(|parent| {
                        parent.spawn(label(prompt, 18.0, TEXT));
                    });
            }
            let below = choices.len().saturating_sub(first + SHOWN_CHOICES);
            if below > 0 {
                parent.spawn(label(format!("{below} more below"), 13.0, TEXT_MUTED));
            }
            parent.spawn(label("E choose    Tab leave", 13.0, TEXT_MUTED));
        });
    }
}

/// The mouse marks a topic, and a click chooses it. A mouse that rests over the list leaves the mark
/// to the keys, although the list is new after each change.
fn click_choices(
    mut conversation: ResMut<Conversation>,
    console: Option<Res<ConsoleState>>,
    menu: Option<Res<SettingsMenuState>>,
    mut moves: MessageReader<CursorMoved>,
    buttons: Query<(Ref<Interaction>, &ChoiceButton)>,
) {
    let moved = moves.read().count() > 0;
    if others_have_input(console.as_deref(), menu.as_deref()) {
        return;
    }
    for (interaction, ChoiceButton(at)) in &buttons {
        let clicks = *interaction == Interaction::Pressed && interaction.is_changed();
        let hovers = *interaction == Interaction::Hovered && moved;
        // A change draws the list again, so only a real one may count as a change.
        let marked = conversation.talk.as_ref().map(|talk| talk.marked);
        if (hovers || clicks)
            && marked != Some(*at)
            && let Some(talk) = &mut conversation.talk
        {
            talk.marked = *at;
        }
        if clicks {
            conversation.choose();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::config::EngineConfig;
    use crate::physics::CursorCapture;
    use rusqlite::Connection;
    use shared::records::{ArchivedRecordData, ArchivedSubRecord};

    const ACTOR: u32 = 0x200;

    /// A pack with one actor who greets nobody and has as many topics as asked. The line of each
    /// one says its number, and the last one is a goodbye.
    fn write_pack(folder: &Path, topics: u32) {
        let database = Connection::open(folder.join("skyrim_world.db")).unwrap();
        database
            .execute_batch(
                "CREATE TABLE records(form_id INTEGER PRIMARY KEY, record_type TEXT, data BLOB);
                 CREATE TABLE \"references\"(id INTEGER PRIMARY KEY, base_form_id INTEGER,
                    header_flags INTEGER);
                 CREATE TABLE info_topics(info_id INTEGER PRIMARY KEY, topic_id INTEGER,
                    position INTEGER);
                 CREATE TABLE perks(id INTEGER PRIMARY KEY, conditions_complete INTEGER);
                 CREATE TABLE condition_lists(owner_id INTEGER, owner_kind TEXT,
                    parent_index INTEGER, after_tag TEXT, after_index INTEGER, complete INTEGER);
                 CREATE TABLE record_conditions(owner_id INTEGER, owner_kind TEXT,
                    parent_index INTEGER, position INTEGER, operator INTEGER, flags INTEGER,
                    comparison_value REAL, comparison_global_id INTEGER, function_index INTEGER,
                    param1_raw INTEGER, param1_form_id INTEGER, param1_string TEXT,
                    param2_raw INTEGER, param2_form_id INTEGER, param2_string TEXT,
                    run_on INTEGER, reference_id INTEGER, param3 INTEGER);
                 INSERT INTO \"references\" VALUES (512, 513, 0);",
            )
            .unwrap();
        let record = |id: u32, record_type: &str, fields: Vec<([u8; 4], Vec<u8>)>| {
            let fields = fields.into_iter();
            let subrecords = fields.map(|(tag, data)| ArchivedSubRecord { tag, data });
            let record = ArchivedRecordData {
                subrecords: subrecords.collect(),
            };
            let data = rkyv::to_bytes::<rkyv::rancor::Error>(&record).unwrap();
            let row = rusqlite::params![id, record_type, data.as_slice()];
            let sql = "INSERT INTO records VALUES (?1, ?2, ?3)";
            database.execute(sql, row).unwrap();
        };
        let link = |id: u32| id.to_le_bytes().to_vec();
        let text = |text: String| format!("{text}\0").into_bytes();
        record(ACTOR, "ACHR", vec![]);
        let name = (*b"FULL", text("Someone".into()));
        record(0x201, "NPC_", vec![(*b"ACBS", vec![0; 24]), name]);
        let mut general = vec![0; 12];
        general[0] = 1;
        record(0x100, "QUST", vec![(*b"DNAM", general)]);
        for number in 0..topics {
            let branch = 0x1000 + number * 0x10;
            let kind = (*b"DNAM", link(1));
            let start = (*b"SNAM", link(branch + 1));
            record(branch, "DLBR", vec![(*b"TNAM", link(0)), kind, start]);
            let fields = vec![
                (*b"FULL", text(format!("Topic {number}"))),
                (*b"PNAM", 50.0_f32.to_le_bytes().to_vec()),
                (*b"QNAM", link(0x100)),
            ];
            record(branch + 1, "DIAL", fields);
            let goodbye = u32::from(number + 1 == topics);
            let words = (*b"NAM1", text(format!("Line {number}")));
            record(branch + 2, "INFO", vec![(*b"ENAM", link(goodbye)), words]);
            let sql = "INSERT INTO info_topics VALUES (?1, ?2, 0)";
            database.execute(sql, [branch + 2, branch + 1]).unwrap();
        }
    }

    struct Game {
        app: App,
        _pack: tempfile::TempDir,
    }

    impl Game {
        /// The player looks along the axis -Z from the eyes of a person.
        fn new(topics: u32) -> Self {
            let pack = tempfile::tempdir().unwrap();
            write_pack(pack.path(), topics);
            let mut app = App::new();
            app.add_plugins(MinimalPlugins)
                .init_resource::<ButtonInput<KeyCode>>()
                .insert_resource(CursorCapture::Captured)
                .insert_resource(EngineConfig {
                    assets_dir: pack.path().to_owned(),
                    ..default()
                })
                .add_plugins(ConversationPlugin);
            app.world_mut()
                .spawn((StreamingCamera, Transform::from_xyz(0.0, 120.0, 0.0)));
            Self { app, _pack: pack }
        }

        fn person(&mut self, distance: f32) -> Entity {
            use crate::actors::{ActorResolution, ActorSex};
            let place = Vec3::new(0.0, 0.0, -distance);
            let actor = Actor::new(0x201, 0, ActorSex::Female, ActorResolution::BodyHead);
            self.app
                .world_mut()
                .spawn((
                    actor,
                    FormId(ACTOR),
                    GlobalTransform::from_translation(place),
                ))
                .id()
        }

        fn press(&mut self, key: KeyCode) {
            let world = self.app.world_mut();
            world.resource_mut::<ButtonInput<KeyCode>>().press(key);
            self.app.update();
            let world = self.app.world_mut();
            world.resource_mut::<ButtonInput<KeyCode>>().reset_all();
        }

        fn conversation(&self) -> &Conversation {
            self.app.world().resource()
        }

        fn captured(&self) -> bool {
            *self.app.world().resource::<CursorCapture>() == CursorCapture::Captured
        }

        /// Let the thread answer.
        fn wait(&mut self, until: impl Fn(&Conversation) -> bool) {
            let start = std::time::Instant::now();
            while !until(self.conversation()) {
                assert!(start.elapsed().as_secs() < 20, "{:?}", self.conversation());
                std::thread::sleep(std::time::Duration::from_millis(2));
                self.app.update();
            }
        }

        fn choices(&mut self) -> Vec<String> {
            let answered = |talk: &Talk| talk.choices.is_some();
            self.wait(|conversation| conversation.talk.as_ref().is_none_or(answered));
            let talk = self.conversation().talk.as_ref();
            let choices = talk.and_then(|talk| talk.choices.clone());
            let choices = choices.expect("the conversation is over").into_iter();
            choices.map(|(_, prompt)| prompt).collect()
        }

        /// The texts on the screen.
        fn screen(&mut self) -> Vec<String> {
            let mut texts = self.app.world_mut().query::<&Text>();
            texts
                .iter(self.app.world())
                .map(|text| text.0.clone())
                .collect()
        }
    }

    #[test]
    fn a_conversation_from_the_first_word_to_the_goodbye() {
        let mut game = Game::new(2);
        game.person(100.0);
        game.press(KeyCode::KeyE);
        assert!(game.conversation().blocks_gameplay());
        assert!(!game.captured());
        assert_eq!(game.choices(), ["Topic 0", "Topic 1"]);
        game.press(KeyCode::KeyE);
        assert_eq!(game.choices(), ["Topic 0", "Topic 1"]);
        let screen = game.screen();
        for text in ["Someone", "Line 0", "Topic 0", "Topic 1"] {
            assert!(
                screen.iter().any(|shown| shown == text),
                "{text}: {screen:?}"
            );
        }
        game.press(KeyCode::ArrowDown);
        game.press(KeyCode::Enter);
        game.wait(|conversation| conversation.talk.is_none());
        let last = game.conversation().last_words.as_ref().unwrap();
        assert_eq!(last.said, ["Line 1"]);
        let memory = game.app.world().resource::<DialogueMemory>();
        assert!(memory.has_talked(ACTOR));
        assert!(memory.last_said(ACTOR, 0x1002).is_some());
        // The control is back one frame later.
        assert!(game.conversation().blocks_gameplay());
        game.app.update();
        assert!(!game.conversation().blocks_gameplay());
        assert!(game.captured());
    }

    #[test]
    fn the_scripts_of_a_line_run_before_the_next_topics() {
        use crate::line_scripts::test_script_data;
        use crate::papyrus_host::{HostConfig, MemoryForms, PapyrusHost};
        use crate::papyrus_plugin::{install, script_state};
        let mut game = Game::new(2);
        let folder = game._pack.path().to_owned();
        let class = |name: &str, parent: &str, body: &str| {
            let text = format!(
                "local Script = {{}}\nScript.__index = Script\nScript.__name = \"{name}\"\n\
                 Script.__parent = \"{parent}\"\nfunction Script.new(runtime) \
                 return setmetatable({{ __runtime = runtime }}, Script) end\n{body}\nreturn Script\n"
            );
            let file = format!("{}.luau", name.to_lowercase());
            std::fs::write(folder.join(file), text).unwrap();
        };
        class("Form", "", "");
        class("ObjectReference", "Form", "");
        class("Quest", "Form", "");
        class("TopicInfo", "Form", "");
        let set = |function: &str, stage: u32| {
            format!(
                "Script.{function} = function(self) local rt = self.__runtime \
                 rt:native(rt:native(self, \"GetOwningQuest\", {{}}), \"SetCurrentStageID\", {{{stage}}}) end\n"
            )
        };
        let body = [set("First", 10), set("Last", 20)].concat();
        class("TIF_Test", "TopicInfo", &body);

        // The first line has the script.
        let database = Connection::open(folder.join("skyrim_world.db")).unwrap();
        let fields = [
            (*b"ENAM", vec![0; 4]),
            (*b"VMAD", test_script_data("TIF_Test", ["First", "Last"])),
            (*b"NAM1", b"Line 0\0".to_vec()),
        ];
        let subrecords = fields.map(|(tag, data)| ArchivedSubRecord { tag, data });
        let record = ArchivedRecordData {
            subrecords: subrecords.into(),
        };
        let data = rkyv::to_bytes::<rkyv::rancor::Error>(&record).unwrap();
        let sql = "UPDATE records SET data = ?1 WHERE form_id = 4098";
        assert_eq!(database.execute(sql, [data.as_slice()]), Ok(1));

        let mut forms = MemoryForms::default();
        forms.line_quests.insert(0x1002, 0x100);
        let host = PapyrusHost::new(HostConfig::new(&folder), std::rc::Rc::new(forms)).unwrap();
        install(&mut game.app, host);
        game.person(100.0);
        game.press(KeyCode::KeyE);
        game.choices();
        game.press(KeyCode::KeyE);
        assert_eq!(game.choices(), ["Topic 0", "Topic 1"]);
        let talk = game.conversation().talk.as_ref().unwrap();
        assert_eq!(talk.said, ["Line 0"]);
        assert!(!talk.goes_on);
        let state = script_state(game.app.world()).unwrap();
        let stages: Vec<_> = state.quests[&0x100].stages_done.iter().copied().collect();
        assert_eq!((stages, state.quests[&0x100].stage), (vec![10, 20], 20));
    }

    #[test]
    fn leaving_gives_the_control_back_at_once() {
        let mut game = Game::new(2);
        let person = game.person(100.0);
        game.press(KeyCode::KeyE);
        // Before the first words are there.
        game.press(KeyCode::Escape);
        assert!(game.conversation().talk.is_none());
        game.app.update();
        assert!(game.captured());
        game.press(KeyCode::KeyE);
        game.choices();
        game.press(KeyCode::Tab);
        assert!(game.conversation().talk.is_none());
        game.app.update();
        assert!(game.captured());
        // The actor can also go away.
        game.press(KeyCode::KeyE);
        game.choices();
        game.app.world_mut().despawn(person);
        game.app.update();
        game.app.update();
        assert!(!game.conversation().blocks_gameplay());
    }

    #[test]
    fn e_needs_a_person_in_reach() {
        let mut game = Game::new(2);
        game.press(KeyCode::KeyE);
        assert!(!game.conversation().blocks_gameplay());
        let far = game.person(DOOR_REACH + 100.0);
        game.press(KeyCode::KeyE);
        assert!(!game.conversation().blocks_gameplay());
        game.app.world_mut().despawn(far);
        game.person(100.0);
        *game.app.world_mut().resource_mut::<CursorCapture>() = CursorCapture::Released;
        game.press(KeyCode::KeyE);
        assert!(!game.conversation().blocks_gameplay());
    }

    #[test]
    fn an_open_console_keeps_the_keys() {
        let mut game = Game::new(2);
        game.person(100.0);
        game.press(KeyCode::KeyE);
        game.choices();
        game.app.insert_resource(ConsoleState {
            open: true,
            ..default()
        });
        game.press(KeyCode::Escape);
        assert!(game.conversation().talk.is_some());
        // The list stays visible above the console, but a click there is not for it.
        let click = |game: &mut Game| {
            let world = game.app.world_mut();
            let mut buttons = world.query::<(&mut Interaction, &ChoiceButton)>();
            for (mut interaction, ChoiceButton(at)) in buttons.iter_mut(world) {
                if *at == 1 {
                    *interaction = Interaction::Pressed;
                }
            }
            game.app.update();
            let talk = game.conversation().talk.as_ref().unwrap();
            (talk.marked, talk.choices.is_some())
        };
        assert_eq!(click(&mut game), (0, true));
        game.app.insert_resource(ConsoleState::default());
        assert_eq!(click(&mut game), (1, false));
    }

    #[test]
    fn escape_in_the_console_leaves_the_cursor_free_after_a_conversation() {
        for escape in [true, false] {
            let mut game = Game::new(2);
            game.person(100.0);
            game.press(KeyCode::KeyE);
            game.choices();
            game.app.insert_resource(ConsoleState {
                open: true,
                ..default()
            });
            game.app.world_mut().resource_mut::<Conversation>().leave();
            game.app.update();
            game.app.insert_resource(ConsoleState {
                closing: true,
                restore_capture: (!escape).then_some(CursorCapture::Released),
                ..default()
            });
            game.app.update();
            game.app.insert_resource(ConsoleState::default());
            game.app.update();
            assert_eq!(game.captured(), !escape);
            assert!(!game.conversation().blocks_gameplay());
        }
    }

    #[test]
    fn a_conversation_with_words_counts_however_it_ends() {
        let talked = |game: &Game| {
            let memory = game.app.world().resource::<DialogueMemory>();
            memory.has_talked(ACTOR)
        };
        let start = || {
            let mut game = Game::new(2);
            let person = game.person(100.0);
            game.press(KeyCode::KeyE);
            game.choices();
            game.press(KeyCode::KeyE);
            game.choices();
            assert!(!talked(&game));
            (game, person)
        };
        // The next conversation starts before the answer to the farewell is there.
        let (mut game, _) = start();
        game.press(KeyCode::Tab);
        game.press(KeyCode::KeyE);
        assert!(game.conversation().talk.is_some());
        assert_eq!(game.choices(), ["Topic 0", "Topic 1"]);
        assert!(talked(&game));
        assert!(game.conversation().farewell.is_none());
        // The actor goes away.
        let (mut game, person) = start();
        game.app.world_mut().despawn(person);
        game.app.update();
        assert!(talked(&game));
        // The farewell or the next answer fails.
        for key in [KeyCode::Tab, KeyCode::KeyE] {
            let (mut game, _) = start();
            let mut config = game.app.world_mut().resource_mut::<EngineConfig>();
            config.assets_dir = "no such folder".into();
            game.press(key);
            game.wait(|conversation| {
                conversation.talk.is_none() && conversation.farewell.is_none()
            });
            assert!(talked(&game));
        }
    }

    #[test]
    fn a_resting_mouse_leaves_the_mark_to_the_keys() {
        let mut game = Game::new(3);
        game.person(100.0);
        game.press(KeyCode::KeyE);
        game.choices();
        let hover = |game: &mut Game, place: usize| {
            let world = game.app.world_mut();
            let mut buttons = world.query::<(&mut Interaction, &ChoiceButton)>();
            for (mut interaction, ChoiceButton(at)) in buttons.iter_mut(world) {
                if *at == place {
                    *interaction = Interaction::Hovered;
                }
            }
        };
        let marked = |game: &Game| game.conversation().talk.as_ref().unwrap().marked;
        game.press(KeyCode::ArrowDown);
        // The new button under the mouse gets its state.
        hover(&mut game, 0);
        game.app.update();
        assert_eq!(marked(&game), 1);
        game.app.world_mut().write_message(CursorMoved {
            window: Entity::PLACEHOLDER,
            position: Vec2::ZERO,
            delta: None,
        });
        game.app.update();
        assert_eq!(marked(&game), 0);
    }

    #[test]
    fn a_long_list_moves_with_the_marked_topic() {
        let mut game = Game::new(12);
        game.person(100.0);
        game.press(KeyCode::KeyE);
        assert_eq!(game.choices().len(), 12);
        let place = |game: &Game| {
            let talk = game.conversation().talk.as_ref().unwrap();
            (talk.first, talk.marked)
        };
        for _ in 0..8 {
            game.press(KeyCode::ArrowDown);
        }
        assert_eq!(place(&game), (0, 8));
        game.press(KeyCode::ArrowDown);
        assert_eq!(place(&game), (1, 9));
        let screen = game.screen();
        assert!(screen.contains(&"1 more above".to_owned()), "{screen:?}");
        assert!(screen.contains(&"2 more below".to_owned()), "{screen:?}");
        for _ in 0..5 {
            game.press(KeyCode::ArrowDown);
        }
        assert_eq!(place(&game), (3, 11));
        game.press(KeyCode::ArrowUp);
        assert_eq!(place(&game), (3, 10));
    }

    #[test]
    fn a_pack_that_cannot_be_read_ends_the_conversation() {
        let mut game = Game::new(1);
        game.app
            .world_mut()
            .resource_mut::<EngineConfig>()
            .assets_dir = "no such folder".into();
        game.person(100.0);
        game.press(KeyCode::KeyE);
        game.wait(|conversation| conversation.talk.is_none());
        game.app.update();
        assert!(game.captured());
    }
}
