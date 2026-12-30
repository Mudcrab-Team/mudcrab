//! Condition lists of the converted pack, answered from what the engine knows.
//!
//! [`load_lists`] reads the lists of a record, [`EngineFacts`] answers the condition functions and
//! two console commands show the result. [`crate::dialogue`] uses the answers.
//!
//! [`EngineFacts`] answers from the records of the pack, the state that scripts changed and the
//! game clock. The engine has no combat, dialogue, scenes or AI yet, so an actor does nothing. What
//! the records leave open has no answer, and the evaluator reports it. The place of a reference is
//! the one that was authored, and the player is where the caller says. See `docs/specs/engine/conditions.md`.

mod activity;
pub use activity::{ActivityContext, ReferenceActivity, StoryMember};
mod inputs;
mod scenario;
pub use scenario::{ActorObservation, ActorPair, CameraObservation, ConditionScenario, Relation};
mod providers;

pub use inputs::{
    AnimationValue, CastingType, DeliveryType, EquippedSpell, InventoryStack, ProcedureState,
    RuntimeInputs, SpellSlot, Weekday,
};

pub use providers::{ProviderError, RuntimeConditions};

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use bevy::prelude::*;
use condition_rules::{
    Activity, Call, Comparison, ConditionFunction, ConditionItem, Crimes, Flags, FormId, Functions,
    GameState, ItemCount, LifeState, Operator, Parameter, RunOn, RuntimeQuery, Scope, Sex,
    UnknownReason, Verdict, WeatherKind, evaluate, evaluate_until_failed,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use shared::coordinates::runtime_to_creation_vector;
use shared::initial_enable::{EnableDecisionInput, EnableStateResolver, InitialEnableInputs};

use crate::color_pipeline::SceneGradeSource;
use crate::config::EngineConfig;
use crate::console::{AppConsoleExt, ConsoleCommand};
use crate::dialogue_memory::DialogueMemory;
use crate::papyrus_host::{
    PropertyStatus, PropertyValue, QuestState, ScriptDefaults, ScriptVariable, WorldState,
    authored_properties,
};
use crate::physics::{MoveMode, MovementTuning, PlayerBody, body_height_above_feet};
use crate::quests::{AliasFlags, Candidate, Fill, Gift, Holder, QuestStart, matches_follow};
use crate::shots::shot_camera_translation;
use crate::streaming::{ActiveSpace, RenderOrigin};
use crate::sun::GameClock;

const PLAYER_REFERENCE: u32 = 0x14;
const PLAYER_BASE: u32 = 0x7;
/// The `GameHour` global, which follows the game clock.
const GAME_HOUR: u32 = 0x38;
/// `GameYear`, `GameMonth` and `GameDay`. The game changes them, but the engine only counts the
/// days, so their authored values hold until the first midnight.
const CALENDAR: [u32; 3] = [0x35, 0x36, 0x37];
/// The `GameDaysPassed` global, which follows the game clock.
pub const GAME_DAYS_PASSED: u32 = 0x39;
/// How many decoded records [`RecordCache`] keeps.
const CACHED_RECORDS: usize = 16_384;
/// Side of an exterior cell in game units.
const CELL_SIDE: f64 = 4096.0;
/// Header flag of a reference that is always loaded.
const PERSISTENT: u32 = 0x400;
/// Header flag of a placed actor that starts dead. Other references use it for something else.
const STARTS_DEAD: u32 = 0x200;
/// `NPC_/ACBS` flag of a female actor.
const ACBS_FEMALE: u32 = 0x1;
const ACBS_ESSENTIAL: u32 = 0x2;
const ACBS_UNIQUE: u32 = 0x20;
/// The level of the actor is a multiple of the player's level.
const ACBS_LEVEL_OF_PLAYER: u32 = 0x80;
const ACBS_PROTECTED: u32 = 0x800;
const ACBS_GHOST: u32 = 0x2000_0000;
const ACBS_LEVEL: usize = 8;
/// Offset of the flags in `RACE/DATA`, and the flag of a race of children.
const RACE_FLAGS: usize = 32;
const RACE_CHILD: u32 = 0x4;
/// The flag of a race that can fly. In the measured pack, six races of dragons have it, and no other.
const RACE_FLIES: u32 = 0x80;
/// Flags of a map marker (`FNAM`), as xEdit names them.
const MARKER_VISIBLE: u32 = 0x1;
const MARKER_TRAVEL: u32 = 0x2;
/// Offset of the flags for the kind of weather in `WTHR/DATA`.
const WEATHER_FLAGS: usize = 11;
/// Offset of the template flags in `NPC_/ACBS`, and the flags for the parts that are read here.
const ACBS_TEMPLATE_FLAGS: usize = 18;
const USE_TRAITS: u16 = 0x0001;
const USE_STATS: u16 = 0x0002;
/// Place of the flags in `CLAS/DATA`.
const CLASS_FLAGS: usize = 35;
/// The class is one of guards. Four classes have this flag, and they are the ones whose editor id
/// starts with "Guard".
const GUARD_CLASS: u8 = 0x01;
const USE_FACTIONS: u16 = 0x0004;
const USE_SPELLS_AND_PERKS: u16 = 0x0008;
const USE_AI_DATA: u16 = 0x0010;
const USE_BASE_DATA: u16 = 0x0080;
const USE_INVENTORY: u16 = 0x0100;
const USE_KEYWORDS: u16 = 0x1000;
/// Record types of items. An actor can wear or hold the first ones.
const WEARABLE: [&str; 4] = ["AMMO", "ARMO", "LIGH", "WEAP"];
const OTHER_ITEMS: [&str; 8] = [
    "ALCH", "APPA", "BOOK", "INGR", "KEYM", "MISC", "SCRL", "SLGM",
];

/// The keyword `ActorTypeUndead`.
const UNDEAD: FormId = FormId(0x13796);
/// Offset of the type in `SPEL/SPIT`, and the type of a spell that always works on its owner.
const SPELL_TYPE: usize = 8;
const ABILITY: u32 = 4;
/// Offsets of the two actor values in `MGEF/DATA` that an effect can change.
const EFFECT_VALUES: [usize; 2] = [0x44, 0x58];

/// One condition list of a record.
#[derive(Debug, Clone, PartialEq)]
pub struct ConditionList {
    /// Type of the record, for example `QUST`.
    pub owner_kind: String,
    /// Number of the list in its record.
    pub index: u32,
    /// The subrecord in front of the list, and how many of the same tag come before that one.
    pub after: Option<(String, u32)>,
    /// The conditions. `None` when the converter could not decode all of them.
    pub items: Option<Vec<ConditionItem>>,
}

impl ConditionList {
    /// The conditions of the log entry of a quest stage. Its number is the one in the whole record.
    pub fn is_of_log_entry(&self, entry: u32) -> bool {
        let after = self.after.as_ref();
        after.is_some_and(|(tag, number)| tag == "QSDT" && *number == entry)
    }

    /// Whether the conditions pass.
    pub fn verdict(&self, scope: Scope, facts: &EngineFacts<'_>) -> Verdict {
        match &self.items {
            Some(items) => evaluate_until_failed(items, scope, &Functions(facts)).verdict,
            None => Verdict::Unknown,
        }
    }
}

/// Read the condition lists of a record. The conditions of perk effects are not included, because
/// a perk effect needs the actors of its entry point.
pub fn load_lists(connection: &Connection, owner: u32) -> Result<Vec<ConditionList>, String> {
    read_lists(connection, owner).map_err(|error| {
        format!(
            "cannot read the conditions of {owner:08X} (a pack from an older converter has no \
             condition lists): {error}"
        )
    })
}

fn read_lists(connection: &Connection, owner: u32) -> rusqlite::Result<Vec<ConditionList>> {
    let mut lists = Vec::new();
    let mut statement = connection.prepare_cached(
        "SELECT owner_kind, parent_index, after_tag, after_index, complete FROM condition_lists
         -- A tag without a number is a lost field that is no condition.
         WHERE owner_id = ?1 AND (after_tag IS NULL OR after_index IS NOT NULL)
         UNION ALL
         SELECT 'PERK', 0, NULL, NULL, conditions_complete FROM perks WHERE id = ?1
         ORDER BY 1, 2",
    )?;
    let mut rows = statement.query([owner])?;
    while let Some(row) = rows.next()? {
        let tag: Option<String> = row.get(2)?;
        let position: Option<u32> = row.get(3)?;
        let mut list = ConditionList {
            owner_kind: row.get(0)?,
            index: row.get(1)?,
            after: tag.zip(position),
            items: None,
        };
        if row.get(4)? {
            let items = read_items(connection, owner, &list.owner_kind, list.index)?;
            // A perk has a row also when it has no conditions.
            if items.is_empty() && list.owner_kind == "PERK" {
                continue;
            }
            list.items = Some(items);
        }
        lists.push(list);
    }
    Ok(lists)
}

/// A line of a topic.
pub struct TopicLine {
    pub id: u32,
    /// The conditions. `None` when the converter could not decode all of them.
    pub conditions: Option<Vec<ConditionItem>>,
}

/// Read the lines of a topic in their order. A topic can have hundreds, so this is one query.
fn load_topic(connection: &Connection, topic: u32) -> Result<Vec<TopicLine>, String> {
    read_topic(connection, topic).map_err(|error| {
        format!(
            "cannot read the lines of {topic:08X} (a pack from an older converter has none): {error}"
        )
    })
}

fn read_topic(connection: &Connection, topic: u32) -> rusqlite::Result<Vec<TopicLine>> {
    let mut statement = connection.prepare_cached(
        "SELECT operator, flags, comparison_value, comparison_global_id, function_index,
                param1_raw, param1_form_id, param1_string,
                param2_raw, param2_form_id, param2_string,
                run_on, reference_id, param3, line.info_id, list.complete
         FROM info_topics AS line
         LEFT JOIN condition_lists AS list
            ON list.owner_id = line.info_id AND list.owner_kind = 'INFO'
         LEFT JOIN record_conditions AS condition
            ON condition.owner_id = line.info_id AND condition.owner_kind = 'INFO'
            AND condition.parent_index = list.parent_index
         WHERE line.topic_id = ?1
         ORDER BY line.position, list.parent_index, condition.position",
    )?;
    let mut rows = statement.query([topic])?;
    let mut lines = Vec::<TopicLine>::new();
    while let Some(row) = rows.next()? {
        let id = row.get(14)?;
        if lines.last().is_none_or(|line| line.id != id) {
            let conditions = Some(Vec::new());
            lines.push(TopicLine { id, conditions });
        }
        let Some(line) = lines.last_mut() else {
            continue;
        };
        if row.get::<_, Option<bool>>(15)? == Some(false) {
            line.conditions = None;
        }
        if let Some(conditions) = &mut line.conditions
            && row.get::<_, Option<u16>>(4)?.is_some()
        {
            conditions.push(read_item(row)?);
        }
    }
    Ok(lines)
}

fn read_items(
    connection: &Connection,
    owner: u32,
    owner_kind: &str,
    index: u32,
) -> rusqlite::Result<Vec<ConditionItem>> {
    connection
        .prepare_cached(
            "SELECT operator, flags, comparison_value, comparison_global_id, function_index,
                    param1_raw, param1_form_id, param1_string,
                    param2_raw, param2_form_id, param2_string,
                    run_on, reference_id, param3
             FROM record_conditions
             WHERE owner_id = ?1 AND owner_kind = ?2 AND parent_index = ?3 ORDER BY position",
        )?
        .query_map(params![owner, owner_kind, index], read_item)?
        .collect()
}

fn read_item(row: &Row<'_>) -> rusqlite::Result<ConditionItem> {
    let form = |column| -> rusqlite::Result<Option<FormId>> {
        Ok(row.get::<_, Option<u32>>(column)?.map(FormId))
    };
    let parameter = |column| -> rusqlite::Result<Parameter> {
        Ok(Parameter {
            raw: row.get(column)?,
            form: form(column + 1)?,
            text: row.get(column + 2)?,
        })
    };
    let flags = Flags(row.get(1)?);
    let comparison = if flags.contains(Flags::USE_GLOBAL) {
        form(3)?.map(Comparison::Global)
    } else {
        row.get::<_, Option<f32>>(2)?.map(Comparison::Value)
    };
    Ok(ConditionItem {
        function: row.get(4)?,
        parameters: [parameter(5)?, parameter(8)?],
        operator: Operator::from_number(row.get(0)?),
        comparison: comparison.unwrap_or(Comparison::Missing),
        flags,
        run_on: RunOn::from_number(row.get(11)?),
        reference: form(12)?,
        run_on_argument: row.get(13)?,
    })
}

/// The subrecords of one record.
#[derive(Clone)]
pub struct Fields(Rc<Vec<shared::records::ArchivedSubRecord>>);

impl Fields {
    /// Every subrecord with its tag, in the order of the record.
    pub fn tagged(&self) -> impl Iterator<Item = (&[u8; 4], &[u8])> {
        let fields = self.0.iter();
        fields.map(|field| (&field.tag, field.data.as_slice()))
    }

    /// Every subrecord with this tag.
    pub fn all(&self, tag: &[u8; 4]) -> impl DoubleEndedIterator<Item = &[u8]> {
        let fields = self.0.iter().filter(move |field| field.tag == *tag);
        fields.map(|field| field.data.as_slice())
    }

    /// The first subrecord with this tag.
    pub fn find(&self, tag: &[u8; 4]) -> Option<&[u8]> {
        self.all(tag).next()
    }

    /// The record that a subrecord names. A link of 0 names none.
    pub fn link(&self, tag: &[u8; 4]) -> Option<u32> {
        linked(self.find(tag)?)
    }

    /// The records in a subrecord that is a plain list, such as `KWDA`.
    fn links(&self, tag: &[u8; 4]) -> Vec<u32> {
        // silent-ok: a record without the subrecord has an empty list.
        let (words, _) = self.find(tag).unwrap_or_default().as_chunks::<4>();
        words.iter().map(|word| u32::from_le_bytes(*word)).collect()
    }
}

/// The record that a plain link names. A link of 0 names none.
fn linked(data: &[u8]) -> Option<u32> {
    let id = data.try_into().ok()?; // silent-ok: a link of another size names nothing.
    Some(u32::from_le_bytes(id)).filter(|id| *id != 0)
}

/// A quest alias that gives something.
struct Giver {
    quest: u32,
    alias: u16,
    with_game: bool,
    holder: Holder,
}

/// A `RELA` record.
#[derive(Clone, Copy)]
struct Relationship {
    /// The first actor in the authored pair, before sorting the lookup key.
    parent: u32,
    /// 0 for lover up to 8 for archnemesis.
    rank: u8,
    association: u32,
}

/// Parts of a row of `reference_details`.
#[derive(Default)]
struct Details {
    locked: bool,
    open: bool,
    is_marker: bool,
    marker: Option<u32>,
}

/// The relationships by their two actor records, the lower id first.
#[derive(Default)]
struct Relationships {
    pairs: HashMap<(u32, u32), Relationship>,
    /// Pairs with several records, or with one that names them and cannot be used. Which record
    /// counts is not known.
    repeated: HashSet<(u32, u32)>,
    /// A record could not be read, so a pair that is absent here can still have one.
    incomplete: bool,
}

impl Relationships {
    /// Whether an actor record can have relationships that are not known.
    fn is_open_for(&self, actor: u32) -> bool {
        let mut repeated = self.repeated.iter();
        self.incomplete || repeated.any(|pair| counterpart(*pair, actor).is_some())
    }
}

fn counterpart((one, two): (u32, u32), actor: u32) -> Option<u32> {
    if one == actor {
        Some(two)
    } else if two == actor {
        Some(one)
    } else {
        None
    }
}

impl Relationship {
    fn value(self) -> Option<i8> {
        let rank = i8::try_from(self.rank).ok()?; // silent-ok: an invalid rank has no value.
        (rank <= 8).then_some(4 - rank)
    }
}

type Givers = HashMap<Gift, Vec<Giver>>;

/// The match conditions of an alias. `None` when it has none that can be read.
type MatchConditions = Option<Rc<Vec<ConditionItem>>>;

/// What [`EngineFacts`] worked out from the records. It depends on nothing else, so it stays valid
/// as long as the pack is the same.
#[derive(Default)]
pub struct RecordCache {
    quest_starts: RefCell<HashMap<u32, Option<Rc<QuestStart>>>>,
    /// The placed references of each actor record, read when a unique actor is first needed.
    placed_actors: RefCell<Option<HashMap<u32, Vec<u32>>>>,
    /// The quest aliases that give a faction, keyword or item, read when one is first needed.
    /// The inner `Option` is `None` when the scan failed or any quest could not be read.
    givers: RefCell<Option<Option<Rc<Givers>>>>,
    /// The items that a leveled list can give.
    leveled_items: RefCell<HashMap<u32, Rc<HashSet<u32>>>>,
    /// Memoized authored `start_items` results, which nothing at run time changed.
    start_items: RefCell<HashMap<(u32, u32), Option<u32>>>,
    /// Memoized authored `faction_rank` results, which nothing at run time changed.
    faction_ranks: RefCell<HashMap<(u32, u32), KnownRank>>,
    relationships: RefCell<Option<Relationships>>,
    /// The types of the records and the authored base records of the references that were asked.
    types: RefCell<HashMap<u32, String>>,
    bases: RefCell<HashMap<u32, u32>>,
    /// The lines of the topics that were asked.
    topics: RefCell<HashMap<u32, Rc<Vec<TopicLine>>>>,
    /// The match conditions of quest aliases.
    matches: RefCell<HashMap<(u32, u16), MatchConditions>>,
    /// The last records that were read, with their types. Most conditions ask about the same few.
    records: RefCell<HashMap<u32, (String, Fields)>>,
    enable_states: RefCell<EnableStateResolver>,
}

/// The outer `None` is unknown. The inner one is an actor outside the faction.
type KnownRank = Option<Option<i8>>;

/// Where the player stands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerPlace {
    /// The interior cell. `None` outside.
    pub interior: Option<u32>,
    /// The worldspace. It says nothing about an interior.
    pub worldspace: u32,
    /// The feet in game units.
    pub position: [f32; 3],
}

/// What the running game knows apart from the scripts, for the conditions that a script asks about.
#[derive(Clone, Debug, Default)]
pub struct LiveFacts {
    pub player: Option<PlayerPlace>,
    pub weather: Option<u32>,
    /// The actor in a conversation with the player.
    pub speaker: Option<u32>,
    pub memory: Arc<DialogueMemory>,
}

/// An input of a package.
struct PackageInput {
    /// `Bool`, `Int`, `Float`, `SingleRef` and others.
    kind: Vec<u8>,
    /// The tag of the value and its bytes.
    value: Option<([u8; 4], Vec<u8>)>,
}

impl PackageInput {
    fn value(&self, tag: &[u8; 4]) -> Option<&[u8]> {
        let (kind, data) = self.value.as_ref()?;
        (kind == tag).then_some(data.as_slice())
    }
}

/// The inputs of a package by their numbers. They follow after `PKCU`, first all of them as `ANAM`
/// with the kind and one subrecord with the value, then the number of each one as `UNAM`. `XNAM`
/// ends them. In the measured pack that holds for all 7,633 packages.
fn package_inputs(fields: &Fields) -> Option<HashMap<u8, PackageInput>> {
    let mut after = fields.0.iter().skip_while(|field| field.tag != *b"PKCU");
    after.next()?;
    let (mut inputs, mut numbers) = (Vec::new(), Vec::new());
    for field in after.take_while(|field| field.tag != *b"XNAM") {
        match &field.tag {
            b"ANAM" => inputs.push(PackageInput {
                kind: field.data.strip_suffix(b"\0")?.to_vec(),
                value: None,
            }),
            b"UNAM" => numbers.push(*field.data.first()?),
            b"CNAM" | b"PLDT" | b"PTDA" => {
                inputs.last_mut()?.value = Some((field.tag, field.data.clone()));
            }
            _ => {}
        }
    }
    (inputs.len() == numbers.len()).then(|| numbers.into_iter().zip(inputs).collect())
}

/// The game state as far as the engine knows it.
pub struct EngineFacts<'a> {
    connection: &'a Connection,
    /// What scripts changed. `None` when scripts are off, and then nothing was changed.
    scripts: Option<&'a WorldState>,
    hour: Option<f64>,
    /// Midnights since the start of the game.
    days: Option<f64>,
    player: Option<PlayerPlace>,
    weather: Option<u32>,
    scenario: Option<Box<ConditionScenario>>,
    providers: Option<&'a RuntimeConditions>,
    view: Option<&'a ViewState>,
    /// The actor that the player talks to.
    speaker: Option<FormId>,
    /// What the actors said so far. A conversation adds to it.
    memory: RefCell<DialogueMemory>,
    /// The facts are the ones at the start of the game.
    is_start: bool,
    /// State of the random numbers. `None` without a source of them.
    random: Cell<Option<u64>>,
    script_defaults: Option<&'a ScriptDefaults>,
    cache: Rc<RecordCache>,
    /// Errors of the database and the scripts. The question has no answer then, and the caller must
    /// show them.
    faults: RefCell<Vec<String>>,
}

impl<'a> EngineFacts<'a> {
    pub fn new(
        connection: &'a Connection,
        scripts: Option<&'a WorldState>,
        hour: Option<f64>,
    ) -> Self {
        Self {
            connection,
            scripts,
            hour,
            days: None,
            player: None,
            weather: None,
            scenario: None,
            providers: None,
            view: None,
            speaker: None,
            memory: RefCell::default(),
            is_start: false,
            random: Cell::default(),
            script_defaults: None,
            cache: Rc::default(),
            faults: RefCell::default(),
        }
    }

    /// Supply a single scenario for this evaluator only. No changes reach the world.
    pub fn with_scenario(mut self, scenario: ConditionScenario) -> Self {
        self.scenario = Some(Box::new(scenario));
        self
    }

    /// Share what was worked out from the records of the same pack.
    pub fn with_cache(mut self, cache: Rc<RecordCache>) -> Self {
        self.cache = cache;
        self
    }

    /// Answer questions about the days since the start of the game.
    pub fn with_days(mut self, days: Option<f64>) -> Self {
        self.days = days;
        self
    }

    /// Attach the same optional providers that a live moment would capture.
    pub fn with_providers(mut self, providers: &'a RuntimeConditions) -> Self {
        self.providers = Some(providers);
        self
    }

    fn with_view(mut self, view: &'a ViewState) -> Self {
        self.view = Some(view);
        self
    }

    /// Answer questions about the place of the player.
    pub fn with_player(mut self, player: Option<PlayerPlace>) -> Self {
        self.player = player;
        self
    }

    /// Answer questions about the weather. The engine changes it at once, without a transition.
    pub fn with_weather(mut self, weather: Option<u32>) -> Self {
        self.weather = weather;
        self
    }

    /// Answer questions about what scripts do not change themselves. What the actors said is left to
    /// the caller, because it can be long.
    pub fn with_live(mut self, live: &LiveFacts) -> Self {
        self.speaker = live.speaker.map(FormId);
        self.with_player(live.player).with_weather(live.weather)
    }

    /// Answer questions for a random number. The same seed gives the same numbers.
    pub fn with_random_numbers(self, seed: u64) -> Self {
        self.random.set(Some(seed));
        self
    }

    /// Answer questions about script variables from the converted scripts as well.
    pub fn with_script_defaults(mut self, defaults: &'a ScriptDefaults) -> Self {
        self.script_defaults = Some(defaults);
        self
    }

    /// Answer questions about what the actors said.
    pub fn with_memory(mut self, memory: DialogueMemory) -> Self {
        self.memory = RefCell::new(memory);
        self
    }

    /// Whether scripts run, and can change what comes next.
    pub fn has_scripts(&self) -> bool {
        self.scripts.is_some()
    }

    /// What the actors said so far.
    pub fn memory(&self) -> &RefCell<DialogueMemory> {
        &self.memory
    }

    fn observed_hour(&self) -> Option<f64> {
        match self.scenario.as_ref().and_then(|state| state.hour) {
            Some(value) => ((0.0..24.0).contains(&value) && single(value) < 24.0).then_some(value),
            None => self.hour,
        }
    }

    /// The hours since the first midnight of the game.
    pub fn hours(&self) -> Option<f64> {
        Some(self.days? * 24.0 + self.observed_hour()?)
    }

    /// The actor is in a conversation with the player.
    pub fn with_conversation(mut self, speaker: FormId) -> Self {
        self.speaker = Some(speaker);
        self
    }

    /// The pack that the answers come from.
    pub fn connection(&self) -> &Connection {
        self.connection
    }

    /// The errors since the last call.
    pub fn take_faults(&self) -> Vec<String> {
        self.faults.take()
    }

    /// Keep a database error. An absent row is `None` as well.
    fn read<T>(&self, answer: rusqlite::Result<Option<T>>) -> Option<T> {
        answer.unwrap_or_else(|error| {
            self.faults.borrow_mut().push(error.to_string());
            None
        })
    }

    /// The first column of the first row for an id. `None` also when it is NULL.
    fn column(&self, sql: &str, id: u32) -> Option<u32> {
        let row = self
            .connection
            .prepare_cached(sql)
            .and_then(|mut statement| statement.query_row([id], |row| row.get(0)).optional());
        self.read(row).flatten()
    }

    fn is_record(&self, record: u32, record_type: &str) -> Option<bool> {
        Some(self.record_type(record)? == record_type)
    }

    /// Whether a reference is an actor. `None` for one that does not exist.
    fn is_actor(&self, reference: FormId) -> Option<bool> {
        if reference.0 == PLAYER_REFERENCE {
            return Some(true);
        }
        self.is_record(reference.0, "ACHR")
    }

    /// The interior cell or the worldspace of a reference, and its place there.
    fn position(&self, reference: FormId) -> Option<(u32, [f32; 3])> {
        if reference.0 == PLAYER_REFERENCE {
            let place = self.player?;
            return Some((place.interior.unwrap_or(place.worldspace), place.position)); // silent-ok: outside of interiors the worldspace is the space.
        }
        let row = self
            .connection
            .prepare_cached(
                "SELECT CASE WHEN is_exterior THEN worldspace_id ELSE cell_id END,
                        pos_x, pos_y, pos_z
                 FROM \"references\" WHERE id = ?1",
            )
            .and_then(|mut statement| {
                statement
                    .query_row([reference.0], |row| {
                        let space: Option<u32> = row.get(0)?;
                        let place = [row.get(1)?, row.get(2)?, row.get(3)?];
                        Ok(space.map(|space| (space, place)))
                    })
                    .optional()
            });
        self.read(row).flatten()
    }

    /// From one reference to another in the same space.
    fn offset(&self, from: FormId, to: FormId) -> Option<[f32; 3]> {
        let (from_space, [from_x, from_y, from_z]) = self.position(from)?;
        let (to_space, [to_x, to_y, to_z]) = self.position(to)?;
        (from_space == to_space).then_some([to_x - from_x, to_y - from_y, to_z - from_z])
    }

    /// The type of a record. `None` when the pack has no such record.
    pub fn record_type(&self, record: u32) -> Option<String> {
        if let Some(known) = self.cache.types.borrow().get(&record) {
            return Some(known.clone());
        }
        let row = self
            .connection
            .prepare_cached("SELECT record_type FROM records WHERE form_id = ?1")
            .and_then(|mut statement| statement.query_row([record], |row| row.get(0)).optional());
        let found: String = self.read(row)?;
        let mut types = self.cache.types.borrow_mut();
        types.insert(record, found.clone());
        Some(found)
    }

    /// The subrecords of a record of this type.
    pub fn fields(&self, record: u32, record_type: &str) -> Option<Fields> {
        if let Some((known_type, fields)) = self.cache.records.borrow().get(&record) {
            return (known_type == record_type).then(|| fields.clone());
        }
        let fields = self.read_fields(record, record_type)?;
        let mut records = self.cache.records.borrow_mut();
        if records.len() >= CACHED_RECORDS {
            records.clear();
        }
        records.insert(record, (record_type.to_owned(), fields.clone()));
        Some(fields)
    }

    fn read_fields(&self, record: u32, record_type: &str) -> Option<Fields> {
        let row = self
            .connection
            .prepare_cached("SELECT data FROM records WHERE form_id = ?1 AND record_type = ?2")
            .and_then(|mut statement| {
                statement
                    .query_row(params![record, record_type], |row| row.get::<_, Vec<u8>>(0))
                    .optional()
            });
        let data = self.read(row)?;
        let mut aligned = rkyv::util::AlignedVec::<16>::new();
        aligned.extend_from_slice(&data);
        match rkyv::from_bytes::<shared::records::ArchivedRecordData, rkyv::rancor::Error>(&aligned)
        {
            Ok(record) => Some(Fields(Rc::new(record.subrecords))),
            Err(error) => {
                let fault = format!("{record_type} {record:08X} cannot be decoded: {error}");
                self.faults.borrow_mut().push(fault);
                None
            }
        }
    }

    /// The base record as authored. It can stand for a leveled actor.
    fn authored_base(&self, reference: FormId) -> Option<u32> {
        if reference.0 == PLAYER_REFERENCE {
            return Some(PLAYER_BASE);
        }
        if let Some(known) = self.cache.bases.borrow().get(&reference.0) {
            return Some(*known);
        }
        let base = self.column(
            "SELECT base_form_id FROM \"references\" WHERE id = ?1",
            reference.0,
        )?;
        self.cache.bases.borrow_mut().insert(reference.0, base);
        Some(base)
    }

    /// The actor record that provides a part of an actor, named by a template flag. `None` when a
    /// leveled list picks it.
    fn actor_part(&self, base: u32, part: u16) -> Option<Fields> {
        let mut seen = HashSet::new();
        let mut current = base;
        while seen.insert(current) {
            let fields = self.fields(current, "NPC_")?;
            let flags = fields
                .find(b"ACBS")?
                .get(ACBS_TEMPLATE_FLAGS..ACBS_TEMPLATE_FLAGS + 2)?;
            if u16::from_le_bytes([flags[0], flags[1]]) & part == 0 {
                return Some(fields);
            }
            current = fields.link(b"TPLT")?;
        }
        None
    }

    /// The actor record that provides race, sex and voice.
    fn traits(&self, reference: FormId) -> Option<Fields> {
        self.actor_part(self.authored_base(reference)?, USE_TRAITS)
    }

    /// The actor record that provides the name of an actor. `None` when a leveled list picks it.
    pub fn naming_record(&self, reference: FormId) -> Option<Fields> {
        self.actor_part(self.authored_base(reference)?, USE_BASE_DATA)
    }

    /// The record that provides the name of a reference of any kind.
    pub fn name_fields(&self, reference: FormId) -> Option<Fields> {
        let base = self.authored_base(reference)?;
        match self.record_type(base)?.as_str() {
            "NPC_" => self.naming_record(reference),
            kind => self.fields(base, kind),
        }
    }

    /// The next random number. `None` without a source of them.
    fn random_number(&self) -> Option<u64> {
        let state = self.random.get()?.wrapping_add(0x9E37_79B9_7F4A_7C15);
        self.random.set(Some(state));
        let mut mixed = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Some(mixed ^ (mixed >> 31))
    }

    /// One of some records at random. `None` without a source of random numbers.
    pub fn pick(&self, records: &[u32]) -> Option<u32> {
        if let [only] = records {
            return Some(*only);
        }
        let count = u64::try_from(records.len()).ok()?; // silent-ok: a length always fits.
        let at = self.random_number()?.checked_rem(count)?;
        records.get(usize::try_from(at).ok()?).copied() // silent-ok: it is less than the length.
    }

    /// Whether a leveled list picks the actor for this actor record.
    fn is_leveled(&self, base: u32) -> Option<bool> {
        let mut seen = HashSet::new();
        let mut current = base;
        while seen.insert(current) {
            match self.record_type(current)?.as_str() {
                "LVLN" => return Some(true),
                "NPC_" => match self.fields(current, "NPC_")?.link(b"TPLT") {
                    Some(template) => current = template,
                    None => return Some(false),
                },
                _ => return Some(false),
            }
        }
        None
    }

    /// The quest that the conditions of a record belong to. `None` when the record has no quest, and
    /// for dialogue also when an older converter or the legacy reader wrote the pack.
    fn owning_quest(&self, owner: u32, owner_kind: &str) -> Option<FormId> {
        let quest = match owner_kind {
            "QUST" => return Some(FormId(owner)),
            "INFO" => {
                let topic =
                    self.column("SELECT topic_id FROM info_topics WHERE info_id = ?1", owner)?;
                self.fields(topic, "DIAL")?.link(b"QNAM")?
            }
            // The inputs of the package template follow after `PKCU` and use the same tag.
            "PACK" => {
                let fields = self.fields(owner, "PACK")?;
                let mut own = fields.0.iter().take_while(|field| field.tag != *b"PKCU");
                linked(&own.find(|field| field.tag == *b"QNAM")?.data)?
            }
            // The packages of the scene's actions use the same tag and come before the quest.
            "SCEN" => linked(self.fields(owner, "SCEN")?.all(b"PNAM").next_back()?)?,
            _ => return None,
        };
        (self.record_type(quest)? == "QUST").then_some(FormId(quest))
    }

    /// The stages of a quest and how it handles them. The conditions that a quest lost in conversion
    /// say nothing about these, but the aliases in the answer can be wrong then. `None` when it lost
    /// a field that the stages, log entries or objectives are counted from.
    pub(crate) fn quest_stages(&self, quest: u32) -> Option<Rc<QuestStart>> {
        self.quest_start(quest).or_else(|| {
            if self.lost_fields(quest, "QUST", true)? {
                return None;
            }
            let fields = self.fields(quest, "QUST")?;
            QuestStart::read(&fields.0, |_, _| None).map(Rc::new)
        })
    }

    /// How a quest starts. `None` when the record is no quest, or when conversion lost its conditions
    /// or a field that its start, stages or aliases need.
    pub(crate) fn quest_start(&self, quest: u32) -> Option<Rc<QuestStart>> {
        if let Some(known) = self.cache.quest_starts.borrow().get(&quest) {
            return known.clone();
        }
        let start = if self.lost_conditions(quest, "QUST")? {
            None
        } else {
            self.fields(quest, "QUST").and_then(|fields| {
                QuestStart::read(&fields.0, |candidate, flags| {
                    self.alias_candidate(candidate, flags)
                })
            })
        };
        let start = start.map(Rc::new);
        self.cache
            .quest_starts
            .borrow_mut()
            .insert(quest, start.clone());
        start
    }

    /// Whether a record lost condition fields, or a quest one that others are counted
    /// from. `None` after an error of the database.
    fn lost_conditions(&self, owner: u32, owner_kind: &str) -> Option<bool> {
        self.lost_fields(owner, owner_kind, false)
    }

    /// The same, or with `only_places` whether a quest lost a field that its stages, log entries or
    /// objectives are counted from.
    fn lost_fields(&self, owner: u32, owner_kind: &str, only_places: bool) -> Option<bool> {
        let incomplete = self
            .connection
            .prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM condition_lists
                    WHERE owner_id = ?1 AND owner_kind = ?2 AND complete = 0
                      AND (NOT ?3 OR after_index IS NULL
                          AND after_tag IN ('', 'DNAM', 'INDX', 'QSDT', 'QOBJ'))
                )",
            )
            .and_then(|mut statement| {
                statement.query_row(params![owner, owner_kind, only_places], |row| {
                    row.get::<_, bool>(0)
                })
            });
        match incomplete {
            Ok(lost) => Some(lost),
            // Minimal test databases without `condition_lists` have no lost condition lists.
            Err(error) if error.to_string().contains("no such table: condition_lists") => {
                Some(false)
            }
            Err(error) => {
                self.faults.borrow_mut().push(error.to_string());
                None
            }
        }
    }

    /// The reference for an alias, when it is certain that it can fill the alias in a new game.
    fn alias_candidate(&self, candidate: Candidate, flags: AliasFlags) -> Option<u32> {
        let reference = match candidate {
            // The pack does not list the player among the placed references.
            Candidate::Reference(PLAYER_REFERENCE) | Candidate::UniqueActor(PLAYER_BASE) => {
                return Some(PLAYER_REFERENCE);
            }
            Candidate::Reference(reference) => {
                return self.can_fill(reference, true, flags).then_some(reference);
            }
            Candidate::UniqueActor(actor) => {
                let reference = self.placed_actor(actor)?;
                // Creation Kit wiki, Persistence (Creation Kit) (revision 24039): the reference has
                // to be persistent, or needs a persist location.
                let flags = self.column(
                    "SELECT header_flags FROM \"references\" WHERE id = ?1",
                    reference,
                )?;
                if flags & PERSISTENT == 0 {
                    self.fields(reference, "ACHR")?.link(b"XLCN")?;
                }
                reference
            }
            // Which one the game takes when there are more is not known.
            Candidate::InLocation { location, kind } => {
                match self.location_references(location, kind)?.as_slice() {
                    [reference] => *reference,
                    _ => return None,
                }
            }
            Candidate::SeveralInLocation { location, kind } => {
                let references = self.location_references(location, kind)?;
                let fits = |reference: &u32| self.can_fill(*reference, false, flags);
                return u32::try_from(references.len())
                    .ok() // silent-ok: no location lists so many, and the fill stays unknown.
                    .filter(|_| references.iter().all(fits));
            }
            // A leveled list can give nothing.
            Candidate::NewObject(object) => {
                return (self.record_type(object)? != "LVLI").then_some(object);
            }
        };
        self.can_fill(reference, false, flags).then_some(reference)
    }

    /// Whether it is certain that a placed reference can fill an alias. `is_named` is for an alias
    /// that names the reference itself.
    fn can_fill(&self, reference: u32, is_named: bool, flags: AliasFlags) -> bool {
        let Some(header) = self.column(
            "SELECT header_flags FROM \"references\" WHERE id = ?1",
            reference,
        ) else {
            return false;
        };
        let is_dead =
            header & STARTS_DEAD != 0 && self.record_type(reference).as_deref() != Some("REFR");
        if is_dead && !flags.allows_dead() {
            return false;
        }
        // Creation Kit wiki, Bethesda Tutorial Quest Loose Ends (revision 24907): an alias with a
        // specific reference takes a disabled one also without "allow disabled".
        is_named || flags.allows_disabled() || self.authored_disabled(reference) == Some(false)
    }

    /// The placed reference of an actor record, when there is exactly one.
    fn placed_actor(&self, actor: u32) -> Option<u32> {
        match self.placed_references(actor)?.as_slice() {
            [reference] => Some(*reference),
            _ => None,
        }
    }

    /// The placed references of an actor record. `None` when they could not be read. The next
    /// question tries again then.
    fn placed_references(&self, actor: u32) -> Option<Vec<u32>> {
        let mut known = self.cache.placed_actors.borrow_mut();
        if known.is_none() {
            let rows = self
                .connection
                .prepare(
                    "SELECT placed.base_form_id, placed.id FROM records \
                     JOIN \"references\" AS placed ON placed.id = records.form_id \
                     WHERE records.record_type = 'ACHR'",
                )
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                        .collect::<rusqlite::Result<Vec<(u32, u32)>>>()
                });
            let mut placed = HashMap::<_, Vec<_>>::new();
            for (actor, reference) in self.read(rows.map(Some))? {
                placed.entry(actor).or_default().push(reference);
            }
            *known = Some(placed);
        }
        // silent-ok: an actor that is nowhere placed has no reference.
        Some(known.as_ref()?.get(&actor).cloned().unwrap_or_default())
    }

    /// The relationship between the actor records of two references. The outer `None` when one of
    /// them is no actor, when the pair has several records, or when it has none and not every record
    /// could be read. Actors get no relationships from a template.
    fn relationship(&self, reference: FormId, other: FormId) -> Option<Option<Relationship>> {
        let actor = |reference| {
            let base = self.authored_base(reference)?;
            (self.record_type(base)? == "NPC_").then_some(base)
        };
        let (one, two) = (actor(reference)?, actor(other)?);
        let mut known = self.cache.relationships.borrow_mut();
        let known = known.get_or_insert_with(|| self.read_relationships());
        let pair = (one.min(two), one.max(two));
        if known.repeated.contains(&pair) {
            return None;
        }
        let pair = known.pairs.get(&pair).copied();
        // A pair that was read counts. A missing one can be in a record that was not.
        (pair.is_some() || !known.incomplete).then_some(pair)
    }

    fn matches_association(
        &self,
        relationship: Relationship,
        kind: Option<FormId>,
    ) -> Option<bool> {
        if let Some(kind) = kind {
            return Some(relationship.association == kind.0);
        }
        if relationship.association == 0 {
            return Some(false);
        }
        let association = self.fields(relationship.association, "ASTP")?;
        Some(association.link(b"DATA").is_some())
    }

    // HasParentRelationship (11853), Relationship (14849). This is a role in the record.
    fn parent_role(&self, actor: FormId, other: FormId) -> Option<bool> {
        let relation = self.relationship(actor, other)?;
        let base = self.authored_base(actor)?;
        Some(relation.is_some_and(|pair| pair.parent == base))
    }

    fn observed_reference(&self, query: RuntimeQuery<'_>) -> Result<FormId, UnknownReason> {
        self.observed_reference_slot(query)?
            .ok_or(UnknownReason::Unsettled(
                "what an empty alias in a parameter gives",
            ))
    }

    fn observed_reference_slot(
        &self,
        query: RuntimeQuery<'_>,
    ) -> Result<Option<FormId>, UnknownReason> {
        let parameter = &query.parameters[0];
        let missing = UnknownReason::ParameterMissing(0);
        let other = if query.uses_package_data {
            return Err(UnknownReason::Unsettled(
                "the owner of the package reference",
            ));
        } else if query.uses_aliases {
            let quest = query.scope.quest.ok_or(UnknownReason::NoQuest)?;
            let alias = parameter.raw.ok_or(missing)?.cast_signed();
            self.alias_reference(quest, alias)
                .ok_or(UnknownReason::Fact("the reference in the quest alias"))?
        } else {
            Some(parameter.form.ok_or(missing)?)
        };
        Ok(other)
    }

    fn parent_query(&self, query: RuntimeQuery<'_>) -> Result<f32, UnknownReason> {
        let actor = query.scope.subject.ok_or(UnknownReason::NoSubject)?;
        let other = self.observed_reference(query)?;
        self.parent_role(actor, other)
            .map(|value| f32::from(u8::from(value)))
            .ok_or(UnknownReason::Fact(
                "the directed relationship between the actors",
            ))
    }

    fn read_relationships(&self) -> Relationships {
        let records = self
            .connection
            .prepare("SELECT form_id FROM records WHERE record_type = 'RELA'")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<u32>>>()
            });
        let mut relationships = Relationships::default();
        let Some(records) = self.read(records.map(Some)) else {
            relationships.incomplete = true;
            return relationships;
        };
        for record in records {
            let Some(fields) = self.fields(record, "RELA") else {
                relationships.incomplete = true;
                continue;
            };
            // Parent, child, rank, two unknown bytes and the association type.
            let data = fields.find(b"DATA").and_then(|data| data.as_array::<16>());
            let Some([a, b, c, d, e, f, g, h, rank, 0, _, _, association @ ..]) = data else {
                relationships.incomplete = true;
                if let Some([a, b, c, d, e, f, g, h, ..]) = fields.find(b"DATA") {
                    let one = u32::from_le_bytes([*a, *b, *c, *d]);
                    let two = u32::from_le_bytes([*e, *f, *g, *h]);
                    relationships.repeated.insert((one.min(two), one.max(two)));
                }
                let fault = format!("RELA {record:08X} has no usable data");
                self.faults.borrow_mut().push(fault);
                continue;
            };
            let one = u32::from_le_bytes([*a, *b, *c, *d]);
            let two = u32::from_le_bytes([*e, *f, *g, *h]);
            let relationship = Relationship {
                parent: one,
                rank: *rank,
                association: u32::from_le_bytes(*association),
            };
            let pair = (one.min(two), one.max(two));
            if relationships.pairs.insert(pair, relationship).is_some() {
                relationships.repeated.insert(pair);
            }
        }
        relationships
    }

    /// The flags of the actor record that provides a part of an actor.
    fn actor_flags(&self, reference: FormId, part: u16) -> Option<u32> {
        let actor = self.actor_part(self.authored_base(reference)?, part)?;
        let flags = actor.find(b"ACBS")?.first_chunk::<4>()?;
        Some(u32::from_le_bytes(*flags))
    }

    fn givers(&self) -> Option<Rc<Givers>> {
        if let Some(known) = &*self.cache.givers.borrow() {
            return known.clone();
        }
        let quests = self
            .connection
            .prepare("SELECT form_id FROM records WHERE record_type = 'QUST'")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<u32>>>()
            });
        let Some(quests) = self.read(quests.map(Some)) else {
            *self.cache.givers.borrow_mut() = Some(None);
            return None;
        };
        let mut givers = HashMap::<_, Vec<_>>::new();
        for quest in quests {
            if let Some(start) = self.quest_start(quest) {
                for (alias, gift, holder) in start.gifts() {
                    givers.entry(*gift).or_default().push(Giver {
                        quest,
                        alias: *alias,
                        with_game: start.starts_with_game(),
                        holder: *holder,
                    });
                }
                continue;
            }
            // A quest whose start could not be read may still hold alias gifts, unless its fields
            // decoded cleanly with no aliases at all.
            let Some(fields) = self.fields(quest, "QUST") else {
                *self.cache.givers.borrow_mut() = Some(None);
                return None;
            };
            if fields
                .0
                .iter()
                .any(|field| matches!(&field.tag, b"ALST" | b"ALLS"))
            {
                *self.cache.givers.borrow_mut() = Some(None);
                return None;
            }
        }
        let givers = Some(Rc::new(givers));
        *self.cache.givers.borrow_mut() = Some(givers.clone());
        givers
    }

    /// Whether a quest that runs, or that may run, can have given something to a reference.
    fn may_be_given(&self, reference: FormId, gift: Gift) -> bool {
        let Some(givers) = self.givers() else {
            return true;
        };
        // silent-ok: no alias gives it.
        givers.get(&gift).into_iter().flatten().any(|giver| {
            let changed = self
                .scripts
                .and_then(|scripts| scripts.quests.get(&giver.quest));
            if !giver.with_game && !changed.is_some_and(|quest| quest.running) {
                return false;
            }
            let key = (FormId(giver.quest), giver.alias);
            let filled = self
                .binding(|c| c.aliases.get(&key).copied())
                .map(|holder| holder.map(|holder| holder.0))
                .or_else(|| {
                    let scripts = self.scripts?;
                    scripts.aliases.get(&(giver.quest, giver.alias)).copied()
                });
            match filled {
                Some(Some(holder)) if holder == reference.0 => return true,
                // Whoever was in the alias before can still have its items.
                Some(_) if !matches!(gift, Gift::Item(_)) => return false,
                _ => {}
            }
            match giver.holder {
                Holder::Reference(holder) => holder == reference.0,
                Holder::Actor(actor) => self.authored_base(reference) == Some(actor),
                Holder::Matching | Holder::Anyone => true,
            }
        })
    }

    /// The items that an entry of an inventory can turn into: itself, or what its leveled list
    /// names.
    fn possible_items(&self, entry: u32) -> Option<Rc<HashSet<u32>>> {
        if let Some(known) = self.cache.leveled_items.borrow().get(&entry) {
            return Some(known.clone());
        }
        let mut items = HashSet::new();
        let mut seen = HashSet::new();
        let mut open = vec![entry];
        while let Some(record) = open.pop() {
            if !seen.insert(record) {
                continue;
            }
            // Without its record nobody knows whether the entry is a list.
            if self.record_type(record)? != "LVLI" {
                items.insert(record);
                continue;
            }
            for item in self.fields(record, "LVLI")?.all(b"LVLO") {
                // The level, two unused bytes, the item and its count.
                let id = item.get(4..8)?.try_into().ok()?; // silent-ok: a damaged list leaves the inventory unknown.
                open.push(u32::from_le_bytes(id));
            }
        }
        let items = Rc::new(items);
        self.cache
            .leveled_items
            .borrow_mut()
            .insert(entry, items.clone());
        Some(items)
    }

    /// Distinct items that could contribute to an inventory keyword count. The existing
    /// item counter handles multiplicity and unresolved sources for each matching record.
    fn inventory_candidates(&self, reference: FormId) -> Option<HashSet<u32>> {
        let base = self.authored_base(reference)?;
        let actor = self.record_type(base)? == "NPC_";
        let owner = if actor {
            self.actor_part(base, USE_INVENTORY)?
        } else {
            self.fields(base, "CONT")?
        };
        let mut entries = Vec::new();
        for entry in owner.all(b"CNTO") {
            let [a, b, c, d, ..] = *entry.as_array::<8>()?;
            entries.push(u32::from_le_bytes([a, b, c, d]));
        }
        if let Some(outfit) = owner.find(b"DOFT") {
            let outfit = self.fields(linked(outfit)?, "OTFT")?;
            for entry in outfit.all(b"INAM") {
                for word in entry.as_chunks::<4>().0 {
                    entries.push(linked(word)?);
                }
                if !entry.len().is_multiple_of(4) {
                    return None;
                }
            }
        }
        if actor
            && self.is_dead(reference) != Some(false)
            && let Some(death) = self.actor_part(base, USE_TRAITS)?.find(b"INAM")
        {
            entries.push(linked(death)?);
        }
        if let Some(state) = self.scripts {
            for &(holder, item) in state.items.keys() {
                if holder == reference.0 {
                    entries.push(item);
                }
            }
        }
        let givers = self.givers()?;
        for gift in givers.keys() {
            if let Gift::Item(item) = gift
                && self.may_be_given(reference, *gift)
            {
                entries.push(*item);
            }
        }
        let mut candidates = HashSet::new();
        for entry in entries {
            let possible = self.possible_items(entry)?;
            if possible.is_empty() {
                return None;
            }
            candidates.extend(possible.iter().copied());
        }
        Some(candidates)
    }

    fn inventory_keyword_count(&self, holder: FormId, keyword: FormId) -> Option<u32> {
        if !self.is_record(keyword.0, "KYWD")? {
            return None;
        }
        let mut total = 0_u32;
        for id in self.inventory_candidates(holder)? {
            let kind = self.record_type(id)?;
            let fields = self.fields(id, &kind)?;
            if fields
                .all(b"KWDA")
                .any(|data| !data.len().is_multiple_of(4))
            {
                return None;
            }
            let matches = if kind == "ARMO" {
                self.is_armor_with_keyword(id, keyword)?
            } else {
                self.form_has_keyword(id, keyword.0)?
            };
            if matches {
                let count = self.item_count(holder, FormId(id))?;
                total = total.checked_add(count.carried)?.checked_add(count.worn)?;
            }
        }
        Some(total)
    }

    fn slot_spell(&self, actor: FormId, source: i32) -> Option<&EquippedSpell> {
        self.scenario
            .as_ref()
            .and_then(|s| s.inputs.spell(actor, source))
            .or_else(|| self.providers?.inputs.spell(actor, source))
    }

    /// Read from the pack and script deltas only when no explicit provider owns the call.
    fn inventory_query(&self, query: RuntimeQuery<'_>) -> Result<f32, UnknownReason> {
        if !matches!(query.function, 465 | 497) {
            return Err(UnknownReason::Function);
        }
        if query.uses_aliases || query.uses_package_data {
            return Err(UnknownReason::Unsettled(
                "how the inventory argument is bound",
            ));
        }
        let subject = query.scope.subject.ok_or(UnknownReason::NoSubject)?;
        let parameter = &query.parameters[0];
        // Creation Kit wiki, GetKeywordItemCount (10963).
        if query.function == 465 {
            let keyword = parameter.form.ok_or(UnknownReason::ParameterMissing(0))?;
            return self
                .inventory_keyword_count(subject, keyword)
                .map(|count| single(f64::from(count)))
                .ok_or(UnknownReason::Fact("the inventory keyword count"));
        }
        // CanPayCrimeGold (8214) compares the actor's carried gold and the total owed.
        let faction = match (parameter.raw, parameter.form) {
            (_, Some(id)) if self.is_record(id.0, "FACT") == Some(true) => Some(id),
            (Some(0), None) => None,
            _ => return Err(UnknownReason::ParameterMissing(0)),
        };
        let owed = self
            .crime_gold(subject, faction, Crimes::All)
            .ok_or(UnknownReason::Fact("the crime gold"))?;
        let gold = self
            .item_count(subject, FormId(0xF))
            .ok_or(UnknownReason::Fact("the gold"))?;
        Ok(f32::from(u8::from(gold.carried >= owed)))
    }

    /// How many items of a kind a reference has before a script gives it some. `None` when a
    /// leveled list, an outfit or a quest can add one.
    pub(crate) fn start_items(&self, reference: FormId, item: FormId) -> Option<u32> {
        if self.is_authored()
            && let Some(&cached) = self.cache.start_items.borrow().get(&(reference.0, item.0))
        {
            return cached;
        }
        let result = self.compute_start_items(reference, item);
        if self.is_authored() {
            self.cache
                .start_items
                .borrow_mut()
                .insert((reference.0, item.0), result);
        }
        result
    }

    fn compute_start_items(&self, reference: FormId, item: FormId) -> Option<u32> {
        let kind = self.record_type(item.0)?;
        if !WEARABLE.contains(&kind.as_str()) && !OTHER_ITEMS.contains(&kind.as_str()) {
            return None;
        }
        let base = self.authored_base(reference)?;
        let owner = match self.record_type(base)?.as_str() {
            "CONT" => self.fields(base, "CONT")?,
            "NPC_" => self.actor_part(base, USE_INVENTORY)?,
            _ => return None,
        };
        let mut total = 0_u32;
        for entry in owner.all(b"CNTO") {
            let entry: &[u8; 8] = entry.try_into().ok()?; // silent-ok: a damaged entry leaves the inventory unknown.
            let [a, b, c, d, count @ ..] = *entry;
            let id = u32::from_le_bytes([a, b, c, d]);
            if id == item.0 {
                total = total.checked_add(u32::from_le_bytes(count))?;
            } else if self.possible_items(id)?.contains(&item.0) {
                return None;
            }
        }
        let mut more = Vec::new();
        if let Some(outfit) = owner.link(b"DOFT") {
            more.extend(self.fields(outfit, "OTFT")?.links(b"INAM"));
        }
        // An actor gets its death item when it dies.
        if self.record_type(base)? == "NPC_" && self.is_dead(reference) != Some(false) {
            more.extend(self.actor_part(base, USE_TRAITS)?.link(b"INAM"));
        }
        for entry in more {
            if self.possible_items(entry)?.contains(&item.0) {
                return None;
            }
        }
        (!self.may_be_given(reference, Gift::Item(item.0))).then_some(total)
    }

    /// Whether a reference starts disabled. `None` with an enable parent, because the state depends
    /// on that one then, and the chain is not followed here.
    fn authored_disabled(&self, reference: u32) -> Option<bool> {
        let inputs = self.read(self.enable_inputs(reference))?;
        let mut states = self.cache.enable_states.borrow_mut();
        let state = states.resolve(reference, inputs, |parent| self.enable_inputs(parent));
        // A chain with a missing parent or a loop has no state.
        self.read(state.map(Result::ok)).map(|enabled| !enabled)
    }

    fn enable_inputs(&self, reference: u32) -> rusqlite::Result<Option<InitialEnableInputs>> {
        self.connection
            .prepare_cached(
                "SELECT header_flags, enable_parent_id, enable_parent_flags
                 FROM \"references\" WHERE id = ?1",
            )?
            .query_row([reference], |row| {
                let parent_id = row.get::<_, Option<u32>>(1)?.filter(|parent| *parent != 0);
                Ok(InitialEnableInputs {
                    header_flags: row.get(0)?,
                    parent_id,
                    // Only a reference with a parent has these flags.
                    parent_flags: match parent_id {
                        Some(_) => row.get(2)?,
                        None => 0,
                    },
                })
            })
            .optional()
    }

    /// Whether a script enabled or disabled a parent that decides the state of a reference.
    fn parent_was_changed(&self, reference: u32) -> bool {
        let states = self.cache.enable_states.borrow();
        // silent-ok: a reference without a known state has no answer anyway.
        let chain = states.decision_inputs(reference).unwrap_or_default();
        let changed = |id: &u32| {
            self.scripts.is_some_and(|scripts| {
                scripts.disabled.contains(id) || scripts.enabled.contains(id)
            })
        };
        chain.iter().any(|input| match input {
            EnableDecisionInput::Reference { form_id, .. } => changed(form_id),
            EnableDecisionInput::Player => changed(&PLAYER_REFERENCE),
            EnableDecisionInput::MissingParent(_) | EnableDecisionInput::Cycle(_) => false,
        })
    }

    /// The references of a type that a location lists.
    fn location_references(&self, location: u32, kind: u32) -> Option<Vec<u32>> {
        let fields = self.fields(location, "LCTN")?;
        // A plugin can take entries out of the list of its master.
        if fields.find(b"RCSR").is_some() {
            return None;
        }
        let mut references = Vec::new();
        for list in fields.all(b"LCSR").chain(fields.all(b"ACSR")) {
            // The type, the reference and its place.
            let (entries, []) = list.as_chunks::<16>() else {
                return None;
            };
            for [a, b, c, d, e, f, g, h, ..] in entries {
                if u32::from_le_bytes([*a, *b, *c, *d]) == kind {
                    references.push(u32::from_le_bytes([*e, *f, *g, *h]));
                }
            }
        }
        Some(references)
    }

    /// The spells of an actor and its race. It can name shouts and leveled lists as well.
    fn known_spells(&self, reference: FormId) -> Option<Vec<u32>> {
        let actor = self.actor_part(self.authored_base(reference)?, USE_SPELLS_AND_PERKS)?;
        let race = self.fields(self.race(reference)??.0, "RACE")?;
        let spells = actor.all(b"SPLO").chain(race.all(b"SPLO"));
        Some(spells.filter_map(linked).collect())
    }

    /// The abilities that the perks of an actor give.
    fn perk_abilities(&self, reference: FormId) -> Option<Vec<u32>> {
        let actor = self.actor_part(self.authored_base(reference)?, USE_SPELLS_AND_PERKS)?;
        let mut abilities = Vec::new();
        for entry in actor.all(b"PRKR") {
            let perk = u32::from_le_bytes(*entry.first_chunk::<4>()?);
            let mut gives_ability = false;
            for field in self.fields(perk, "PERK")?.0.iter() {
                match &field.tag {
                    // 0 for a quest, 1 for an ability, 2 for an entry point.
                    b"PRKE" => gives_ability = field.data.first() == Some(&1),
                    b"DATA" if gives_ability => abilities.extend(linked(&field.data)),
                    _ => {}
                }
            }
        }
        Some(abilities)
    }

    /// The magic effects of a spell when it is an ability, each with whether it has conditions. An
    /// ability always works on its owner, but an effect with conditions only while they pass.
    fn ability_effects(&self, spell: u32) -> Option<Vec<(u32, bool)>> {
        match self.record_type(spell)?.as_str() {
            "SPEL" => {}
            "LVSP" => return None,
            _ => return Some(Vec::new()),
        }
        let fields = self.fields(spell, "SPEL")?;
        let kind = fields
            .find(b"SPIT")?
            .get(SPELL_TYPE..)?
            .first_chunk::<4>()?;
        if u32::from_le_bytes(*kind) != ABILITY {
            return Some(Vec::new());
        }
        // The conditions follow the effect that they belong to. One that was lost can belong to any.
        let lost = self.lost_conditions(spell, "SPEL")?;
        let mut effects = Vec::new();
        for field in fields.0.iter() {
            match &field.tag {
                b"EFID" => effects.push((linked(&field.data), lost)),
                b"CTDA" => {
                    if let Some((_, conditional)) = effects.last_mut() {
                        *conditional = true;
                    }
                }
                _ => {}
            }
        }
        let named = |(effect, conditional)| Some((effect?, conditional));
        Some(effects.into_iter().filter_map(named).collect())
    }

    /// Whether an ability with an effect of this kind is on an actor. `None` when a quest or a
    /// leveled list may have given it one. An effect with conditions is there also while they fail,
    /// so `conditional` tells what a match with one means: `None` when the question is whether it
    /// works.
    fn has_effect(
        &self,
        reference: FormId,
        conditional: Option<bool>,
        wanted: impl Fn(u32) -> Option<bool>,
    ) -> Option<bool> {
        let mut known = self.known_spells(reference)?;
        known.extend(self.perk_abilities(reference)?);
        let gives = |spell: u32| {
            let mut open = false;
            for (effect, has_conditions) in self.ability_effects(spell)? {
                match wanted(effect) {
                    Some(true) if !has_conditions || conditional == Some(true) => {
                        return Some(true);
                    }
                    Some(false) => {}
                    Some(true) | None => open = true,
                }
            }
            (!open).then_some(false)
        };
        let mut open = false;
        for spell in known {
            match gives(spell) {
                Some(true) => return Some(true),
                Some(false) => {}
                None => open = true,
            }
        }
        match self.givers() {
            Some(givers) => {
                open |= givers.keys().any(|gift| match gift {
                    Gift::Spell(spell) => {
                        gives(*spell) != Some(false) && self.may_be_given(reference, *gift)
                    }
                    Gift::Faction(_)
                    | Gift::Keyword(_)
                    | Gift::Item(_)
                    | Gift::Essential
                    | Gift::Protected => false,
                });
            }
            None => open = true,
        }
        (!open).then_some(false)
    }

    /// Whether a piece of armor has a keyword, itself or in the record that it is made from.
    fn is_armor_with_keyword(&self, item: u32, keyword: FormId) -> Option<bool> {
        if self.record_type(item)? != "ARMO" {
            return Some(false);
        }
        let armor = self.fields(item, "ARMO")?;
        let has = |fields: &Fields| fields.links(b"KWDA").contains(&keyword.0);
        if has(&armor) {
            return Some(true);
        }
        match armor.link(b"TNAM") {
            Some(template) => Some(has(&self.fields(template, "ARMO")?)),
            None => Some(false),
        }
    }

    /// Everything that an actor may have on: what it carries, its outfit and its skin.
    fn possible_clothes(&self, reference: FormId) -> Option<HashSet<u32>> {
        let owner = self.actor_part(self.authored_base(reference)?, USE_INVENTORY)?;
        let mut entries: Vec<u32> = owner
            .all(b"CNTO")
            .filter_map(|entry| (entry.len() == 8).then(|| linked(&entry[..4])).flatten())
            .collect();
        if let Some(outfit) = owner.link(b"DOFT") {
            entries.extend(self.fields(outfit, "OTFT")?.links(b"INAM"));
        }
        let mut clothes = HashSet::new();
        for entry in entries {
            clothes.extend(self.possible_items(entry)?.iter());
        }
        let traits = self.traits(reference)?;
        clothes.extend(traits.link(b"WNAM"));
        clothes.extend(self.fields(traits.link(b"RNAM")?, "RACE")?.link(b"WNAM"));
        if let Some(scripts) = self.scripts {
            let added = scripts
                .items
                .keys()
                .filter(|(owner, _)| *owner == reference.0);
            clothes.extend(added.map(|(_, item)| *item));
        }
        let givers = self.givers()?;
        for gift in givers.keys() {
            if let Gift::Item(item) = gift
                && self.may_be_given(reference, *gift)
            {
                clothes.insert(*item);
            }
        }
        Some(clothes)
    }

    fn race_flags(&self, reference: FormId) -> Option<u32> {
        let race = self.fields(self.race(reference)??.0, "RACE")?;
        let flags = race.find(b"DATA")?.get(RACE_FLAGS..)?.first_chunk::<4>()?;
        Some(u32::from_le_bytes(*flags))
    }

    /// Lock level, open by default, map marker and its flags of a placed reference. Only references
    /// with something of the kind have a row.
    fn details(&self, reference: FormId) -> Option<Details> {
        self.authored_base(reference)?;
        let row = self
            .connection
            .prepare_cached(
                "SELECT lock_level IS NOT NULL, open_by_default, map_marker, map_marker_flags
                 FROM reference_details WHERE reference_id = ?1",
            )
            .and_then(|mut statement| {
                statement
                    .query_row([reference.0], |row| {
                        Ok(Details {
                            locked: row.get(0)?,
                            open: row.get(1)?,
                            is_marker: row.get(2)?,
                            marker: row.get(3)?,
                        })
                    })
                    .optional()
            });
        // silent-ok: a reference without a row has none of the details.
        self.read(row.map(|details| Some(details.unwrap_or_default())))
    }

    /// Whether a magic effect changes an actor value.
    fn changes_value(&self, effect: u32, value: i32) -> Option<bool> {
        let fields = self.fields(effect, "MGEF")?;
        let data = fields.find(b"DATA")?;
        for offset in EFFECT_VALUES {
            let changed = data.get(offset..)?.first_chunk::<4>()?;
            if i32::from_le_bytes(*changed) == value {
                return Some(true);
            }
        }
        Some(false)
    }

    /// The state of a quest now. A quest that no script changed is as a new game starts it. `None`
    /// when the engine cannot tell whether the quest starts then.
    fn quest_state(&self, quest: FormId) -> Option<QuestState> {
        if let Some(state) = self
            .scripts
            .and_then(|scripts| scripts.quests.get(&quest.0))
        {
            return Some(state.clone());
        }
        self.quest_start(quest.0)?.new_game()
    }

    /// The base of an actor value in a new game.
    fn authored_actor_value(&self, reference: FormId, value: i32) -> Option<f32> {
        let part = |flag| self.actor_part(self.authored_base(reference)?, flag);
        let slot = usize::try_from(value).ok()?; // silent-ok: no actor value has a negative number.
        match value {
            // Aggression, confidence, energy, morality, mood and assistance.
            0..=5 => Some(f32::from(*part(USE_AI_DATA)?.find(b"AIDT")?.get(slot)?)),
            // The record of the player has the skills of its race at level 1. The class of any other
            // actor has a say in them.
            6..=23 if reference.0 == PLAYER_REFERENCE => {
                Some(f32::from(*part(USE_STATS)?.find(b"DNAM")?.get(slot - 6)?))
            }
            // Variable01 to Variable10 and WaitingForPlayer.
            // retail-default: Creation Kit wiki, Actor Value (revision 23158): the implicit base is
            // "usually 0". That it is 0 for these is unverified.
            68..=77 | 95 => self.is_actor(reference)?.then_some(0.0),
            _ => None,
        }
    }

    /// What the start of a new game put into an alias.
    fn new_game_fill(&self, quest: FormId, alias: i32) -> Option<Fill> {
        let alias = u16::try_from(alias).ok()?; // silent-ok: no alias has such a number.
        let start = self.quest_start(quest.0)?;
        let fill = start.alias(alias)?;
        let initial = start.new_game()?.running;
        if let Some(&running) = self.scenario.as_ref().and_then(|s| s.running.get(&quest))
            && running != initial
        {
            // A start or stop since initialization invalidates the initial binding.
            // Explicit observations and script fills have already been checked.
            return None;
        }
        if initial {
            return Some(fill);
        }
        // The aliases of a quest that never ran are empty. A script that started it filled them in a
        // way that is not recorded for every alias.
        let started = self
            .scripts
            .is_some_and(|scripts| scripts.quests.contains_key(&quest.0));
        (!started).then_some(Fill::Empty)
    }

    /// Whether something is in an alias, also when it is not known what. `None` when that is open.
    pub(crate) fn alias_is_filled(&self, quest: FormId, alias: i32) -> Option<bool> {
        if let Some(reference) = self.alias_reference(quest, alias) {
            return Some(reference.is_some());
        }
        matches!(
            self.new_game_fill(quest, alias)?,
            Fill::Created | Fill::OneOfSeveral
        )
        .then_some(true)
    }

    /// Whether a form has a keyword. A placed reference also has the ones of its base record.
    pub fn form_has_keyword(&self, form: u32, keyword: u32) -> Option<bool> {
        // The pack has no record for the reference of the player.
        if form == PLAYER_REFERENCE {
            return self.has_keyword(FormId(form), FormId(keyword));
        }
        let kind = self.record_type(form)?;
        if kind == "ACHR" || kind == "REFR" {
            return self.has_keyword(FormId(form), FormId(keyword));
        }
        Some(self.fields(form, &kind)?.links(b"KWDA").contains(&keyword))
    }

    /// Whether an actor record has the flag for a unique actor.
    pub fn is_unique_record(&self, actor: u32) -> Option<bool> {
        let record = self.fields(actor, "NPC_")?;
        let flags = record.find(b"ACBS")?.first_chunk::<4>()?;
        Some(u32::from_le_bytes(*flags) & ACBS_UNIQUE != 0)
    }

    /// How a faction reacts to another one: 0 neutral, 1 enemy, 2 ally, 3 friend.
    pub fn faction_reaction(&self, faction: u32, other: u32) -> Option<u8> {
        let fields = self.fields(faction, "FACT")?;
        let id = other.to_le_bytes();
        let relation = fields.all(b"XNAM").find(|data| data.starts_with(&id));
        match relation {
            Some(data) => data.get(8).copied(),
            None => Some(0),
        }
    }

    /// The lines of a topic in their order. The pack does not change, so they are read once.
    pub fn topic_lines(&self, topic: u32) -> Result<Rc<Vec<TopicLine>>, String> {
        if let Some(known) = self.cache.topics.borrow().get(&topic) {
            return Ok(Rc::clone(known));
        }
        let lines = Rc::new(load_topic(self.connection, topic)?);
        let mut topics = self.cache.topics.borrow_mut();
        topics.insert(topic, Rc::clone(&lines));
        Ok(lines)
    }

    /// Whether a reference certainly failed the match conditions of an alias when the game started.
    fn never_matched(&self, quest: FormId, alias: u16, reference: FormId) -> bool {
        let started_later = self
            .scripts
            .is_some_and(|scripts| scripts.quests.contains_key(&quest.0));
        // The conditions of one alias can ask about another one, and so on in a circle.
        if self.is_start || started_later {
            return false;
        }
        let Some(items) = self.match_conditions(quest.0, alias) else {
            return false;
        };
        // What scripts and time changed came after the start.
        let mut facts = EngineFacts::new(self.connection, None, None);
        facts.cache = Rc::clone(&self.cache);
        facts.is_start = true;
        let scope = Scope {
            quest: Some(quest),
            subject: Some(reference),
            target: None,
            package: None,
        };
        let verdict = evaluate(&items, scope, &Functions(&facts)).verdict;
        self.faults.borrow_mut().extend(facts.take_faults());
        verdict == Verdict::False
    }

    /// The match conditions of an alias. `None` when it has none that can be read.
    fn match_conditions(&self, quest: u32, alias: u16) -> MatchConditions {
        let known = self.cache.matches.borrow().get(&(quest, alias)).cloned();
        known.unwrap_or_else(|| {
            let items = self.read_match_conditions(quest, alias).map(Rc::new);
            let mut matches = self.cache.matches.borrow_mut();
            matches.insert((quest, alias), items.clone());
            items
        })
    }

    fn read_match_conditions(&self, quest: u32, alias: u16) -> Option<Vec<ConditionItem>> {
        let before = matches_follow(&self.fields(quest, "QUST")?.0, alias)?;
        let lists = load_lists(self.connection, quest);
        let lists = lists.map_err(|error| self.faults.borrow_mut().push(error));
        let mut lists = lists.ok()?.into_iter(); // silent-ok: the error is kept with the faults.
        lists
            .find(|list| list.after.as_ref() == Some(&before))?
            .items
    }

    /// The scripts of a record.
    fn script_names(&self, record: u32) -> Option<Vec<String>> {
        let names = self
            .connection
            .prepare_cached("SELECT script_name FROM scripts WHERE form_id = ?1")
            .and_then(|mut statement| {
                statement
                    .query_map([record], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            });
        self.read(names.map(Some))
    }

    /// The value of a script variable before any script ran. A later owner of the script, such as the
    /// reference after its base record, changes the properties of an earlier one.
    fn authored_variable(&self, owners: &[u32], name: &str) -> Option<f32> {
        // A script that ran can have changed the variable.
        let ran = |scripts: &WorldState| owners.iter().any(|owner| scripts.has_attached(*owner));
        if let Some(scripts) = self.scripts.filter(|scripts| ran(scripts)) {
            return owners
                .iter()
                .find_map(|owner| scripts.variable(*owner, name));
        }
        // Records spell the name of one script in different ways.
        let mut scripts = BTreeMap::<String, Vec<(u32, String)>>::new();
        for owner in owners {
            for script in self.script_names(*owner)? {
                let owners = scripts.entry(script.to_ascii_lowercase()).or_default();
                owners.push((*owner, script));
            }
        }
        let mut answer = None;
        for (script, owners) in scripts {
            let declared = match self.script_defaults {
                Some(defaults) => defaults.variable(&script, name).unwrap_or_else(|error| {
                    let fault = format!("script {script} cannot be read: {error}");
                    self.faults.borrow_mut().push(fault);
                    ScriptVariable::NoScript
                }),
                None => ScriptVariable::NoScript,
            };
            if declared == ScriptVariable::Undeclared {
                continue;
            }
            // A property named `Name` keeps its value in the variable `::Name_var`.
            let mut property = None;
            for (owner, script) in owners.iter().rev() {
                for candidate in authored_properties(self.connection, *owner, script) {
                    if let PropertyStatus::Unreadable(reason) = &candidate.status {
                        self.faults.borrow_mut().push(format!(
                            "script {script} property {}: {reason}",
                            candidate.name
                        ));
                        return None;
                    }
                    if property.is_none()
                        && format!("::{}_var", candidate.name).eq_ignore_ascii_case(name)
                        && !matches!(candidate.status, PropertyStatus::Removed { .. })
                    {
                        property = Some(candidate);
                    }
                }
            }
            let value = match (property, declared) {
                (Some(property), _) => match (property.status, property.value) {
                    (PropertyStatus::Edited, PropertyValue::Int(value)) => value as f32,
                    (PropertyStatus::Edited, PropertyValue::Float(value)) => value as f32,
                    (PropertyStatus::Edited, PropertyValue::Bool(value)) => {
                        f32::from(u8::from(value))
                    }
                    _ => return None,
                },
                (None, ScriptVariable::Value(value)) => value,
                (None, _) => continue,
            };
            // Which script the condition means is not certain when two of them have the variable.
            if answer.replace(value).is_some() {
                return None;
            }
        }
        answer
    }

    /// The number and the value of a package input. What the package leaves out comes from its
    /// template.
    fn package_input(&self, package: FormId, input: i32) -> Option<PackageInput> {
        let input = u8::try_from(input).ok()?; // silent-ok: no input has such a number.
        let mut seen = HashSet::new();
        let mut current = package.0;
        while seen.insert(current) {
            let fields = self.fields(current, "PACK")?;
            if let Some(found) = package_inputs(&fields)?.remove(&input) {
                return Some(found);
            }
            // The number of inputs, the template and a version.
            let template = fields.find(b"PKCU")?.get(4..8)?;
            current = linked(template)?;
        }
        None
    }

    /// The exterior cell at a place of a worldspace. A `stored` cell wins over others there. The
    /// persistent cell of the worldspace claims the place 0, 0 as well, but it is the last choice.
    fn exterior_cell(&self, world: u32, (x, y): (f64, f64), stored: Option<u32>) -> Option<u32> {
        let row = self
            .connection
            .prepare_cached(
                "SELECT id FROM cells WHERE worldspace_id = ?1 AND grid_x = ?2 AND grid_y = ?3
                 ORDER BY flags & 1024, id = ?4 DESC, id LIMIT 1",
            )
            .and_then(|mut statement| {
                let (grid_x, grid_y) = ((x / CELL_SIDE).floor(), (y / CELL_SIDE).floor());
                statement
                    .query_row(params![world, grid_x, grid_y, stored], |row| row.get(0))
                    .optional()
            });
        self.read(row)
    }

    /// The authored value of a global.
    fn authored_global(&self, global: u32) -> Option<f32> {
        let value = self.fields(global, "GLOB")?;
        let bytes = value.find(b"FLTV")?.try_into().ok()?; // silent-ok: a value of another size cannot be read.
        Some(f32::from_le_bytes(bytes))
    }

    fn location_matches(&self, mut current: Option<u32>, location: FormId) -> Option<bool> {
        let mut seen = HashSet::new();
        while let Some(id) = current {
            if id == location.0 {
                return Some(true);
            }
            if !seen.insert(id) {
                return None;
            }
            current = self.fields(id, "LCTN")?.link(b"PNAM");
        }
        Some(false)
    }

    /// The location of the place where a reference is. `Some(None)` when that place has none.
    fn current_location(&self, reference: FormId) -> Option<Option<u32>> {
        if let Some(value) = self.binding(|c| c.current_locations.get(&reference).copied()) {
            return Some(value.map(|location| location.0));
        }
        self.cell_location(reference)
    }

    fn cell_location(&self, reference: FormId) -> Option<Option<u32>> {
        let cell = self.cell(reference)?;
        let of_cell = self
            .connection
            .prepare_cached("SELECT location_id FROM cell_environment WHERE cell_id = ?1")
            .and_then(|mut statement| {
                statement
                    .query_row([cell.0], |row| row.get::<_, Option<u32>>(0))
                    .optional()
            });
        let of_cell = match of_cell {
            Ok(row) => row.flatten(),
            Err(error) => {
                self.faults.borrow_mut().push(error.to_string());
                return None;
            }
        };
        if of_cell.is_some() {
            return Some(of_cell);
        }
        // An exterior cell without its own location belongs to the one of its worldspace.
        let world = self.worldspace(reference)?;
        match world {
            Some(world) => Some(self.fields(world.0, "WRLD")?.link(b"XLCN")),
            None => Some(None),
        }
    }
}

/// The number of an actor value by its name in scripts (Creation Kit wiki, Actor Value, revision
/// 23158). `None` for the ones that nothing in the engine asks for. The numbers are the ones that
/// conditions use; see `docs/specs/engine/conditions.md`.
pub fn actor_value_number(name: &str) -> Option<i32> {
    const FIRST: [&str; 27] = [
        "aggression",
        "confidence",
        "energy",
        "morality",
        "mood",
        "assistance",
        "onehanded",
        "twohanded",
        "marksman",
        "block",
        "smithing",
        "heavyarmor",
        "lightarmor",
        "pickpocket",
        "lockpicking",
        "sneak",
        "alchemy",
        "speechcraft",
        "alteration",
        "conjuration",
        "destruction",
        "illusion",
        "restoration",
        "enchanting",
        "health",
        "magicka",
        "stamina",
    ];
    let name = name.to_ascii_lowercase();
    if name == "waitingforplayer" {
        return Some(95);
    }
    if let Some(number) = name.strip_prefix("variable") {
        // silent-ok: another name that starts like this has no number here.
        let number = number.parse::<i32>().ok()?;
        return (1..=10).contains(&number).then(|| 67 + number);
    }
    let position = FIRST.iter().position(|known| *known == name)?;
    i32::try_from(position).ok() // silent-ok: the list is short.
}

/// Whether a global variable belongs to the clock of the game.
pub fn is_clock(global: u32) -> bool {
    global == GAME_HOUR || global == GAME_DAYS_PASSED || CALENDAR.contains(&global)
}

/// The number in the precision that conditions compare with.
pub fn single(number: f64) -> f32 {
    number as f32
}

impl EngineFacts<'_> {
    // A scenario supplies individual bindings. An explicitly empty binding masks a live
    // one, but a measurement for a different key must not hide an entire resource.
    fn binding<T>(&self, read: impl Fn(&ActivityContext) -> Option<T>) -> Option<T> {
        self.scenario
            .as_ref()
            .and_then(|s| s.inputs.activity())
            .and_then(&read)
            .or_else(|| read(self.providers?.inputs.activity()?))
    }

    fn observed_package_reference(&self, scope: Scope, input: i32) -> Option<Option<FormId>> {
        let package = scope.package?;
        let Ok(index) = u32::try_from(input) else {
            return None;
        };
        self.binding(|context| {
            scope
                .subject
                .and_then(|actor| context.actor_package_refs.get(&(actor, package, index)))
                .or_else(|| context.package_refs.get(&(package, index)))
                .copied()
        })
    }

    /// Whether the answers come from the records alone, and can be kept for other questions.
    fn is_authored(&self) -> bool {
        self.scripts.is_none() && self.scenario.is_none() && self.providers.is_none()
    }

    fn opponent(&self, actor: FormId) -> Option<Option<FormId>> {
        let read = |targets: &HashMap<FormId, FormId>, absent: &HashSet<FormId>| {
            if absent.contains(&actor) {
                Some(None)
            } else {
                targets.get(&actor).copied().map(Some)
            }
        };
        self.scenario
            .as_ref()
            .and_then(|s| read(&s.opponents, &s.no_opponent))
            .or_else(|| self.binding(|c| read(&c.opponents, &c.no_opponent)))
    }

    // Both run-on and GetEventData must see the same typed member. An unscoped
    // reference belongs only to the current event, never a retained quest event.
    fn story_member(&self, owner: Option<FormId>, index: i32) -> Option<StoryMember> {
        let typed = |c: &ActivityContext| {
            // Only the legacy run-on map has signed keys.
            let Ok(member) = u16::try_from(index) else {
                return None;
            };
            c.story.get(&(owner, member)).copied()
        };
        let current = |events: &HashMap<i32, FormId>| {
            if owner.is_some() {
                return None;
            }
            events.get(&index).copied().map(StoryMember::Reference)
        };
        if let Some(s) = &self.scenario
            && let Some(value) = s
                .inputs
                .activity()
                .and_then(typed)
                .or_else(|| current(&s.events))
        {
            return Some(value);
        }
        self.binding(|c| typed(c).or_else(|| current(&c.events)))
    }
}

impl GameState for EngineFacts<'_> {
    fn runtime_function(&self, query: RuntimeQuery<'_>) -> Result<f32, UnknownReason> {
        if let Some(scenario) = &self.scenario
            && !self.providers.is_some_and(|p| p.registered(query.function))
        {
            match scenario.answer(self, query) {
                Err(UnknownReason::Function) => {}
                answer => return answer,
            }
        }
        if let Some(answer) = self.providers.and_then(|providers| providers.answer(query)) {
            return answer;
        }
        match query.function {
            261 => self.parent_query(query),
            465 | 497 => self.inventory_query(query),
            447 | 571 | 572 | 645 | 675 => RuntimeInputs::default().answer(query),
            _ => self.activity_answer(query),
        }
    }

    fn loaded_3d(&self, reference: FormId) -> Option<bool> {
        if let Some(&loaded) = self
            .scenario
            .as_ref()
            .and_then(|s| s.loaded_models.get(&reference))
        {
            return Some(loaded);
        }
        let loaded = self.view?.loaded.as_ref()?;
        // Player bodies are separate from streamed reference models.
        if reference.0 == PLAYER_REFERENCE {
            return None;
        }
        if loaded.contains(&reference.0) {
            return Some(true);
        }
        self.authored_base(reference).map(|_| false)
    }

    fn first_person(&self) -> Option<bool> {
        self.scenario
            .as_ref()
            .and_then(|state| state.first_person)
            .or_else(|| self.view?.first_person)
    }

    fn base_record(&self, reference: FormId) -> Option<FormId> {
        if let Some(base) = self.binding(|c| c.resolved_bases.get(&reference).copied()) {
            return Some(base);
        }
        let base = self.authored_base(reference)?;
        // The function asks for the actor that the leveled list picked, and none was picked yet.
        (!self.is_leveled(base)?).then_some(FormId(base))
    }

    fn voice_type(&self, reference: FormId) -> Option<Option<FormId>> {
        Some(self.traits(reference)?.link(b"VTCK").map(FormId))
    }

    fn has_keyword(&self, reference: FormId, keyword: FormId) -> Option<bool> {
        let base = self.authored_base(reference)?;
        let kind = self.record_type(base)?;
        if kind != "NPC_" {
            let fields = self.fields(base, &kind)?;
            if fields.links(b"KWDA").contains(&keyword.0) {
                return Some(true);
            }
            return (!self.may_be_given(reference, Gift::Keyword(keyword.0))).then_some(false);
        }
        let own = self.actor_part(base, USE_KEYWORDS)?;
        if own.links(b"KWDA").contains(&keyword.0) {
            return Some(true);
        }
        // The Race page of the wiki (revision 24677) calls them the keywords of all actors of the
        // race, and GetIsCreature (23364) uses this function for one that the records put on races.
        let race = self.traits(reference)?.link(b"RNAM")?;
        let of_race = self.fields(race, "RACE")?.links(b"KWDA");
        if of_race.contains(&keyword.0) {
            return Some(true);
        }
        (!self.may_be_given(reference, Gift::Keyword(keyword.0))).then_some(false)
    }

    fn form_list(&self, record: FormId) -> Option<Vec<FormId>> {
        if self.record_type(record.0)? != "FLST" {
            return Some(vec![record]);
        }
        let list = self.fields(record.0, "FLST")?;
        list.all(b"LNAM")
            .map(|data| {
                let id = data.try_into().ok()?; // silent-ok: a damaged entry leaves the list unknown.
                Some(FormId(u32::from_le_bytes(id)))
            })
            .collect()
    }

    fn quest_stage(&self, quest: FormId) -> Option<u16> {
        if let Some(&value) = self.scenario.as_ref().and_then(|s| s.stages.get(&quest)) {
            return Some(value);
        }
        // silent-ok: a stage outside the format is no answer.
        u16::try_from(self.quest_state(quest)?.highest_stage()).ok()
    }

    fn quest_stage_done(&self, quest: FormId, stage: i32) -> Option<bool> {
        if let Some(&value) = self
            .scenario
            .as_ref()
            .and_then(|s| s.stage_flags.get(&(quest, stage)))
        {
            return Some(value);
        }
        let state = self.quest_state(quest)?;
        Some(state.stages_done.contains(&i64::from(stage)))
    }

    fn is_quest_running(&self, quest: FormId) -> Option<bool> {
        if let Some(&value) = self.scenario.as_ref().and_then(|s| s.running.get(&quest)) {
            return Some(value);
        }
        Some(self.quest_state(quest)?.running)
    }

    fn is_quest_completed(&self, quest: FormId) -> Option<bool> {
        let changed = self
            .scripts
            .and_then(|scripts| scripts.quests.get(&quest.0));
        if changed.is_some_and(|state| state.completed) {
            return Some(true);
        }
        let start = self.quest_start(quest.0)?;
        let Some(state) = self.quest_state(quest) else {
            // Nothing but the start-up stages can have completed it.
            let completed = start.completed_by(start.start_up_stages())?;
            return (!completed).then_some(false);
        };
        if state.completed {
            return Some(true);
        }
        start.completed_by(&state.stages_done)
    }

    fn is_in_alias(&self, quest: FormId, alias: i32, reference: FormId) -> Option<bool> {
        if let Some(filled) = self.alias_reference(quest, alias) {
            return Some(filled == Some(reference));
        }
        // The quest can be in doubt, but not who it wants.
        let alias = u16::try_from(alias).ok()?; // silent-ok: no alias has such a number.
        let start = self.quest_start(quest.0)?;
        // Nobody is in an alias that the quest does not have.
        let could_be = match start.holder(alias).flatten() {
            None => false,
            Some(Holder::Reference(holder)) => holder == reference.0,
            Some(Holder::Actor(actor)) => self.authored_base(reference)? == actor,
            Some(Holder::Matching) => {
                !(start.starts_with_game() && self.never_matched(quest, alias, reference))
            }
            Some(Holder::Anyone) => true,
        };
        (!could_be).then_some(false)
    }

    fn alias_reference(&self, quest: FormId, alias: i32) -> Option<Option<FormId>> {
        if let Ok(index) = u16::try_from(alias)
            && let Some(value) = self.binding(|c| c.aliases.get(&(quest, index)).copied())
        {
            return Some(value);
        }
        let filled = self.scripts.and_then(|scripts| {
            let alias = u16::try_from(alias).ok()?; // silent-ok: no alias has such a number.
            scripts.aliases.get(&(quest.0, alias))
        });
        if let Some(reference) = filled {
            return Some(reference.map(FormId));
        }
        match self.new_game_fill(quest, alias)? {
            Fill::Empty => Some(None),
            Fill::Reference(reference) => Some(Some(FormId(reference))),
            _ => None,
        }
    }

    fn alias_location(&self, quest: FormId, alias: i32) -> Option<Option<FormId>> {
        if let Ok(index) = u16::try_from(alias)
            && let Some(value) = self.binding(|c| c.location_aliases.get(&(quest, index)).copied())
        {
            return Some(value);
        }
        let set = self.scripts.and_then(|scripts| {
            let alias = u16::try_from(alias).ok()?; // silent-ok: no alias has such a number.
            scripts.location_in_alias(quest.0, alias)
        });
        if let Some(location) = set {
            return Some(location.map(FormId));
        }
        match self.new_game_fill(quest, alias)? {
            Fill::Empty => Some(None),
            Fill::Location(location) => Some(Some(FormId(location))),
            _ => None,
        }
    }

    // A quest script that did not run yet still holds what it started with.
    fn quest_variable(&self, quest: FormId, name: &str) -> Option<f32> {
        self.authored_variable(&[quest.0], name)
    }

    // Nothing in the engine puts something into a hand or equips a spell or a shout yet. The
    // default outfit is worn, so clothes are only excluded for someone who has none of them.
    fn is_equipped(&self, reference: FormId, item: FormId) -> Option<bool> {
        if let Some(&value) = self
            .scenario
            .as_ref()
            .and_then(|s| s.equipped.get(&(reference, item)))
        {
            return Some(value);
        }
        if self.is_actor(reference)? && self.record_type(item.0)? == "ARMO" {
            let count = self.item_count(reference, item)?;
            return (count == ItemCount::default()).then_some(false);
        }
        Some(false)
    }

    fn equipped_item_type(&self, reference: FormId, source: i32) -> Option<u8> {
        if matches!(source, 0 | 1) && self.slot_spell(reference, source).is_some() {
            return Some(9);
        }
        self.is_actor(reference)?.then_some(0)
    }

    fn equipped_shout(&self, reference: FormId) -> Option<Option<FormId>> {
        self.is_actor(reference)?.then_some(None)
    }

    fn equipped_spell_has_keyword(
        &self,
        reference: FormId,
        source: i32,
        keyword: FormId,
    ) -> Option<bool> {
        if let Some(spell) = self.slot_spell(reference, source) {
            return Some(spell.keywords.as_ref()?.contains(&keyword));
        }
        self.is_actor(reference)?.then_some(false)
    }

    fn has_equipped_spell(&self, reference: FormId, source: i32) -> Option<bool> {
        if self.slot_spell(reference, source).is_some() {
            return Some(true);
        }
        self.is_actor(reference)?.then_some(false)
    }

    // It is open which clothes an actor wears, so only someone who has none of the kind is certain.
    fn worn_with_keyword(&self, reference: FormId, keyword: FormId) -> Option<u32> {
        if !self.is_actor(reference)? {
            return None;
        }
        for item in self.possible_clothes(reference)? {
            if self.is_armor_with_keyword(item, keyword)? {
                return None;
            }
        }
        Some(0)
    }

    fn is_cell_in_region(&self, reference: FormId, region: FormId) -> Option<bool> {
        let cell = self.cell(reference)?;
        let row = self
            .connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM cell_regions WHERE cell_id = ?1 AND region_id = ?2)",
            )
            .and_then(|mut statement| {
                statement.query_row([cell.0, region.0], |row| row.get::<_, bool>(0))
            });
        self.read(row.map(Some))
    }

    fn place(&self, reference: FormId) -> Option<[f32; 3]> {
        self.position(reference).map(|(_, place)| place)
    }

    fn is_actor(&self, reference: FormId) -> Option<bool> {
        Self::is_actor(self, reference)
    }

    fn is_unique(&self, reference: FormId) -> Option<bool> {
        let own = self.fields(self.authored_base(reference)?, "NPC_")?;
        let own = u32::from_le_bytes(*own.find(b"ACBS")?.first_chunk::<4>()?);
        // It is open which part of a template the flag belongs to.
        let of_template = self.actor_flags(reference, USE_BASE_DATA)?;
        ((own ^ of_template) & ACBS_UNIQUE == 0).then_some(own & ACBS_UNIQUE != 0)
    }

    // What else keeps a dragon on the ground is not known here.
    fn may_fly(&self, reference: FormId) -> Option<bool> {
        let can = self.is_actor(reference)? && self.race_flags(reference)? & RACE_FLIES != 0;
        (!can).then_some(false)
    }

    fn has_flight_heights(&self, reference: FormId) -> Option<bool> {
        let Some(world) = self.worldspace(reference)? else {
            return Some(false);
        };
        Some(self.fields(world.0, "WRLD")?.find(b"MHDT").is_some())
    }

    fn has_magic_effect_keyword(&self, reference: FormId, keyword: FormId) -> Option<bool> {
        if !self.is_actor(reference)? {
            return None;
        }
        // Creation Kit wiki, HasMagicEffectKeyword: an effect counts also while its conditions fail.
        self.has_effect(reference, Some(true), |effect| {
            let keywords = self.fields(effect, "MGEF")?.links(b"KWDA");
            Some(keywords.contains(&keyword.0))
        })
    }

    // Nothing in the engine casts a spell, eats or drinks yet, so only abilities work on an actor.
    fn is_spell_target(&self, reference: FormId, spell: FormId) -> Option<bool> {
        if !self.is_actor(reference)? {
            return None;
        }
        match self.record_type(spell.0)?.as_str() {
            "ALCH" | "INGR" => return Some(false),
            "SPEL" => {}
            _ => return None,
        }
        let mut known = self.known_spells(reference)?;
        known.extend(self.perk_abilities(reference)?);
        if known.contains(&spell.0) {
            let is_ability = !self.ability_effects(spell.0)?.is_empty();
            return is_ability.then_some(true);
        }
        let leveled = |entry: &u32| self.record_type(*entry).as_deref() == Some("LVSP");
        let open = known.iter().any(leveled) || self.may_be_given(reference, Gift::Spell(spell.0));
        (!open).then_some(false)
    }

    fn is_locked(&self, reference: FormId) -> Option<bool> {
        let changed = self
            .scripts
            .and_then(|scripts| scripts.locked.get(&reference.0));
        match changed {
            Some(locked) => Some(*locked),
            None => Some(self.details(reference)?.locked),
        }
    }

    // Nothing in the engine opens or closes a door yet. Load doors only lead somewhere.
    fn open_state(&self, reference: FormId) -> Option<u8> {
        if self.record_type(self.authored_base(reference)?)? != "DOOR" {
            return Some(0);
        }
        Some(if self.details(reference)?.open { 1 } else { 3 })
    }

    fn map_marker(&self, reference: FormId) -> Option<u8> {
        let details = self.details(reference)?;
        if !details.is_marker {
            return Some(0);
        }
        let flags = details.marker?;
        // A script can show a marker, but the engine has no map that keeps it.
        if self
            .scripts
            .is_some_and(|scripts| scripts.map_markers.contains(&reference.0))
        {
            return None;
        }
        Some(match (flags & MARKER_VISIBLE, flags & MARKER_TRAVEL) {
            (0, _) => 0,
            (_, 0) => 1,
            _ => 2,
        })
    }

    // Nothing in the engine damages an object yet.
    fn destruction_stage(&self, reference: FormId) -> Option<u8> {
        self.authored_base(reference).map(|_| 0)
    }

    // Creation Kit wiki, `IsPlayerMovingIntoNewSpace` (revision 12504): 1 only in the loading
    // screen. The engine asks no conditions there.
    fn is_player_changing_place(&self) -> Option<bool> {
        Some(false)
    }

    fn package_number(&self, package: FormId, input: i32) -> Option<f32> {
        let input = self.package_input(package, input)?;
        match input.kind.as_slice() {
            b"Bool" => input
                .value(b"CNAM")?
                .first()
                .map(|yes| f32::from(*yes != 0)),
            b"Int" => {
                let bytes = input.value(b"CNAM")?.try_into().ok()?; // silent-ok: a value of another size cannot be read.
                // silent-ok: a larger number has no exact answer.
                Some(f32::from(i16::try_from(i32::from_le_bytes(bytes)).ok()?))
            }
            b"Float" => {
                let bytes = input.value(b"CNAM")?.try_into().ok()?; // silent-ok: a value of another size cannot be read.
                Some(f32::from_le_bytes(bytes))
            }
            _ => Some(0.0),
        }
    }

    fn direct_owner(&self, reference: FormId) -> Option<Option<FormId>> {
        let kind = self.record_type(reference.0)?;
        if !matches!(kind.as_str(), "ACHR" | "REFR") {
            return None;
        }
        let fields = self.fields(reference.0, &kind)?;
        match fields.find(b"XOWN") {
            None => Some(None),
            Some(data) => Some(Some(FormId(linked(data)?))),
        }
    }

    fn null_package_data(&self, scope: Scope, input: i32) -> Option<bool> {
        if let Some(value) = self.observed_package_reference(scope, input) {
            return Some(value.is_none());
        }
        let data = self.package_input(scope.package?, input)?;
        // Only the linked reference case is available. Object lists need a running package.
        if data.kind != b"SingleRef"
            || data.value(b"PTDA")?.first_chunk::<4>()? != &3_u32.to_le_bytes()
        {
            return None;
        }
        Some(self.package_reference(scope, input)?.is_none())
    }

    fn package_reference(&self, scope: Scope, input: i32) -> Option<Option<FormId>> {
        if let Some(value) = self.observed_package_reference(scope, input) {
            return Some(value);
        }
        let input = self.package_input(scope.package?, input)?;
        if input.kind != b"SingleRef" {
            return None;
        }
        // The kind of the target, the target and a number that has no part in this.
        let (words, _) = input.value(b"PTDA")?.as_chunks::<4>();
        let [kind, target, ..] = words else {
            return None;
        };
        let id = u32::from_le_bytes(*target);
        // The numbers of the kinds are the ones of xEdit (`wbPTDA`), and unverified.
        match u32::from_le_bytes(*kind) {
            0 => (id != 0).then_some(Some(FormId(id))),
            3 => self.linked_reference(scope.subject?, (id != 0).then_some(FormId(id))),
            4 => self.alias_reference(scope.quest?, id.cast_signed()),
            6 => scope.subject.map(Some),
            // Any object of a kind. The engine runs no packages, so none was picked.
            _ => None,
        }
    }

    // Creation Kit wiki, `EPTemperingItemIsEnchanted` (revision 23512): 0 outside of tempering, and
    // the engine has no tempering yet.
    fn is_tempering_enchanted_item(&self) -> Option<bool> {
        Some(false)
    }

    fn is_guard(&self, reference: FormId) -> Option<bool> {
        let actor = self.actor_part(self.authored_base(reference)?, USE_STATS)?;
        let class = self.fields(actor.link(b"CNAM")?, "CLAS")?;
        Some(*class.find(b"DATA")?.get(CLASS_FLAGS)? & GUARD_CLASS != 0)
    }

    fn script_variable(&self, reference: FormId, name: &str) -> Option<f32> {
        self.authored_variable(&[self.authored_base(reference)?, reference.0], name)
    }

    fn observed_membership(&self, reference: FormId, faction: FormId) -> Option<bool> {
        self.scenario
            .as_ref()?
            .memberships
            .get(&(reference, faction))
            .copied()
    }

    fn faction_rank(&self, reference: FormId, faction: FormId) -> Option<Option<i8>> {
        if let Some(rank) = self.binding(|c| c.faction_ranks.get(&(reference, faction)).copied()) {
            return Some(Some(rank));
        }
        let key = (reference.0, faction.0);
        if let Some(rank) = self.scripts.and_then(|scripts| scripts.factions.get(&key)) {
            let Some(rank) = rank else {
                return Some(None);
            };
            return Some(Some(i8::try_from(*rank).ok()?)); // silent-ok: a rank outside the format is no answer.
        }
        if self.is_authored()
            && let Some(&cached) = self.cache.faction_ranks.borrow().get(&key)
        {
            return cached;
        }
        let result = (|| {
            let actor = self.actor_part(self.authored_base(reference)?, USE_FACTIONS)?;
            for entry in actor.all(b"SNAM") {
                // The faction, its rank and three unused bytes.
                let entry: &[u8; 8] = entry.try_into().ok()?; // silent-ok: a damaged entry leaves the memberships unknown.
                let [a, b, c, d, rank, ..] = *entry;
                if u32::from_le_bytes([a, b, c, d]) == faction.0 {
                    return Some(Some(i8::from_le_bytes([rank])));
                }
            }
            // The rank that an alias gives is not known.
            (!self.may_be_given(reference, Gift::Faction(faction.0))).then_some(None)
        })();
        if self.is_authored() {
            self.cache.faction_ranks.borrow_mut().insert(key, result);
        }
        result
    }

    fn item_count(&self, reference: FormId, item: FormId) -> Option<ItemCount> {
        if let Some(&value) = self
            .scenario
            .as_ref()
            .and_then(|s| s.inventory.get(&(reference, item)))
        {
            return Some(value);
        }
        let start = i64::from(self.start_items(reference, item)?);
        let key = (reference.0, item.0);
        let added = self
            .scripts
            .and_then(|scripts| scripts.items.get(&key).copied())
            .unwrap_or(0); // silent-ok: no script added one.
        // silent-ok: a count outside the format is no answer.
        let carried = u32::try_from(start.checked_add(added)?).ok()?;
        // The engine does not say here what an actor wears.
        let can_wear = WEARABLE.contains(&self.record_type(item.0)?.as_str())
            && self.record_type(self.authored_base(reference)?)? == "NPC_";
        (carried == 0 || !can_wear).then_some(ItemCount { carried, worn: 0 })
    }

    fn has_perk(&self, reference: FormId, perk: FormId) -> Option<bool> {
        // No script can add or remove a perk yet, so the authored list is the current one.
        let actor = self.actor_part(self.authored_base(reference)?, USE_SPELLS_AND_PERKS)?;
        for entry in actor.all(b"PRKR") {
            // The perk, its rank and three unused bytes.
            let id = entry.first_chunk::<4>()?;
            if u32::from_le_bytes(*id) == perk.0 {
                return Some(true);
            }
        }
        Some(false)
    }

    // Creation Kit wiki GetDead (revision 10625). Fall back to the initial state.
    fn is_dead(&self, reference: FormId) -> Option<bool> {
        if let Some(&dead) = self.scenario.as_ref().and_then(|s| s.dead.get(&reference)) {
            return Some(dead);
        }
        if reference.0 == PLAYER_REFERENCE {
            return Some(false);
        }
        if self.record_type(reference.0)? != "ACHR" {
            return None;
        }
        let header = self.column(
            "SELECT header_flags FROM \"references\" WHERE id = ?1",
            reference.0,
        )?;
        Some(header & STARTS_DEAD != 0)
    }

    fn global_value(&self, global: FormId) -> Option<f32> {
        if global.0 == GAME_HOUR {
            return self.hour();
        }
        if global.0 == GAME_DAYS_PASSED {
            // Creation Kit wiki, `GetCurrentGameTime - Utility` (revision 25107): the days passed,
            // whose fraction is the time of the day.
            let start = f64::from(self.authored_global(global.0)?).floor();
            return Some(single(start + self.days? + self.observed_hour()? / 24.0));
        }
        if CALENDAR.contains(&global.0) && self.days != Some(0.0) {
            return None;
        }
        let set = self
            .scripts
            .and_then(|scripts| scripts.globals.get(&global.0));
        set.copied().or_else(|| self.authored_global(global.0))
    }

    fn hour(&self) -> Option<f32> {
        self.observed_hour().map(single)
    }

    fn ignores_combat(&self, reference: FormId) -> Option<bool> {
        self.binding(|c| c.references.get(&reference)?.ignores_combat)
    }

    fn activity(&self, reference: FormId, activity: Activity) -> Option<f32> {
        // The player's combat state and current opponent can change independently.
        if matches!(activity, Activity::InCombat | Activity::CombatState)
            && let Some(value) = self.binding(|c| {
                let actor = c.references.get(&reference)?;
                if activity == Activity::InCombat {
                    actor.in_combat.map(|v| f32::from(u8::from(v)))
                } else {
                    actor.combat_state.filter(|v| *v <= 2).map(f32::from)
                }
            })
        {
            return Some(value);
        }
        let opponent = self.opponent(reference);
        match activity {
            Activity::InCombat | Activity::CombatState if opponent.flatten().is_some() => {
                return Some(1.0);
            }
            // The actor is seen to have no target.
            Activity::CombatTarget if opponent == Some(None) => {}
            // A fight or a specific opponent does not determine a group or satisfy every target
            // filter.
            Activity::CombatTarget
            | Activity::CombatTargetKeyword
            | Activity::CombatGroupMembers => {
                let fights = [Activity::InCombat, Activity::CombatState]
                    .into_iter()
                    .any(|state| self.activity(reference, state).is_some_and(|v| v != 0.0));
                if fights || opponent.flatten().is_some() {
                    return None;
                }
            }
            // Nobody killed the living. The records do not name the killer of a dead actor.
            Activity::Killer if self.is_dead(reference) != Some(false) => return None,
            _ => {}
        }
        if activity == Activity::TalkedToPlayer && self.memory.borrow().has_talked(reference.0) {
            return Some(1.0);
        }
        let moves = matches!(
            activity,
            Activity::Moving
                | Activity::MovementDirection
                | Activity::Sprinting
                | Activity::MovementSpeed
        );
        let known = self.is_actor(reference)? && !(moves && reference.0 == PLAYER_REFERENCE);
        known.then_some(0.0)
    }

    // The engine reads no killer, no furniture in use and no keyword of a target. What it knows is
    // that none of them can be there, and that is the same answer for each of them.
    fn activity_with(&self, reference: FormId, activity: Activity, _: FormId) -> Option<f32> {
        self.activity(reference, activity)
    }

    fn sitting(&self, reference: FormId) -> Option<u8> {
        self.is_actor(reference)?.then_some(0)
    }

    // Something that is no actor never talks.
    fn is_talking_to_player(&self, reference: FormId) -> Option<bool> {
        let speaks = self.speaker == Some(reference);
        self.is_actor(reference).map(|is_actor| is_actor && speaks)
    }

    // The engine plays no scenes yet.
    fn is_scene_playing(&self, scene: FormId) -> Option<bool> {
        self.is_record(scene.0, "SCEN")?.then_some(false)
    }

    fn is_scene_action_complete(&self, scene: FormId, _action: i32) -> Option<bool> {
        self.is_scene_playing(scene)
    }

    // The player cannot commit a crime yet.
    fn crime_gold(
        &self,
        reference: FormId,
        _faction: Option<FormId>,
        _crimes: Crimes,
    ) -> Option<u32> {
        self.is_actor(reference)?.then_some(0)
    }

    fn weather(&self) -> Option<FormId> {
        self.weather.map(FormId)
    }

    fn weather_share(&self, kind: WeatherKind) -> Option<f32> {
        let weather = self.fields(self.weather?, "WTHR")?;
        let flags = weather.find(b"DATA")?.get(WEATHER_FLAGS)?;
        let flag = match kind {
            WeatherKind::Pleasant => 0x1,
            WeatherKind::Rainy => 0x4,
            WeatherKind::Snowy => 0x8,
        };
        Some(f32::from(u8::from(flags & flag != 0)))
    }

    /// SplitMix64, which needs nothing but a seed.
    fn random_percent(&self) -> Option<f32> {
        let [percent, ..] = (self.random_number()? % 100).to_le_bytes();
        Some(f32::from(percent))
    }

    // The distance between two spaces is not known.
    fn horizontal_offset(&self, from: FormId, to: FormId) -> Option<[f32; 2]> {
        let [east, north, _] = self.offset(from, to)?;
        Some([east, north])
    }

    fn angles(&self, reference: FormId) -> Option<[f32; 3]> {
        if reference.0 == PLAYER_REFERENCE {
            return None;
        }
        let row = self
            .connection
            .prepare_cached(r#"SELECT rot_x, rot_y, rot_z FROM "references" WHERE id = ?1"#)
            .and_then(|mut statement| {
                statement
                    .query_row([reference.0], |row| {
                        Ok([row.get::<_, Option<f32>>(0)?, row.get(1)?, row.get(2)?])
                    })
                    .optional()
            });
        let [x, y, z] = self.read(row)?;
        let angles = [x?, y?, z?].map(f32::to_degrees);
        angles
            .iter()
            .all(|angle| angle.is_finite())
            .then_some(angles)
    }

    // Creation Kit wiki, GetType - Form (25329). Only mapped base types are known.
    fn object_type(&self, reference: FormId) -> Option<i32> {
        let base = self.base_record(reference)?;
        Some(match self.record_type(base.0)?.as_str() {
            "SCRL" => 23,
            "ACTI" => 24,
            "TACT" => 25,
            "ARMO" => 26,
            "BOOK" => 27,
            "CONT" => 28,
            "DOOR" => 29,
            "INGR" => 30,
            "LIGH" => 31,
            "MISC" => 32,
            "APPA" => 33,
            "STAT" => 34,
            "SCOL" => 35,
            "MSTT" => 36,
            "GRAS" => 37,
            "TREE" => 38,
            "FLOR" => 39,
            "FURN" => 40,
            "WEAP" => 41,
            "AMMO" => 42,
            "NPC_" => 43,
            "KEYM" => 45,
            "ALCH" => 46,
            "IDLM" => 47,
            "NOTE" => 48,
            "COBJ" => 49,
            "PROJ" => 50,
            "HAZD" => 51,
            "SLGM" => 52,
            "LVLI" => 53,
            _ => return None,
        })
    }

    fn distance(&self, from: FormId, to: FormId) -> Option<f32> {
        if let Some(value) = self
            .scenario
            .as_ref()
            .and_then(|s| s.distances.get(&(from, to)).copied())
            .or_else(|| self.binding(|c| c.distances.get(&(from, to)).copied()))
        {
            return (value.is_finite() && value >= 0.0).then_some(value);
        }
        let squares = self.offset(from, to)?.map(|side| side * side);
        Some(squares.iter().sum::<f32>().sqrt())
    }

    fn height_difference(&self, reference: FormId, other: FormId) -> Option<f32> {
        let [_, _, height] = self.offset(reference, other)?;
        Some(height)
    }

    fn is_disabled(&self, reference: FormId) -> Option<bool> {
        if let Some(scripts) = self.scripts {
            if scripts.disabled.contains(&reference.0) {
                return Some(true);
            }
            if scripts.enabled.contains(&reference.0) {
                return Some(false);
            }
        }
        let disabled = self.authored_disabled(reference.0)?;
        (!self.parent_was_changed(reference.0)).then_some(disabled)
    }

    fn base_actor_value(&self, reference: FormId, value: i32) -> Option<f32> {
        if let Some(&base) = self
            .scenario
            .as_ref()
            .and_then(|s| s.base_values.get(&(reference, value)))
        {
            return base.is_finite().then_some(base);
        }
        let set = self
            .scripts
            .and_then(|scripts| scripts.actor_base(reference.0, value));
        set.or_else(|| self.authored_actor_value(reference, value))
    }

    // Without an observation the fallback excludes worn and consumed modifiers.
    fn actor_value(&self, reference: FormId, value: i32) -> Option<f32> {
        if let Some(&value) = self
            .scenario
            .as_ref()
            .and_then(|s| s.current_values.get(&(reference, value)))
        {
            return value.is_finite().then_some(value);
        }
        let base = self.base_actor_value(reference, value)?;
        let changed =
            self.has_effect(reference, None, |effect| self.changes_value(effect, value))?;
        let added = self
            .scripts
            .map_or(0.0, |scripts| scripts.actor_modifier(reference.0, value));
        (!changed).then_some(base + added)
    }

    fn actor_value_part(&self, reference: FormId, value: i32) -> Option<f32> {
        // Health, magicka and stamina. Nothing damages a living actor yet.
        if self
            .scripts
            .is_some_and(|scripts| scripts.actor_modifier(reference.0, value) != 0.0)
        {
            return None;
        }
        let is_whole = matches!(value, 24..=26) && !self.is_dead(reference)?;
        is_whole.then_some(1.0)
    }

    // Nothing in the engine reanimates an actor yet.
    fn is_undead(&self, reference: FormId) -> Option<bool> {
        if !self.is_actor(reference)? {
            return None;
        }
        self.has_keyword(reference, UNDEAD)
    }

    // No spell is cast yet, so only the abilities of an actor work on it.
    fn has_magic_effect(&self, reference: FormId, effect: FormId) -> Option<bool> {
        if !self.is_actor(reference)? {
            return None;
        }
        self.has_effect(reference, None, |other| Some(other == effect.0))
    }

    // The engine runs no packages yet.
    fn package(&self, reference: FormId) -> Option<Option<FormId>> {
        self.is_actor(reference)?.then_some(None)
    }

    fn allows_world_interactions(&self, reference: FormId) -> Option<bool> {
        Some(!self.is_actor(reference)?)
    }

    fn location_has_reference_type(&self, subject: FormId, kind: FormId) -> Option<bool> {
        let location = if self.record_type(subject.0).as_deref() == Some("LCTN") {
            subject.0
        } else {
            match self.current_location(subject)? {
                Some(location) => location,
                None => return Some(false),
            }
        };
        Some(!self.location_references(location, kind.0)?.is_empty())
    }

    fn reference_count(&self, location: FormId, kind: FormId, state: LifeState) -> Option<u32> {
        let mut count = 0;
        for reference in self.location_references(location.0, kind.0)? {
            let reference = FormId(reference);
            // It is open whether a disabled one counts.
            if self.is_disabled(reference)? {
                return None;
            }
            if self.is_dead(reference)? == (state == LifeState::Dead) {
                count += 1;
            }
        }
        Some(count)
    }

    fn race(&self, reference: FormId) -> Option<Option<FormId>> {
        Some(self.traits(reference)?.link(b"RNAM").map(FormId))
    }

    fn sex(&self, reference: FormId) -> Option<Sex> {
        if let Some(sex) = self.binding(|c| c.actor_sexes.get(&reference).copied()) {
            return Some(sex);
        }
        let flags = self.actor_flags(reference, USE_TRAITS)?;
        Some(if flags & ACBS_FEMALE == 0 {
            Sex::Male
        } else {
            Sex::Female
        })
    }

    fn cell(&self, reference: FormId) -> Option<FormId> {
        if reference.0 == PLAYER_REFERENCE {
            let place = self.player?;
            let [x, y, _] = place.position.map(f64::from);
            let cell = match place.interior {
                Some(interior) => Some(interior),
                None => self.exterior_cell(place.worldspace, (x, y), None),
            };
            return cell.map(FormId);
        }
        let row = self
            .connection
            .prepare_cached(
                "SELECT cell_id, worldspace_id, is_exterior, pos_x, pos_y FROM \"references\"
                 WHERE id = ?1",
            )
            .and_then(|mut statement| {
                statement
                    .query_row([reference.0], |row| {
                        let cell: u32 = row.get(0)?;
                        let world: Option<u32> = row.get(1)?;
                        let exterior: bool = row.get(2)?;
                        let place: (f64, f64) = (row.get(3)?, row.get(4)?);
                        Ok((cell, world, exterior.then_some(place)))
                    })
                    .optional()
            });
        let (cell, world, exterior) = self.read(row)?;
        let Some((x, y)) = exterior else {
            return Some(FormId(cell));
        };
        // A persistent reference is stored in one cell for the whole worldspace, so the position
        // decides.
        self.exterior_cell(world?, (x, y), Some(cell)).map(FormId)
    }

    fn worldspace(&self, reference: FormId) -> Option<Option<FormId>> {
        if reference.0 == PLAYER_REFERENCE {
            let place = self.player?;
            let outside = place.interior.is_none();
            return Some(outside.then_some(FormId(place.worldspace)));
        }
        let row = self
            .connection
            .prepare_cached("SELECT worldspace_id FROM \"references\" WHERE id = ?1")
            .and_then(|mut statement| {
                statement
                    .query_row([reference.0], |row| row.get::<_, Option<u32>>(0))
                    .optional()
            });
        Some(self.read(row)?.map(FormId))
    }

    fn is_in_location(&self, reference: FormId, location: FormId) -> Option<bool> {
        if let Some(answer) =
            self.binding(|c| c.current_matches.get(&(reference, location)).copied())
        {
            return Some(answer);
        }
        self.location_matches(self.current_location(reference)?, location)
    }

    fn location(&self, reference: FormId) -> Option<Option<FormId>> {
        Some(self.current_location(reference)?.map(FormId))
    }

    fn placed_location(&self, reference: FormId) -> Option<Option<FormId>> {
        if let Some(value) = self.binding(|c| c.editor_locations.get(&reference).copied()) {
            return Some(value);
        }
        if reference.0 == PLAYER_REFERENCE {
            return None;
        }
        Some(self.cell_location(reference)?.map(FormId))
    }

    fn is_placed_in_location(&self, reference: FormId, location: FormId) -> Option<bool> {
        if let Some(answer) =
            self.binding(|c| c.editor_matches.get(&(reference, location)).copied())
        {
            return Some(answer);
        }
        let placed = self.placed_location(reference)?.map(|id| id.0);
        self.location_matches(placed, location)
    }

    fn enclosing_location(&self, location: FormId, keyword: FormId) -> Option<Option<FormId>> {
        let mut seen = HashSet::new();
        let mut current = Some(location.0);
        while let Some(id) = current {
            if !seen.insert(id) {
                return None;
            }
            let fields = self.fields(id, "LCTN")?;
            if fields.links(b"KWDA").contains(&keyword.0) {
                return Some(Some(FormId(id)));
            }
            current = fields.link(b"PNAM");
        }
        Some(None)
    }

    fn is_location_of_kind(&self, location: FormId, keyword: FormId) -> Option<bool> {
        let keywords = self.fields(location.0, "LCTN")?.links(b"KWDA");
        Some(keywords.contains(&keyword.0))
    }

    fn location_keyword_data(&self, location: FormId, keyword: FormId) -> Option<f32> {
        let is = |record: FormId, kind| self.record_type(record.0).as_deref() == Some(kind);
        if !is(location, "LCTN") || !is(keyword, "KYWD") {
            return None;
        }
        let scripts = self.scripts;
        match scripts.and_then(|scripts| scripts.keyword_data(location.0, keyword.0)) {
            Some(stored) => Some(stored),
            // Creation Kit wiki, GetKeywordDataForLocation: 0 when none was stored.
            None => Some(0.0),
        }
    }

    fn is_in_interior(&self, reference: FormId) -> Option<bool> {
        if reference.0 == PLAYER_REFERENCE {
            return Some(self.player?.interior.is_some());
        }
        let exterior = self.column(
            "SELECT is_exterior FROM \"references\" WHERE id = ?1",
            reference.0,
        )?;
        Some(exterior == 0)
    }

    fn has_reference_type(&self, reference: FormId, kind: FormId) -> Option<bool> {
        if let Some(value) = self.binding(|c| c.reference_types.get(&(reference, kind)).copied()) {
            return Some(value);
        }
        let fields = self.fields(reference.0, &self.record_type(reference.0)?)?;
        // One subrecord can hold several types, and there can be several subrecords.
        let mut words = fields.all(b"XLRT").flat_map(|data| data.as_chunks::<4>().0);
        Some(words.any(|word| u32::from_le_bytes(*word) == kind.0))
    }

    fn linked_reference(
        &self,
        reference: FormId,
        keyword: Option<FormId>,
    ) -> Option<Option<FormId>> {
        if let Some(link) = self.binding(|c| c.links.get(&(reference, keyword)).copied()) {
            return Some(link);
        }
        if reference.0 != PLAYER_REFERENCE {
            self.authored_base(reference)?;
        }
        let row = self
            .connection
            .prepare_cached(
                "SELECT linked_ref_id FROM reference_linked_refs
                 WHERE reference_id = ?1 AND keyword_id IS ?2 ORDER BY position LIMIT 1",
            )
            .and_then(|mut statement| {
                let keyword = keyword.map(|keyword| keyword.0);
                statement
                    .query_row(params![reference.0, keyword], |row| row.get(0))
                    .optional()
            });
        match self.read(row.map(Some))? {
            // The link names a reference that the converter could not keep.
            Some(None) => None,
            Some(Some(linked)) => Some(Some(FormId(linked))),
            None => Some(None),
        }
    }

    fn level(&self, reference: FormId) -> Option<u16> {
        let actor = self.actor_part(self.authored_base(reference)?, USE_STATS)?;
        let data = actor.find(b"ACBS")?;
        // How the game rounds a multiple of the player's level is not known.
        if u32::from_le_bytes(*data.first_chunk::<4>()?) & ACBS_LEVEL_OF_PLAYER != 0 {
            return None;
        }
        let level = data.get(ACBS_LEVEL..)?.first_chunk::<2>()?;
        Some(u16::from_le_bytes(*level))
    }

    // Nothing in the engine kills an actor yet. It is open whether a corpse counts.
    fn dead_count(&self, base: FormId) -> Option<u32> {
        if self.record_type(base.0)? != "NPC_" {
            return None;
        }
        let placed = self.placed_references(base.0)?;
        let alive = |reference: &u32| self.is_dead(FormId(*reference)) == Some(false);
        placed.iter().all(alive).then_some(0)
    }

    fn is_child(&self, reference: FormId) -> Option<bool> {
        Some(self.race_flags(reference)? & RACE_CHILD != 0)
    }

    fn is_essential(&self, reference: FormId) -> Option<bool> {
        if self.actor_flags(reference, USE_BASE_DATA)? & ACBS_ESSENTIAL != 0 {
            return Some(true);
        }
        (!self.may_be_given(reference, Gift::Essential)).then_some(false)
    }

    fn is_ghost(&self, reference: FormId) -> Option<bool> {
        Some(self.actor_flags(reference, USE_BASE_DATA)? & ACBS_GHOST != 0)
    }

    fn has_association(
        &self,
        reference: FormId,
        other: FormId,
        kind: Option<FormId>,
    ) -> Option<bool> {
        let Some(relationship) = self.relationship(reference, other)? else {
            return Some(false);
        };
        self.matches_association(relationship, kind)
    }

    fn has_any_association(&self, reference: FormId, kind: Option<FormId>) -> Option<bool> {
        let actor = self.authored_base(reference)?;
        if self.record_type(actor)? != "NPC_" {
            return None;
        }
        let mut cache = self.cache.relationships.borrow_mut();
        let records = cache.get_or_insert_with(|| self.read_relationships());
        if records.is_open_for(actor) {
            return None;
        }
        let mut answer = Some(false);
        for (&pair, &relationship) in &records.pairs {
            if counterpart(pair, actor).is_some() {
                match self.matches_association(relationship, kind) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => answer = None,
                }
            }
        }
        answer
    }

    fn relationship_rank(&self, reference: FormId, other: FormId) -> Option<i8> {
        let pair = WorldState::pair(reference.0, other.0);
        if let Some(rank) = self
            .scripts
            .and_then(|state| state.relationships.get(&pair))
        {
            return Some(*rank);
        }
        let Some(relationship) = self.relationship(reference, other)? else {
            // retail-default: <https://en.uesp.net/wiki/Skyrim:Disposition>: the rank is 0 at first.
            return Some(0);
        };
        relationship.value()
    }

    fn lowest_relationship_rank(&self, reference: FormId) -> Option<i8> {
        let actor = self.base_record(reference)?.0;
        if self.record_type(actor)? != "NPC_" {
            return None;
        }
        let mut cache = self.cache.relationships.borrow_mut();
        let records = cache.get_or_insert_with(|| self.read_relationships());
        if records.is_open_for(actor) {
            return None;
        }
        let mut ranks = HashMap::new();
        for (&pair, relationship) in &records.pairs {
            if let Some(other) = counterpart(pair, actor) {
                ranks.insert(other, relationship.value()?);
            }
        }
        if let Some(state) = self.scripts {
            let mut changed = HashSet::new();
            for (&pair, &rank) in &state.relationships {
                let Some(other) = counterpart(pair, reference.0) else {
                    continue;
                };
                let base = self.base_record(FormId(other))?.0;
                // Changes name references, while the authored pairs name base records.
                if !changed.insert(base) || self.record_type(base)? != "NPC_" {
                    return None;
                }
                ranks.insert(base, rank);
            }
        }
        // GetLowestRelationshipRank (11023) uses zero only for an empty set.
        Some(ranks.into_values().min().unwrap_or(0)) // silent-ok: no defined relationships.
    }

    fn has_spell(&self, reference: FormId, spell: FormId) -> Option<bool> {
        let known = self.known_spells(reference)?;
        if known.contains(&spell.0) {
            return Some(true);
        }
        let leveled = |entry: &u32| self.record_type(*entry).as_deref() == Some("LVSP");
        let open = known.iter().any(leveled) || self.may_be_given(reference, Gift::Spell(spell.0));
        (!open).then_some(false)
    }

    fn location_has_keyword(&self, reference: FormId, keyword: FormId) -> Option<bool> {
        let Some(location) = self.current_location(reference)? else {
            return Some(false);
        };
        let keywords = self.fields(location, "LCTN")?.links(b"KWDA");
        Some(keywords.contains(&keyword.0))
    }

    fn scoped_event_data(&self, scope: Scope, parameters: &[Parameter; 2]) -> Option<f32> {
        // The converter's conditions.json puts the function in the low word, the member in the high word.
        let [a, b, c, d] = parameters[0].raw?.to_le_bytes();
        let operation = u16::from_le_bytes([a, b]);
        let index = u16::from_le_bytes([c, d]);
        let member = self.story_member(scope.quest, i32::from(index))?;
        if let StoryMember::Number(value) = member {
            return (operation == 2 && value.is_finite()).then_some(value);
        }
        let argument = parameters[1].form?;
        let form = match member {
            StoryMember::Reference(r) if operation == 3 => r,
            StoryMember::Reference(r) => self.base_record(r)?,
            StoryMember::Form(f) => f,
            StoryMember::Number(_) => return None,
        };
        let yes = match operation {
            0 => form == argument,
            1 if self.is_record(argument.0, "FLST")? => self.form_list(argument)?.contains(&form),
            3 if self.is_record(argument.0, "KYWD")? => {
                self.form_has_keyword(form.0, argument.0)?
            }
            _ => return None,
        };
        Some(f32::from(u8::from(yes)))
    }

    fn run_on(&self, call: Call<'_>) -> Result<Option<FormId>, UnknownReason> {
        let unknown = Err(UnknownReason::RunOn(call.item.run_on));
        match call.item.run_on {
            RunOn::CombatTarget => call
                .scope
                .subject
                .and_then(|actor| self.opponent(actor))
                .map_or(unknown, Ok),
            RunOn::EventData => {
                match self.story_member(call.scope.quest, call.item.run_on_argument) {
                    Some(StoryMember::Reference(id)) => Ok(Some(id)),
                    _ => unknown,
                }
            }
            RunOn::QuestAlias => {
                let quest = call.scope.quest.ok_or(UnknownReason::NoQuest)?;
                self.alias_reference(quest, call.item.run_on_argument)
                    .map_or(unknown, Ok)
            }
            RunOn::PackageData => {
                let reference = self.package_reference(call.scope, call.item.run_on_argument);
                reference.map_or(unknown, Ok)
            }
            // No condition of the measured pack names a keyword for the link.
            RunOn::LinkedReference if call.item.reference.is_none() => {
                let subject = call.scope.subject.ok_or(UnknownReason::NoSubject)?;
                self.linked_reference(subject, None).map_or(unknown, Ok)
            }
            _ => unknown,
        }
    }
}

/// How many conditions of a pack call a function that the evaluator has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coverage {
    pub conditions: u64,
    pub covered: u64,
    /// Numbers of the other functions with their counts, most frequent first.
    pub missing: Vec<(u16, u64)>,
}

/// Count the conditions of the whole pack, perks included.
pub fn coverage(connection: &Connection) -> rusqlite::Result<Coverage> {
    let mut statement = connection.prepare(
        "SELECT function_index, COUNT(*) FROM record_conditions
         GROUP BY function_index ORDER BY COUNT(*) DESC, function_index",
    )?;
    let counts = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(u16, u64)>>>()?;
    let (covered, missing): (Vec<_>, Vec<_>) = counts
        .into_iter()
        .partition(|(number, _)| ConditionFunction::from_number(*number).is_some());
    let sum = |counts: &[(u16, u64)]| counts.iter().map(|(_, count)| count).sum::<u64>();
    Ok(Coverage {
        conditions: sum(&covered) + sum(&missing),
        covered: sum(&covered),
        missing,
    })
}

/// Add `ConditionCoverage` and `EvaluateConditions` to the console registry.
pub fn register_condition_commands(app: &mut App) {
    app.add_console_command(coverage_command())
        .add_console_command(evaluate_command());
}

fn coverage_command() -> ConsoleCommand {
    ConsoleCommand::new(
        "ConditionCoverage",
        "ConditionCoverage",
        "count the conditions of the pack whose function the evaluator has",
        |world, _| {
            let coverage = coverage(&open_database(&pack_directory(world)?)?)
                .map_err(|error| error.to_string())?;
            let missing: Vec<_> = coverage
                .missing
                .iter()
                .take(10)
                .map(|(number, count)| format!("{number} ({count})"))
                .collect();
            Ok(format!(
                "{} of {} conditions call a function that the evaluator has\n\
                 most frequent other functions: {}",
                coverage.covered,
                coverage.conditions,
                missing.join(", ")
            ))
        },
    )
}

const EVALUATE_USAGE: &str = "EvaluateConditions <record id> [subject id] [target id] [quest id] [observations...] (hex ids, - for none)";

fn evaluate_command() -> ConsoleCommand {
    ConsoleCommand::new(
        "EvaluateConditions",
        EVALUATE_USAGE,
        "answer the condition lists of a record; the subject is the player unless named",
        |world, args| {
            let split = args.iter().take_while(|s| !s.contains('=')).count();
            let (owner, mut scope, quest_given) = parse_evaluate_args(&args[..split])?;
            let observed = scenario::console_scenario(&args[split..])?;
            with_facts(world, |facts| {
                let facts = match observed {
                    Some(state) => facts.with_scenario(state),
                    None => facts,
                };
                let lists = load_lists(facts.connection(), owner)?;
                if lists.is_empty() {
                    return Err(format!("{owner:08X} has no condition lists"));
                }
                // Aliases and script variables in the conditions are the ones of this quest.
                if !quest_given && scope.quest.is_none() {
                    scope.quest = facts.owning_quest(owner, &lists[0].owner_kind);
                }
                scope.package = (lists[0].owner_kind == "PACK").then_some(FormId(owner));
                let mut lines: Vec<_> = lists
                    .iter()
                    .flat_map(|list| describe(owner, list, scope, &facts))
                    .collect();
                lines.extend(
                    facts
                        .take_faults()
                        .into_iter()
                        .map(|fault| format!("error: {fault}")),
                );
                Ok(lines.join("\n"))
            })
        },
    )
}

/// Answer a question from the pack and the state of the running game. Every call draws new random
/// numbers.
pub fn with_facts<T>(
    world: &mut World,
    ask: impl FnOnce(EngineFacts<'_>) -> Result<T, String>,
) -> Result<T, String> {
    let sources = FactSources::open(&pack_directory(world)?)?;
    let moment = Moment::now(world);
    ask(sources.facts(&moment))
}

/// Only a running renderer can supply model readiness. An empty live set differs from no snapshot.
#[derive(Debug, Default)]
struct ViewState {
    loaded: Option<HashSet<u32>>,
    first_person: Option<bool>,
}

impl ViewState {
    fn capture(world: &mut World) -> Self {
        use crate::physics::ControlledCamera;
        let loaded = crate::streaming::lod_trees::loaded_reference_ids(world);
        let mut cameras = world.query_filtered::<&Camera, With<ControlledCamera>>();
        let first_person = match cameras.single(world) {
            Ok(camera) if camera.is_active => world
                .get_resource::<MoveMode>()
                .map(|mode| *mode == MoveMode::Walk),
            Ok(_) | Err(_) => None,
        };
        Self {
            loaded,
            first_person,
        }
    }
}

/// What the answers depend on besides the pack, as it was at one moment. Another thread can use it
/// while the game goes on.
#[derive(Debug, Default)]
pub struct Moment {
    providers: RuntimeConditions,
    view: ViewState,
    player: Option<PlayerPlace>,
    hour: Option<f64>,
    days: Option<f64>,
    weather: Option<u32>,
    scripts: Option<WorldState>,
    memory: DialogueMemory,
    /// Where the random numbers start.
    seed: u64,
}

impl Moment {
    /// The state of the running game.
    pub fn now(world: &mut World) -> Self {
        let clock = world.get_resource::<GameClock>().copied();
        let weather = world
            .get_resource::<SceneGradeSource>()
            .and_then(SceneGradeSource::weather_form);
        let since_start = std::time::UNIX_EPOCH.elapsed();
        Self {
            providers: RuntimeConditions::capture(world, clock.map(|clock| clock.days())),
            view: ViewState::capture(world),
            player: player_place(world),
            hour: clock.map(|clock| clock.hour()),
            days: clock.map(|clock| clock.days()),
            weather,
            scripts: crate::papyrus_plugin::script_state(world).map(|state| state.clone()),
            memory: world
                .get_resource::<DialogueMemory>()
                .cloned()
                .unwrap_or_default(), // silent-ok: without conversations nobody said anything.
            seed: since_start.map_or(0, |time| u64::from(time.subsec_nanos())),
        }
    }
}

/// The files of a pack that answers come from, and what was worked out from them. They stay on the
/// thread that opened them.
pub struct FactSources {
    connection: Connection,
    /// The converted scripts. `None` when the pack has none.
    script_defaults: Option<ScriptDefaults>,
    cache: Rc<RecordCache>,
}

impl FactSources {
    /// Open the pack in a folder of converted assets.
    pub fn open(pack: &Path) -> Result<Self, String> {
        let connection = open_database(pack)?;
        let scripts = pack.join("scripts");
        let script_defaults = scripts
            .is_dir()
            .then(|| ScriptDefaults::new(scripts))
            .transpose()
            .map_err(|error| format!("cannot read the scripts of the pack: {error}"))?;
        Ok(Self {
            connection,
            script_defaults,
            cache: Rc::default(),
        })
    }

    /// Answer questions about one moment.
    pub fn facts<'a>(&'a self, moment: &'a Moment) -> EngineFacts<'a> {
        let facts = EngineFacts::new(&self.connection, moment.scripts.as_ref(), moment.hour)
            .with_days(moment.days)
            .with_providers(&moment.providers)
            .with_view(&moment.view)
            .with_player(moment.player)
            .with_weather(moment.weather)
            .with_memory(moment.memory.clone())
            .with_random_numbers(moment.seed)
            .with_cache(Rc::clone(&self.cache));
        match &self.script_defaults {
            Some(defaults) => facts.with_script_defaults(defaults),
            None => facts,
        }
    }
}

/// Read the record and the references of `EvaluateConditions`.
fn parse_evaluate_args(args: &[&str]) -> Result<(u32, Scope, bool), String> {
    let usage = || format!("usage: {EVALUATE_USAGE}");
    let [owner, references @ ..] = args else {
        return Err(usage());
    };
    if references.len() > 3 {
        return Err(usage());
    }
    let quest_given = references.len() >= 3;
    let id = |text: &str| u32::from_str_radix(text, 16).map_err(|_| usage());
    let reference = |position: usize, default: Option<u32>| match references.get(position) {
        None => Ok(default.map(FormId)),
        Some(&"-") => Ok(None),
        Some(text) => id(text).map(|id| Some(FormId(id))),
    };
    let scope = Scope {
        subject: reference(0, Some(PLAYER_REFERENCE))?,
        target: reference(1, None)?,
        quest: reference(2, None)?,
        package: None,
    };
    Ok((id(owner)?, scope, quest_given))
}

/// One line for the answer of a list, and one for each condition without an answer.
fn describe(
    owner: u32,
    list: &ConditionList,
    scope: Scope,
    facts: &EngineFacts<'_>,
) -> Vec<String> {
    let place = list
        .after
        .as_ref()
        .map_or_else(String::new, |(tag, index)| format!(" after {tag} {index}"));
    let name = format!("{} {owner:08X} list {}{place}", list.owner_kind, list.index);
    let Some(items) = &list.items else {
        return vec![format!("{name}: unknown, a condition could not be decoded")];
    };
    let evaluation = evaluate(items, scope, &Functions(facts));
    let verdict = match evaluation.verdict {
        Verdict::True => "true",
        Verdict::False => "false",
        Verdict::Unknown => "unknown",
    };
    let mut lines = vec![format!("{name}: {verdict}")];
    lines.extend(evaluation.unknowns.iter().map(|unknown| {
        format!(
            "  condition {}, function {}: {}",
            unknown.position, unknown.function, unknown.reason
        )
    }));
    lines
}

/// Where the player stands. `None` while the camera flies, because the player is nowhere then.
pub fn player_place(world: &mut World) -> Option<PlayerPlace> {
    if *world.get_resource::<MoveMode>()? != MoveMode::Walk {
        return None;
    }
    let mut bodies = world.query_filtered::<&Transform, With<PlayerBody>>();
    let body = bodies.iter(world).next()?.translation;
    let feet = body - Vec3::Y * body_height_above_feet(world.get_resource::<MovementTuning>()?);
    let space = *world.get_resource::<ActiveSpace>()?;
    // Interiors use absolute coordinates.
    let interior = space.interior_cell();
    let origin = match interior {
        Some(_) => IVec2::ZERO,
        None => world.get_resource::<RenderOrigin>()?.0,
    };
    let configured = world.get_resource::<EngineConfig>()?.worldspace_id;
    let absolute = feet - shot_camera_translation([0.0; 3], origin);
    Some(PlayerPlace {
        interior,
        worldspace: space.exterior_worldspace(configured),
        position: runtime_to_creation_vector(absolute.to_array()),
    })
}

fn open_database(pack: &Path) -> Result<Connection, String> {
    let path = pack.join("skyrim_world.db");
    Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))
}

/// The folder of the converted assets.
pub fn pack_directory(world: &World) -> Result<PathBuf, String> {
    let config = world.get_resource::<EngineConfig>();
    let config = config.ok_or("no world is loaded in this run")?;
    Ok(config.assets_dir().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use condition_rules::UnknownReport;

    mod runtime;
    use shared::records::{ArchivedRecordData, ArchivedSubRecord};

    const NORD: u32 = 0x100;
    const VOICE: u32 = 0x101;
    const VOICES: u32 = 0x102;
    const KEYWORD: u32 = 0x103;
    const RACE_KEYWORD: u32 = 0x104;
    const GLOBAL: u32 = 0x105;
    const TOWN: u32 = 0x106;
    const HOLD: u32 = 0x107;
    const WORLD: u32 = 0x108;
    const WOMAN: u32 = 0x110;
    /// Takes her traits from [`WOMAN`].
    const COPY: u32 = 0x111;
    const LEVELED: u32 = 0x112;
    const LEVELED_LIST: u32 = 0x113;
    const QUEST: u32 = 0x120;
    const PERK: u32 = 0x121;
    const TOPIC: u32 = 0x122;
    const LINE: u32 = 0x123;
    const PACKAGE: u32 = 0x124;
    const SCENE: u32 = 0x125;
    const GUARDS: u32 = 0x130;
    const TRADERS: u32 = 0x131;
    /// References.
    const INSIDE: u32 = 0x200;
    const OUTSIDE: u32 = 0x201;
    const GUARD: u32 = 0x202;

    type Field = ([u8; 4], Vec<u8>);

    fn acbs(female: bool, templates: u16) -> Vec<u8> {
        let mut data = vec![0; 24];
        data[0] = u8::from(female);
        data[ACBS_TEMPLATE_FLAGS..ACBS_TEMPLATE_FLAGS + 2]
            .copy_from_slice(&templates.to_le_bytes());
        data
    }

    fn link(id: u32) -> Vec<u8> {
        id.to_le_bytes().to_vec()
    }

    fn membership(faction: u32, rank: i8) -> Vec<u8> {
        let mut data = link(faction);
        data.extend([rank.to_le_bytes()[0], 0, 0, 0]);
        data
    }

    fn pack() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE records(form_id INTEGER PRIMARY KEY, record_type TEXT, data BLOB);
                 CREATE TABLE \"references\"(id INTEGER PRIMARY KEY, cell_id INTEGER,
                    worldspace_id INTEGER, base_form_id INTEGER, is_exterior INTEGER, pos_x REAL,
                    pos_y REAL, header_flags INTEGER, enable_parent_id INTEGER,
                    enable_parent_flags INTEGER);
                 CREATE TABLE cells(id INTEGER PRIMARY KEY, worldspace_id INTEGER, grid_x INTEGER,
                    grid_y INTEGER, flags INTEGER);
                 CREATE TABLE cell_environment(cell_id INTEGER PRIMARY KEY, location_id INTEGER);
                 CREATE TABLE perks(id INTEGER PRIMARY KEY, conditions_complete INTEGER);
                 CREATE TABLE info_topics(info_id INTEGER PRIMARY KEY, topic_id INTEGER);
                 INSERT INTO info_topics VALUES (291, 290);
                 CREATE TABLE condition_lists(owner_id INTEGER, owner_kind TEXT,
                    parent_index INTEGER, after_tag TEXT, after_index INTEGER, complete INTEGER);
                 CREATE TABLE record_conditions(owner_id INTEGER, owner_kind TEXT,
                    parent_index INTEGER, position INTEGER, operator INTEGER, flags INTEGER,
                    comparison_value REAL, comparison_global_id INTEGER, function_index INTEGER,
                    param1_raw INTEGER, param1_form_id INTEGER, param1_string TEXT,
                    param2_raw INTEGER, param2_form_id INTEGER, param2_string TEXT,
                    run_on INTEGER, reference_id INTEGER, param3 INTEGER);
                 -- 0x200 stands in an interior that belongs to the town. 0x201 is persistent: it is
                 -- stored in cell 50, but stands in cell 51. 0x202 has an enable parent.
                 INSERT INTO \"references\" VALUES
                    (512, 40, NULL, 273, 0, 0, 0, 0, NULL, NULL),
                    (513, 50, 264, 272, 1, -10, 5000, 2048, NULL, NULL),
                    (514, 40, NULL, 274, 0, 0, 0, 0, 513, 0);
                 INSERT INTO cells VALUES (40, NULL, NULL, NULL, 0), (50, 264, 0, 0, 1024),
                    (51, 264, -1, 1, 0), (52, 264, 0, 0, 0);
                 INSERT INTO cell_environment VALUES (40, 262), (51, NULL);
                 INSERT INTO perks VALUES (289, 0), (290, 1);
                 INSERT INTO condition_lists VALUES
                    (288, 'QUST', 1, 'QSDT', 3, 0), (288, 'QUST', 0, NULL, NULL, 1);
                 -- Is a woman or has the global at 1, and stage 10 of the quest is done.
                 INSERT INTO record_conditions VALUES
                    (288, 'QUST', 0, 0, 0, 1, 1.0, NULL, 70, 1, NULL, NULL, 0, NULL, NULL, 0, NULL, -1),
                    (288, 'QUST', 0, 1, 0, 4, NULL, 261, 74, 261, 261, NULL, 0, NULL, NULL, 0, NULL, -1),
                    (288, 'QUST', 0, 2, 0, 0, 1.0, NULL, 59, 288, 288, NULL, 10, NULL, NULL, 0, NULL, -1),
                    (288, 'QUST', 0, 3, 0, 4, NULL, NULL, 9999, NULL, NULL, 'text', 0, NULL, NULL, 2, 513, 7);",
            )
            .unwrap();
        let records: [(u32, &str, Vec<Field>); 16] = [
            (NORD, "RACE", vec![(*b"KWDA", link(RACE_KEYWORD))]),
            (VOICE, "VTYP", vec![]),
            (
                VOICES,
                "FLST",
                vec![(*b"LNAM", link(VOICE)), (*b"LNAM", link(NORD))],
            ),
            (
                GLOBAL,
                "GLOB",
                vec![(*b"FLTV", 2.5_f32.to_le_bytes().to_vec())],
            ),
            (
                TOWN,
                "LCTN",
                vec![(*b"KWDA", link(KEYWORD)), (*b"PNAM", link(HOLD))],
            ),
            (HOLD, "LCTN", vec![]),
            (WORLD, "WRLD", vec![(*b"XLCN", link(HOLD))]),
            (
                WOMAN,
                "NPC_",
                vec![
                    (*b"ACBS", acbs(true, 0)),
                    (*b"RNAM", link(NORD)),
                    (*b"VTCK", link(VOICE)),
                    (*b"KWDA", link(KEYWORD)),
                    (*b"SNAM", membership(GUARDS, 2)),
                    (*b"SNAM", membership(TRADERS, -1)),
                ],
            ),
            (
                COPY,
                "NPC_",
                vec![
                    (*b"ACBS", acbs(false, USE_TRAITS | USE_FACTIONS)),
                    (*b"TPLT", link(WOMAN)),
                    // Not used, because the factions come from the template.
                    (*b"SNAM", membership(GUARDS, 5)),
                ],
            ),
            (
                LEVELED,
                "NPC_",
                vec![
                    (*b"ACBS", acbs(false, USE_TRAITS | USE_FACTIONS)),
                    (*b"TPLT", link(LEVELED_LIST)),
                ],
            ),
            (LEVELED_LIST, "LVLN", vec![]),
            (QUEST, "QUST", vec![]),
            (TOPIC, "DIAL", vec![(*b"QNAM", link(QUEST))]),
            (
                PACKAGE,
                "PACK",
                vec![
                    (*b"QNAM", link(QUEST)),
                    (*b"PKCU", vec![0; 12]),
                    (*b"QNAM", link(TOPIC)),
                ],
            ),
            (
                PACKAGE + 0x100,
                "PACK",
                vec![(*b"PKCU", vec![0; 12]), (*b"QNAM", link(QUEST))],
            ),
            (
                SCENE,
                "SCEN",
                vec![(*b"PNAM", link(PACKAGE)), (*b"PNAM", link(QUEST))],
            ),
        ];
        for (id, record_type, fields) in records {
            insert(&connection, id, record_type, fields);
        }
        connection
    }

    fn insert(connection: &Connection, id: u32, record_type: &str, fields: Vec<Field>) {
        let record = ArchivedRecordData {
            subrecords: fields
                .into_iter()
                .map(|(tag, data)| ArchivedSubRecord { tag, data })
                .collect(),
        };
        let data = rkyv::to_bytes::<rkyv::rancor::Error>(&record).unwrap();
        connection
            .execute(
                "INSERT INTO records VALUES (?1, ?2, ?3)",
                params![id, record_type, data.as_slice()],
            )
            .unwrap();
    }

    const RUNNING: u32 = 0x140;
    const WAITING: u32 = 0x141;
    const DOUBTFUL: u32 = 0x142;

    fn alias(id: u32, flags: u32, fill: Option<([u8; 4], u32)>) -> Vec<Field> {
        let mut fields = vec![(*b"ALST", link(id)), (*b"FNAM", link(flags))];
        fields.extend(fill.map(|(tag, id)| (tag, link(id))));
        fields.push((*b"ALED", vec![]));
        fields
    }

    /// Three quests: one that runs from the start, one that waits for a script and one that needs an
    /// alias whose fill is not known. The placed actor at `INSIDE` is the only one of her record.
    fn pack_with_quests() -> Connection {
        let connection = pack();
        insert(&connection, INSIDE, "ACHR", vec![(*b"XLCN", link(TOWN))]);
        insert(&connection, OUTSIDE, "ACHR", vec![(*b"XLCN", link(TOWN))]);
        let start_up = (*b"INDX", vec![5, 0, 2, 0]);
        let last = [(*b"INDX", vec![20, 0, 0, 0]), (*b"QSDT", vec![1])];

        let mut running = vec![(*b"DNAM", vec![1; 12]), start_up.clone()];
        running.extend(last.clone());
        running.extend(alias(0, 0, Some((*b"ALUA", COPY))));
        // The reference starts disabled, which this alias does not allow.
        running.extend(alias(1, 2, Some((*b"ALUA", WOMAN))));
        // An alias that names the reference takes it anyway (ALLOW_REUSE so the preceding
        // uncertain alias does not block it).
        running.extend(alias(2, 0x2 | 0x8, Some((*b"ALFR", OUTSIDE))));
        running.extend(alias(3, 2, None));
        running.extend([
            (*b"ALLS", link(4)),
            (*b"FNAM", link(0)),
            (*b"ALFL", link(HOLD)),
            (*b"ALED", vec![]),
        ]);
        insert(&connection, RUNNING, "QUST", running);

        let mut waiting = vec![(*b"DNAM", vec![0; 12]), start_up.clone()];
        waiting.extend(last);
        waiting.extend(alias(0, 0x200, Some((*b"ALFR", INSIDE))));
        insert(&connection, WAITING, "QUST", waiting);

        let mut doubtful = vec![(*b"DNAM", vec![1; 12]), start_up];
        doubtful.extend(alias(0, 0, Some((*b"ALCO", WOMAN))));
        insert(&connection, DOUBTFUL, "QUST", doubtful);
        connection
    }

    #[test]
    fn an_objective_has_the_title_of_a_created_reference() {
        const TITLE: u32 = 0x1A0;
        let connection = pack_with_quests();
        let named = |id: u32, name: &[u8], fill: Vec<Field>| {
            let mut fields = vec![(*b"ALST", link(id)), (*b"ALID", name.to_vec())];
            fields.push((*b"FNAM", link(2)));
            fields.extend(fill);
            fields.push((*b"ALED", vec![]));
            fields
        };
        let title = || (*b"ALDN", link(TITLE));
        let mut quest = vec![
            (*b"DNAM", vec![1; 12]),
            (*b"QOBJ", vec![10, 0]),
            (
                *b"NNAM",
                b"<Alias=Made>, <Alias=Plain>, <Alias=Nobody>\0".to_vec(),
            ),
        ];
        quest.extend(alias(0, 0, Some((*b"ALUA", COPY))));
        let created = || vec![(*b"ALCO", link(WOMAN)), (*b"ALCA", link(0x8000_0000))];
        let mut titled = created();
        titled.push(title());
        quest.extend(named(1, b"Made\0", titled));
        quest.extend(named(2, b"Plain\0", created()));
        quest.extend(named(3, b"Nobody\0", vec![title()]));
        insert(&connection, 0x1A1, "QUST", quest);
        insert(
            &connection,
            TITLE,
            "MESG",
            vec![(*b"FULL", b"The Stranger\0".to_vec())],
        );
        let facts = EngineFacts::new(&connection, None, None);
        let filled = [0, 1, 2, 3, 9].map(|at| facts.alias_is_filled(FormId(0x1A1), at));
        assert_eq!(
            filled,
            [Some(true), Some(true), Some(true), Some(false), None]
        );
        let text = crate::objectives::objective_text(&facts, 0x1A1, 10).unwrap();
        assert_eq!(text.objective, "The Stranger, [...], [...]");
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn an_untouched_quest_is_as_a_new_game_starts_it() {
        let connection = pack_with_quests();
        let facts = EngineFacts::new(&connection, None, None);
        let [running, waiting, doubtful] = [RUNNING, WAITING, DOUBTFUL].map(FormId);

        assert_eq!(facts.is_quest_running(running), Some(true));
        assert_eq!(facts.quest_stage(running), Some(5));
        assert_eq!(facts.quest_stage_done(running, 5), Some(true));
        assert_eq!(facts.quest_stage_done(running, 20), Some(false));
        assert_eq!(facts.is_quest_completed(running), Some(false));
        let filled = |alias| facts.alias_reference(running, alias);
        assert_eq!(filled(0), Some(Some(FormId(INSIDE))));
        assert_eq!(filled(1), None);
        assert_eq!(filled(2), Some(Some(FormId(OUTSIDE))));
        assert_eq!(filled(3), Some(None));
        assert_eq!(facts.alias_location(running, 4), Some(Some(FormId(HOLD))));
        // The quest has no such alias.
        assert_eq!(filled(9), None);
        assert_eq!(filled(-1), None);

        assert_eq!(facts.is_quest_running(waiting), Some(false));
        assert_eq!(facts.quest_stage(waiting), Some(0));
        assert_eq!(facts.quest_stage_done(waiting, 5), Some(false));
        assert_eq!(facts.alias_reference(waiting, 0), Some(None));

        assert_eq!(facts.is_quest_running(doubtful), None);
        assert_eq!(facts.quest_stage(doubtful), None);
        assert_eq!(facts.is_quest_completed(doubtful), Some(false));
        assert_eq!(facts.alias_reference(doubtful, 0), None);
        // The first alias gets a new object, and the player is not the actor of the second.
        let player = FormId(PLAYER_REFERENCE);
        assert_eq!(facts.is_in_alias(doubtful, 0, player), Some(false));
        assert_eq!(facts.is_in_alias(running, 1, player), Some(false));
        assert_eq!(facts.is_in_alias(running, 1, FormId(OUTSIDE)), None);
        assert_eq!(facts.is_in_alias(running, 0, FormId(INSIDE)), Some(true));

        // The record is no quest.
        assert_eq!(facts.is_quest_running(FormId(NORD)), None);
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn the_player_and_a_persistent_actor_fill_their_aliases() {
        let connection = pack_with_quests();
        let mut fields = vec![(*b"DNAM", vec![1; 12])];
        fields.extend(alias(0, 0, Some((*b"ALUA", PLAYER_BASE))));
        fields.extend(alias(1, 0, Some((*b"ALUA", COPY))));
        insert(&connection, 0x143, "QUST", fields);
        // Without a persist location.
        connection
            .execute("DELETE FROM records WHERE form_id = ?1", [INSIDE])
            .unwrap();
        insert(&connection, INSIDE, "ACHR", vec![]);
        let filled = |alias| {
            let facts = EngineFacts::new(&connection, None, None);
            facts.alias_reference(FormId(0x143), alias)
        };
        assert_eq!(filled(1), None);
        let sql = "UPDATE \"references\" SET header_flags = header_flags | ?1 WHERE id = ?2";
        connection.execute(sql, [PERSISTENT, INSIDE]).unwrap();
        assert_eq!(filled(1), Some(Some(FormId(INSIDE))));
        assert_eq!(filled(0), Some(Some(FormId(PLAYER_REFERENCE))));
    }

    #[test]
    fn who_fails_the_match_conditions_was_never_in_the_alias() {
        const MATCHING: u32 = 0x143;
        let connection = pack_with_quests();
        let mut fields = vec![(*b"DNAM", vec![1; 12])];
        fields.extend(alias(0, 0, None));
        let mut matching = alias(1, 0, None);
        // The conditions stand before the end of the alias.
        matching.insert(2, (*b"CTDA", vec![0; 32]));
        fields.extend(matching);
        insert(&connection, MATCHING, "QUST", fields);
        connection
            .execute_batch(
                "INSERT INTO condition_lists VALUES (323, 'QUST', 0, 'FNAM', 1, 1);
                 -- The record is the one of the woman.
                 INSERT INTO record_conditions VALUES
                    (323, 'QUST', 0, 0, 0, 0, 1.0, NULL, 72, 272, 272, NULL, 0, NULL, NULL, 0, NULL, -1);",
            )
            .unwrap();
        let is_in = |scripts, reference| {
            let facts = EngineFacts::new(&connection, scripts, None);
            let answer = facts.is_in_alias(FormId(MATCHING), 1, FormId(reference));
            assert_eq!(facts.take_faults(), Vec::<String>::new());
            answer
        };
        assert_eq!(is_in(None, INSIDE), Some(false));
        let facts = EngineFacts::new(&connection, None, None);
        let missing = facts.is_in_alias(FormId(MATCHING), 9, FormId(OUTSIDE));
        assert_eq!(missing, Some(false));
        // She passes, but somebody else can pass too.
        assert_eq!(is_in(None, OUTSIDE), None);
        // Nobody knows what held when a script started the quest.
        let mut scripts = WorldState::default();
        scripts.quests.insert(MATCHING, QuestState::default());
        assert_eq!(is_in(Some(&scripts), INSIDE), None);
    }

    #[test]
    fn a_quest_that_scripts_changed_keeps_their_state() {
        let connection = pack_with_quests();
        let mut scripts = WorldState::default();
        scripts.quests.insert(
            WAITING,
            QuestState {
                running: true,
                stage: 20,
                stages_done: [5, 20].into(),
                completed: false,
            },
        );
        scripts.quests.insert(
            DOUBTFUL,
            QuestState {
                completed: true,
                ..QuestState::default()
            },
        );
        scripts.aliases.insert((RUNNING, 0), Some(GUARD));
        let facts = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(facts.is_quest_running(FormId(WAITING)), Some(true));
        assert_eq!(facts.quest_stage(FormId(WAITING)), Some(20));
        // Stage 20 completes the quest.
        assert_eq!(facts.is_quest_completed(FormId(WAITING)), Some(true));
        // The script host did not say what it put there.
        assert_eq!(facts.alias_reference(FormId(WAITING), 0), None);
        assert_eq!(facts.is_quest_completed(FormId(DOUBTFUL)), Some(true));
        assert_eq!(
            facts.alias_reference(FormId(RUNNING), 0),
            Some(Some(FormId(GUARD)))
        );
    }

    const KEY: u32 = 0x150;
    const SWORD: u32 = 0x151;
    const GEM: u32 = 0x152;
    const RING: u32 = 0x153;
    const LETTER: u32 = 0x154;
    const CHEST: u32 = 0x160;
    const MERCHANT: u32 = 0x161;
    const IN_CHEST: u32 = 0x210;
    const CORPSE: u32 = 0x211;
    const ALIVE: u32 = 0x212;

    /// A chest, and an actor who is placed dead and alive. A gem comes from nested leveled lists, the
    /// ring from the outfit and the letter is the death item.
    fn pack_with_items() -> Connection {
        let connection = pack_with_quests();
        for (id, kind) in [
            (KEY, "KEYM"),
            (SWORD, "WEAP"),
            (GEM, "MISC"),
            (RING, "ARMO"),
            (LETTER, "BOOK"),
        ] {
            insert(&connection, id, kind, vec![]);
        }
        let entry = |id: u32, count: u32| [link(id), link(count)].concat();
        let leveled = |id: u32| (*b"LVLO", [link(1), link(id), link(1)].concat());
        insert(&connection, 0x170, "LVLI", vec![leveled(0x171)]);
        // A list that names itself does not hang the search.
        let inner = vec![leveled(GEM), leveled(0x170)];
        insert(&connection, 0x171, "LVLI", inner);
        insert(&connection, 0x172, "OTFT", vec![(*b"INAM", link(RING))]);
        let chest = vec![
            (*b"CNTO", entry(KEY, 2)),
            (*b"CNTO", entry(KEY, 1)),
            (*b"CNTO", entry(SWORD, 1)),
            (*b"CNTO", entry(0x170, 1)),
        ];
        insert(&connection, CHEST, "CONT", chest);
        let merchant = vec![
            (*b"ACBS", acbs(false, 0)),
            (*b"CNTO", entry(KEY, 1)),
            (*b"CNTO", entry(SWORD, 1)),
            (*b"DOFT", link(0x172)),
            (*b"INAM", link(LETTER)),
            (*b"PRKR", entry(PERK, 1)),
        ];
        insert(&connection, MERCHANT, "NPC_", merchant);
        insert(&connection, CORPSE, "ACHR", vec![]);
        insert(&connection, ALIVE, "ACHR", vec![]);
        connection
            .execute_batch(
                "INSERT INTO \"references\" VALUES
                    (528, 40, NULL, 352, 0, 0, 0, 0, NULL, NULL),
                    (529, 40, NULL, 353, 0, 0, 0, 512, NULL, NULL),
                    (530, 40, NULL, 353, 0, 0, 0, 0, NULL, NULL);",
            )
            .unwrap();
        connection
    }

    #[test]
    fn items_come_from_the_inventory_unless_something_can_add_them() {
        let connection = pack_with_items();
        let facts = EngineFacts::new(&connection, None, None);
        let count = |reference, item| {
            let count = facts.item_count(FormId(reference), FormId(item))?;
            assert_eq!(count.worn, 0);
            Some(count.carried)
        };
        assert_eq!(count(IN_CHEST, KEY), Some(3));
        assert_eq!(count(IN_CHEST, SWORD), Some(1));
        assert_eq!(count(IN_CHEST, GEM), None);
        assert_eq!(count(IN_CHEST, RING), Some(0));
        // A keyword or a leveled list is no item.
        assert_eq!(count(IN_CHEST, 0x170), None);

        assert_eq!(count(ALIVE, KEY), Some(1));
        // The actor can hold it.
        assert_eq!(count(ALIVE, SWORD), None);
        assert_eq!(count(ALIVE, RING), None);
        assert_eq!(count(ALIVE, LETTER), Some(0));
        assert_eq!(count(CORPSE, LETTER), None);
        assert_eq!(count(ALIVE, GEM), Some(0));
        assert_eq!(facts.take_faults(), Vec::<String>::new());

        let mut scripts = WorldState::default();
        scripts.items.insert((IN_CHEST, KEY), 4);
        let changed = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(
            changed.item_count(FormId(IN_CHEST), FormId(KEY)),
            Some(ItemCount {
                carried: 7,
                worn: 0
            })
        );
    }

    #[test]
    fn perks_and_death_come_from_the_records() {
        let connection = pack_with_items();
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.has_perk(FormId(ALIVE), FormId(PERK)), Some(true));
        assert_eq!(facts.has_perk(FormId(ALIVE), FormId(PERK + 1)), Some(false));
        assert_eq!(facts.has_perk(FormId(GUARD), FormId(PERK)), Some(false));
        assert_eq!(facts.is_dead(FormId(CORPSE)), Some(true));
        assert_eq!(facts.is_dead(FormId(ALIVE)), Some(false));
        assert_eq!(facts.is_dead(FormId(PLAYER_REFERENCE)), Some(false));
        assert_eq!(facts.is_dead(FormId(IN_CHEST)), None);
    }

    #[test]
    fn an_alias_of_a_running_quest_can_give_a_faction_a_keyword_or_an_item() {
        let connection = pack_with_items();
        let gives = |reference| {
            let mut fields = alias(0, 0x202, Some((*b"ALFR", reference)));
            let gifts = [
                (*b"ALFC", link(NORD)),
                (*b"KWDA", link(VOICE)),
                (*b"CNTO", [link(GEM), link(1)].concat()),
            ];
            fields.splice(2..2, gifts);
            fields
        };
        let quest = |flags: u8, reference| {
            let mut fields = vec![(*b"DNAM", vec![flags; 12])];
            fields.extend(gives(reference));
            fields
        };
        insert(&connection, 0x180, "QUST", quest(1, ALIVE));
        insert(&connection, 0x181, "QUST", quest(0, CORPSE));
        let answers = |facts: &EngineFacts<'_>, reference| {
            let reference = FormId(reference);
            let answers = (
                facts.faction_rank(reference, FormId(NORD)),
                facts.start_items(reference, FormId(GEM)),
            );
            assert_eq!(facts.take_faults(), Vec::<String>::new());
            answers
        };
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(answers(&facts, ALIVE), (None, None));
        assert_eq!(answers(&facts, CORPSE), (Some(None), Some(0)));
        assert!(facts.may_be_given(FormId(ALIVE), Gift::Keyword(VOICE)));
        assert!(!facts.may_be_given(FormId(ALIVE), Gift::Keyword(NORD)));

        // Someone else is in the alias now. The first one can still have the item. An answer for
        // that moment is not kept for the others.
        let filled = format!("alias.180.0={CORPSE:X}");
        let scenario = scenario::console_scenario(&[&filled]).unwrap().unwrap();
        let mut other = EngineFacts::new(&connection, None, None).with_scenario(scenario);
        other.cache = Rc::clone(&facts.cache);
        for _ in 0..2 {
            assert_eq!(answers(&other, ALIVE), (Some(None), None));
            assert_eq!(answers(&other, CORPSE), (None, None));
            assert_eq!(answers(&facts, ALIVE), (None, None));
            assert_eq!(answers(&facts, CORPSE), (Some(None), Some(0)));
        }

        // A script started the second quest.
        let mut scripts = WorldState::default();
        scripts.quests.entry(0x181).or_default().running = true;
        let facts = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(answers(&facts, CORPSE), (None, None));
    }

    #[test]
    fn places_and_links_come_from_the_placement() {
        let connection = pack();
        let marker = vec![(*b"XLRT", link(KEYWORD))];
        insert(&connection, INSIDE, "ACHR", marker);
        connection
            .execute_batch(
                "CREATE TABLE reference_linked_refs(reference_id INTEGER, position INTEGER,
                    keyword_id INTEGER, linked_ref_id INTEGER);
                 INSERT INTO reference_linked_refs VALUES
                    (512, 0, 260, 514), (512, 1, NULL, 513), (513, 0, 260, NULL);",
            )
            .unwrap();
        let facts = EngineFacts::new(&connection, None, None);
        let [inside, outside, guard] = [INSIDE, OUTSIDE, GUARD].map(FormId);
        let keyword = Some(FormId(260));
        assert_eq!(facts.linked_reference(inside, keyword), Some(Some(guard)));
        assert_eq!(facts.linked_reference(inside, None), Some(Some(outside)));
        assert_eq!(facts.linked_reference(guard, None), Some(None));
        // The link is there, but its reference is not.
        assert_eq!(facts.linked_reference(outside, keyword), None);
        assert_eq!(facts.linked_reference(FormId(0x999), None), None);

        assert_eq!(
            facts.has_reference_type(inside, FormId(KEYWORD)),
            Some(true)
        );
        assert_eq!(facts.has_reference_type(inside, FormId(NORD)), Some(false));
        assert_eq!(facts.has_reference_type(guard, FormId(NORD)), None);

        assert_eq!(facts.is_in_interior(inside), Some(true));
        assert_eq!(facts.is_in_interior(outside), Some(false));
        assert_eq!(facts.is_in_interior(FormId(PLAYER_REFERENCE)), None);
        assert_eq!(facts.placed_location(inside), Some(Some(FormId(TOWN))));
        assert_eq!(facts.placed_location(outside), Some(Some(FormId(HOLD))));
        let around =
            |location, keyword| facts.enclosing_location(FormId(location), FormId(keyword));
        assert_eq!(around(TOWN, KEYWORD), Some(Some(FormId(TOWN))));
        assert_eq!(around(HOLD, KEYWORD), Some(None));
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn traits_of_an_actor_come_from_its_records() {
        let connection = pack();
        let mut race = vec![0; 164];
        race[RACE_FLAGS] = 4;
        let child_race = vec![(*b"DATA", race), (*b"SPLO", link(0x192))];
        insert(&connection, 0x190, "RACE", child_race);
        let mut data = acbs(false, 0);
        data[..4].copy_from_slice(&(ACBS_ESSENTIAL | ACBS_GHOST | ACBS_PROTECTED).to_le_bytes());
        data[ACBS_LEVEL] = 12;
        let child = vec![
            (*b"ACBS", data.clone()),
            (*b"RNAM", link(0x190)),
            (*b"SPLO", link(0x191)),
        ];
        insert(&connection, 0x193, "NPC_", child);
        data[..4].copy_from_slice(&ACBS_LEVEL_OF_PLAYER.to_le_bytes());
        insert(&connection, 0x194, "NPC_", vec![(*b"ACBS", data)]);
        let relationship = [link(WOMAN), link(0x193), vec![1, 0, 0, 0], link(0x195)].concat();
        insert(&connection, 0x196, "RELA", vec![(*b"DATA", relationship)]);
        insert(&connection, 0x195, "ASTP", vec![(*b"DATA", link(1))]);
        connection
            .execute_batch(
                "INSERT INTO \"references\" VALUES
                    (768, 40, NULL, 403, 0, 0, 0, 0, NULL, NULL),
                    (769, 40, NULL, 404, 0, 0, 0, 0, NULL, NULL),
                    (770, 40, NULL, 272, 0, 0, 0, 0, NULL, NULL);",
            )
            .unwrap();
        let facts = EngineFacts::new(&connection, None, None);
        let [child, follower, woman] = [768, 769, 770].map(FormId);
        assert_eq!(facts.level(child), Some(12));
        assert_eq!(facts.level(follower), None);
        assert_eq!(facts.is_child(child), Some(true));
        assert_eq!(facts.protected_actor(child), Some(true));
        assert_eq!(facts.protected_actor(follower), Some(false));
        assert_eq!(facts.is_essential(child), Some(true));
        assert_eq!(facts.is_essential(follower), Some(false));
        assert_eq!(facts.is_ghost(child), Some(true));
        assert_eq!(facts.is_ghost(follower), Some(false));
        for (spell, known) in [(0x191, true), (0x192, true), (0x193, false)] {
            assert_eq!(facts.has_spell(child, FormId(spell)), Some(known));
        }

        assert_eq!(facts.parent_role(woman, child), Some(true));
        assert_eq!(facts.parent_role(child, woman), Some(false));
        assert_eq!(facts.parent_role(woman, follower), Some(false));
        assert_eq!(facts.parent_role(woman, FormId(0x999)), None);
        assert_eq!(facts.lowest_relationship_rank(child), Some(3));
        assert_eq!(facts.lowest_relationship_rank(woman), Some(3));
        assert_eq!(facts.lowest_relationship_rank(follower), Some(0));
        assert_eq!(facts.relationship_rank(child, woman), Some(3));
        assert_eq!(facts.relationship_rank(woman, child), Some(3));
        assert_eq!(facts.relationship_rank(woman, follower), Some(0));
        let mut scripts = WorldState::default();
        scripts.relationships.insert((769, 770), 4);
        scripts.globals.insert(0x197, 6.0);
        let changed = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(changed.lowest_relationship_rank(woman), Some(3));
        assert_eq!(changed.lowest_relationship_rank(follower), Some(4));
        assert_eq!(changed.relationship_rank(woman, follower), Some(4));
        assert_eq!(changed.global_value(FormId(0x197)), Some(6.0));
        let related =
            |other, kind: Option<u32>| facts.has_association(woman, other, kind.map(FormId));
        assert_eq!(related(child, None), Some(true));
        assert_eq!(related(child, Some(0x195)), Some(true));
        assert_eq!(related(child, Some(0x196)), Some(false));
        assert_eq!(related(follower, None), Some(false));
        assert_eq!(facts.has_any_association(woman, None), Some(true));
        assert_eq!(
            facts.has_any_association(child, Some(FormId(0x195))),
            Some(true)
        );
        assert_eq!(
            facts.has_any_association(woman, Some(FormId(0x196))),
            Some(false)
        );
        assert_eq!(facts.has_any_association(follower, None), Some(false));
        *facts.cache.relationships.borrow_mut() = Some(Relationships {
            incomplete: true,
            ..Relationships::default()
        });
        assert_eq!(facts.has_any_association(woman, None), None);
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn an_effect_with_conditions_leaves_the_answer_open() {
        const ABILITY_SPELL: u32 = 0x7000;
        const LOST: u32 = 0x7001;
        const FIGHTER: u32 = 0x7002;
        const ALWAYS: u32 = 0x7003;
        const SOMETIMES: u32 = 0x7004;
        let connection = pack();
        let mut kind = vec![0; SPELL_TYPE];
        kind.extend(link(ABILITY));
        let actor = |spell| {
            vec![
                (*b"ACBS", acbs(false, 0)),
                (*b"RNAM", link(NORD)),
                (*b"SPLO", link(spell)),
            ]
        };
        insert(&connection, FIGHTER, "NPC_", actor(ABILITY_SPELL));
        insert(&connection, FIGHTER + 0x100, "NPC_", actor(LOST));
        let effects = vec![
            (*b"SPIT", kind.clone()),
            (*b"EFID", link(SOMETIMES)),
            (*b"CTDA", vec![0; 32]),
            (*b"EFID", link(ALWAYS)),
        ];
        insert(&connection, ABILITY_SPELL, "SPEL", effects);
        let effects = vec![(*b"SPIT", kind), (*b"EFID", link(ALWAYS))];
        insert(&connection, LOST, "SPEL", effects);
        connection
            .execute(
                "INSERT INTO condition_lists VALUES (?1, 'SPEL', 0, 'EFIT', 0, 0)",
                [LOST],
            )
            .unwrap();
        for (base, reference) in [(FIGHTER, INSIDE), (FIGHTER + 0x100, OUTSIDE)] {
            insert(&connection, reference, "ACHR", vec![]);
            connection
                .execute(
                    "UPDATE \"references\" SET base_form_id = ?1 WHERE id = ?2",
                    [base, reference],
                )
                .unwrap();
        }
        let facts = EngineFacts::new(&connection, None, None);
        for (reference, effect, answer) in [
            (INSIDE, ALWAYS, Some(true)),
            (INSIDE, SOMETIMES, None),
            (INSIDE, WOMAN, Some(false)),
            // The converter lost the conditions of this one.
            (OUTSIDE, ALWAYS, None),
            (OUTSIDE, WOMAN, Some(false)),
        ] {
            assert_eq!(
                facts.has_magic_effect(FormId(reference), FormId(effect)),
                answer,
                "{reference:X} {effect:X}"
            );
        }
        // The keyword of an effect counts also while the conditions of the effect fail.
        insert(&connection, ALWAYS, "MGEF", vec![(*b"KWDA", link(VOICE))]);
        insert(&connection, SOMETIMES, "MGEF", vec![(*b"KWDA", link(NORD))]);
        let facts = EngineFacts::new(&connection, None, None);
        for (reference, keyword, answer) in [
            (INSIDE, NORD, Some(true)),
            (INSIDE, WOMAN, Some(false)),
            (OUTSIDE, VOICE, Some(true)),
            (OUTSIDE, NORD, Some(false)),
        ] {
            assert_eq!(
                facts.has_magic_effect_keyword(FormId(reference), FormId(keyword)),
                answer,
                "{reference:X} {keyword:X}"
            );
        }
    }

    #[test]
    fn an_inventory_with_an_entry_without_a_record_stays_unknown() {
        let connection = pack_with_items();
        let entry = |id: u32| [link(id), link(1)].concat();
        let chest = vec![(*b"CNTO", entry(KEY)), (*b"CNTO", entry(0x7777))];
        connection
            .execute("DELETE FROM records WHERE form_id = ?1", [CHEST])
            .unwrap();
        insert(&connection, CHEST, "CONT", chest);
        let facts = EngineFacts::new(&connection, None, None);
        // The missing record can be a list that holds any of them.
        for item in [KEY, GEM] {
            assert_eq!(facts.start_items(FormId(IN_CHEST), FormId(item)), None);
        }
    }

    #[test]
    fn a_scan_that_failed_is_no_answer_and_is_tried_again() {
        let connection = pack();
        let facts = EngineFacts::new(&connection, None, None);
        let rename = |from: &str, to: &str| {
            let sql = format!("ALTER TABLE \"{from}\" RENAME TO \"{to}\"");
            connection.execute_batch(&sql).unwrap();
        };
        rename("references", "away");
        assert_eq!(facts.dead_count(FormId(COPY)), None);
        assert!(!facts.take_faults().is_empty());
        rename("away", "references");
        assert_eq!(facts.dead_count(FormId(COPY)), Some(0));
    }

    #[test]
    fn a_relationship_is_known_unless_it_has_two_records() {
        let pair = |one: u32, two: u32| {
            let mut data = [link(one), link(two)].concat();
            data.extend([1, 0, 0, 0, 0, 0, 0, 0]);
            vec![(*b"DATA", data)]
        };
        let (woman, copy) = (FormId(OUTSIDE), FormId(INSIDE));
        for (second, rank) in [
            (None, Some(3)),
            (Some(vec![(*b"DATA", vec![0; 3])]), Some(3)),
            (Some(pair(COPY, WOMAN)), None),
        ] {
            let connection = pack();
            insert(&connection, 0x7000, "RELA", pair(WOMAN, COPY));
            let second_is_absent = second.is_none();
            if let Some(fields) = second {
                insert(&connection, 0x7001, "RELA", fields);
            }
            let facts = EngineFacts::new(&connection, None, None);
            assert_eq!(facts.relationship_rank(woman, copy), rank);
            assert_eq!(
                facts.has_association(woman, copy, None),
                rank.map(|_| false)
            );
            // The broken record can be about one of them and somebody else.
            let all = second_is_absent.then_some(false);
            assert_eq!(facts.has_any_association(woman, None), all);
        }
    }

    #[test]
    fn a_placement_can_have_several_reference_types() {
        let connection = pack();
        let types = vec![
            (*b"XLRT", [link(KEYWORD), link(VOICE)].concat()),
            (*b"XLRT", link(NORD)),
        ];
        insert(&connection, OUTSIDE, "ACHR", types);
        let facts = EngineFacts::new(&connection, None, None);
        for (kind, answer) in [(KEYWORD, true), (VOICE, true), (NORD, true), (TOWN, false)] {
            assert_eq!(
                facts.has_reference_type(FormId(OUTSIDE), FormId(kind)),
                Some(answer)
            );
        }
    }

    #[test]
    fn a_script_completes_a_quest_whose_conditions_were_lost() {
        let connection = pack();
        let mut scripts = WorldState::default();
        let quest = FormId(QUEST);
        let facts = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(facts.is_quest_completed(quest), None);
        let done = QuestState {
            completed: true,
            ..QuestState::default()
        };
        scripts.quests.insert(QUEST, done);
        let facts = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(facts.is_quest_completed(quest), Some(true));
    }

    #[test]
    fn actor_values_come_from_the_records_unless_an_ability_changes_them() {
        const FIGHTER: u32 = 0x150;
        const BRAVERY: u32 = 0x151;
        const COURAGE: u32 = 0x152;
        const FRIGHT: u32 = 0x153;
        let connection = pack();
        let effect = |value: i32| {
            let mut data = vec![0; 152];
            data[0x44..0x48].copy_from_slice(&value.to_le_bytes());
            data[0x58..0x5C].copy_from_slice(&(-1_i32).to_le_bytes());
            vec![(*b"DATA", data)]
        };
        let spell = |kind: u8, effect| {
            let mut data = vec![0; 36];
            data[SPELL_TYPE] = kind;
            vec![(*b"SPIT", data), (*b"EFID", link(effect))]
        };
        insert(&connection, COURAGE, "MGEF", effect(1));
        insert(&connection, BRAVERY, "SPEL", spell(4, COURAGE));
        // A spell that is no ability has to be cast first.
        insert(&connection, FRIGHT, "SPEL", spell(0, WOMAN));
        let fighter = vec![
            (*b"ACBS", acbs(false, 0)),
            (*b"RNAM", link(NORD)),
            (*b"AIDT", vec![2, 3, 50, 0, 0, 1]),
            (*b"SPLO", link(BRAVERY)),
            (*b"SPLO", link(FRIGHT)),
        ];
        insert(&connection, FIGHTER, "NPC_", fighter);
        insert(&connection, INSIDE, "ACHR", vec![]);
        connection
            .execute(
                "UPDATE \"references\" SET base_form_id = ?1 WHERE id = ?2",
                [FIGHTER, INSIDE],
            )
            .unwrap();
        let facts = EngineFacts::new(&connection, None, None);
        let fighter = FormId(INSIDE);
        assert_eq!(facts.actor_value(fighter, 0), Some(2.0));
        assert_eq!(facts.base_actor_value(fighter, 1), Some(3.0));
        assert_eq!(facts.actor_value(fighter, 1), None);
        assert_eq!(facts.actor_value(fighter, 73), Some(0.0));
        // The skills depend on the class.
        assert_eq!(facts.actor_value(fighter, 17), None);
        assert_eq!(facts.actor_value_part(fighter, 24), Some(1.0));
        assert_eq!(facts.actor_value_part(fighter, 17), None);

        // A script sets the base and adds to it. The ability still leaves the sum open.
        let mut scripts = WorldState::default();
        let number = |name| actor_value_number(name).unwrap();
        assert_eq!(number("WaitingForPlayer"), 95);
        assert_eq!(number("health"), 24);
        assert_eq!(actor_value_number("Variable11"), None);
        assert_eq!(actor_value_number("Variable2147483647"), None);
        for (name, base) in [
            ("Aggression", 1.0),
            ("Confidence", 0.0),
            ("Variable07", 4.0),
        ] {
            scripts.change_actor_value(INSIDE, number(name), Some(base), 0.0);
        }
        scripts.change_actor_value(INSIDE, 73, None, 2.0);
        let changed = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(changed.actor_value(fighter, 0), Some(1.0));
        assert_eq!(changed.base_actor_value(fighter, 1), Some(0.0));
        assert_eq!(changed.actor_value(fighter, 1), None);
        assert_eq!(changed.actor_value(fighter, 73), Some(2.0));
        assert_eq!(changed.base_actor_value(fighter, 73), Some(0.0));
        assert_eq!(changed.actor_value(fighter, 74), Some(4.0));

        assert_eq!(facts.has_magic_effect(fighter, FormId(COURAGE)), Some(true));
        assert_eq!(facts.has_magic_effect(fighter, FormId(WOMAN)), Some(false));
        assert_eq!(facts.is_undead(fighter), Some(false));
        assert_eq!(facts.package(fighter), Some(None));
        assert_eq!(facts.allows_world_interactions(fighter), Some(false));
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn a_location_lists_its_references_by_type() {
        const CAMP: u32 = 0x160;
        const BOSS: u32 = 0x161;
        let connection = pack();
        let entry = |reference| [link(BOSS), link(reference), vec![0; 8]].concat();
        let both = [entry(INSIDE), entry(OUTSIDE)].concat();
        insert(&connection, CAMP, "LCTN", vec![(*b"LCSR", entry(INSIDE))]);
        insert(&connection, CAMP + 0x100, "LCTN", vec![(*b"LCSR", both)]);
        insert(&connection, INSIDE, "ACHR", vec![]);
        insert(&connection, OUTSIDE, "ACHR", vec![]);
        let facts = EngineFacts::new(&connection, None, None);
        let [camp, both, boss] = [CAMP, CAMP + 0x100, BOSS].map(FormId);
        assert_eq!(facts.location_has_reference_type(camp, boss), Some(true));
        assert_eq!(facts.location_has_reference_type(camp, camp), Some(false));
        // The town of this reference lists nothing.
        let inside = FormId(INSIDE);
        assert_eq!(facts.location_has_reference_type(inside, boss), Some(false));
        assert_eq!(facts.reference_count(camp, boss, LifeState::Alive), Some(1));
        assert_eq!(facts.reference_count(camp, boss, LifeState::Dead), Some(0));
        // One of the two starts disabled.
        assert_eq!(facts.reference_count(both, boss, LifeState::Alive), None);
        let find = |location| {
            let one = Candidate::InLocation {
                location,
                kind: BOSS,
            };
            facts.alias_candidate(one, AliasFlags::default())
        };
        assert_eq!(find(CAMP), Some(INSIDE));
        assert_eq!(find(CAMP + 0x100), None);

        // One of the two starts disabled. Only an alias that names it takes it as it is.
        let several = Candidate::SeveralInLocation {
            location: CAMP + 0x100,
            kind: BOSS,
        };
        let named = Candidate::Reference(OUTSIDE);
        let allowed = AliasFlags(0x80);
        assert_eq!(facts.alias_candidate(several, AliasFlags::default()), None);
        assert_eq!(facts.alias_candidate(several, allowed), Some(2));
        assert_eq!(
            facts.alias_candidate(named, AliasFlags::default()),
            Some(OUTSIDE)
        );
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn an_actor_does_nothing_until_the_engine_can_act() {
        let connection = pack_with_quests();
        let facts = EngineFacts::new(&connection, None, None);
        let [actor, player] = [INSIDE, PLAYER_REFERENCE].map(FormId);
        for reference in [actor, player] {
            assert_eq!(facts.activity(reference, Activity::Sneaking), Some(0.0));
            assert_eq!(facts.sitting(reference), Some(0));
            assert_eq!(facts.is_talking_to_player(reference), Some(false));
            assert_eq!(facts.crime_gold(reference, None, Crimes::All), Some(0));
        }
        for reference in [actor, player] {
            assert_eq!(facts.equipped_item_type(reference, 1), Some(0));
            assert_eq!(facts.equipped_shout(reference), Some(None));
            let has = facts.equipped_spell_has_keyword(reference, 0, FormId(NORD));
            assert_eq!(has, Some(false));
        }
        assert_eq!(facts.equipped_shout(FormId(0x999)), None);
        assert_eq!(facts.is_tempering_enchanted_item(), Some(false));
        // The player can walk.
        assert_eq!(facts.activity(actor, Activity::Moving), Some(0.0));
        assert_eq!(facts.activity(player, Activity::Moving), None);
        // A race is no actor.
        assert_eq!(facts.activity(FormId(NORD), Activity::Sneaking), None);
        assert_eq!(facts.is_talking_to_player(FormId(0x999)), None);

        assert_eq!(facts.is_scene_playing(FormId(SCENE)), Some(false));
        assert_eq!(
            facts.is_scene_action_complete(FormId(SCENE), 1),
            Some(false)
        );
        assert_eq!(facts.is_scene_playing(FormId(QUEST)), None);
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn clothes_are_not_worn_by_someone_without_them() {
        const ARMOR: u32 = 0x170;
        let connection = pack_with_quests();
        insert(&connection, ARMOR, "ARMO", vec![]);
        insert(&connection, ARMOR + 1, "WEAP", vec![]);
        let facts = EngineFacts::new(&connection, None, None);
        let player = FormId(PLAYER_REFERENCE);
        let count = facts.item_count(player, FormId(ARMOR));
        let has_none = count.filter(|count| *count == ItemCount::default());
        let worn = facts.is_equipped(player, FormId(ARMOR));
        assert_eq!(worn, has_none.map(|_| false));
        assert_eq!(facts.is_equipped(player, FormId(ARMOR + 1)), Some(false));
        assert_eq!(facts.is_equipped(player, FormId(0x999)), None);
    }

    #[test]
    fn clothes_with_a_keyword_can_come_from_the_outfit_or_a_script() {
        const ARMOR: u32 = 0x170;
        const OUTFIT: u32 = 0x171;
        const MADE_FROM: u32 = 0x172;
        let connection = pack_with_quests();
        let kind = (*b"KWDA", link(KEYWORD));
        insert(&connection, ARMOR, "ARMO", vec![kind]);
        insert(
            &connection,
            MADE_FROM,
            "ARMO",
            vec![(*b"TNAM", link(ARMOR))],
        );
        insert(
            &connection,
            OUTFIT,
            "OTFT",
            vec![(*b"INAM", link(MADE_FROM))],
        );
        let actor = |outfit: Option<u32>| {
            let mut fields = vec![(*b"ACBS", acbs(true, 0)), (*b"RNAM", link(NORD))];
            fields.extend(outfit.map(|outfit| (*b"DOFT", link(outfit))));
            fields
        };
        insert(&connection, 0x174, "NPC_", actor(None));
        insert(&connection, 0x175, "NPC_", actor(Some(OUTFIT)));
        for at in [0x174, 0x175] {
            let place = format!(
                "INSERT INTO \"references\" VALUES ({}, 40, NULL, {at}, 0, 0, 0, 0, NULL, NULL);",
                at + 4
            );
            connection.execute_batch(&place).unwrap();
            insert(&connection, at + 4, "ACHR", vec![]);
        }
        let [bare, dressed] = [0x178, 0x179].map(FormId);
        let facts = EngineFacts::new(&connection, None, None);
        let worn = |facts: &EngineFacts, who| facts.worn_with_keyword(who, FormId(KEYWORD));
        assert_eq!(worn(&facts, bare), Some(0));
        assert_eq!(worn(&facts, dressed), None);
        assert_eq!(facts.worn_with_keyword(dressed, FormId(0x999)), Some(0));
        let mut scripts = WorldState::default();
        scripts.items.insert((bare.0, ARMOR), 1);
        let facts = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(worn(&facts, bare), None);
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn locks_doors_and_markers_come_from_the_placed_reference() {
        const DOOR: u32 = 0x180;
        let connection = pack();
        connection
            .execute_batch(
                "CREATE TABLE reference_details(reference_id INTEGER PRIMARY KEY,
                    lock_level INTEGER, open_by_default INTEGER, map_marker INTEGER,
                    map_marker_flags INTEGER);
                 INSERT INTO \"references\" VALUES
                    (400, 40, NULL, 384, 0, 0, 0, 0, NULL, NULL),
                    (401, 40, NULL, 384, 0, 0, 0, 0, NULL, NULL),
                    (402, 40, NULL, 385, 0, 0, 0, 0, NULL, NULL),
                    (403, 40, NULL, 385, 0, 0, 0, 0, NULL, NULL);
                 INSERT INTO reference_details VALUES (400, 25, 0, 0, NULL),
                    (401, NULL, 1, 0, NULL), (402, NULL, 0, 1, 1), (403, NULL, 0, 1, 2);",
            )
            .unwrap();
        insert(&connection, DOOR, "DOOR", vec![]);
        insert(&connection, DOOR + 1, "STAT", vec![]);
        let facts = EngineFacts::new(&connection, None, None);
        let [locked, open, seen, hidden, plain] = [400, 401, 402, 403, OUTSIDE].map(FormId);
        assert_eq!(facts.is_locked(locked), Some(true));
        assert_eq!(facts.is_locked(open), Some(false));
        assert_eq!(facts.is_locked(plain), Some(false));
        assert_eq!(facts.is_locked(FormId(0x999)), None);
        assert_eq!(facts.open_state(locked), Some(3));
        assert_eq!(facts.open_state(open), Some(1));
        assert_eq!(facts.open_state(seen), Some(0));
        assert_eq!(facts.map_marker(seen), Some(1));
        assert_eq!(facts.map_marker(hidden), Some(0));
        assert_eq!(facts.map_marker(open), Some(0));
        assert_eq!(facts.destruction_stage(open), Some(0));

        let mut scripts = WorldState::default();
        scripts.locked.insert(400, false);
        scripts.map_markers.insert(403);
        let facts = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(facts.is_locked(locked), Some(false));
        assert_eq!(facts.map_marker(hidden), None);
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn regions_and_flight_heights_come_from_the_place() {
        let connection = pack();
        connection
            .execute_batch(
                "CREATE TABLE cell_regions(cell_id INTEGER, region_id INTEGER);
                 INSERT INTO cell_regions VALUES (51, 700);",
            )
            .unwrap();
        let facts = EngineFacts::new(&connection, None, None);
        let [inside, outside] = [INSIDE, OUTSIDE].map(FormId);
        assert_eq!(facts.is_cell_in_region(outside, FormId(700)), Some(true));
        assert_eq!(facts.is_cell_in_region(outside, FormId(701)), Some(false));
        assert_eq!(facts.is_cell_in_region(inside, FormId(700)), Some(false));
        assert_eq!(facts.has_flight_heights(inside), Some(false));
        assert_eq!(facts.has_flight_heights(outside), Some(false));
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn the_class_of_an_actor_says_whether_it_is_a_guard() {
        const FIRST: u32 = 0x180;
        let connection = pack();
        for (at, flags) in [(0, GUARD_CLASS), (1, 0)] {
            let mut data = vec![0; CLASS_FLAGS];
            data.push(flags);
            insert(&connection, FIRST + at, "CLAS", vec![(*b"DATA", data)]);
            let class = link(FIRST + at);
            let traits = (*b"ACBS", acbs(false, 0));
            let actor = vec![traits, (*b"CNAM", class)];
            insert(&connection, FIRST + 2 + at, "NPC_", actor);
            let place = format!(
                "INSERT INTO \"references\" VALUES ({}, 40, NULL, {}, 0, 0, 0, 0, NULL, NULL);",
                FIRST + 4 + at,
                FIRST + 2 + at
            );
            connection.execute_batch(&place).unwrap();
            insert(&connection, FIRST + 4 + at, "ACHR", vec![]);
        }
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.is_guard(FormId(FIRST + 4)), Some(true));
        assert_eq!(facts.is_guard(FormId(FIRST + 5)), Some(false));
        assert_eq!(facts.is_guard(FormId(0x999)), None);
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn direct_ownership_distinguishes_absent_and_broken_links() {
        let connection = pack();
        insert(&connection, INSIDE, "REFR", vec![(*b"XOWN", link(GUARDS))]);
        insert(&connection, OUTSIDE, "REFR", vec![]);
        insert(&connection, GUARD, "ACHR", vec![(*b"XOWN", vec![0])]);
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(
            facts.direct_owner(FormId(INSIDE)),
            Some(Some(FormId(GUARDS)))
        );
        assert_eq!(facts.direct_owner(FormId(OUTSIDE)), Some(None));
        assert_eq!(facts.direct_owner(FormId(GUARD)), None);
        assert_eq!(facts.direct_owner(FormId(0x999)), None);
    }

    #[test]
    fn placement_angles_and_base_types_need_known_references() {
        let connection = pack();
        connection
            .execute_batch(
                r#"
            ALTER TABLE "references" ADD COLUMN rot_x REAL;
            ALTER TABLE "references" ADD COLUMN rot_y REAL;
            ALTER TABLE "references" ADD COLUMN rot_z REAL;
            UPDATE "references" SET rot_x=0, rot_y=0, rot_z=1.5707963267948966 WHERE id=512;
        "#,
            )
            .unwrap();
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.object_type(FormId(INSIDE)), Some(43));
        assert_eq!(facts.object_type(FormId(0x999)), None);
        assert_eq!(facts.angles(FormId(INSIDE)), Some([0.0, 0.0, 90.0]));
        assert_eq!(facts.angles(FormId(OUTSIDE)), None);
        assert_eq!(facts.angles(FormId(PLAYER_REFERENCE)), None);
        assert!(facts.take_faults().is_empty());
    }

    #[test]
    fn distances_need_one_space() {
        let connection = pack();
        connection
            .execute_batch(
                "ALTER TABLE \"references\" ADD COLUMN pos_z REAL;
                 UPDATE \"references\" SET pos_z = 0;
                 UPDATE \"references\" SET pos_x = 3, pos_y = 4, pos_z = 12 WHERE id = 514;",
            )
            .unwrap();
        let facts = EngineFacts::new(&connection, None, None);
        let [inside, outside, guard] = [INSIDE, OUTSIDE, GUARD].map(FormId);
        assert_eq!(facts.distance(inside, guard), Some(13.0));
        assert_eq!(facts.height_difference(inside, guard), Some(12.0));
        assert_eq!(facts.height_difference(guard, inside), Some(-12.0));
        assert_eq!(facts.distance(inside, outside), None);
        assert_eq!(facts.distance(inside, FormId(PLAYER_REFERENCE)), None);
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn the_weather_and_random_numbers_come_from_the_caller() {
        let connection = pack();
        let mut rain = vec![0; 19];
        rain[WEATHER_FLAGS] = 0x14;
        insert(&connection, 0x1A0, "WTHR", vec![(*b"DATA", rain)]);
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.weather(), None);
        assert_eq!(facts.weather_share(WeatherKind::Rainy), None);
        assert_eq!(facts.random_percent(), None);

        let facts = facts.with_weather(Some(0x1A0)).with_random_numbers(7);
        assert_eq!(facts.weather(), Some(FormId(0x1A0)));
        assert_eq!(facts.weather_share(WeatherKind::Rainy), Some(1.0));
        assert_eq!(facts.weather_share(WeatherKind::Snowy), Some(0.0));
        assert_eq!(facts.weather_share(WeatherKind::Pleasant), Some(0.0));
        let rolls: Vec<_> = (0..2000).map(|_| facts.random_percent().unwrap()).collect();
        assert!(
            rolls
                .iter()
                .all(|roll| (0.0..100.0).contains(roll) && roll.fract() == 0.0)
        );
        assert!(rolls.contains(&0.0) && rolls.contains(&99.0));
        let again = EngineFacts::new(&connection, None, None).with_random_numbers(7);
        assert_eq!(again.random_percent(), Some(rolls[0]));
    }

    #[test]
    fn a_placed_corpse_leaves_the_number_of_dead_open() {
        let connection = pack_with_items();
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.dead_count(FormId(MERCHANT)), None);
        assert_eq!(facts.dead_count(FormId(COPY)), Some(0));
        assert_eq!(facts.dead_count(FormId(CHEST)), None);
    }

    #[test]
    fn a_unique_actor_needs_one_placed_reference() {
        let connection = pack_with_quests();
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.placed_actor(COPY), Some(INSIDE));
        assert_eq!(facts.placed_actor(LEVELED), None);
        connection
            .execute_batch(
                "INSERT INTO \"references\" VALUES (515, 40, NULL, 273, 0, 0, 0, 0, NULL, NULL);",
            )
            .unwrap();
        insert(&connection, 515, "ACHR", vec![]);
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.placed_actor(COPY), None);
    }

    #[test]
    fn a_quest_variable_starts_with_its_property_or_the_value_of_the_script() {
        let connection = pack_with_quests();
        connection
            .execute_batch(
                "CREATE TABLE scripts(form_id INTEGER, script_name TEXT);
                 CREATE TABLE script_properties(form_id INTEGER, script_name TEXT,
                    property_index INTEGER, name TEXT, property_type INTEGER, status INTEGER,
                    value_count INTEGER);
                 CREATE TABLE script_property_values(form_id INTEGER, script_name TEXT,
                    property_index INTEGER, value_index INTEGER, object_form_id INTEGER,
                    alias_id INTEGER, string_value TEXT, integer_value INTEGER,
                    float_bits INTEGER, boolean_value INTEGER);
                 INSERT INTO scripts VALUES (320, 'child'), (321, 'child'), (321, 'base'),
                    (322, 'missing');
                 INSERT INTO script_properties VALUES (320, 'child', 0, 'Count', 3, 1, 1),
                    (322, 'missing', 0, 'Open', 5, 1, 1);
                 INSERT INTO script_property_values VALUES
                    (320, 'child', 0, 0, NULL, NULL, NULL, 7, NULL, NULL),
                    (322, 'missing', 0, 0, NULL, NULL, NULL, NULL, NULL, 1);",
            )
            .unwrap();
        let folder = tempfile::tempdir().unwrap();
        for (name, parent, types, values) in [
            (
                "child",
                "base",
                "[\"::Count_var\"] = \"int\", ready = \"bool\", [\"::Who_var\"] = \"actor\"",
                "[\"::Count_var\"] = 3, ready = true",
            ),
            (
                "base",
                "",
                "Pace = \"float\", unset = \"int\"",
                "Pace = 1.5",
            ),
        ] {
            let text = format!(
                "local Script = {{}}\nScript.__index = Script\nScript.__name = \"{name}\"\n\
                 Script.__parent = \"{parent}\"\nScript.__autoState = \"\"\n\
                 Script.__types = {{ {types} }}\n\
                 function Script.new(runtime) return setmetatable({{ __runtime = runtime, {values} }}, Script) end\n\
                 return Script\n"
            );
            std::fs::write(folder.path().join(format!("{name}.luau")), text).unwrap();
        }
        let defaults = ScriptDefaults::new(folder.path()).unwrap();
        let facts = EngineFacts::new(&connection, None, None).with_script_defaults(&defaults);
        let value = |quest, name| facts.quest_variable(FormId(quest), name);
        assert_eq!(value(RUNNING, "::count_VAR"), Some(7.0));
        assert_eq!(value(RUNNING, "Ready"), Some(1.0));
        assert_eq!(value(RUNNING, "pace"), Some(1.5));
        assert_eq!(value(RUNNING, "unset"), Some(0.0));
        assert_eq!(value(RUNNING, "::Who_var"), None);
        assert_eq!(value(RUNNING, "nothing"), None);
        // No property here, so the value of the script counts.
        assert_eq!(value(WAITING, "::Count_var"), Some(3.0));
        // Two scripts of the quest have it.
        assert_eq!(value(WAITING, "Pace"), None);
        assert_eq!(value(DOUBTFUL, "::Open_var"), Some(1.0));
        assert_eq!(facts.take_faults(), Vec::<String>::new());

        // The reference has its own value for one property, and another spelling of the script.
        connection
            .execute_batch(
                "INSERT INTO scripts VALUES (273, 'child'), (273, 'missing'), (512, 'Child');
                 INSERT INTO script_properties VALUES (273, 'child', 0, 'Count', 3, 1, 1),
                    (273, 'missing', 0, 'Open', 5, 1, 1), (512, 'Child', 0, 'Count', 3, 1, 1);
                 INSERT INTO script_property_values VALUES
                    (273, 'child', 0, 0, NULL, NULL, NULL, 8, NULL, NULL),
                    (273, 'missing', 0, 0, NULL, NULL, NULL, NULL, NULL, 1),
                    (512, 'Child', 0, 0, NULL, NULL, NULL, 9, NULL, NULL);",
            )
            .unwrap();
        let value = |name| facts.script_variable(FormId(INSIDE), name);
        assert_eq!(value("::Count_var"), Some(9.0));
        assert_eq!(value("::Open_var"), Some(1.0));
        assert_eq!(value("nothing"), None);

        // Their scripts ran.
        let mut scripts = WorldState::default();
        scripts.attach([INSIDE, RUNNING]);
        let changed =
            EngineFacts::new(&connection, Some(&scripts), None).with_script_defaults(&defaults);
        let [inside, running, waiting] = [INSIDE, RUNNING, WAITING].map(FormId);
        assert_eq!(changed.script_variable(inside, "::Count_var"), None);
        assert_eq!(changed.quest_variable(running, "::Count_var"), None);
        assert_eq!(changed.quest_variable(waiting, "::Count_var"), Some(3.0));

        let without = EngineFacts::new(&connection, None, None);
        assert_eq!(
            without.quest_variable(FormId(RUNNING), "::Count_var"),
            Some(7.0)
        );
        assert_eq!(without.quest_variable(FormId(RUNNING), "Ready"), None);
    }

    #[test]
    fn lists_come_in_order_and_an_undecoded_one_has_no_conditions() {
        let connection = pack();
        let lists = load_lists(&connection, QUEST).unwrap();
        assert_eq!(lists.len(), 2);
        assert_eq!((lists[0].index, &lists[0].after), (0, &None));
        assert_eq!(lists[1].after, Some(("QSDT".to_owned(), 3)));
        assert_eq!(lists[1].items, None);
        let items = lists[0].items.as_ref().unwrap();
        assert_eq!(items[0].comparison, Comparison::Value(1.0));
        assert_eq!(items[0].flags, Flags::OR);
        assert_eq!(items[1].comparison, Comparison::Global(FormId(GLOBAL)));
        // The global of the last condition is gone, and its first parameter too.
        assert_eq!(items[3].comparison, Comparison::Missing);
        assert_eq!(
            items[3].parameters[0],
            Parameter {
                raw: None,
                form: None,
                text: Some("text".to_owned())
            }
        );
        assert_eq!(items[3].run_on, RunOn::Reference);
        assert_eq!(items[3].reference, Some(FormId(OUTSIDE)));
        assert_eq!(items[3].run_on_argument, 7);

        let perk = load_lists(&connection, PERK).unwrap();
        assert_eq!((perk.len(), &perk[0].items), (1, &None));
        // The other perk is complete and has no conditions.
        assert_eq!(load_lists(&connection, PERK + 1).unwrap(), []);
    }

    #[test]
    fn a_pack_without_condition_lists_is_an_error() {
        let connection = Connection::open_in_memory().unwrap();
        let error = load_lists(&connection, QUEST).unwrap_err();
        assert!(error.contains("older converter"), "{error}");
    }

    #[test]
    fn a_quest_that_lost_a_field_keeps_its_conditions_but_has_no_known_start() {
        const DAMAGED: u32 = 0x180;
        let connection = pack();
        insert(&connection, DAMAGED, "QUST", vec![(*b"DNAM", vec![0; 12])]);
        let start = || EngineFacts::new(&connection, None, None).quest_start(DAMAGED);
        let add = |row: &str| {
            let row = format!("INSERT INTO condition_lists VALUES ({DAMAGED}, 'QUST', {row})");
            connection.execute(&row, []).unwrap();
        };
        add("0, NULL, NULL, 1");
        assert!(start().is_some());
        add("2, 'ENAM', NULL, 0");
        assert!(start().is_none());
        let lists = load_lists(&connection, DAMAGED).unwrap();
        assert!(matches!(&lists[..], [ConditionList { items: Some(_), .. }]));
    }

    #[test]
    fn records_answer_for_an_actor_and_its_templates() {
        let connection = pack();
        let facts = EngineFacts::new(&connection, None, None);
        for reference in [INSIDE, OUTSIDE].map(FormId) {
            assert_eq!(facts.sex(reference), Some(Sex::Female));
            assert_eq!(facts.race(reference), Some(Some(FormId(NORD))));
            assert_eq!(facts.voice_type(reference), Some(Some(FormId(VOICE))));
        }
        assert_eq!(facts.base_record(FormId(INSIDE)), Some(FormId(COPY)));
        assert_eq!(
            facts.has_keyword(FormId(OUTSIDE), FormId(KEYWORD)),
            Some(true)
        );
        // Only the traits come from the template, not the keywords.
        assert_eq!(
            facts.has_keyword(FormId(INSIDE), FormId(KEYWORD)),
            Some(false)
        );
        assert_eq!(
            facts.has_keyword(FormId(INSIDE), FormId(RACE_KEYWORD)),
            Some(true)
        );
        // The player has no record of a reference.
        let fields = vec![(*b"ACBS", acbs(false, 0)), (*b"KWDA", link(KEYWORD))];
        insert(&connection, PLAYER_BASE, "NPC_", fields);
        assert_eq!(
            facts.form_has_keyword(PLAYER_REFERENCE, KEYWORD),
            Some(true)
        );
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn an_actor_that_a_leveled_list_picks_is_unknown() {
        let connection = pack();
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.base_record(FormId(GUARD)), None);
        assert_eq!(facts.sex(FormId(GUARD)), None);
        assert_eq!(facts.race(FormId(GUARD)), None);
    }

    #[test]
    fn factions_come_from_the_actor_record_unless_a_script_set_a_rank() {
        let connection = pack();
        let mut scripts = WorldState::default();
        scripts.factions.insert((OUTSIDE, GUARDS), Some(4));
        scripts.factions.insert((OUTSIDE, NORD), Some(1000));
        // A script removed the actor from a faction of its record.
        scripts.factions.insert((OUTSIDE, TRADERS), None);
        let rank = |facts: &EngineFacts<'_>, reference, faction| {
            facts.faction_rank(FormId(reference), FormId(faction))
        };
        let authored = EngineFacts::new(&connection, None, None);
        assert_eq!(rank(&authored, OUTSIDE, GUARDS), Some(Some(2)));
        assert_eq!(rank(&authored, OUTSIDE, TRADERS), Some(Some(-1)));
        assert_eq!(rank(&authored, OUTSIDE, NORD), Some(None));
        // The template provides the factions.
        assert_eq!(rank(&authored, INSIDE, GUARDS), Some(Some(2)));
        // A leveled list picks the actor.
        assert_eq!(rank(&authored, GUARD, GUARDS), None);

        let changed = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(rank(&changed, OUTSIDE, GUARDS), Some(Some(4)));
        assert_eq!(rank(&changed, OUTSIDE, TRADERS), Some(None));
        assert_eq!(rank(&changed, OUTSIDE, NORD), None);
        assert_eq!(rank(&changed, INSIDE, GUARDS), Some(Some(2)));
        assert_eq!(changed.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn a_record_finds_the_quest_that_its_conditions_belong_to() {
        let connection = pack();
        let facts = EngineFacts::new(&connection, None, None);
        for (owner, kind) in [
            (QUEST, "QUST"),
            (LINE, "INFO"),
            (PACKAGE, "PACK"),
            (SCENE, "SCEN"),
        ] {
            let quest = facts.owning_quest(owner, kind);
            assert_eq!(quest, Some(FormId(QUEST)), "{kind}");
        }
        // This package has a quest only as an input of its template.
        assert_eq!(facts.owning_quest(PACKAGE + 0x100, "PACK"), None);
        assert_eq!(facts.owning_quest(LINE + 1, "INFO"), None);
        assert_eq!(facts.owning_quest(NORD, "RACE"), None);
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn a_place_follows_the_position_and_the_parent_locations() {
        let connection = pack();
        let facts = EngineFacts::new(&connection, None, None);
        let (inside, outside) = (FormId(INSIDE), FormId(OUTSIDE));
        assert_eq!(facts.cell(inside), Some(FormId(40)));
        assert_eq!(facts.cell(outside), Some(FormId(51)));
        assert_eq!(facts.worldspace(inside), Some(None));
        assert_eq!(facts.worldspace(outside), Some(Some(FormId(WORLD))));
        assert_eq!(facts.is_in_location(inside, FormId(TOWN)), Some(true));
        assert_eq!(facts.is_in_location(inside, FormId(HOLD)), Some(true));
        // The cell outside has no location, so the one of the worldspace counts.
        assert_eq!(facts.is_in_location(outside, FormId(HOLD)), Some(true));
        assert_eq!(facts.is_in_location(outside, FormId(TOWN)), Some(false));
        assert_eq!(
            facts.location_has_keyword(inside, FormId(KEYWORD)),
            Some(true)
        );
        assert_eq!(
            facts.location_has_keyword(outside, FormId(KEYWORD)),
            Some(false)
        );
        // The engine does not say here where the player is.
        assert_eq!(facts.cell(FormId(PLAYER_REFERENCE)), None);
    }

    #[test]
    fn globals_and_form_lists_come_from_their_records() {
        let connection = pack();
        let facts = EngineFacts::new(&connection, None, Some(13.5));
        assert_eq!(facts.global_value(FormId(GLOBAL)), Some(2.5));
        assert_eq!(facts.global_value(FormId(GAME_HOUR)), Some(13.5));
        assert_eq!(facts.global_value(FormId(CALENDAR[0])), None);
        assert_eq!(facts.global_value(FormId(VOICE)), None);
        assert_eq!(
            facts.form_list(FormId(VOICES)),
            Some(vec![FormId(VOICE), FormId(NORD)])
        );
        assert_eq!(facts.form_list(FormId(VOICE)), Some(vec![FormId(VOICE)]));
        assert_eq!(facts.form_list(FormId(0x9999)), None);
    }

    #[test]
    fn a_broken_relationship_cannot_prove_an_empty_set() {
        let connection = pack();
        insert(&connection, 0x196, "RELA", vec![(*b"DATA", vec![1])]);
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.parent_role(FormId(OUTSIDE), FormId(INSIDE)), None);
        assert_eq!(facts.lowest_relationship_rank(FormId(OUTSIDE)), None);
        assert!(!facts.take_faults().is_empty());
    }

    #[test]
    fn a_broken_relationship_leaves_the_others_known() {
        let connection = pack();
        let relationship = [link(WOMAN), link(COPY), vec![1, 0, 0, 0], link(0)].concat();
        insert(&connection, 0x195, "RELA", vec![(*b"DATA", relationship)]);
        insert(&connection, 0x196, "RELA", vec![(*b"DATA", vec![1])]);
        insert(&connection, 0x197, "NPC_", vec![(*b"ACBS", acbs(false, 0))]);
        connection
            .execute_batch(
                "INSERT INTO \"references\" (id, cell_id, base_form_id) VALUES (768, 40, 407);",
            )
            .unwrap();
        for (reference, base) in [(INSIDE, WOMAN), (OUTSIDE, COPY)] {
            connection
                .execute(
                    "UPDATE \"references\" SET base_form_id = ?1 WHERE id = ?2",
                    [base, reference],
                )
                .unwrap();
        }
        let facts = EngineFacts::new(&connection, None, None);
        let [woman, copy, stranger] = [INSIDE, OUTSIDE, 768].map(FormId);
        assert_eq!(facts.relationship_rank(woman, copy), Some(3));
        assert_eq!(facts.has_association(woman, copy, None), Some(false));
        // Their record can be the broken one.
        assert_eq!(facts.relationship_rank(woman, stranger), None);
        assert_eq!(facts.has_association(woman, stranger, None), None);

        // This one names the pair, so either of the two can count.
        let unusable = [link(COPY), link(WOMAN), vec![1, 1, 0, 0], link(0)].concat();
        insert(&connection, 0x198, "RELA", vec![(*b"DATA", unusable)]);
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.relationship_rank(woman, copy), None);
        assert_eq!(facts.has_association(woman, copy, None), None);
    }

    #[test]
    fn the_calendar_follows_the_clock() {
        let connection = pack();
        let value = |number: f32| vec![(*b"FLTV", number.to_le_bytes().to_vec())];
        insert(&connection, CALENDAR[2], "GLOB", value(17.0));
        insert(&connection, GAME_DAYS_PASSED, "GLOB", value(1.0));
        let at = |days, hour| EngineFacts::new(&connection, None, Some(hour)).with_days(days);
        let [day, passed] = [CALENDAR[2], GAME_DAYS_PASSED].map(FormId);
        assert_eq!(at(Some(0.0), 6.0).global_value(day), Some(17.0));
        assert_eq!(at(Some(0.0), 6.0).global_value(passed), Some(1.25));
        assert_eq!(at(Some(3.0), 12.0).global_value(passed), Some(4.5));
        // The engine does not know how long a month is.
        assert_eq!(at(Some(3.0), 12.0).global_value(day), None);
        assert_eq!(at(None, 12.0).global_value(passed), None);
    }

    #[test]
    fn camera_and_model_readiness_use_the_captured_view() {
        use crate::physics::ControlledCamera;
        use crate::streaming::StreamingWorld;

        let mut world = World::new();
        let connection = pack();
        let facts = |view| EngineFacts::new(&connection, None, None).with_view(view);
        let before = ViewState::capture(&mut world);
        assert_eq!(facts(&before).first_person(), None);
        assert_eq!(facts(&before).loaded_3d(FormId(INSIDE)), None);
        world.init_resource::<StreamingWorld>();
        world.insert_resource(MoveMode::Walk);
        let camera = world.spawn((Camera::default(), ControlledCamera)).id();
        let mut walking = ViewState::capture(&mut world);
        walking.loaded = Some(HashSet::from([INSIDE]));
        world.insert_resource(MoveMode::Noclip);
        let flying = ViewState::capture(&mut world);
        assert_eq!(facts(&walking).first_person(), Some(true));
        assert_eq!(facts(&walking).loaded_3d(FormId(INSIDE)), Some(true));
        assert_eq!(facts(&walking).loaded_3d(FormId(OUTSIDE)), Some(false));
        assert_eq!(facts(&walking).loaded_3d(FormId(PLAYER_REFERENCE)), None);
        assert_eq!(facts(&walking).loaded_3d(FormId(0x999)), None);
        assert_eq!(facts(&flying).first_person(), Some(false));
        assert_eq!(facts(&flying).loaded_3d(FormId(INSIDE)), Some(false));
        world
            .entity_mut(camera)
            .get_mut::<Camera>()
            .unwrap()
            .is_active = false;
        assert_eq!(ViewState::capture(&mut world).first_person, None);
    }

    #[test]
    fn the_player_is_where_the_caller_says() {
        let connection = pack();
        let player = FormId(PLAYER_REFERENCE);
        let at = |interior, position| {
            EngineFacts::new(&connection, None, None).with_player(Some(PlayerPlace {
                interior,
                worldspace: WORLD,
                position,
            }))
        };
        let outside = at(None, [-10.0, 5000.0, 0.0]);
        assert_eq!(outside.cell(player), Some(FormId(51)));
        assert_eq!(outside.worldspace(player), Some(Some(FormId(WORLD))));
        assert_eq!(outside.location(player), Some(Some(FormId(HOLD))));
        assert_eq!(outside.is_in_interior(player), Some(false));
        assert_eq!(
            outside.position(player),
            Some((WORLD, [-10.0, 5000.0, 0.0]))
        );
        let inside = at(Some(40), [1.0, 2.0, 3.0]);
        assert_eq!(inside.cell(player), Some(FormId(40)));
        assert_eq!(inside.worldspace(player), Some(None));
        assert_eq!(inside.is_in_location(player, FormId(TOWN)), Some(true));
        assert_eq!(inside.is_in_interior(player), Some(true));
        assert_eq!(inside.position(player), Some((40, [1.0, 2.0, 3.0])));
        // Nobody placed the player there.
        assert_eq!(inside.placed_location(player), None);
        assert_eq!(inside.is_placed_in_location(player, FormId(TOWN)), None);
        // The persistent cell claims this place as well.
        assert_eq!(at(None, [9.0, 9.0, 0.0]).cell(player), Some(FormId(52)));
        // No cell of the pack is that far away.
        assert_eq!(at(None, [9e6, 0.0, 0.0]).cell(player), None);
    }

    #[test]
    fn package_data_comes_from_the_package_or_its_template() {
        const TEMPLATE: u32 = 0x700;
        const PACKAGE: u32 = 0x701;
        let connection = pack();
        let counted =
            |count: u32, template: u32| [count, template, 1].map(u32::to_le_bytes).concat();
        let target = |kind: u32, id: u32| [kind, id, 0].map(u32::to_le_bytes).concat();
        let kind = |name: &str| (*b"ANAM", [name.as_bytes(), b"\0"].concat());
        let tail = (*b"XNAM", vec![0]);
        // Before `PKCU` the tags mean something else.
        let of_template = vec![
            (*b"CNAM", link(NORD)),
            (*b"PKCU", counted(5, 0)),
            kind("Bool"),
            (*b"CNAM", vec![1]),
            kind("Int"),
            (*b"CNAM", 7_i32.to_le_bytes().to_vec()),
            kind("Location"),
            (*b"PLDT", vec![0; 12]),
            kind("SingleRef"),
            (*b"PTDA", target(6, 0)),
            kind("SingleRef"),
            (*b"PTDA", target(2, 5)),
            (*b"UNAM", vec![2]),
            (*b"UNAM", vec![4]),
            (*b"UNAM", vec![5]),
            (*b"UNAM", vec![6]),
            (*b"UNAM", vec![7]),
            tail.clone(),
            (*b"UNAM", vec![9]),
        ];
        let own = vec![
            (*b"PKCU", counted(3, TEMPLATE)),
            kind("Float"),
            (*b"CNAM", 1.5_f32.to_le_bytes().to_vec()),
            kind("SingleRef"),
            (*b"PTDA", target(0, 0x201)),
            kind("SingleRef"),
            (*b"PTDA", target(3, 0)),
            (*b"UNAM", vec![4]),
            (*b"UNAM", vec![8]),
            (*b"UNAM", vec![10]),
            tail,
        ];
        insert(&connection, TEMPLATE, "PACK", of_template);
        insert(&connection, PACKAGE, "PACK", own);
        let facts = EngineFacts::new(&connection, None, None);
        let package = FormId(PACKAGE);
        let numbers = [2, 4, 5, 9, -1].map(|input| facts.package_number(package, input));
        // The package replaces the whole number of its template.
        assert_eq!(numbers, [Some(1.0), Some(1.5), Some(0.0), None, None]);
        assert_eq!(facts.package_number(FormId(TEMPLATE), 4), Some(7.0));
        let actor = FormId(0x200);
        let scope = Scope {
            subject: Some(actor),
            package: Some(package),
            ..Scope::default()
        };
        connection
            .execute_batch(
                "CREATE TABLE reference_linked_refs(reference_id INTEGER, position INTEGER,
             keyword_id INTEGER, linked_ref_id INTEGER);
             INSERT INTO reference_linked_refs VALUES (512,0,NULL,513),(513,0,NULL,NULL);",
            )
            .unwrap();
        let empty = |id| {
            facts.null_package_data(
                Scope {
                    subject: Some(FormId(id)),
                    ..scope
                },
                10,
            )
        };
        assert_eq!(empty(INSIDE), Some(false));
        assert_eq!(empty(OUTSIDE), None);
        assert_eq!(empty(GUARD), Some(true));
        assert_eq!(facts.null_package_data(scope, 8), None);
        assert_eq!(facts.null_package_data(scope, 99), None);
        // The input for the actor itself needs the one that runs the package.
        let sights = ["sight.200.200=1", "sight.201.201=1"];
        let scenario = scenario::console_scenario(&sights).unwrap().unwrap();
        let seen = EngineFacts::new(&connection, None, None).with_scenario(scenario);
        let sees = |run_on, subject, input| {
            let item = ConditionItem {
                function: 27,
                parameters: [
                    Parameter {
                        raw: Some(input),
                        ..Parameter::default()
                    },
                    Parameter::default(),
                ],
                operator: Operator::Equal,
                comparison: Comparison::Value(0.0),
                flags: Flags::USE_PACKAGE_DATA,
                run_on,
                reference: None,
                run_on_argument: 0,
            };
            let scope = Scope {
                subject: Some(FormId(subject)),
                ..scope
            };
            use condition_rules::Facts;
            Functions(&seen).function(Call { item: &item, scope })
        };
        assert_eq!(sees(RunOn::Subject, INSIDE, 6), Ok(1.0));
        assert!(sees(RunOn::Target, OUTSIDE, 6).is_err());
        assert_eq!(sees(RunOn::Target, OUTSIDE, 8), Ok(1.0));
        let references = [6, 7, 8, 2].map(|input| facts.package_reference(scope, input));
        assert_eq!(
            references,
            [Some(Some(actor)), None, Some(Some(FormId(0x201))), None]
        );
        assert_eq!(facts.take_faults(), Vec::<String>::new());
    }

    #[test]
    fn script_state_wins_over_the_authored_state() {
        let connection = pack();
        let authored = EngineFacts::new(&connection, None, None);
        assert_eq!(authored.is_disabled(FormId(INSIDE)), Some(false));
        assert_eq!(authored.is_disabled(FormId(OUTSIDE)), Some(true));
        // Its enable parent starts disabled.
        assert_eq!(authored.is_disabled(FormId(GUARD)), Some(true));
        assert_eq!(authored.quest_stage(FormId(QUEST)), None);

        let mut scripts = WorldState::default();
        scripts.disabled.insert(INSIDE);
        scripts.enabled.insert(OUTSIDE);
        scripts.aliases.insert((QUEST, 3), Some(INSIDE));
        let quest = scripts.quests.entry(QUEST).or_default();
        // A lower stage was set last. The highest one counts.
        quest.stages_done.extend([20, 10]);
        quest.stage = 10;
        let facts = EngineFacts::new(&connection, Some(&scripts), None);
        assert_eq!(facts.is_disabled(FormId(INSIDE)), Some(true));
        assert_eq!(facts.is_disabled(FormId(OUTSIDE)), Some(false));
        // A script changed the parent. What the child does then is not worked out.
        assert_eq!(facts.is_disabled(FormId(GUARD)), None);
        assert_eq!(facts.quest_stage(FormId(QUEST)), Some(20));
        assert_eq!(facts.quest_stage_done(FormId(QUEST), 15), Some(false));
        assert_eq!(facts.is_quest_running(FormId(QUEST)), Some(false));
        assert_eq!(
            facts.alias_reference(FormId(QUEST), 3),
            Some(Some(FormId(INSIDE)))
        );
        assert_eq!(facts.alias_reference(FormId(QUEST), 4), None);
    }

    #[test]
    fn a_database_error_is_kept_and_is_no_answer() {
        let connection = Connection::open_in_memory().unwrap();
        let facts = EngineFacts::new(&connection, None, None);
        assert_eq!(facts.sex(FormId(INSIDE)), None);
        assert_eq!(facts.take_faults().len(), 1);
    }

    #[test]
    fn a_list_is_answered_with_its_gaps_named() {
        let connection = pack();
        let mut scripts = WorldState::default();
        let quest = scripts.quests.entry(QUEST).or_default();
        quest.stages_done.insert(10);
        let facts = EngineFacts::new(&connection, Some(&scripts), None);
        let lists = load_lists(&connection, QUEST).unwrap();
        let (_, scope, _) = parse_evaluate_args(&["120", "200"]).unwrap();
        let lines = describe(QUEST, &lists[0], scope, &facts);
        assert_eq!(
            lines,
            [
                "QUST 00000120 list 0: unknown",
                "  condition 3, function 9999: the function is not implemented",
            ]
        );
        let mut answerable = lists[0].clone();
        answerable.items.as_mut().unwrap().pop();
        let lines = describe(QUEST, &answerable, scope, &facts);
        assert_eq!(lines, ["QUST 00000120 list 0: true"]);
        assert_eq!(
            describe(QUEST, &lists[1], scope, &facts),
            ["QUST 00000120 list 1 after QSDT 3: unknown, a condition could not be decoded"]
        );
    }

    #[test]
    fn coverage_counts_the_functions_that_the_evaluator_has() {
        assert_eq!(
            coverage(&pack()).unwrap(),
            Coverage {
                conditions: 4,
                covered: 3,
                missing: vec![(9999, 1)]
            }
        );
    }

    #[test]
    fn evaluate_arguments_are_hexadecimal_and_a_dash_means_none() {
        let (owner, scope, quest_given) = parse_evaluate_args(&["0001A2B3"]).unwrap();
        assert!(!quest_given);
        assert_eq!(owner, 0x1_A2B3);
        assert_eq!(scope.subject, Some(FormId(PLAYER_REFERENCE)));
        assert_eq!((scope.target, scope.quest), (None, None));
        let (_, scope, quest_given) = parse_evaluate_args(&["1", "-", "2", "3"]).unwrap();
        assert!(quest_given);
        assert_eq!(scope.subject, None);
        assert_eq!(scope.target, Some(FormId(2)));
        assert_eq!(scope.quest, Some(FormId(3)));
        for bad in [&[][..], &["xyz"], &["1", "?"], &["1", "2", "3", "4", "5"]] {
            assert!(
                parse_evaluate_args(bad).unwrap_err().contains("usage"),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_console_commands_read_the_pack_of_the_running_engine() {
        use crate::console::{ConsoleState, execute_line};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("skyrim_world.db");
        pack()
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        let mut app = App::new();
        app.init_resource::<ConsoleState>()
            .insert_resource(EngineConfig {
                assets_dir: directory.path().to_owned(),
                ..default()
            });
        register_condition_commands(&mut app);
        for line in [
            "ConditionCoverage",
            "EvaluateConditions 120 200",
            "EvaluateConditions 9999",
        ] {
            execute_line(app.world_mut(), line);
        }
        let text = app.world().resource::<ConsoleState>().scrollback.join("\n");
        for expected in [
            "3 of 4 conditions call a function that the evaluator has",
            "most frequent other functions: 9999 (1)",
            "QUST 00000120 list 0: unknown",
            "condition 2, function 59: whether the quest stage is done is not available",
            "00009999 has no condition lists",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
    }

    /// Asks every list of a real pack about one reference and prints how many have an answer.
    /// `MUDCRAB_CONDITION_PACK` names the `skyrim_world.db`, `MUDCRAB_CONDITION_SUBJECT` the
    /// reference in hexadecimal and `MUDCRAB_CONDITION_SCRIPTS`, if set, the converted scripts.
    #[test]
    #[ignore = "needs a converted pack"]
    fn measure_a_real_pack() {
        let path = std::env::var("MUDCRAB_CONDITION_PACK").unwrap();
        let subject = std::env::var("MUDCRAB_CONDITION_SUBJECT").unwrap();
        let connection =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let owners: Vec<u32> = connection
            .prepare("SELECT DISTINCT owner_id FROM condition_lists")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        // `SkyrimClear` in the first morning, with the player where the engine starts by default.
        let start = EngineConfig::default();
        let mut facts = EngineFacts::new(&connection, None, Some(8.0))
            .with_days(Some(0.0))
            .with_player(Some(PlayerPlace {
                interior: None,
                worldspace: start.worldspace_id,
                position: [2048.0, 2048.0, 0.0],
            }))
            .with_weather(Some(0x81A))
            .with_random_numbers(1);
        let defaults = std::env::var("MUDCRAB_CONDITION_SCRIPTS")
            .ok()
            .map(|folder| ScriptDefaults::new(folder).unwrap());
        if let Some(defaults) = &defaults {
            facts = facts.with_script_defaults(defaults);
        }
        let inline = std::env::var_os("MUDCRAB_CONDITION_SCENARIO");
        let file = std::env::var_os("MUDCRAB_CONDITION_SCENARIO_FILE");
        let observations = match (inline, file) {
            (Some(_), Some(_)) => panic!("choose either inline observations or a scenario file"),
            (Some(raw), None) => Some(raw.into_string().unwrap()),
            (None, Some(path)) => Some(std::fs::read_to_string(path).unwrap()),
            (None, None) => None,
        };
        if let Some(raw) = observations {
            let args: Vec<_> = raw.split_whitespace().collect();
            let scenario = scenario::console_scenario(&args)
                .unwrap()
                .expect("empty scenario");
            facts = facts.with_scenario(scenario);
            println!(
                "scenario measurement with {} supplied observations",
                args.len()
            );
        }
        let (mut yes, mut no, mut unknown, mut conditions) = (0, 0, 0, 0);
        let mut report = UnknownReport::default();
        let mut missing_subjects = std::collections::BTreeMap::new();
        for owner in owners {
            for list in load_lists(&connection, owner).unwrap() {
                let Some(items) = list.items else {
                    unknown += 1;
                    continue;
                };
                conditions += items.len();
                let scope = Scope {
                    subject: Some(FormId(u32::from_str_radix(&subject, 16).unwrap())),
                    target: Some(FormId(PLAYER_REFERENCE)),
                    quest: facts.owning_quest(owner, &list.owner_kind),
                    package: (list.owner_kind == "PACK").then_some(FormId(owner)),
                };
                let evaluation = evaluate(&items, scope, &Functions(&facts));
                match evaluation.verdict {
                    Verdict::True => yes += 1,
                    Verdict::False => no += 1,
                    Verdict::Unknown => unknown += 1,
                }
                for gap in &evaluation.unknowns {
                    if gap.reason == UnknownReason::NoSubject {
                        let run_on = items[gap.position].run_on;
                        let key = format!("{} {run_on:?}", list.owner_kind);
                        *missing_subjects.entry(key).or_insert(0usize) += 1;
                    }
                }
                report.record(&evaluation);
            }
        }
        for (source, count) in missing_subjects {
            println!("missing subject by owner and run-on {source} {count}");
        }
        let ranked = report.ranked();
        let gaps: u64 = ranked.iter().map(|(_, count)| count).sum();
        println!("lists: {yes} true, {no} false, {unknown} unknown");
        println!("conditions: {conditions}, without an answer: {gaps}");
        for (key, count) in &ranked {
            println!("{count:6} function {}: {}", key.function, key.reason);
        }
        let quests: Vec<u32> = connection
            .prepare("SELECT form_id FROM records WHERE record_type = 'QUST'")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let starts = quests.iter().filter_map(|quest| facts.quest_start(*quest));
        let with_game: Vec<_> = starts.filter(|start| start.starts_with_game()).collect();
        let known = with_game.iter().filter(|start| start.new_game().is_some());
        println!(
            "{} quests, {} start with the game, {} of them certainly",
            quests.len(),
            with_game.len(),
            known.count()
        );
        for quest in &quests {
            if let Some(start) = facts.quest_start(*quest)
                && start.starts_with_game()
                && start.new_game().is_none()
            {
                println!("quest {quest:08X} needs {:?}", start.unmet());
            }
        }
        println!("{} errors", facts.take_faults().len());
        println!("{:?}", coverage(&connection).unwrap().covered);
    }
}
