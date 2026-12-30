//! The engine's host for converted Papyrus scripts.
//!
//! [`PapyrusHost`] owns the sandboxed Luau VM, loads converted scripts on demand, attaches
//! them to placed references, dispatches events and binds the first slice of natives to a
//! small in-memory [`WorldState`]. It has no Bevy types, so tests drive it with a fake form
//! source and assert on state and [`Effect`]s. `crate::papyrus_plugin` applies the effects to
//! the real scene.
//!
//! Policy (see #630, #575, #645):
//! - A script fault logs and the script continues or ends; it never reaches the engine.
//! - A native nobody bound is counted and logged with its `Class::Function`, and the call
//!   gives `None`. [`PapyrusHost::unbound_natives`] ranks them by call count.
//! - Every entry into script code gets a fresh instruction budget.

use crate::conditions::{
    ConditionList, EngineFacts, GAME_DAYS_PASSED, LiveFacts, RecordCache, actor_value_number,
    is_clock, load_lists, single,
};
use crate::line_scripts::{LineScript, StageFunction, stage_functions};
use crate::objectives::{ObjectiveChange, ObjectiveText};
use crate::papyrus_runtime::{
    self as runtime, DEFAULT_CALL_BUDGET, DEFAULT_FRAME_BUDGET, DEFAULT_MEMORY_LIMIT,
    ExecutionBudget,
};
use crate::quests::{Fill, QuestStart};
use crate::world::enable_state::INITIALLY_DISABLED;
use condition_rules::{FormId, GameState, Scope, Verdict};
use mlua::{Function, IntoLua, Lua, MultiValue, Table, Value};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// VMAD property value types as the converter writes them to `script_properties` (the
/// decoder is `crates/converter/src/records/vmad.rs`, `scalar` and `property`). An array of a
/// scalar type has the scalar's code plus 10.
const VMAD_OBJECT: i64 = 1;
const VMAD_STRING: i64 = 2;
const VMAD_INT: i64 = 3;
const VMAD_FLOAT: i64 = 4;
const VMAD_BOOL: i64 = 5;
const VMAD_ARRAY_OFFSET: i64 = 10;
const VMAD_ARRAY_FIRST: i64 = VMAD_OBJECT + VMAD_ARRAY_OFFSET;
const VMAD_ARRAY_LAST: i64 = VMAD_BOOL + VMAD_ARRAY_OFFSET;
/// Type code of a property that holds no value (`None`). It has no value rows.
const VMAD_NONE: i64 = 0;
/// An object property whose alias id is this value is not bound to a quest alias. The
/// converter stores the signed 16-bit alias id `-1` as `0xFFFF`.
const VMAD_NO_ALIAS: u16 = u16::MAX;
/// The alias types the engine declares natively, as `__types` spells them in lowercase.
/// Any other type that derives from `Alias` is a script with its own property values.
const BASE_ALIAS_TYPES: [&str; 3] = ["alias", "referencealias", "locationalias"];

/// `VMAD.Property.Flags` as the converter writes them to `script_properties.status`
/// (xEdit 053da98 `wbDefinitionsTES5.pas`, the `Flags` enum of a VMAD property: `1 = Edited`,
/// `3 = Removed`; `0` and `2` are unnamed there). The value is stored as the file holds it.
const VMAD_STATUS_EDITED: i64 = 1;
const VMAD_STATUS_REMOVED: i64 = 3;

/// The form id of the player reference.
pub const PLAYER_REFERENCE: u32 = 0x14;

/// Scripts the engine attaches by default. Each is exercised by a headless test in this
/// module and only calls natives the host binds. Every other converted script stays
/// detached until its natives exist, so a script cannot reach an unbound native in play.
pub const SLICE_SCRIPTS: &[&str] = &[
    "defaultDisableSelfOnActivate",
    "defaultUnlockOnLoad",
    "dunDeadMensRotatingDoor",
    "dunPOIDragonNoteScript",
];

/// Something a script asked the engine to do that the engine must apply to the scene.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Disable {
        reference: u32,
    },
    Enable {
        reference: u32,
    },
    Lock {
        reference: u32,
        locked: bool,
    },
    PlayAnimation {
        reference: u32,
        event: String,
    },
    AddToMap {
        reference: u32,
    },
    /// An objective that is on the screen, or comes there, changed.
    Objective {
        quest: u32,
        number: i64,
        change: ObjectiveChange,
    },
}

/// Per-quest state the stage natives read and write.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct QuestState {
    pub running: bool,
    /// The stage that was set last.
    pub stage: i64,
    pub stages_done: BTreeSet<i64>,
    /// Whether a script completed the quest. A stage can complete it as well; see
    /// [`QuestStart::completed_by`].
    pub completed: bool,
}

impl QuestState {
    /// The highest stage that was set. A quest without one stands at 0.
    pub fn highest_stage(&self) -> i64 {
        self.stages_done.last().copied().unwrap_or(self.stage)
    }

    /// The quest runs from now on, and its start-up stages are done.
    pub fn start(&mut self, start_up_stages: &BTreeSet<i64>) {
        self.running = true;
        self.stages_done.extend(start_up_stages);
        self.stage = self.highest_stage();
    }
}

/// Everything the natives read and write. Public so tests can seed and inspect it.
#[derive(Debug, Default, Clone)]
pub struct WorldState {
    /// References a script disabled, and references a script enabled although they start disabled.
    pub disabled: HashSet<u32>,
    pub enabled: HashSet<u32>,
    pub locked: HashMap<u32, bool>,
    /// Items that scripts added, per (container reference, item form). They come on top of what the
    /// reference has in a new game.
    pub items: HashMap<(u32, u32), i64>,
    /// Faction rank per (actor reference, faction form). `None` when a script removed the actor.
    /// An absent entry leaves the membership of the actor record in force.
    pub factions: HashMap<(u32, u32), Option<i64>>,
    /// The rank between two actor references that a script set, the lower id first.
    pub relationships: HashMap<(u32, u32), i8>,
    /// The global variables that scripts set. The clock keeps its own.
    pub globals: HashMap<u32, f32>,
    /// The quests that scripts changed. The others are as a new game starts them.
    pub quests: HashMap<u32, QuestState>,
    pub map_markers: BTreeSet<u32>,
    /// References and quests whose scripts were attached. Their variables can have changed.
    attached: HashSet<u32>,
    /// The numbers in the variables of attached scripts, by form and lowercase name. There is one
    /// for each script of the form that has the variable.
    variables: HashMap<(u32, String), Vec<f32>>,
    /// Reference bound to each (quest, alias id). `None` when a script cleared the alias.
    pub aliases: HashMap<(u32, u16), Option<u32>>,
    /// The same for the aliases of locations.
    locations: HashMap<(u32, u16), Option<u32>>,
    /// What scripts did to the actor values, by actor reference and number of the value.
    actor_values: HashMap<(u32, i32), ActorValueChange>,
    /// The reaction of a faction to another one that a script set.
    reactions: HashMap<(u32, u32), u8>,
    /// The objectives that scripts touched, by quest and number.
    pub objectives: BTreeMap<(u32, i64), Objective>,
    /// The time of the game: days since the start and hour of the day.
    clock: Option<(f64, f64)>,
    /// What the conditions of scripts can ask about the running game.
    pub live: LiveFacts,
    pub effects: Vec<Effect>,
    /// The numbers that scripts stored on a keyword of a location.
    keyword_data: HashMap<(u32, u32), f32>,
}

/// What scripts did to one actor value (Creation Kit wiki, Actor Value, revision 23158).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ActorValueChange {
    base: Option<f32>,
    /// The permanent modifier. It is added to the base.
    modifier: f32,
}

/// What scripts did to an objective of a quest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Objective {
    pub displayed: bool,
    pub completed: bool,
    pub failed: bool,
}

impl WorldState {
    /// The base of an actor value that a script set.
    pub fn actor_base(&self, reference: u32, value: i32) -> Option<f32> {
        self.actor_values.get(&(reference, value))?.base
    }

    /// What scripts added to an actor value.
    pub fn actor_modifier(&self, reference: u32, value: i32) -> f32 {
        match self.actor_values.get(&(reference, value)) {
            Some(change) => change.modifier,
            // No script touched the value, so nothing was added.
            None => 0.0,
        }
    }

    /// The number that a script stored on a keyword of a location.
    pub fn keyword_data(&self, location: u32, keyword: u32) -> Option<f32> {
        self.keyword_data.get(&(location, keyword)).copied()
    }

    /// Set the base of an actor value, or add to it, or both.
    pub fn change_actor_value(&mut self, actor: u32, value: i32, base: Option<f32>, added: f32) {
        let change = self.actor_values.entry((actor, value)).or_default();
        change.base = base.or(change.base);
        change.modifier += added;
    }

    /// The location that a script or the start of a quest put into an alias. The inner `None` when a
    /// script cleared it.
    pub fn location_in_alias(&self, quest: u32, alias: u16) -> Option<Option<u32>> {
        self.locations.get(&(quest, alias)).copied()
    }

    /// Tell the scripts the time of the game.
    pub fn set_clock(&mut self, days: f64, hour: f64) {
        self.clock = Some((days, hour));
    }

    /// The key of two actors in [`Self::relationships`].
    pub fn pair(one: u32, other: u32) -> (u32, u32) {
        (one.min(other), one.max(other))
    }

    /// Whether the scripts of a reference or a quest were attached.
    pub fn has_attached(&self, form: u32) -> bool {
        self.attached.contains(&form)
    }

    /// The value of a script variable of a form whose scripts were attached. `None` when no script
    /// has a number there, or more than one.
    pub fn variable(&self, form: u32, name: &str) -> Option<f32> {
        match self
            .variables
            .get(&(form, name.to_ascii_lowercase()))?
            .as_slice()
        {
            [value] => Some(*value),
            _ => None,
        }
    }

    /// Note that the scripts of these forms were attached.
    pub(crate) fn attach(&mut self, forms: impl IntoIterator<Item = u32>) {
        self.attached.extend(forms);
    }
}

/// A log line from the VM or the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub level: String,
    pub message: String,
}

/// What a script property row says about itself, before any value is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertyStatus {
    /// The record sets this property (`VMAD.Property.Flags` 1, Edited). Seed its value.
    Edited,
    /// The record removed its override (`VMAD.Property.Flags` 3, Removed). The row still
    /// carries a value. It must not be seeded: an earlier owner's value, or the script's
    /// own default, stays. The value rows are still read and checked: `fault` says what is
    /// damaged in them, so the host can log it.
    Removed { fault: Option<String> },
    /// The row cannot be read as retail data: a column that its property type needs is
    /// NULL, a count or range is wrong, or the status or type is not a defined value. The
    /// reason is logged and the property is not seeded. Nothing is invented in its place.
    Unreadable(String),
}

/// One script property as the world database stores it.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptProperty {
    pub name: String,
    pub value: PropertyValue,
    pub status: PropertyStatus,
}

impl ScriptProperty {
    /// A property its record sets ([`PropertyStatus::Edited`]).
    pub fn edited(name: impl Into<String>, value: PropertyValue) -> Self {
        Self {
            name: name.into(),
            value,
            status: PropertyStatus::Edited,
        }
    }

    fn unreadable(name: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: PropertyValue::None,
            status: PropertyStatus::Unreadable(reason.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PropertyValue {
    None,
    Object { form_id: u32, alias: Option<u16> },
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Array(Vec<PropertyValue>),
}

impl PropertyValue {
    /// Whether this value, or an array element of it, is an object bound to a quest alias.
    fn has_alias_binding(&self) -> bool {
        match self {
            Self::Object {
                alias: Some(alias), ..
            } => *alias != VMAD_NO_ALIAS,
            Self::Array(items) => items.iter().any(Self::has_alias_binding),
            Self::None
            | Self::Object { alias: None, .. }
            | Self::Str(_)
            | Self::Int(_)
            | Self::Float(_)
            | Self::Bool(_) => false,
        }
    }
}

/// Read access to the converted world: which scripts a form carries and what the natives
/// need to know about other forms. The engine uses [`SqliteForms`]; tests use a fake.
pub trait FormSource {
    /// Names of the scripts attached to this form (a reference or a base record).
    fn script_names(&self, form_id: u32) -> Vec<String>;
    fn script_properties(&self, form_id: u32, script_name: &str) -> Vec<ScriptProperty>;
    /// The base record of a placed reference.
    fn base_form(&self, reference: u32) -> Option<u32>;
    fn record_type(&self, form_id: u32) -> Option<String>;
    /// The reference this one links to under `keyword` (`None` = the unkeyed link).
    fn linked_ref(&self, reference: u32, keyword: Option<u32>) -> Option<u32>;
    /// Whether the reference starts enabled. Enable-parent chains are not followed here.
    fn initially_enabled(&self, reference: u32) -> bool;
    /// How a quest starts. `None` when the form is no quest or the source has no records.
    fn quest_start(&self, _quest: u32) -> Option<Rc<QuestStart>> {
        None
    }
    /// How many items of a kind a reference has in a new game. `None` when the source cannot tell.
    fn start_items(&self, _reference: u32, _item: u32) -> Option<u32> {
        None
    }
    /// The rank that the actor record gives a reference in a faction. `Some(None)` when the faction
    /// is not in its list, and `None` when the source cannot tell.
    fn faction_rank(&self, _reference: u32, _faction: u32) -> Option<Option<i8>> {
        None
    }
    /// The stages of a quest and how it handles them. They are also known when conditions of the
    /// quest were lost, which leaves its start unknown.
    fn quest_stages(&self, quest: u32) -> Option<Rc<QuestStart>> {
        self.quest_start(quest)
    }
    /// The rank between two actor references in a new game. `None` when the source cannot tell.
    fn relationship_rank(&self, _one: u32, _other: u32) -> Option<i8> {
        None
    }
    /// The value of a global variable now. `None` when the source cannot tell.
    fn global_value(&self, _world: &WorldState, _global: u32) -> Option<f32> {
        None
    }
    /// An actor value now, and its base. `None` when the source cannot tell.
    fn actor_value(&self, _world: &WorldState, _reference: u32, _value: i32) -> Option<f32> {
        None
    }
    fn base_actor_value(&self, _world: &WorldState, _reference: u32, _value: i32) -> Option<f32> {
        None
    }
    /// The level of an actor. `None` when the source cannot tell.
    fn level(&self, _reference: u32) -> Option<u16> {
        None
    }
    /// The words for an objective of a quest.
    fn objective_text(
        &self,
        _world: &WorldState,
        _quest: u32,
        _number: i64,
    ) -> Option<ObjectiveText> {
        None
    }
    /// Whether an actor reference is dead, and whether an actor record is unique. `None` when the
    /// source cannot tell.
    fn is_dead(&self, _reference: u32) -> Option<bool> {
        None
    }
    fn is_unique(&self, _actor: u32) -> Option<bool> {
        None
    }
    /// Whether a form has a keyword. `None` when the source cannot tell.
    fn has_keyword(&self, _world: &WorldState, _form: u32, _keyword: u32) -> Option<bool> {
        None
    }
    /// How a faction reacts to another one in a new game: 0 neutral, 1 enemy, 2 ally, 3 friend.
    fn faction_reaction(&self, _faction: u32, _other: u32) -> Option<u8> {
        None
    }
    /// The quest that a dialogue line belongs to.
    fn owning_quest(&self, _line: u32) -> Option<u32> {
        None
    }
    /// The functions that run when a quest gets to a stage now: those of every log entry whose
    /// conditions pass.
    fn stage_functions(&self, _world: &WorldState, _quest: u32, _stage: i64) -> Vec<StageFunction> {
        Vec::new()
    }
    /// Rows this source could not read since the last call. The host logs each one.
    fn take_faults(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Host settings.
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// Directory holding `<lowercase script name>.luau`.
    pub scripts_dir: PathBuf,
    /// When set, only these scripts (case-insensitive) attach to references.
    pub allowed: Option<HashSet<String>>,
    pub memory_limit: usize,
    pub call_budget: u64,
    /// Interrupts all entries in one frame may use together; see [`ExecutionBudget`].
    pub frame_budget: u64,
    /// Make an unbound native raise instead of log. Tests use this.
    pub strict_natives: bool,
}

impl HostConfig {
    pub fn new(scripts_dir: impl Into<PathBuf>) -> Self {
        Self {
            scripts_dir: scripts_dir.into(),
            allowed: None,
            memory_limit: DEFAULT_MEMORY_LIMIT,
            call_budget: DEFAULT_CALL_BUDGET,
            frame_budget: DEFAULT_FRAME_BUDGET,
            strict_natives: false,
        }
    }

    pub fn allow_only(mut self, scripts: &[&str]) -> Self {
        self.allowed = Some(scripts.iter().map(|name| name.to_lowercase()).collect());
        self
    }
}

/// What attaching scripts to one reference did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AttachReport {
    pub attached: Vec<String>,
    /// Scripts that exist for the form but did not attach, with the reason.
    pub skipped: Vec<(String, String)>,
    /// `false` when the reference already had its scripts and only got cell events again.
    pub first_attach: bool,
}

pub struct PapyrusHost {
    lua: Lua,
    runtime: Table,
    budget: ExecutionBudget,
    world: Rc<RefCell<WorldState>>,
    forms: Rc<dyn FormSource>,
    log: Rc<RefCell<Vec<LogLine>>>,
    allowed: Option<Rc<HashSet<String>>>,
    /// How many stages are running their functions, one inside the other.
    depth: Rc<Cell<u32>>,
}

/// How many stages can run inside each other. Each one nests calls between the VM and the engine.
const MAX_STAGE_DEPTH: u32 = 16;

/// What a command needs to act as the host. It leaves out the VM, which would keep itself alive.
#[derive(Clone)]
struct HostParts {
    budget: ExecutionBudget,
    world: Rc<RefCell<WorldState>>,
    forms: Rc<dyn FormSource>,
    log: Rc<RefCell<Vec<LogLine>>>,
    allowed: Option<Rc<HashSet<String>>>,
    depth: Rc<Cell<u32>>,
}

impl HostParts {
    fn host(&self, lua: &Lua, runtime: Table) -> PapyrusHost {
        let parts = self.clone();
        PapyrusHost {
            lua: lua.clone(),
            runtime,
            budget: parts.budget,
            world: parts.world,
            forms: parts.forms,
            log: parts.log,
            allowed: parts.allowed,
            depth: parts.depth,
        }
    }
}

impl PapyrusHost {
    pub fn new(config: HostConfig, forms: Rc<dyn FormSource>) -> mlua::Result<Self> {
        let (lua, budget) = runtime::new_sandboxed_vm_with_frame(
            config.memory_limit,
            config.call_budget,
            config.frame_budget,
        )?;
        let runtime_table = runtime::load_runtime(&lua)?;
        runtime_table.set("strict_natives", config.strict_natives)?;
        let log = Rc::new(RefCell::new(Vec::<LogLine>::new()));
        let world = Rc::new(RefCell::new(WorldState::default()));

        let sink = log.clone();
        let logger = lua.create_function(move |_, (level, message): (String, String)| {
            match level.as_str() {
                "error" => bevy::log::error!(target: "papyrus", "{message}"),
                "warn" => bevy::log::warn!(target: "papyrus", "{message}"),
                _ => bevy::log::info!(target: "papyrus", "{message}"),
            }
            let mut lines = sink.borrow_mut();
            if lines.len() >= 1024 {
                lines.remove(0);
            }
            lines.push(LogLine { level, message });
            Ok(())
        })?;
        runtime_table.set("logger", logger)?;

        let reset = budget.clone();
        let reset_fn = lua.create_function(move |_, ()| {
            reset.reset();
            Ok(())
        })?;
        runtime_table.set("reset_budget", reset_fn)?;

        let dir = config.scripts_dir.clone();
        let loader_log = log.clone();
        let loader = lua.create_function(move |lua, lowered: String| -> mlua::Result<Value> {
            if lowered.is_empty() || !lowered.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Ok(Value::Nil);
            }
            let path = dir.join(format!("{lowered}.luau"));
            let source = match std::fs::read_to_string(&path) {
                Ok(source) => source,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Value::Nil);
                }
                Err(error) => {
                    loader_log.borrow_mut().push(LogLine {
                        level: "error".into(),
                        message: format!("cannot read script {}: {error}", path.display()),
                    });
                    return Ok(Value::Nil);
                }
            };
            match lua
                .load(source)
                .set_name(format!("@{lowered}.luau"))
                .eval::<Table>()
            {
                Ok(class) => Ok(Value::Table(class)),
                Err(error) => {
                    bevy::log::error!(target: "papyrus", "script {lowered} failed to load: {error}");
                    loader_log.borrow_mut().push(LogLine {
                        level: "error".into(),
                        message: format!("script {lowered} failed to load: {error}"),
                    });
                    Ok(Value::Nil)
                }
            }
        })?;
        runtime_table.set("loader", loader)?;

        let parts = HostParts {
            budget,
            world,
            forms,
            log,
            allowed: config.allowed.map(Rc::new),
            depth: Rc::default(),
        };
        let hook = parts.clone();
        let attach = lua.create_function(move |lua, (runtime, quest): (Table, u32)| {
            Ok(hook.host(lua, runtime).attach_wanted_quest(quest))
        })?;
        runtime_table.set("attach_scripts", attach)?;
        bind_natives(&lua, &runtime_table, &parts)?;
        Ok(parts.host(&lua, runtime_table))
    }

    pub fn world(&self) -> std::cell::RefMut<'_, WorldState> {
        self.world.borrow_mut()
    }

    /// Make the per-frame script budget whole again. Call once at the start of each frame.
    pub fn begin_frame(&self) {
        self.budget.begin_frame();
    }

    pub fn budget(&self) -> &ExecutionBudget {
        &self.budget
    }

    pub fn lua(&self) -> &Lua {
        &self.lua
    }

    pub fn runtime(&self) -> &Table {
        &self.runtime
    }

    /// Everything logged so far (capped at 1,024 lines).
    pub fn log_lines(&self) -> Vec<LogLine> {
        self.log.borrow().clone()
    }

    /// Take the effects scripts queued since the last call.
    pub fn drain_effects(&self) -> Vec<Effect> {
        std::mem::take(&mut self.world.borrow_mut().effects)
    }

    /// Natives scripts called that nothing bound, most-called first.
    pub fn unbound_natives(&self) -> Vec<(String, u64)> {
        let mut rows = Vec::new();
        if let Ok(table) = self.runtime.get::<Table>("unbound") {
            for pair in table.pairs::<String, u64>().flatten() {
                rows.push(pair);
            }
        }
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        rows
    }

    fn allowed(&self, script_name: &str) -> bool {
        self.allowed
            .as_ref()
            .is_none_or(|set| set.contains(&script_name.to_lowercase()))
    }

    /// Attach the scripts of a placed reference and its base record, seed their
    /// properties, then send `OnInit`, `OnCellAttach` and `OnLoad`. Calling it again for the
    /// same reference only repeats the two cell events.
    pub fn attach_reference(&mut self, reference: u32) -> AttachReport {
        // The base record's values apply first and the reference's values override them.
        let mut owners = Vec::new();
        if let Some(base) = self.forms.base_form(reference) {
            owners.push(base);
        }
        owners.push(reference);
        self.attach_form(
            reference,
            &owners,
            "ObjectReference",
            &["OnInit", "OnCellAttach", "OnLoad"],
            &|name| self.allowed(name),
        )
    }

    /// Attach the scripts of a quest record and send `OnInit`.
    pub fn attach_quest(&mut self, quest: u32) -> AttachReport {
        let allowed = |name: &str| self.allowed(name);
        self.attach_form(quest, &[quest], "Quest", &["OnInit"], &allowed)
    }

    /// Attach the scripts of a quest because another script needs them. The list of allowed scripts
    /// is only about what the engine attaches by itself. Returns false when a later call can do more.
    fn attach_wanted_quest(&self, quest: u32) -> bool {
        if self.is_attached(quest) || self.forms.record_type(quest).as_deref() != Some("QUST") {
            return true;
        }
        if self.depth.get() >= MAX_STAGE_DEPTH {
            self.note_once(
                "warn",
                format!(
                    "quest {quest:08X} attaches inside {MAX_STAGE_DEPTH} nested calls; its scripts are left out"
                ),
            );
            return false;
        }
        let depth = self.depth.get();
        self.depth.set(depth + 1);
        let report = self.attach_form(quest, &[quest], "Quest", &["OnInit"], &|_| true);
        self.depth.set(depth);
        for (script, reason) in report.skipped {
            self.note_once(
                "warn",
                format!("script {script} of quest {quest:08X} is missing: {reason}"),
            );
        }
        true
    }

    /// Copy the numbers in the variables of all attached scripts, for conditions that ask for them.
    pub fn note_variables(&self) {
        let mut variables: HashMap<(u32, String), Vec<f32>> = HashMap::new();
        let forms: Vec<u32> = self.world().attached.iter().copied().collect();
        let objects = self.runtime.get::<Table>("objects");
        for form in forms {
            let list = objects
                .as_ref()
                .map(|objects| objects.get::<Option<Table>>(form));
            let Ok(Ok(Some(list))) = list else {
                continue;
            };
            for object in list.sequence_values::<Table>().flatten() {
                for (name, value) in object.pairs::<String, Value>().flatten() {
                    let value = match value {
                        Value::Boolean(value) => f32::from(u8::from(value)),
                        Value::Integer(value) => value as f32,
                        Value::Number(value) => value as f32,
                        _ => continue,
                    };
                    let key = (form, name.to_ascii_lowercase());
                    variables.entry(key).or_default().push(value);
                }
            }
        }
        self.world().variables = variables;
    }

    /// Start a quest that is not running: its aliases are filled and its start-up stages run.
    fn start_quest(&self, quest: u32) {
        if quest_now(&self.world(), &*self.forms, quest).running {
            return;
        }
        start_quest(&mut self.world(), &*self.forms, quest);
        if let Some(start) = self.forms.quest_stages(quest) {
            for stage in start.start_up_stages() {
                self.run_stage(quest, *stage);
            }
        }
    }

    /// Stop a quest: its shut-down stages run.
    fn stop_quest(&self, quest: u32) {
        let mut state = quest_now(&self.world(), &*self.forms, quest);
        let stages = match self.forms.quest_stages(quest) {
            Some(start) if state.running => start.shut_down_stages().clone(),
            _ => BTreeSet::new(),
        };
        state.running = false;
        state.stages_done.extend(&stages);
        self.world().quests.insert(quest, state);
        self.forget_updates(quest);
        for stage in stages {
            self.run_stage(quest, stage);
        }
        // The functions of the last stages can set timers too, or start the quest again.
        if !quest_now(&self.world(), &*self.forms, quest).running {
            self.forget_updates(quest);
        }
    }

    /// End the timers of a quest and its aliases.
    fn forget_updates(&self, quest: u32) {
        if let Ok(forget) = self.runtime.get::<Function>("forget_updates")
            && let Err(error) = forget.call::<()>((self.runtime.clone(), quest))
        {
            self.note(
                "error",
                format!("cannot end the timers of a quest: {error}"),
            );
        }
    }

    /// Set the stage of a quest and run its functions. Returns whether that changed anything.
    fn set_stage(&self, quest: u32, stage: i64) -> bool {
        let start = self.forms.quest_stages(quest);
        // Creation Kit wiki, SetCurrentStageID - Quest (revision 25862): without such a stage
        // nothing changes.
        if start
            .as_ref()
            .is_some_and(|start| start.entries(stage).is_none())
        {
            return false;
        }
        // Creation Kit wiki, Quest Data Tab (revision 14621): a stage of a running quest runs once,
        // unless the quest allows repeated stages.
        let repeats = start.as_ref().is_some_and(|start| start.repeats_stages());
        let now = quest_now(&self.world(), &*self.forms, quest);
        if now.running && now.stages_done.contains(&stage) && !repeats {
            return false;
        }
        // Creation Kit wiki, Quest Stages Tab (revision 14654): setting a stage starts a quest that
        // is not running, and its start-up stage runs too.
        self.start_quest(quest);
        if start.is_some_and(|start| !now.running && start.start_up_stages().contains(&stage)) {
            return true;
        }
        {
            let mut world = self.world();
            let was_done = now.stages_done.contains(&stage);
            let state = world.quests.entry(quest).or_insert(now);
            // A start-up stage can have set this one.
            if !state.stages_done.insert(stage) && !was_done && !repeats {
                return true;
            }
            state.stage = state.highest_stage();
        }
        self.run_stage(quest, stage);
        true
    }

    /// Run the functions of a stage. A function that waits goes on later, and this does not wait for
    /// it.
    fn run_stage(&self, quest: u32, stage: i64) {
        if self.depth.get() >= MAX_STAGE_DEPTH {
            self.note_once(
                "error",
                format!("stage {stage} of quest {quest:08X} runs inside {MAX_STAGE_DEPTH} others; its functions are left out"),
            );
            return;
        }
        // The conditions can ask for a variable of the quest, and its `OnInit` can set that.
        self.attach_wanted_quest(quest);
        self.note_variables();
        let functions = self.forms.stage_functions(&self.world(), quest, stage);
        for fault in self.forms.take_faults() {
            self.note_once("error", fault);
        }
        if functions.is_empty() {
            return;
        }
        self.depth.set(self.depth.get() + 1);
        for StageFunction {
            script, function, ..
        } in functions
        {
            match self.script_object(quest, &script) {
                Some(object) if self.send_to_object(quest, &object, &function, &[]) => {}
                _ => self.note_once(
                    "error",
                    format!("stage {stage} of quest {quest:08X} needs {function} of script {script}, which is missing"),
                ),
            }
        }
        self.depth.set(self.depth.get() - 1);
    }

    /// The attached script of a form with this name.
    fn script_object(&self, form: u32, script: &str) -> Option<Table> {
        // silent-ok: the caller reports a script that is not there.
        let list = self
            .runtime
            .get::<Table>("objects")
            .ok()?
            .get::<Option<Table>>(form)
            .ok()??;
        let mut objects = list.sequence_values::<Table>().flatten();
        objects.find(|object| {
            let name = object.get::<String>("__name");
            name.is_ok_and(|name| name.eq_ignore_ascii_case(script))
        })
    }

    fn attach_form(
        &self,
        form_id: u32,
        owners: &[u32],
        required_class: &str,
        events: &[&str],
        allowed: &dyn Fn(&str) -> bool,
    ) -> AttachReport {
        self.budget.reset();
        let mut report = AttachReport::default();
        if self.is_attached(form_id) {
            for event in events.iter().filter(|event| **event != "OnInit") {
                self.send_to_form(form_id, event, &[]);
            }
            return report;
        }
        let mut order: Vec<String> = Vec::new();
        let mut properties: HashMap<String, Vec<ScriptProperty>> = HashMap::new();
        for owner in owners {
            for name in self.forms.script_names(*owner) {
                if !allowed(&name) {
                    continue;
                }
                let key = name.to_lowercase();
                if !properties.contains_key(&key) {
                    order.push(name.clone());
                }
                let rows = self.forms.script_properties(*owner, &name);
                self.note_row_faults(*owner, &name, &rows);
                properties.entry(key).or_default().extend(rows);
            }
        }
        for fault in self.forms.take_faults() {
            self.note("error", fault);
        }
        if order.is_empty() {
            return report;
        }
        report.first_attach = true;
        self.world().attach([form_id]);
        for name in order {
            let props = properties
                .get(&name.to_lowercase())
                .cloned()
                .unwrap_or_default(); // silent-ok: no rows means the script declares no properties.
            match self.new_object(form_id, &name, &props, required_class) {
                Ok(_) => report.attached.push(name),
                Err(reason) => report.skipped.push((name, reason)),
            }
        }
        for event in events {
            self.send_to_form(form_id, event, &[]);
        }
        report
    }

    /// Make the object of a script on a form, with its properties. The error says why not.
    fn new_object(
        &self,
        form_id: u32,
        name: &str,
        props: &[ScriptProperty],
        required_class: &str,
    ) -> Result<Table, String> {
        let make = || {
            let instantiate: Function = self.runtime.get("instantiate")?;
            instantiate.call::<Option<Table>>((self.runtime.clone(), name, form_id))
        };
        let object = make().map_err(|error| error.to_string())?;
        let object = object.ok_or("no converted script with this name")?;
        // silent-ok: a script without __name fails the inherits check below, which reports it.
        let class_name: String = object.get("__name").unwrap_or_default();
        // A script of another base type (a quest script in a reference's VMAD) must not
        // attach (#577): it would run events against the wrong kind of form.
        let refused = match self.inherits(&class_name, required_class) {
            Ok(true) => None,
            Ok(false) => Some(format!("script does not extend {required_class}")),
            Err(error) => Some(format!("its base types cannot be read: {error}")),
        };
        if let Some(reason) = refused {
            self.detach(form_id, &object);
            self.note(
                "error",
                format!("script {name} not attached to {form_id:08X}: {reason}"),
            );
            return Err(reason);
        }
        self.seed_properties(&object, form_id, name, props);
        Ok(object)
    }

    /// Run the functions of a dialogue line that an actor says. The script object lasts only for
    /// that (Creation Kit wiki, Topic Info Fragments, revision 26063). Returns how many ran.
    pub fn run_line(&self, speaker: u32, line: &LineScript) -> Result<usize, String> {
        self.budget.reset();
        let id = line.line;
        // The functions and the properties can spell the name of the script in different ways.
        let names = self.forms.script_names(id);
        let mut alike = names
            .iter()
            .filter(|name| name.eq_ignore_ascii_case(&line.script));
        let name = match (names.contains(&line.script), alike.next(), alike.next()) {
            (false, Some(_), Some(_)) => {
                return Err(format!(
                    "line {id:08X} has several scripts with the name {}",
                    line.script
                ));
            }
            (false, Some(name), None) => name.as_str(),
            _ => line.script.as_str(),
        };
        let props = self.forms.script_properties(id, name);
        self.note_row_faults(id, name, &props);
        let object = self.new_object(id, name, &props, "TopicInfo");
        let object = object.map_err(|error| format!("script {name} of line {id:08X}: {error}"))?;
        let args = self.event_args(&line.functions.join(", "), &[EventArg::Reference(speaker)]);
        // The last line of a conversation still belongs to it.
        let before = self.world().live.speaker.replace(speaker);
        let ran = args.map(|args| {
            let functions = line.functions.iter();
            functions
                .filter(|function| self.send_to_object(id, &object, function, &args))
                .count()
        });
        self.world().live.speaker = before;
        self.detach(id, &object);
        // Each line has a script of its own, so keeping them would fill the memory of the VM.
        if let Ok(classes) = self.runtime.get::<Table>("classes") {
            let _ = classes.raw_remove(name.to_ascii_lowercase());
        }
        for fault in self.forms.take_faults() {
            self.note("error", fault);
        }
        ran.ok_or_else(|| format!("script {name} of line {id:08X} got no speaker"))
    }

    /// Remove a rejected script object from the form's list.
    fn detach(&self, reference: u32, object: &Table) {
        if let Ok(objects) = self.runtime.get::<Table>("objects")
            && let Ok(list) = objects.get::<Table>(reference)
        {
            let mut kept = Vec::new();
            for value in list.sequence_values::<Table>().flatten() {
                // Not `equals`: that one takes all scripts of the form for the same.
                if value != *object {
                    kept.push(value);
                }
            }
            if let Ok(fresh) = self.lua.create_sequence_from(kept) {
                let _ = objects.set(reference, fresh);
            }
        }
    }

    fn note(&self, level: &str, message: String) {
        if let Ok(log) = self.runtime.get::<Function>("log") {
            let _ = log.call::<()>((self.runtime.clone(), level, message));
        }
    }

    /// Like [`Self::note`], but each distinct message logs once and the repeats are counted.
    fn note_once(&self, level: &str, message: String) {
        if let Ok(log) = self.runtime.get::<Function>("log_once") {
            let _ = log.call::<()>((self.runtime.clone(), level, message));
        }
    }

    /// Log each property whose rows are damaged. This runs when the rows are read, so a
    /// script that cannot attach still reports them. A base record that many references
    /// share logs its fault once.
    fn note_row_faults(&self, owner: u32, script: &str, props: &[ScriptProperty]) {
        for property in props {
            let name = &property.name;
            let fault = match &property.status {
                PropertyStatus::Edited | PropertyStatus::Removed { fault: None } => continue,
                PropertyStatus::Removed { fault: Some(fault) } => format!(
                    "removed property {name} has damaged value rows ({fault}); a removed property is not set"
                ),
                PropertyStatus::Unreadable(reason) => {
                    format!("property {name} is unreadable ({reason}); it is not set")
                }
            };
            self.note_once("error", format!("script {script} on {owner:08X}: {fault}"));
        }
    }

    /// Seed the properties of one script object. `props` lists the base record's rows
    /// before the reference's rows.
    fn seed_properties(
        &self,
        object: &Table,
        reference: u32,
        script: &str,
        props: &[ScriptProperty],
    ) {
        let set: Function = match self.runtime.get("set_property") {
            Ok(function) => function,
            Err(_) => return,
        };
        let find: Function = match self.runtime.get("find_method") {
            Ok(function) => function,
            Err(_) => return,
        };
        // Only an Edited row sets a value. xEdit 053da98 `wbDefinitionsTES5.pas` names VMAD
        // property flag 3 `Removed`: such a row sets nothing, so the script's own default
        // stays (#1052). When the base record also sets the property, the base value
        // stays; that merge is unverified against retail.
        let edited = || {
            props
                .iter()
                .filter(|row| row.status == PropertyStatus::Edited)
        };
        let mut rows_by_name: HashMap<String, Vec<&ScriptProperty>> = HashMap::new();
        for row in edited() {
            rows_by_name
                .entry(row.name.to_ascii_lowercase())
                .or_default()
                .push(row);
        }
        for property in edited() {
            let rows = &rows_by_name[&property.name.to_ascii_lowercase()];
            // The last Edited row of a name wins (a reference over its base record), at its
            // own place in the order. An earlier row runs only if the later one is
            // rejected, so a replaced alias binding never fixes the class of a shared
            // alias object.
            if !rows
                .last()
                .is_some_and(|last| std::ptr::eq(*last, property))
            {
                continue;
            }
            for row in rows.iter().rev() {
                if self.apply_property(object, reference, script, row, &set, &find) {
                    break;
                }
            }
        }
    }

    /// Set one property from its row. `false` when the value cannot be built or the setter
    /// rejects it, so an earlier row of the same property should apply instead.
    fn apply_property(
        &self,
        object: &Table,
        reference: u32,
        script: &str,
        property: &ScriptProperty,
        set: &Function,
        find: &Function,
    ) -> bool {
        let setter: Value = find
            .call((
                self.runtime.clone(),
                object.clone(),
                "",
                format!("set_{}", property.name),
            ))
            .unwrap_or(Value::Nil);
        if matches!(setter, Value::Nil) {
            self.note(
                "warn",
                format!(
                    "script {script} on {reference:08X} has no property {}; the attached value is ignored",
                    property.name
                ),
            );
            return true;
        }
        let declared = if property.value.has_alias_binding() {
            self.declared_type(object, &property.name)
        } else {
            None
        };
        let value = match self.property_value(
            &property.value,
            script,
            &property.name,
            declared.as_deref(),
        ) {
            Ok(value) => value,
            Err(error) => {
                self.note(
                    "error",
                    format!(
                        "script {script} on {reference:08X}: property {} could not be built: {error}",
                        property.name
                    ),
                );
                return false;
            }
        };
        if let Err(error) = set.call::<()>((
            self.runtime.clone(),
            object.clone(),
            property.name.clone(),
            value,
        )) {
            self.note(
                "error",
                format!(
                    "script {script} on {reference:08X}: setting property {} failed: {error}",
                    property.name
                ),
            );
            return false;
        }
        true
    }

    /// The Papyrus type a script declares for an auto property, lowercase and without the
    /// array suffix. Converted scripts record it as `__types["::<name>_var"]`, the backing
    /// variable of the property. The class chain is searched, because a derived script
    /// inherits properties its parent declares. `None` when no class in the chain names it.
    fn declared_type(&self, object: &Table, name: &str) -> Option<String> {
        let class_named: Function = self.runtime.get("class_named").ok()?; // silent-ok: a runtime without class lookup cannot name a type.
        let identifier_key: Function = self.runtime.get("identifier_key").ok()?; // silent-ok: a runtime without key lookup cannot name a type.
        let variable = format!("::{name}_var");
        let mut types: Option<Table> = object.get("__types").ok().flatten(); // silent-ok: a script without type metadata declares no types.
        let mut parent: Option<String> = object.get("__parent").ok().flatten(); // silent-ok: a script without a parent ends the search.
        for _ in 0..64 {
            if let Some(table) = &types
                && let Ok(Some(key)) = identifier_key.call::<Option<String>>((
                    self.runtime.clone(),
                    table.clone(),
                    variable.clone(),
                ))
                && let Ok(Some(declared)) = table.get::<Option<String>>(key)
            {
                let lowered = declared.to_lowercase();
                return Some(lowered.strip_suffix("[]").unwrap_or(&lowered).to_string());
            }
            let class: Option<Table> = parent
                .as_deref()
                .and_then(|name| class_named.call((self.runtime.clone(), name)).ok()); // silent-ok: an unknown parent ends the search.
            let class = class?;
            types = class.get("__types").ok().flatten(); // silent-ok: a class without type metadata declares no types.
            parent = class.get("__parent").ok().flatten(); // silent-ok: a class without a parent ends the search.
        }
        None
    }

    /// Whether the class is `ancestor` or derives from it, following `__parent`.
    fn inherits(&self, class_name: &str, ancestor: &str) -> mlua::Result<bool> {
        let inherits: Function = self.runtime.get("inherits")?;
        inherits.call((self.runtime.clone(), class_name, ancestor))
    }

    /// A new object of an alias class, which must set no instance fields of its own.
    /// [`Self::alias_object`] changes the class of a shared object by swapping only its
    /// metatable, from `Alias` to a subtype. That assumes `new` of every engine alias
    /// class sets nothing but the runtime's own two keys, so no field can be missing after
    /// the swap. A converted class that gains a field is refused with an error.
    fn new_alias_instance(&self, class: &Table, declared: &str) -> mlua::Result<Table> {
        let new: Function = class.get("new")?;
        let object: Table = new.call(self.runtime.clone())?;
        for pair in object.pairs::<String, Value>() {
            let (key, _) = pair?;
            if key != "__runtime" && key != "__state" {
                return Err(mlua::Error::runtime(format!(
                    "alias class {declared} sets the instance field {key}; a shared alias object cannot hold it"
                )));
            }
        }
        Ok(object)
    }

    /// The object for one quest alias. Properties with compatible declared types share it,
    /// so Papyrus `==` is true for the same alias. It stores the quest and alias ids for
    /// `ReferenceAlias.GetReference`, which reads the current fill in
    /// [`WorldState::aliases`]. One property may declare `Alias` and another a subtype of
    /// it; the object then takes the subtype's class. `None` when two declared types for one
    /// alias are unrelated (`ReferenceAlias` and `LocationAlias`).
    fn alias_object(&self, quest: u32, alias: u16, declared: &str) -> mlua::Result<Option<Table>> {
        let cache: Table = match self.runtime.get::<Option<Table>>("alias_objects")? {
            Some(table) => table,
            None => {
                let table = self.lua.create_table()?;
                self.runtime.set("alias_objects", table.clone())?;
                table
            }
        };
        let class_named: Function = self.runtime.get("class_named")?;
        let class: Table = class_named
            .call::<Option<Table>>((self.runtime.clone(), declared))?
            .ok_or_else(|| mlua::Error::runtime(format!("alias class {declared} not found")))?;
        // Also run for an upgrade, so a subtype that sets a field is refused there too.
        let fresh = self.new_alias_instance(&class, declared)?;
        let key = format!("{quest:08X}:{alias}");
        if let Some(object) = cache.get::<Option<Table>>(key.as_str())? {
            let held: String = object.get("__name")?;
            if self.inherits(&held, declared)? {
                return Ok(Some(object));
            }
            if self.inherits(declared, &held)? {
                // A script can `table.freeze` a property it holds, and mlua panics when the
                // metatable of a read-only table is set.
                if object.is_readonly() {
                    return Err(mlua::Error::runtime(format!(
                        "the shared object of this alias is read-only, so it cannot take the class {declared}"
                    )));
                }
                // The metatable swap is safe by the check in `new_alias_instance`.
                object.set_metatable(Some(class));
                return Ok(Some(object));
            }
            return Ok(None);
        }
        let object = fresh;
        object.raw_set("__form_id", quest)?;
        object.raw_set("__alias_id", alias)?;
        cache.set(key.as_str(), object.clone())?;
        Ok(Some(object))
    }

    fn property_value(
        &self,
        value: &PropertyValue,
        script: &str,
        name: &str,
        declared: Option<&str>,
    ) -> mlua::Result<Value> {
        Ok(match value {
            PropertyValue::None => Value::Nil,
            PropertyValue::Int(value) => value.into_lua(&self.lua)?,
            PropertyValue::Float(value) => Value::Number(*value),
            PropertyValue::Bool(value) => Value::Boolean(*value),
            PropertyValue::Str(value) => self.lua.create_string(value)?.into_lua(&self.lua)?,
            PropertyValue::Object {
                form_id,
                alias: Some(alias),
            } if *alias != VMAD_NO_ALIAS => {
                // Retail: an object value with an alias id other than -1 is bound to that
                // alias of the quest the FormID names (xEdit 053da98 `wbDefinitionsTES5.pas`,
                // VMAD Object Union: FormID, Alias). The property holds the alias. A
                // `ReferenceAlias` extends `Alias` in the Papyrus class tree, and its
                // `GetReference` returns the current fill, or None for an empty alias
                // (Creation Kit Papyrus reference, GetReference - ReferenceAlias).
                // Only the engine's own alias types are built. A derived alias script needs
                // the property values from the quest's alias VMAD section, which the world
                // database does not hold. An object with empty variables would be a
                // stand-in, so such a property stays None and says so.
                let quest = *form_id;
                let unset = |reason: String| {
                    self.note(
                        "warn",
                        format!(
                            "script {script} property {name}: alias {alias} of form {quest:08X} {reason}; the property stays None"
                        ),
                    );
                    Ok::<Value, mlua::Error>(Value::Nil)
                };
                let Some(declared) = declared else {
                    return unset("is bound, but the script declares no type for it".into());
                };
                if !BASE_ALIAS_TYPES.contains(&declared) {
                    return unset(if self.inherits(declared, "Alias")? {
                        format!(
                            "needs the alias script {declared}, and quest alias scripts are not attached yet"
                        )
                    } else {
                        format!("is bound to type {declared}, which is not an alias type")
                    });
                }
                if self.forms.record_type(quest).as_deref() != Some("QUST") {
                    return unset("names a form that is not a quest in the world database".into());
                }
                match self.alias_object(quest, *alias, declared)? {
                    Some(object) => Value::Table(object),
                    None => {
                        return unset(format!(
                            "is declared {declared} here and an unrelated alias type elsewhere"
                        ));
                    }
                }
            }
            PropertyValue::Object { form_id, .. } => {
                if *form_id == 0 {
                    return Ok(Value::Nil);
                }
                match self.forms.record_type(*form_id) {
                    Some(record) => {
                        let proxy: Function = self.runtime.get("proxy")?;
                        proxy.call((self.runtime.clone(), *form_id, class_for_record(&record)))?
                    }
                    None => {
                        self.note(
                            "warn",
                            format!(
                                "script {script} property {name}: form {form_id:08X} is not in the world database; the property stays None"
                            ),
                        );
                        Value::Nil
                    }
                }
            }
            PropertyValue::Array(items) => {
                let create: Function = self.runtime.get("array_create")?;
                let table: Table = create.call((self.runtime.clone(), items.len()))?;
                for (index, item) in items.iter().enumerate() {
                    table.set(
                        index + 1,
                        self.property_value(item, script, name, declared)?,
                    )?;
                }
                Value::Table(table)
            }
        })
    }

    /// Send an event to every script object attached to the form. Returns how many objects
    /// had a handler. `args` are form ids turned into reference proxies.
    pub fn send_to_form(&self, form_id: u32, event: &str, args: &[EventArg]) -> usize {
        let Ok(objects) = self.runtime.get::<Table>("objects") else {
            return 0;
        };
        let Ok(list) = objects.get::<Table>(form_id) else {
            return 0;
        };
        let Some(args) = self.event_args(event, args) else {
            return 0;
        };
        let objects: Vec<Table> = list.sequence_values::<Table>().flatten().collect();
        objects
            .iter()
            .filter(|object| self.send_to_object(form_id, object, event, &args))
            .count()
    }

    /// The arguments of an event. `None`, with a log line, when one cannot be built.
    fn event_args(&self, event: &str, args: &[EventArg]) -> Option<Vec<Value>> {
        // Building arguments runs Lua (`proxy`), so the budget must be whole first.
        self.budget.reset();
        let args: mlua::Result<_> = args.iter().map(|arg| arg.to_lua(self)).collect();
        args.map_err(|error| {
            self.note_once(
                "error",
                format!("event {event}: argument could not be built: {error}"),
            );
        })
        .ok() // silent-ok: logged above.
    }

    /// Send an event to one script object. Returns whether it has a handler.
    fn send_to_object(&self, form_id: u32, object: &Table, event: &str, args: &[Value]) -> bool {
        self.budget.reset();
        let send = || {
            let send: Function = self.runtime.get("send_event")?;
            let mut call_args = MultiValue::new();
            call_args.push_back(Value::Table(self.runtime.clone()));
            call_args.push_back(Value::Table(object.clone()));
            // `create_string` fails when the VM is at its memory limit. That is a script
            // problem, never an engine panic: log it and skip this object.
            call_args.push_back(Value::String(self.lua.create_string(event)?));
            call_args.extend(args.iter().cloned());
            send.call::<bool>(call_args)
        };
        send().unwrap_or_else(|error| {
            self.note_once("error", format!("event {event} on {form_id:08X}: {error}"));
            false
        })
    }

    /// The player activated `reference`.
    pub fn activate(&self, reference: u32, activator: u32) -> usize {
        self.send_to_form(reference, "OnActivate", &[EventArg::Reference(activator)])
    }

    /// Advance script time: wake waits and fire registered updates.
    pub fn advance(&self, seconds: f32) {
        self.budget.reset();
        if let Ok(advance) = self.runtime.get::<Function>("advance")
            && let Err(error) = advance.call::<()>((self.runtime.clone(), f64::from(seconds)))
        {
            self.note("error", format!("scheduler failed: {error}"));
        }
    }

    /// Tell the scripts the time of the game, and send the updates that are due.
    pub fn set_game_time(&self, days: f64, hour: f64) {
        self.world().set_clock(days, hour);
        self.budget.reset();
        if let Ok(set) = self.runtime.get::<Function>("set_game_time")
            && let Err(error) = set.call::<()>((self.runtime.clone(), days * 24.0 + hour))
        {
            self.note("error", format!("the timers in game time failed: {error}"));
        }
    }

    /// The words for an objective of a quest. `None` when it has none.
    pub fn objective_text(&self, quest: u32, number: i64) -> Option<ObjectiveText> {
        self.forms.objective_text(&self.world(), quest, number)
    }

    /// Run `chunk` as a script thread so it may `Utility.Wait`. Tests use this to drive
    /// scripts directly; the engine goes through events.
    pub fn run_thread(&self, label: &str, chunk: &str) -> mlua::Result<()> {
        self.budget.reset();
        let function = self
            .lua
            .load(chunk)
            .set_name(format!("@{label}"))
            .into_function()?;
        let spawn: Function = self.runtime.get("spawn")?;
        spawn.call::<()>((self.runtime.clone(), label.to_string(), function))
    }

    /// The script object for a form's first attached script, if any.
    pub fn object(&self, form_id: u32) -> Option<Table> {
        // silent-ok: a missing script object is the expected "no script attached" answer.
        let objects = self.runtime.get::<Table>("objects").ok()?;
        // silent-ok: a missing script object is the expected "no script attached" answer.
        let list = objects.get::<Table>(form_id).ok()?;
        list.get::<Table>(1).ok() // silent-ok: an absent entry means no script attached.
    }

    pub fn is_attached(&self, reference: u32) -> bool {
        self.world().has_attached(reference)
    }
}

/// An event argument as a form reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventArg {
    Reference(u32),
}

impl EventArg {
    fn to_lua(self, host: &PapyrusHost) -> mlua::Result<Value> {
        match self {
            EventArg::Reference(id) => {
                let class = reference_class(&*host.forms, id);
                let proxy: Function = host.runtime.get("proxy")?;
                proxy.call((host.runtime.clone(), id, class))
            }
        }
    }
}

/// The converted class a record type's forms are seen as.
pub fn class_for_record(record_type: &str) -> &'static str {
    match record_type {
        "QUST" => "Quest",
        "REFR" | "PGRE" | "PMIS" | "PHZD" | "PARW" | "PBAR" | "PBEA" | "PCON" | "PFLA" => {
            "ObjectReference"
        }
        "ACHR" => "Actor",
        "ACTI" => "Activator",
        "NPC_" => "ActorBase",
        "FACT" => "Faction",
        "KYWD" => "Keyword",
        "MESG" => "Message",
        "GLOB" => "GlobalVariable",
        "WEAP" => "Weapon",
        "ARMO" => "Armor",
        "MISC" => "MiscObject",
        "DOOR" => "Door",
        "CONT" => "Container",
        "BOOK" => "Book",
        "STAT" => "Static",
        "LCTN" => "Location",
        "SCEN" => "Scene",
        "SPEL" => "Spell",
        "PACK" => "Package",
        "LVLI" => "LeveledItem",
        "LVLN" => "LeveledActor",
        "LVSP" => "LeveledSpell",
        "FLST" => "FormList",
        "IDLE" => "Idle",
        "SOUN" => "Sound",
        "SNCT" => "SoundCategory",
        "MUSC" => "MusicType",
        "WRLD" => "WorldSpace",
        "DIAL" => "Topic",
        "INFO" => "TopicInfo",
        "PERK" => "Perk",
        "RACE" => "Race",
        "CLAS" => "Class",
        "OTFT" => "Outfit",
        "VTYP" => "VoiceType",
        "EFSH" => "EffectShader",
        "RFCT" => "VisualEffect",
        "EXPL" => "Explosion",
        "PROJ" => "Projectile",
        "HAZD" => "Hazard",
        "IMAD" => "ImageSpaceModifier",
        "MGEF" => "MagicEffect",
        "ENCH" => "Enchantment",
        "WTHR" => "Weather",
        "ASTP" => "AssociationType",
        "ECZN" => "EncounterZone",
        "IPDS" => "ImpactDataSet",
        "LIGH" => "Light",
        "INGR" => "Ingredient",
        "ALCH" => "Potion",
        "AMMO" => "Ammo",
        "KEYM" => "Key",
        "FLOR" => "Flora",
        "FURN" => "Furniture",
        "SHOU" => "Shout",
        "WOOP" => "WordOfPower",
        "SCRL" => "Scroll",
        "SLGM" => "SoulGem",
        "COBJ" => "ConstructibleObject",
        "TACT" => "TalkingActivator",
        "APPA" => "Apparatus",
        "CELL" => "Cell",
        _ => "Form",
    }
}

/// The converted class of a placed reference. One without a record counts as an object.
fn reference_class(forms: &dyn FormSource, reference: u32) -> &'static str {
    if reference == PLAYER_REFERENCE {
        return "Actor";
    }
    match forms.record_type(reference).as_deref() {
        Some("ACHR") => "Actor",
        _ => "ObjectReference",
    }
}

// ---- Natives -------------------------------------------------------------------------

type NativeResult = mlua::Result<Value>;

fn form_of(target: &Table) -> mlua::Result<u32> {
    target
        .get::<Option<u32>>("__form_id")?
        .ok_or_else(|| mlua::Error::runtime("this script object has no form id"))
}

fn form_arg(value: Option<&Value>) -> Option<u32> {
    match value {
        Some(Value::Table(table)) => table.get::<Option<u32>>("__form_id").ok().flatten(), // silent-ok: a non-form table argument has no form id.
        _ => None,
    }
}

fn int_arg(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Integer(value)) => Some(i64::from(*value)),
        Some(Value::Number(value)) => Some(*value as i64),
        _ => None,
    }
}

fn number_arg(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Integer(value)) => Some(f64::from(*value)),
        Some(Value::Number(value)) => Some(*value),
        _ => None,
    }
}

fn bool_arg(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Boolean(value)) => *value,
        Some(Value::Nil) | None => default,
        _ => default,
    }
}

fn string_arg(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(value)) => value.to_string_lossy(),
        _ => String::new(),
    }
}

fn runtime_of(target: &Table) -> mlua::Result<Table> {
    target.get("__runtime")
}

fn proxy(lua: &Lua, runtime: &Table, form_id: u32, class: &str) -> NativeResult {
    let _ = lua;
    let make: Function = runtime.get("proxy")?;
    make.call((runtime.clone(), form_id, class))
}

fn log_once(runtime: &Table, key: &str, message: &str) {
    if let Ok(note) = runtime.get::<Function>("note_once") {
        let _ = note.call::<()>((runtime.clone(), key.to_string(), message.to_string()));
    }
}

fn native(
    lua: &Lua,
    runtime: &Table,
    class: &str,
    function: &str,
    body: impl Fn(&Lua, &Table, &[Value]) -> NativeResult + 'static,
) -> mlua::Result<()> {
    let callback = lua.create_function(move |lua, (target, args): (Table, MultiValue)| {
        let args: Vec<Value> = args.into_iter().collect();
        body(lua, &target, &args)
    })?;
    runtime::register_native(runtime, class, function, callback)
}

/// Commands that ask for one thing about a form: keywords, base records, factions, locations of
/// aliases, random numbers.
fn bind_plain_values(lua: &Lua, runtime: &Table, parts: &HostParts) -> mlua::Result<()> {
    let (world, forms) = (parts.world.clone(), parts.forms.clone());

    let source = forms.clone();
    native(lua, runtime, "Game", "GetForm", move |lua, target, args| {
        let form = int_arg(args.first()).and_then(|form| {
            i32::try_from(form)
                .ok() // silent-ok: then it can only be the id itself.
                .map(|signed| signed as u32)
                .or_else(|| u32::try_from(form).ok()) // silent-ok: no form has such an id.
        });
        let record = form.and_then(|form| Some((form, source.record_type(form)?)));
        match record {
            Some((form, record)) => {
                proxy(lua, &runtime_of(target)?, form, class_for_record(&record))
            }
            None => Ok(Value::Nil),
        }
    })?;
    let source = forms.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "GetBaseObject",
        move |lua, target, _| {
            let base = source.base_form(form_of(target)?);
            let record = base.and_then(|base| Some((base, source.record_type(base)?)));
            match record {
                Some((base, record)) => {
                    proxy(lua, &runtime_of(target)?, base, class_for_record(&record))
                }
                None => Ok(Value::Nil),
            }
        },
    )?;
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "Form",
        "HasKeyword",
        move |_, target, args| {
            let form = form_of(target)?;
            // Without a keyword there is nothing to have.
            let Some(keyword) = form_arg(args.first()) else {
                return Ok(Value::Boolean(false));
            };
            let answer = source.has_keyword(&state.borrow(), form, keyword);
            if answer.is_none() {
                log_once(
                    &runtime_of(target)?,
                    "host::HasKeyword",
                    &format!(
                        "Form.HasKeyword cannot tell for {form:08X} and others; it says false"
                    ),
                );
            }
            Ok(Value::Boolean(answer == Some(true)))
        },
    )?;

    // Creation Kit wiki: SetAlly (revision 25839), SetEnemy (25868), GetReaction (25286).
    for (name, plain, mild) in [("SetAlly", 2, 3), ("SetEnemy", 1, 0)] {
        let state = world.clone();
        native(lua, runtime, "Faction", name, move |_, target, args| {
            let faction = form_of(target)?;
            let Some(other) = form_arg(args.first()) else {
                return Err(mlua::Error::runtime(format!("{name} needs a faction")));
            };
            let reaction = |is_mild| if is_mild { mild } else { plain };
            let reactions = &mut state.borrow_mut().reactions;
            reactions.insert((faction, other), reaction(bool_arg(args.get(1), false)));
            reactions.insert((other, faction), reaction(bool_arg(args.get(2), false)));
            Ok(Value::Nil)
        })?;
    }
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "Faction",
        "GetReaction",
        move |_, target, args| {
            let faction = form_of(target)?;
            let Some(other) = form_arg(args.first()) else {
                return Err(mlua::Error::runtime("GetReaction needs a faction"));
            };
            let set = state.borrow().reactions.get(&(faction, other)).copied();
            let reaction = set.or_else(|| source.faction_reaction(faction, other));
            let reaction = reaction.ok_or_else(|| {
                mlua::Error::runtime(format!("the reaction of {faction:08X} is not known"))
            })?;
            Ok(Value::Number(f64::from(reaction)))
        },
    )?;

    let alias_of = |target: &Table| {
        let alias = target.get::<Option<u16>>("__alias_id")?;
        let alias = alias.ok_or_else(|| mlua::Error::runtime("this is no alias of a quest"))?;
        Ok::<_, mlua::Error>((form_of(target)?, alias))
    };
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "LocationAlias",
        "GetLocation",
        move |lua, target, _| {
            let (quest, alias) = alias_of(target)?;
            match alias_location(&state.borrow(), &*source, quest, alias) {
                Some(location) => proxy(lua, &runtime_of(target)?, location, "Location"),
                None => Ok(Value::Nil),
            }
        },
    )?;
    let state = world.clone();
    native(
        lua,
        runtime,
        "LocationAlias",
        "ForceLocationTo",
        move |_, target, args| {
            let location = form_arg(args.first());
            state
                .borrow_mut()
                .locations
                .insert(alias_of(target)?, location);
            Ok(Value::Nil)
        },
    )?;
    // Creation Kit wiki, Clear - ReferenceAlias (revision 24934): only an optional alias can be
    // cleared.
    for class in ["ReferenceAlias", "LocationAlias"] {
        let state = world.clone();
        let source = forms.clone();
        native(lua, runtime, class, "Clear", move |_, target, _| {
            let (quest, alias) = alias_of(target)?;
            let start = source.quest_start(quest);
            if start.is_some_and(|start| !start.is_optional(alias)) {
                return Err(mlua::Error::runtime(format!(
                    "alias {alias} of quest {quest:08X} is not optional and cannot be cleared"
                )));
            }
            let mut world = state.borrow_mut();
            let world = &mut *world;
            let filled = match class {
                "ReferenceAlias" => &mut world.aliases,
                _ => &mut world.locations,
            };
            filled.insert((quest, alias), None);
            Ok(Value::Nil)
        })?;
    }

    // The standard library starts each hasher with random keys.
    let seed = RandomState::new().build_hasher().finish();
    let random = Rc::new(Cell::new(seed));
    let next = Rc::clone(&random);
    native(lua, runtime, "Utility", "RandomInt", move |_, _, args| {
        let (Some(low), Some(high)) = (int_arg(args.first()), int_arg(args.get(1))) else {
            return Err(mlua::Error::runtime("RandomInt needs two numbers"));
        };
        let count = high.checked_sub(low).and_then(|span| span.checked_add(1));
        let Some(count @ 1..) = count else {
            return Err(mlua::Error::runtime("RandomInt needs a range"));
        };
        let number = low + (random_unit(&next) * count as f64) as i64;
        Ok(Value::Number(number as f64))
    })?;
    native(lua, runtime, "Utility", "RandomFloat", move |_, _, args| {
        let (Some(low), Some(high)) = (number_arg(args.first()), number_arg(args.get(1))) else {
            return Err(mlua::Error::runtime("RandomFloat needs two numbers"));
        };
        Ok(Value::Number(low + random_unit(&random) * (high - low)))
    })?;
    let (state, source) = (world, forms);
    native(
        lua,
        runtime,
        "Utility",
        "GetCurrentGameTime",
        move |_, _, _| {
            // Creation Kit wiki, GetCurrentGameTime - Utility (revision 25107): the same as the global.
            let days = source.global_value(&state.borrow(), GAME_DAYS_PASSED);
            let days = days.ok_or_else(|| mlua::Error::runtime("the time is not known"))?;
            Ok(Value::Number(f64::from(days)))
        },
    )
}

/// A random number from 0 up to 1, without 1 (SplitMix64).
fn random_unit(state: &Cell<u64>) -> f64 {
    state.set(state.get().wrapping_add(0x9E37_79B9_7F4A_7C15));
    let mut mixed = state.get();
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (mixed >> 32) as f64 / 4_294_967_296.0
}

/// The actor values: skills, behaviour and the variables that packages and dialogue look at.
fn bind_actor_values(lua: &Lua, runtime: &Table, parts: &HostParts) -> mlua::Result<()> {
    let (world, forms) = (parts.world.clone(), parts.forms.clone());
    for name in ["GetActorValue", "GetBaseActorValue"] {
        let state = world.clone();
        let source = forms.clone();
        native(lua, runtime, "Actor", name, move |_, target, args| {
            let actor = form_of(target)?;
            let value = string_arg(args.first());
            let number = actor_value_number(&value);
            let answer = number.and_then(|number| match name {
                "GetActorValue" => source.actor_value(&state.borrow(), actor, number),
                _ => source.base_actor_value(&state.borrow(), actor, number),
            });
            let answer = answer.ok_or_else(|| {
                let reason = format!("the actor value {value} of {actor:08X} is not known");
                mlua::Error::runtime(reason)
            })?;
            Ok(Value::Number(f64::from(answer)))
        })?;
    }
    type Ask = fn(&dyn FormSource, u32) -> Option<bool>;
    let questions: [(&str, &str, Ask); 2] = [
        ("Actor", "IsDead", |forms, actor| forms.is_dead(actor)),
        ("ActorBase", "IsUnique", |forms, actor| {
            forms.is_unique(actor)
        }),
    ];
    for (class, name, ask) in questions {
        let source = forms.clone();
        native(lua, runtime, class, name, move |_, target, _| {
            let actor = form_of(target)?;
            let answer = ask(&*source, actor);
            let answer = answer.ok_or_else(|| {
                mlua::Error::runtime(format!("{name} is not known for {actor:08X}"))
            })?;
            Ok(Value::Boolean(answer))
        })?;
    }
    // Creation Kit wiki: SetActorValue (revision 25834) sets the base and leaves the modifiers,
    // ModActorValue (25560) and ForceActorValue (25038) change the permanent modifier.
    for name in ["SetActorValue", "ModActorValue", "ForceActorValue"] {
        let state = world.clone();
        let source = forms.clone();
        native(lua, runtime, "Actor", name, move |_, target, args| {
            let actor = form_of(target)?;
            let value = string_arg(args.first());
            let Some(amount) = number_arg(args.get(1)) else {
                return Err(mlua::Error::runtime(format!("{name} needs a number")));
            };
            let amount = amount as f32;
            let now = |number| source.actor_value(&state.borrow(), actor, number);
            let change = actor_value_number(&value).and_then(|number| match name {
                "SetActorValue" => Some((number, Some(amount), 0.0)),
                "ModActorValue" => Some((number, None, amount)),
                _ => Some((number, None, amount - now(number)?)),
            });
            let Some((number, base, added)) = change else {
                log_once(
                    &runtime_of(target)?,
                    &format!("host::{name}::{value}"),
                    &format!("Actor.{name} cannot change {value} yet"),
                );
                return Ok(Value::Nil);
            };
            let mut world = state.borrow_mut();
            world.change_actor_value(actor, number, base, added);
            Ok(Value::Nil)
        })?;
    }
    let source = forms.clone();
    native(lua, runtime, "Actor", "GetLevel", move |_, target, _| {
        let actor = form_of(target)?;
        let level = source.level(actor).ok_or_else(|| {
            mlua::Error::runtime(format!("the level of {actor:08X} is not known"))
        })?;
        Ok(Value::Number(f64::from(level)))
    })
}

/// The objectives of quests. They are only kept; nothing shows them yet.
/// Whether a quest has an objective. A quest that is no record of the pack can have any.
fn has_objective(forms: &dyn FormSource, quest: u32, number: i64) -> bool {
    let start = forms.quest_start(quest);
    start.is_none_or(|start| start.objectives().contains(&number))
}

/// The numbers on the keywords of a location (Creation Kit wiki, SetKeywordData - Location, revision
/// 25906, and `GetKeywordDataForLocation`, revision 23375: 0 when none was stored).
fn bind_keyword_data(lua: &Lua, runtime: &Table, parts: &HostParts) -> mlua::Result<()> {
    let key = |target: &Table, args: &[Value]| {
        let keyword = form_arg(args.first());
        let keyword = keyword.ok_or_else(|| mlua::Error::runtime("the keyword is missing"))?;
        Ok::<_, mlua::Error>((form_of(target)?, keyword))
    };
    let state = parts.world.clone();
    native(
        lua,
        runtime,
        "Location",
        "SetKeywordData",
        move |_, target, args| {
            let number = number_arg(args.get(1));
            let number = number.ok_or_else(|| mlua::Error::runtime("the number is missing"))?;
            let key = key(target, args)?;
            state.borrow_mut().keyword_data.insert(key, single(number));
            Ok(Value::Nil)
        },
    )?;
    let state = parts.world.clone();
    native(
        lua,
        runtime,
        "Location",
        "GetKeywordData",
        move |_, target, args| {
            let (location, keyword) = key(target, args)?;
            Ok(Value::Number(
                match state.borrow().keyword_data(location, keyword) {
                    Some(stored) => f64::from(stored),
                    None => 0.0,
                },
            ))
        },
    )
}

fn bind_objectives(lua: &Lua, runtime: &Table, parts: &HostParts) -> mlua::Result<()> {
    use ObjectiveChange::{Completed, Failed, Shown};
    type Part = fn(&mut Objective) -> &mut bool;
    let list: [(&str, &str, ObjectiveChange, Part); 3] = [
        (
            "SetObjectiveDisplayed",
            "IsObjectiveDisplayed",
            Shown,
            |objective| &mut objective.displayed,
        ),
        (
            "SetObjectiveCompleted",
            "IsObjectiveCompleted",
            Completed,
            |objective| &mut objective.completed,
        ),
        (
            "SetObjectiveFailed",
            "IsObjectiveFailed",
            Failed,
            |objective| &mut objective.failed,
        ),
    ];
    let number = |args: &[Value]| {
        let number = int_arg(args.first());
        number.ok_or_else(|| mlua::Error::runtime("an objective needs its number"))
    };
    for (set, is, change, part) in list {
        let (state, source) = (parts.world.clone(), parts.forms.clone());
        native(lua, runtime, "Quest", set, move |_, target, args| {
            let (quest, number) = (form_of(target)?, number(args)?);
            // Creation Kit wiki, SetObjectiveDisplayed (revision 15637): nothing happens to an
            // objective that the quest does not have.
            if !has_objective(&*source, quest, number) {
                return Ok(Value::Nil);
            }
            let mut world = state.borrow_mut();
            let objective = world.objectives.entry((quest, number)).or_default();
            let before = std::mem::replace(part(objective), bool_arg(args.get(1), true));
            let is_new = *part(objective) && (!before || bool_arg(args.get(2), false));
            if is_new && objective.displayed {
                world.effects.push(Effect::Objective {
                    quest,
                    number,
                    change,
                });
            }
            Ok(Value::Nil)
        })?;
        let state = parts.world.clone();
        native(lua, runtime, "Quest", is, move |_, target, args| {
            let key = (form_of(target)?, number(args)?);
            let objective = state.borrow().objectives.get(&key).copied();
            // silent-ok: an objective that no script touched is hidden and open.
            Ok(Value::Boolean(*part(&mut objective.unwrap_or_default())))
        })?;
    }
    let state = parts.world.clone();
    let source = parts.forms.clone();
    native(
        lua,
        runtime,
        "Quest",
        "CompleteAllObjectives",
        move |_, target, _| {
            let quest = form_of(target)?;
            let mut world = state.borrow_mut();
            for number in source
                .quest_start(quest)
                .iter()
                .flat_map(|start| start.objectives())
            {
                let objective = world.objectives.entry((quest, *number)).or_default();
                let before = std::mem::replace(&mut objective.completed, true);
                if objective.displayed && !before {
                    world.effects.push(Effect::Objective {
                        quest,
                        number: *number,
                        change: Completed,
                    });
                }
            }
            Ok(Value::Nil)
        },
    )
}

fn bind_natives(lua: &Lua, runtime: &Table, parts: &HostParts) -> mlua::Result<()> {
    let (world, forms) = (parts.world.clone(), parts.forms.clone());
    // Game
    native(lua, runtime, "Game", "GetPlayer", {
        move |lua, target, _| proxy(lua, &runtime_of(target)?, PLAYER_REFERENCE, "Actor")
    })?;

    // ObjectReference
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "Disable",
        move |_, target, _| {
            let reference = form_of(target)?;
            let mut world = state.borrow_mut();
            let was_enabled = !world.disabled.contains(&reference)
                && (world.enabled.contains(&reference) || source.initially_enabled(reference));
            world.enabled.remove(&reference);
            world.disabled.insert(reference);
            if was_enabled {
                world.effects.push(Effect::Disable { reference });
            }
            Ok(Value::Nil)
        },
    )?;
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "Enable",
        move |_, target, _| {
            let reference = form_of(target)?;
            let mut world = state.borrow_mut();
            let was_disabled = world.disabled.contains(&reference)
                || (!world.enabled.contains(&reference) && !source.initially_enabled(reference));
            world.disabled.remove(&reference);
            world.enabled.insert(reference);
            if was_disabled {
                world.effects.push(Effect::Enable { reference });
            }
            Ok(Value::Nil)
        },
    )?;
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "IsDisabled",
        move |_, target, _| {
            let reference = form_of(target)?;
            let world = state.borrow();
            let disabled = world.disabled.contains(&reference)
                || (!world.enabled.contains(&reference) && !source.initially_enabled(reference));
            Ok(Value::Boolean(disabled))
        },
    )?;
    let state = world.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "Lock",
        move |_, target, args| {
            let reference = form_of(target)?;
            let locked = bool_arg(args.first(), true);
            let mut world = state.borrow_mut();
            world.locked.insert(reference, locked);
            world.effects.push(Effect::Lock { reference, locked });
            Ok(Value::Nil)
        },
    )?;
    let source = forms.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "GetLinkedRef",
        move |lua, target, args| {
            let reference = form_of(target)?;
            let keyword = form_arg(args.first());
            match source.linked_ref(reference, keyword) {
                Some(linked) => {
                    let class = reference_class(&*source, linked);
                    proxy(lua, &runtime_of(target)?, linked, class)
                }
                None => Ok(Value::Nil),
            }
        },
    )?;
    let state = world.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "PlayAnimation",
        move |_, target, args| {
            let reference = form_of(target)?;
            let event = string_arg(args.first());
            let runtime = runtime_of(target)?;
            log_once(
                &runtime,
                "host::PlayAnimation",
                "ObjectReference.PlayAnimation has no animation graph to run yet; it returns false",
            );
            state
                .borrow_mut()
                .effects
                .push(Effect::PlayAnimation { reference, event });
            Ok(Value::Boolean(false))
        },
    )?;
    let state = world.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "AddItem",
        move |_, target, args| {
            let container = form_of(target)?;
            let Some(item) = form_arg(args.first()) else {
                return Err(mlua::Error::runtime("AddItem needs an item form"));
            };
            let count = int_arg(args.get(1)).unwrap_or(1);
            *state
                .borrow_mut()
                .items
                .entry((container, item))
                .or_insert(0) += count;
            Ok(Value::Nil)
        },
    )?;
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "RemoveItem",
        move |_, target, args| {
            let container = form_of(target)?;
            let Some(item) = form_arg(args.first()) else {
                return Err(mlua::Error::runtime("RemoveItem needs an item form"));
            };
            let wanted = match args.get(1) {
                None | Some(Value::Nil) => 1,
                count => int_arg(count).ok_or_else(|| {
                    mlua::Error::runtime("the count of RemoveItem is not a number")
                })?,
            };
            let mut world = state.borrow_mut();
            let added = world.items.entry((container, item)).or_insert(0);
            // A reference cannot lose more than it has. When the start is unknown, only what
            // scripts added is sure to be there.
            let start = source.start_items(container, item).map(i64::from);
            let has = start.map_or(*added, |start| start + *added);
            let removed = wanted.clamp(0, has.max(0));
            *added -= removed;
            if let Some(receiver) = form_arg(args.get(3)) {
                *world.items.entry((receiver, item)).or_insert(0) += removed;
            }
            Ok(Value::Nil)
        },
    )?;
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "GetItemCount",
        move |_, target, args| {
            let container = form_of(target)?;
            let Some(item) = form_arg(args.first()) else {
                return Err(mlua::Error::runtime("GetItemCount needs an item form"));
            };
            let added = state.borrow().items.get(&(container, item)).copied();
            let start = source.start_items(container, item);
            if start.is_none() {
                log_once(
                    &runtime_of(target)?,
                    "host::GetItemCount",
                    "ObjectReference.GetItemCount cannot tell what a reference started with; it counts only what scripts added",
                );
            }
            let known = [start.map(i64::from), added];
            let count: i64 = known.into_iter().flatten().sum();
            Ok(Value::Number(count as f64))
        },
    )?;
    let state = world.clone();
    native(
        lua,
        runtime,
        "ObjectReference",
        "AddToMap",
        move |_, target, _| {
            let reference = form_of(target)?;
            let runtime = runtime_of(target)?;
            log_once(
                &runtime,
                "host::AddToMap",
                "ObjectReference.AddToMap records the marker as discovered; there is no map to show it on yet",
            );
            let mut world = state.borrow_mut();
            if world.map_markers.insert(reference) {
                world.effects.push(Effect::AddToMap { reference });
            }
            Ok(Value::Nil)
        },
    )?;

    // Actor
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "Actor",
        "IsInFaction",
        move |_, target, args| {
            let actor = form_of(target)?;
            let Some(faction) = form_arg(args.first()) else {
                return Ok(Value::Boolean(false));
            };
            let set = state.borrow().factions.get(&(actor, faction)).copied();
            let rank = match set {
                Some(rank) => rank,
                None => source.faction_rank(actor, faction).flatten().map(i64::from),
            };
            Ok(Value::Boolean(rank.is_some_and(|rank| rank >= 0)))
        },
    )?;
    let state = world.clone();
    native(
        lua,
        runtime,
        "Actor",
        "SetFactionRank",
        move |_, target, args| {
            let actor = form_of(target)?;
            let Some(faction) = form_arg(args.first()) else {
                return Err(mlua::Error::runtime("SetFactionRank needs a faction form"));
            };
            let rank = int_arg(args.get(1)).unwrap_or(0);
            let mut world = state.borrow_mut();
            world.factions.insert((actor, faction), Some(rank));
            Ok(Value::Nil)
        },
    )?;
    let state = world.clone();
    native(
        lua,
        runtime,
        "Actor",
        "RemoveFromFaction",
        move |_, target, args| {
            let actor = form_of(target)?;
            let Some(faction) = form_arg(args.first()) else {
                return Err(mlua::Error::runtime(
                    "RemoveFromFaction needs a faction form",
                ));
            };
            state.borrow_mut().factions.insert((actor, faction), None);
            Ok(Value::Nil)
        },
    )?;

    let state = world.clone();
    native(
        lua,
        runtime,
        "Actor",
        "SetRelationshipRank",
        move |_, target, args| {
            let actor = form_of(target)?;
            let rank = int_arg(args.get(1)).and_then(|rank| i8::try_from(rank).ok()); // silent-ok: reported below.
            let (Some(other), Some(rank @ -4..=4)) = (form_arg(args.first()), rank) else {
                return Err(mlua::Error::runtime(
                    "SetRelationshipRank needs an actor and a rank from -4 to 4",
                ));
            };
            let pair = WorldState::pair(actor, other);
            state.borrow_mut().relationships.insert(pair, rank);
            Ok(Value::Nil)
        },
    )?;
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "Actor",
        "GetRelationshipRank",
        move |_, target, args| {
            let actor = form_of(target)?;
            let Some(other) = form_arg(args.first()) else {
                return Err(mlua::Error::runtime("GetRelationshipRank needs an actor"));
            };
            let pair = WorldState::pair(actor, other);
            let set = state.borrow().relationships.get(&pair).copied();
            let rank = set.or_else(|| source.relationship_rank(actor, other));
            let rank = rank.ok_or_else(|| {
                mlua::Error::runtime(format!(
                    "the relationship of {actor:08X} and {other:08X} is not known"
                ))
            })?;
            Ok(Value::Number(f64::from(rank)))
        },
    )?;

    // GlobalVariable
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "GlobalVariable",
        "GetValue",
        move |_, target, _| {
            let global = form_of(target)?;
            let value = source.global_value(&state.borrow(), global);
            let value = value.ok_or_else(|| {
                mlua::Error::runtime(format!("the value of global {global:08X} is not known"))
            })?;
            Ok(Value::Number(f64::from(value)))
        },
    )?;
    let state = world.clone();
    native(
        lua,
        runtime,
        "GlobalVariable",
        "SetValue",
        move |_, target, args| {
            let global = form_of(target)?;
            let value = match args.first() {
                Some(Value::Number(value)) => *value,
                Some(Value::Integer(value)) => f64::from(*value),
                _ => return Err(mlua::Error::runtime("SetValue needs a number")),
            };
            if is_clock(global) {
                log_once(
                    &runtime_of(target)?,
                    "host::SetClock",
                    "GlobalVariable.SetValue cannot move the clock yet",
                );
                return Ok(Value::Nil);
            }
            state.borrow_mut().globals.insert(global, value as f32);
            Ok(Value::Nil)
        },
    )?;

    bind_plain_values(lua, runtime, parts)?;
    bind_actor_values(lua, runtime, parts)?;
    bind_objectives(lua, runtime, parts)?;
    bind_keyword_data(lua, runtime, parts)?;

    // ReferenceAlias
    let state = world.clone();
    native(
        lua,
        runtime,
        "ReferenceAlias",
        "ForceRefTo",
        move |_, target, args| {
            let quest = form_of(target)?;
            let alias = target.get::<Option<u16>>("__alias_id")?;
            let (Some(alias), Some(reference)) = (alias, form_arg(args.first())) else {
                return Err(mlua::Error::runtime("ForceRefTo needs a reference"));
            };
            state
                .borrow_mut()
                .aliases
                .insert((quest, alias), Some(reference));
            Ok(Value::Nil)
        },
    )?;
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "ReferenceAlias",
        "GetReference",
        move |lua, target, _| {
            let quest = form_of(target)?;
            let alias = target.get::<Option<i64>>("__alias_id")?.unwrap_or(-1);
            let bound = u16::try_from(alias) // silent-ok: the -1 default and out-of-range ids match no alias.
                .ok()
                .and_then(|alias| alias_reference(&state.borrow(), &*source, quest, alias));
            match bound {
                Some(reference) => {
                    let class = reference_class(&*source, reference);
                    proxy(lua, &runtime_of(target)?, reference, class)
                }
                None => Ok(Value::Nil),
            }
        },
    )?;

    // TopicInfo
    let source = forms.clone();
    native(
        lua,
        runtime,
        "TopicInfo",
        "GetOwningQuest",
        move |lua, target, _| match source.owning_quest(form_of(target)?) {
            Some(quest) => proxy(lua, &runtime_of(target)?, quest, "Quest"),
            None => Ok(Value::Nil),
        },
    )?;

    // Quest
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "Quest",
        "IsStageDone",
        move |_, target, args| {
            let quest = form_of(target)?;
            let stage = int_arg(args.first()).unwrap_or(0);
            let done = quest_now(&state.borrow(), &*source, quest)
                .stages_done
                .contains(&stage);
            Ok(Value::Boolean(done))
        },
    )?;
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "Quest",
        "GetCurrentStageID",
        move |_, target, _| {
            let quest = form_of(target)?;
            let stage = quest_now(&state.borrow(), &*source, quest).highest_stage();
            Ok(Value::Number(stage as f64))
        },
    )?;
    let host = parts.clone();
    native(
        lua,
        runtime,
        "Quest",
        "SetCurrentStageID",
        move |lua, target, args| {
            let quest = form_of(target)?;
            let Some(stage) = int_arg(args.first()) else {
                return Err(mlua::Error::runtime("SetCurrentStageID needs a stage"));
            };
            let changed = host.host(lua, runtime_of(target)?).set_stage(quest, stage);
            Ok(Value::Boolean(changed))
        },
    )?;
    let state = world.clone();
    let source = forms.clone();
    native(
        lua,
        runtime,
        "Quest",
        "CompleteQuest",
        move |_, target, _| {
            let quest = form_of(target)?;
            let mut state = state.borrow_mut();
            let now = quest_now(&state, &*source, quest);
            state.quests.entry(quest).or_insert(now).completed = true;
            Ok(Value::Nil)
        },
    )?;
    let host = parts.clone();
    native(lua, runtime, "Quest", "Start", move |lua, target, _| {
        let quest = form_of(target)?;
        host.host(lua, runtime_of(target)?).start_quest(quest);
        Ok(Value::Boolean(true))
    })?;
    let host = parts.clone();
    native(lua, runtime, "Quest", "Stop", move |lua, target, _| {
        let quest = form_of(target)?;
        host.host(lua, runtime_of(target)?).stop_quest(quest);
        Ok(Value::Nil)
    })?;
    native(lua, runtime, "Quest", "IsRunning", move |_, target, _| {
        let quest = form_of(target)?;
        let running = quest_now(&world.borrow(), &*forms, quest).running;
        Ok(Value::Boolean(running))
    })?;
    Ok(())
}

/// The state of a quest for a script. A quest that no script changed is as a new game starts it. One
/// whose start the engine cannot tell counts as not running, because a script needs an answer.
fn quest_now(world: &WorldState, forms: &dyn FormSource, quest: u32) -> QuestState {
    let changed = world.quests.get(&quest).cloned();
    changed
        .or_else(|| forms.quest_start(quest)?.new_game())
        .unwrap_or_default() // silent-ok: see above; `EngineFacts` keeps the difference.
}

/// Start a quest that is not running, and give the state that scripts change from now on.
fn start_quest<'a>(
    world: &'a mut WorldState,
    forms: &dyn FormSource,
    quest: u32,
) -> &'a mut QuestState {
    let mut state = quest_now(world, forms, quest);
    if !state.running {
        state.running = true;
        if let Some(stages) = forms.quest_stages(quest) {
            stages.begin(&mut state);
        }
        if let Some(start) = forms.quest_start(quest) {
            for (alias, reference, allows_disabled) in start.filled_references() {
                if allows_disabled || !world.disabled.contains(&reference) {
                    world
                        .aliases
                        .entry((quest, alias))
                        .or_insert(Some(reference));
                }
            }
            for (alias, location) in start.filled_locations() {
                let entry = world.locations.entry((quest, alias));
                entry.or_insert(Some(location));
            }
            for (alias, is_location) in start.empty_aliases() {
                let aliases = match is_location {
                    true => &mut world.locations,
                    false => &mut world.aliases,
                };
                aliases.entry((quest, alias)).or_insert(None);
            }
        }
    }
    let entry = world.quests.entry(quest).or_default();
    *entry = state;
    entry
}

/// The reference in an alias: what a script put there, or what the start of a new game did.
fn alias_reference(
    world: &WorldState,
    forms: &dyn FormSource,
    quest: u32,
    alias: u16,
) -> Option<u32> {
    if let Some(reference) = world.aliases.get(&(quest, alias)) {
        return *reference;
    }
    let start = forms.quest_start(quest)?;
    match start.new_game()?.running.then(|| start.alias(alias))?? {
        Fill::Reference(reference) => Some(reference),
        _ => None,
    }
}

/// The location in an alias: what a script or a started quest put there, or what the start of a new
/// game did.
fn alias_location(
    world: &WorldState,
    forms: &dyn FormSource,
    quest: u32,
    alias: u16,
) -> Option<u32> {
    if let Some(location) = world.location_in_alias(quest, alias) {
        return location;
    }
    let start = forms.quest_start(quest)?;
    match start.new_game()?.running.then(|| start.alias(alias))?? {
        Fill::Location(location) => Some(location),
        _ => None,
    }
}

// ---- Property row decoding -----------------------------------------------------------

/// One `script_property_values` row exactly as stored. A NULL column stays `None`: no
/// column is ever replaced by `0`, an empty string or `false`.
#[derive(Debug, Clone, Default, PartialEq)]
struct ValueRow {
    /// `value_index`: the element's position in the property.
    index: i64,
    object: Option<i64>,
    alias: Option<i64>,
    string: Option<String>,
    integer: Option<i64>,
    float_bits: Option<i64>,
    boolean: Option<i64>,
}

/// Decode one value row of a scalar property type. The column that matches the type must
/// hold a value. A NULL or out-of-range column is corrupt data and is reported, never
/// turned into a default (#1095). The converter writes every column it needs for a type
/// (`crates/converter/src/esm/inhouse_script_properties.rs`).
fn decode_scalar(kind: i64, row: &ValueRow) -> Result<PropertyValue, String> {
    match kind {
        VMAD_OBJECT => {
            let object = row
                .object
                .ok_or_else(|| "object_form_id is NULL".to_string())?;
            let form_id = u32::try_from(object)
                .map_err(|_| format!("object_form_id {object} is not a 32-bit form id"))?;
            let alias = row.alias.ok_or_else(|| "alias_id is NULL".to_string())?;
            let alias = u16::try_from(alias)
                .map_err(|_| format!("alias_id {alias} is not a 16-bit alias id"))?;
            Ok(PropertyValue::Object {
                form_id,
                alias: Some(alias),
            })
        }
        VMAD_STRING => row
            .string
            .clone()
            .map(PropertyValue::Str)
            .ok_or_else(|| "string_value is NULL".to_string()),
        VMAD_INT => {
            let integer = row
                .integer
                .ok_or_else(|| "integer_value is NULL".to_string())?;
            i32::try_from(integer)
                .map(|value| PropertyValue::Int(i64::from(value)))
                .map_err(|_| format!("integer_value {integer} is outside a 32-bit Int"))
        }
        VMAD_FLOAT => {
            let bits = row
                .float_bits
                .ok_or_else(|| "float_bits is NULL".to_string())?;
            u32::try_from(bits)
                .map(|bits| PropertyValue::Float(f64::from(f32::from_bits(bits))))
                .map_err(|_| format!("float_bits {bits} is not 32 bits"))
        }
        VMAD_BOOL => match row.boolean {
            Some(0) => Ok(PropertyValue::Bool(false)),
            Some(1) => Ok(PropertyValue::Bool(true)),
            Some(other) => Err(format!("boolean_value {other} is neither 0 nor 1")),
            None => Err("boolean_value is NULL".to_string()),
        },
        other => Err(format!("property type {other} has no value decoder")),
    }
}

/// Turn one `script_properties` row and its value rows into a [`ScriptProperty`].
/// `status` is checked against the defined VMAD values and an undefined one is rejected.
/// A Removed property keeps no value; damage in its rows is reported with it.
fn decode_property(
    name: String,
    kind: i64,
    status: i64,
    count: i64,
    rows: Vec<Result<ValueRow, String>>,
) -> ScriptProperty {
    match status {
        VMAD_STATUS_EDITED => match decode_value(kind, count, rows) {
            Ok(value) => ScriptProperty::edited(name, value),
            Err(reason) => ScriptProperty::unreadable(name, reason),
        },
        VMAD_STATUS_REMOVED => ScriptProperty {
            name,
            value: PropertyValue::None,
            status: PropertyStatus::Removed {
                fault: decode_value(kind, count, rows).err(),
            },
        },
        other => {
            let reason = format!("status {other} is not a defined VMAD property status");
            ScriptProperty::unreadable(name, reason)
        }
    }
}

/// The value of a property of type `kind`. An undefined type is rejected. The value count
/// the header records must match the rows found, and their indexes must run from 0 with no
/// gap or repeat, so a missing element is reported and the others never move into its place.
fn decode_value(
    kind: i64,
    count: i64,
    rows: Vec<Result<ValueRow, String>>,
) -> Result<PropertyValue, String> {
    let is_array = (VMAD_ARRAY_FIRST..=VMAD_ARRAY_LAST).contains(&kind);
    let scalar_kind = if is_array {
        kind - VMAD_ARRAY_OFFSET
    } else {
        kind
    };
    if kind != VMAD_NONE && !is_array && !(VMAD_OBJECT..=VMAD_BOOL).contains(&kind) {
        return Err(format!(
            "property type {kind} is not a defined VMAD property type"
        ));
    }
    let rows: Vec<ValueRow> = rows
        .into_iter()
        .collect::<Result<_, _>>()
        .map_err(|error| format!("a value row cannot be read: {error}"))?;
    if i64::try_from(rows.len()) != Ok(count) {
        return Err(format!(
            "value_count is {count} but {} value rows exist",
            rows.len()
        ));
    }
    if kind == VMAD_NONE {
        return if rows.is_empty() {
            Ok(PropertyValue::None)
        } else {
            Err("a None property has value rows".to_string())
        };
    }
    if !is_array && rows.len() != 1 {
        return Err(format!(
            "a scalar property has {} value rows, not 1",
            rows.len()
        ));
    }
    let mut elements = Vec::with_capacity(rows.len());
    for (position, row) in rows.iter().enumerate() {
        if i64::try_from(position) != Ok(row.index) {
            return Err(format!(
                "value_index {} is at position {position}; indexes must run from 0 with no gap or repeat",
                row.index
            ));
        }
        let element = decode_scalar(scalar_kind, row)
            .map_err(|error| format!("value row {position}: {error}"))?;
        elements.push(element);
    }
    Ok(if is_array {
        PropertyValue::Array(elements)
    } else {
        // The row count check above leaves exactly one element for a scalar.
        elements.swap_remove(0)
    })
}

// ---- Sqlite form source --------------------------------------------------------------

/// A [`FormSource`] over the converted pack's `skyrim_world.db`, opened read-only.
pub struct SqliteForms {
    connection: rusqlite::Connection,
    scripted: HashSet<u32>,
    cache: Rc<RecordCache>,
    /// The converted scripts next to the database. `None` when the pack has none.
    script_defaults: Option<ScriptDefaults>,
    /// Rows that could not be read, kept until the host takes them to log.
    faults: std::cell::RefCell<Vec<String>>,
}

impl SqliteForms {
    /// Ask about the start of a new game, and keep the faults for the host's log.
    fn ask<T>(&self, question: impl FnOnce(&EngineFacts<'_>) -> T) -> T {
        self.ask_now(None, question)
    }

    /// Whether the conditions of a log entry pass. When the engine cannot tell, the function does not
    /// run, and the log says so.
    fn stage_entry_passes(
        &self,
        facts: &EngineFacts<'_>,
        quest: u32,
        function: &StageFunction,
        list: Option<&ConditionList>,
    ) -> bool {
        let Some(list) = list else {
            return true;
        };
        let scope = Scope {
            quest: Some(FormId(quest)),
            ..Scope::default()
        };
        match list.verdict(scope, facts) {
            Verdict::True => true,
            Verdict::False => false,
            Verdict::Unknown => {
                self.faults.borrow_mut().push(format!(
                    "the conditions of stage {} of quest {quest:08X} cannot be answered; {} does not run",
                    function.stage, function.function
                ));
                false
            }
        }
    }

    /// Ask with what scripts changed.
    fn ask_now<T>(
        &self,
        scripts: Option<&WorldState>,
        question: impl FnOnce(&EngineFacts<'_>) -> T,
    ) -> T {
        let clock = scripts.and_then(|scripts| scripts.clock);
        let mut facts = EngineFacts::new(&self.connection, scripts, clock.map(|(_, hour)| hour))
            .with_days(clock.map(|(days, _)| days))
            .with_cache(self.cache.clone());
        // Without a clock for the first number, a condition that asks for chance stays unknown.
        match std::time::UNIX_EPOCH.elapsed() {
            Ok(time) => facts = facts.with_random_numbers(u64::from(time.subsec_nanos())),
            Err(error) => {
                let fault = format!("the clock of the system gives no random numbers: {error}");
                self.faults.borrow_mut().push(fault);
            }
        }
        if let Some(scripts) = scripts {
            facts = facts.with_live(&scripts.live);
        }
        if let Some(defaults) = &self.script_defaults {
            facts = facts.with_script_defaults(defaults);
        }
        let answer = question(&facts);
        self.faults.borrow_mut().extend(facts.take_faults());
        answer
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        let connection = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        let mut faults = Vec::new();
        let scripted = {
            let mut statement = connection
                .prepare("SELECT DISTINCT form_id FROM scripts")
                .map_err(|error| format!("{} has no scripts table: {error}", path.display()))?;
            let rows = statement
                .query_map([], |row| row.get::<_, u32>(0))
                .map_err(|error| error.to_string())?;
            let mut scripted = HashSet::new();
            for row in rows {
                match row {
                    Ok(form_id) => {
                        scripted.insert(form_id);
                    }
                    Err(error) => faults.push(format!(
                        "a scripts row has an unreadable form_id; its scripts do not attach: {error}"
                    )),
                }
            }
            scripted
        };
        // The in-house record reader writes properties to these two tables. The legacy reader
        // stores them as JSON in `scripts.properties_json` instead, which this host does not
        // read. Refuse such a pack: attaching its scripts without their properties would
        // silently run them with every property `None`.
        let property_tables: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' \
                 AND name IN ('script_properties', 'script_property_values')",
                [],
                |row| row.get(0),
            )
            .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
        if property_tables != 2 {
            return Err(format!(
                "{} has no script_properties and script_property_values tables, so it was made \
                 by the legacy record reader, which stores script properties as JSON. Regenerate \
                 the pack with the in-house reader",
                path.display()
            ));
        }
        let scripts = path.with_file_name("scripts");
        let script_defaults = scripts
            .is_dir()
            .then(|| ScriptDefaults::new(scripts))
            .transpose()
            .map_err(|error| format!("cannot read the scripts of the pack: {error}"))?;
        Ok(Self {
            connection,
            scripted,
            cache: Rc::default(),
            script_defaults,
            faults: std::cell::RefCell::new(faults),
        })
    }

    fn one_u32(&self, sql: &str, id: u32) -> Option<u32> {
        self.connection
            .prepare_cached(sql) // silent-ok: the schema is checked at open; an error means no value.
            .ok()?
            .query_row([id], |row| row.get::<_, Option<u32>>(0)) // silent-ok: an absent row means no value.
            .ok()
            .flatten()
    }
}

/// The properties that a record gives one of its scripts.
pub fn authored_properties(
    connection: &rusqlite::Connection,
    form_id: u32,
    script_name: &str,
) -> Vec<ScriptProperty> {
    // A statement or row that cannot be read becomes an unreadable property, which the
    // host logs. It is never dropped, and its columns are never replaced by zero values.
    let mut properties = match connection.prepare_cached(
        "SELECT property_index, name, property_type, status, value_count \
         FROM script_properties \
         WHERE form_id = ?1 AND script_name = ?2 ORDER BY property_index",
    ) {
        Ok(statement) => statement,
        Err(error) => {
            return vec![ScriptProperty::unreadable(
                "<script_properties>",
                format!("cannot read script_properties: {error}"),
            )];
        }
    };
    let mut values = match connection.prepare_cached(
        "SELECT object_form_id, alias_id, string_value, integer_value, float_bits, boolean_value, \
         value_index FROM script_property_values \
         WHERE form_id = ?1 AND script_name = ?2 AND property_index = ?3 ORDER BY value_index",
    ) {
        Ok(statement) => statement,
        Err(error) => {
            return vec![ScriptProperty::unreadable(
                "<script_property_values>",
                format!("cannot read script_property_values: {error}"),
            )];
        }
    };
    let headers = match properties.query_map(rusqlite::params![form_id, script_name], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))
    }) {
        Ok(headers) => headers,
        Err(error) => {
            return vec![ScriptProperty::unreadable(
                "<script_properties>",
                error.to_string(),
            )];
        }
    };
    headers
        .map(|header| {
            let (index, name, kind, status, count) = match header {
                Ok(header) => header,
                Err(error) => {
                    return ScriptProperty::unreadable(
                        "<unreadable property row>",
                        error.to_string(),
                    );
                }
            };
            // A Removed property's rows are read too, so damage in them is reported.
            let rows: Vec<Result<ValueRow, String>> =
                match values.query_map(rusqlite::params![form_id, script_name, index], |row| {
                    Ok(ValueRow {
                        object: row.get(0)?,
                        alias: row.get(1)?,
                        string: row.get(2)?,
                        integer: row.get(3)?,
                        float_bits: row.get(4)?,
                        boolean: row.get(5)?,
                        index: row.get(6)?,
                    })
                }) {
                    Ok(rows) => rows
                        .map(|row| row.map_err(|error| error.to_string()))
                        .collect(),
                    Err(error) => vec![Err(error.to_string())],
                };
            decode_property(name, kind, status, count, rows)
        })
        .collect()
}

impl FormSource for SqliteForms {
    fn script_names(&self, form_id: u32) -> Vec<String> {
        if !self.scripted.contains(&form_id) {
            return Vec::new();
        }
        let fault = |error: rusqlite::Error| {
            self.faults.borrow_mut().push(format!(
                "a script name of {form_id:08X} cannot be read; that script does not attach: {error}"
            ));
        };
        let mut statement = match self.connection.prepare_cached(
            "SELECT script_name FROM scripts WHERE form_id = ?1 ORDER BY script_name",
        ) {
            Ok(statement) => statement,
            Err(error) => {
                fault(error);
                return Vec::new();
            }
        };
        let rows = match statement.query_map([form_id], |row| row.get::<_, String>(0)) {
            Ok(rows) => rows,
            Err(error) => {
                fault(error);
                return Vec::new();
            }
        };
        let mut names = Vec::new();
        for row in rows {
            match row {
                Ok(name) => names.push(name),
                Err(error) => fault(error),
            }
        }
        names
    }

    fn script_properties(&self, form_id: u32, script_name: &str) -> Vec<ScriptProperty> {
        authored_properties(&self.connection, form_id, script_name)
    }

    fn quest_start(&self, quest: u32) -> Option<Rc<QuestStart>> {
        self.ask(|facts| facts.quest_start(quest))
    }

    fn quest_stages(&self, quest: u32) -> Option<Rc<QuestStart>> {
        self.ask(|facts| facts.quest_stages(quest))
    }

    fn stage_functions(&self, world: &WorldState, quest: u32, stage: i64) -> Vec<StageFunction> {
        let functions = self.ask_now(Some(world), |facts| {
            let Some(data) = facts
                .fields(quest, "QUST")?
                .find(b"VMAD")
                .map(<[u8]>::to_vec)
            else {
                return Some(Ok(Vec::new()));
            };
            let Some(start) = facts.quest_stages(quest) else {
                self.faults.borrow_mut().push(format!(
                    "the stages of quest {quest:08X} are not known; no function of stage {stage} runs"
                ));
                return Some(Ok(Vec::new()));
            };
            let entries = start.entries(stage)?;
            let functions = stage_functions(quest, &data).and_then(|mut functions| {
                functions.retain(|function| function.stage == stage);
                functions.sort_by_key(|function| function.entry);
                let lists = match functions.is_empty() {
                    true => Vec::new(),
                    false => load_lists(facts.connection(), quest)?,
                };
                if !lists.is_empty() {
                    *facts.memory().borrow_mut() = (*world.live.memory).clone();
                }
                let has_unanchored_loss = lists
                    .iter()
                    .any(|list| list.items.is_none() && list.after.is_none());
                let passes = |function: &StageFunction| {
                    let Some(entry) = entries.get(function.entry) else {
                        self.faults.borrow_mut().push(format!(
                            "stage {} of quest {quest:08X} has no log entry {}; {} does not run",
                            function.stage, function.entry, function.function
                        ));
                        return false;
                    };
                    let list = lists.iter().find(|list| list.is_of_log_entry(*entry));
                    if list.is_none() && has_unanchored_loss {
                        self.faults.borrow_mut().push(format!(
                            "quest {quest:08X} lost condition fields; stage {} {} does not run",
                            function.stage, function.function
                        ));
                        return false;
                    }
                    self.stage_entry_passes(facts, quest, function, list)
                };
                functions.retain(passes);
                Ok(functions)
            });
            Some(functions)
        });
        match functions {
            Some(Ok(functions)) => functions,
            Some(Err(error)) => {
                self.faults.borrow_mut().push(error);
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    fn start_items(&self, reference: u32, item: u32) -> Option<u32> {
        self.ask(|facts| facts.start_items(FormId(reference), FormId(item)))
    }

    fn faction_rank(&self, reference: u32, faction: u32) -> Option<Option<i8>> {
        self.ask(|facts| GameState::faction_rank(facts, FormId(reference), FormId(faction)))
    }

    fn relationship_rank(&self, one: u32, other: u32) -> Option<i8> {
        self.ask(|facts| GameState::relationship_rank(facts, FormId(one), FormId(other)))
    }

    fn global_value(&self, world: &WorldState, global: u32) -> Option<f32> {
        self.ask_now(Some(world), |facts| {
            GameState::global_value(facts, FormId(global))
        })
    }

    fn actor_value(&self, world: &WorldState, reference: u32, value: i32) -> Option<f32> {
        self.ask_now(Some(world), |facts| {
            GameState::actor_value(facts, FormId(reference), value)
        })
    }

    fn base_actor_value(&self, world: &WorldState, reference: u32, value: i32) -> Option<f32> {
        self.ask_now(Some(world), |facts| {
            GameState::base_actor_value(facts, FormId(reference), value)
        })
    }

    fn objective_text(&self, world: &WorldState, quest: u32, number: i64) -> Option<ObjectiveText> {
        self.ask_now(Some(world), |facts| {
            crate::objectives::objective_text(facts, quest, number)
        })
    }

    fn is_dead(&self, reference: u32) -> Option<bool> {
        self.ask(|facts| GameState::is_dead(facts, FormId(reference)))
    }

    fn is_unique(&self, actor: u32) -> Option<bool> {
        self.ask(|facts| facts.is_unique_record(actor))
    }

    fn level(&self, reference: u32) -> Option<u16> {
        self.ask(|facts| GameState::level(facts, FormId(reference)))
    }

    fn has_keyword(&self, world: &WorldState, form: u32, keyword: u32) -> Option<bool> {
        self.ask_now(Some(world), |facts| facts.form_has_keyword(form, keyword))
    }

    fn faction_reaction(&self, faction: u32, other: u32) -> Option<u8> {
        self.ask(|facts| facts.faction_reaction(faction, other))
    }

    fn owning_quest(&self, line: u32) -> Option<u32> {
        let topic = self.one_u32("SELECT topic_id FROM info_topics WHERE info_id = ?1", line)?;
        self.ask(|facts| facts.fields(topic, "DIAL")?.link(b"QNAM"))
    }

    fn base_form(&self, reference: u32) -> Option<u32> {
        self.one_u32(
            "SELECT base_form_id FROM \"references\" WHERE id = ?1",
            reference,
        )
    }

    fn record_type(&self, form_id: u32) -> Option<String> {
        self.connection
            .prepare_cached("SELECT record_type FROM records WHERE form_id = ?1") // silent-ok: an error means no record type.
            .ok()?
            .query_row([form_id], |row| row.get::<_, String>(0)) // silent-ok: an absent row means no record type.
            .ok()
    }

    fn linked_ref(&self, reference: u32, keyword: Option<u32>) -> Option<u32> {
        self.connection
            .prepare_cached(
                "SELECT linked_ref_id FROM reference_linked_refs \
                 WHERE reference_id = ?1 AND keyword_id IS ?2 ORDER BY position LIMIT 1",
            ) // silent-ok: an error means no linked reference.
            .ok()?
            .query_row(rusqlite::params![reference, keyword], |row| {
                row.get::<_, Option<u32>>(0)
            }) // silent-ok: an absent row means no linked reference.
            .ok()
            .flatten()
    }

    fn take_faults(&self) -> Vec<String> {
        self.faults.take()
    }

    fn initially_enabled(&self, reference: u32) -> bool {
        // The "initially disabled" header flag, the one the streamer's enable-state resolver
        // reads. Enable-parent chains are not followed here.
        self.one_u32(
            "SELECT header_flags FROM \"references\" WHERE id = ?1",
            reference,
        )
        .is_none_or(|flags| flags & INITIALLY_DISABLED == 0)
    }
}

/// The values that converted scripts give their variables before anything sets them.
pub struct ScriptDefaults(PapyrusHost);

/// What a script says about a variable.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScriptVariable {
    /// There is no converted script with this name.
    NoScript,
    /// Neither the script nor a parent has a number or a yes-or-no value with this name.
    Undeclared,
    /// The value, with 1 for true and 0 for false.
    Value(f32),
}

impl ScriptDefaults {
    /// Read scripts from a folder of converted scripts.
    pub fn new(scripts_dir: impl Into<PathBuf>) -> mlua::Result<Self> {
        let forms = Rc::new(MemoryForms::default());
        PapyrusHost::new(HostConfig::new(scripts_dir), forms).map(Self)
    }

    /// The value that a new object of the script holds in a variable. No event or function of the
    /// script runs.
    pub fn variable(&self, script: &str, name: &str) -> mlua::Result<ScriptVariable> {
        self.0.budget.begin_frame();
        self.0.budget.reset();
        let runtime = &self.0.runtime;
        let class_named: Function = runtime.get("class_named")?;
        let identifier_key: Function = runtime.get("identifier_key")?;
        let mut answer = ScriptVariable::NoScript;
        let mut next = Some(script.to_string());
        for _ in 0..64 {
            let Some(script) = next.take() else { break };
            let Some(class) = class_named.call::<Option<Table>>((runtime.clone(), script))? else {
                break;
            };
            answer = ScriptVariable::Undeclared;
            if let Some(types) = class.get::<Option<Table>>("__types")?
                && let Some(key) =
                    identifier_key.call::<Option<String>>((runtime.clone(), types.clone(), name))?
            {
                let declared: String = types.get(key.as_str())?;
                if !["int", "float", "bool"].contains(&declared.to_ascii_lowercase().as_str()) {
                    return Ok(ScriptVariable::Undeclared);
                }
                let object: Table = class.get::<Function>("new")?.call(runtime.clone())?;
                return Ok(match object.raw_get::<Value>(key)? {
                    Value::Boolean(value) => ScriptVariable::Value(f32::from(u8::from(value))),
                    Value::Integer(value) => ScriptVariable::Value(value as f32),
                    Value::Number(value) => ScriptVariable::Value(value as f32),
                    // Creation Kit wiki, Default Value Reference (revision 9273): a variable
                    // without an initial value starts at 0 or false.
                    Value::Nil => ScriptVariable::Value(0.0),
                    _ => ScriptVariable::Undeclared,
                });
            }
            next = class.get("__parent")?;
        }
        Ok(answer)
    }
}

/// A map of in-memory forms for tests and tools.
#[derive(Default)]
pub struct MemoryForms {
    pub globals: HashMap<u32, f32>,
    pub actor_values: HashMap<(u32, i32), f32>,
    pub keywords: HashSet<(u32, u32)>,
    pub dead: HashSet<u32>,
    /// The quest of each dialogue line.
    pub line_quests: HashMap<u32, u32>,
    pub scripts: BTreeMap<u32, Vec<(String, Vec<ScriptProperty>)>>,
    pub bases: HashMap<u32, u32>,
    pub records: HashMap<u32, String>,
    pub links: HashMap<(u32, Option<u32>), u32>,
    pub initially_disabled: HashSet<u32>,
    pub quest_starts: HashMap<u32, Rc<QuestStart>>,
    pub stage_functions: HashMap<u32, Vec<StageFunction>>,
    pub factions: HashMap<(u32, u32), i8>,
    pub items: HashMap<(u32, u32), u32>,
}

impl FormSource for MemoryForms {
    fn global_value(&self, world: &WorldState, global: u32) -> Option<f32> {
        let set = world.globals.get(&global);
        set.or_else(|| self.globals.get(&global)).copied()
    }

    fn base_actor_value(&self, world: &WorldState, reference: u32, value: i32) -> Option<f32> {
        let set = world.actor_base(reference, value);
        set.or_else(|| self.actor_values.get(&(reference, value)).copied())
    }

    fn actor_value(&self, world: &WorldState, reference: u32, value: i32) -> Option<f32> {
        let base = self.base_actor_value(world, reference, value)?;
        Some(base + world.actor_modifier(reference, value))
    }

    fn is_dead(&self, reference: u32) -> Option<bool> {
        Some(self.dead.contains(&reference))
    }

    fn has_keyword(&self, _: &WorldState, form: u32, keyword: u32) -> Option<bool> {
        Some(self.keywords.contains(&(form, keyword)))
    }

    fn relationship_rank(&self, _one: u32, _other: u32) -> Option<i8> {
        Some(0)
    }

    fn owning_quest(&self, line: u32) -> Option<u32> {
        self.line_quests.get(&line).copied()
    }

    fn quest_start(&self, quest: u32) -> Option<Rc<QuestStart>> {
        self.quest_starts.get(&quest).cloned()
    }

    fn stage_functions(&self, _: &WorldState, quest: u32, stage: i64) -> Vec<StageFunction> {
        let functions = self.stage_functions.get(&quest).into_iter().flatten();
        functions
            .filter(|function| function.stage == stage)
            .cloned()
            .collect()
    }

    fn start_items(&self, reference: u32, item: u32) -> Option<u32> {
        self.items.get(&(reference, item)).copied()
    }

    fn faction_rank(&self, reference: u32, faction: u32) -> Option<Option<i8>> {
        Some(self.factions.get(&(reference, faction)).copied())
    }

    fn script_names(&self, form_id: u32) -> Vec<String> {
        self.scripts
            .get(&form_id)
            .map(|list| list.iter().map(|(name, _)| name.clone()).collect()) // silent-ok: an unlisted form has no scripts.
            .unwrap_or_default()
    }

    fn script_properties(&self, form_id: u32, script_name: &str) -> Vec<ScriptProperty> {
        self.scripts
            .get(&form_id)
            .and_then(|list| list.iter().find(|(name, _)| name == script_name))
            .map(|(_, props)| props.clone()) // silent-ok: an unlisted form has no properties.
            .unwrap_or_default()
    }

    fn base_form(&self, reference: u32) -> Option<u32> {
        self.bases.get(&reference).copied()
    }

    fn record_type(&self, form_id: u32) -> Option<String> {
        self.records.get(&form_id).cloned()
    }

    fn linked_ref(&self, reference: u32, keyword: Option<u32>) -> Option<u32> {
        self.links.get(&(reference, keyword)).copied()
    }

    fn initially_enabled(&self, reference: u32) -> bool {
        !self.initially_disabled.contains(&reference)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const REFERENCE: u32 = 0x1000;
    const QUEST: u32 = 0x2000;
    const MARKER: u32 = 0x3000;
    const CONTROL_QUEST: u32 = 0x4000;

    #[test]
    fn the_functions_of_a_line_run_with_its_quest_and_speaker() {
        let scripts = fixture_dir();
        let mut forms = MemoryForms::default();
        forms.line_quests.insert(0x302, QUEST);
        forms.records.insert(REFERENCE, "ACHR".into());
        // Lines do not need the allowlist.
        let config = HostConfig::new(scripts.path()).allow_only(&[]);
        let host = PapyrusHost::new(config, Rc::new(forms)).unwrap();
        let mut line = LineScript {
            line: 0x302,
            script: "TIF_Test".into(),
            functions: vec!["Fragment_1".into(), "Fragment_0".into()],
        };
        assert_eq!(host.run_line(REFERENCE, &line), Ok(2));
        assert!(host.world().quests[&QUEST].stages_done.contains(&20));
        // The speaker is an actor and not only an object.
        let faction = (REFERENCE, REFERENCE);
        assert_eq!(host.world().factions[&faction], Some(3));
        // Nothing keeps the script object.
        assert!(host.object(0x302).is_none());
        line.script = "TIF_Missing".into();
        assert!(host.run_line(REFERENCE, &line).is_err());
    }

    #[test]
    fn scripts_change_globals_relationships_items_and_aliases() {
        const GLOBAL: u32 = 0x500;
        const OTHER: u32 = 0x501;
        const CHEST: u32 = 0x502;
        let scripts = fixture_dir();
        let mut forms = MemoryForms::default();
        forms.globals.insert(GLOBAL, 2.0);
        forms.items.insert((REFERENCE, MARKER), 5);
        let host = host_with(scripts.path(), forms, true);
        let runtime = host.runtime().clone();
        let object = |form: u32, class: &str| -> Table {
            let proxy: Function = runtime.get("proxy").unwrap();
            proxy.call((runtime.clone(), form, class)).unwrap()
        };
        let call = |target: &Table, name: &str, args: &[Value]| -> Value {
            let native: Function = runtime.get("native").unwrap();
            let args = host.lua().create_sequence_from(args).unwrap();
            let call = (runtime.clone(), target.clone(), name, args);
            native.call(call).unwrap()
        };
        let global = object(GLOBAL, "GlobalVariable");
        assert_eq!(call(&global, "GetValue", &[]), Value::Number(2.0));
        call(&global, "SetValue", &[Value::Number(3.5)]);
        assert_eq!(call(&global, "GetValue", &[]), Value::Number(3.5));

        let actor = object(REFERENCE, "Actor");
        let other = Value::Table(object(OTHER, "Actor"));
        call(&actor, "SetRelationshipRank", &[other, Value::Number(-2.0)]);
        assert_eq!(host.world().relationships[&(OTHER, REFERENCE)], -2);

        let item = Value::Table(object(MARKER, "Form"));
        let chest = Value::Table(object(CHEST, "ObjectReference"));
        let silent = Value::Boolean(true);
        let seven = Value::Number(7.0);
        call(&actor, "RemoveItem", &[item.clone(), seven, silent, chest]);
        assert_eq!(host.world().items[&(CHEST, MARKER)], 5);
        assert_eq!(call(&actor, "GetItemCount", &[item]), Value::Number(0.0));

        let alias = host.alias_object(QUEST, 4, "ReferenceAlias").unwrap();
        call(&alias.unwrap(), "ForceRefTo", &[Value::Table(actor)]);
        assert_eq!(host.world().aliases[&(QUEST, 4)], Some(REFERENCE));
    }

    /// Run the functions of every line of a pack, and rank the commands that are missing.
    #[test]
    #[ignore = "needs MUDCRAB_CONDITION_PACK and MUDCRAB_CONDITION_SCRIPTS"]
    fn measure_the_scripts_of_all_lines() {
        let pack = std::env::var("MUDCRAB_CONDITION_PACK").unwrap();
        let scripts = std::env::var("MUDCRAB_CONDITION_SCRIPTS").unwrap();
        let pack = Path::new(&pack);
        let connection = rusqlite::Connection::open(pack).unwrap();
        let facts = EngineFacts::new(&connection, None, None);
        let records = |kind: &str| -> Vec<u32> {
            let sql = "SELECT form_id FROM records WHERE record_type = ?1";
            let mut records = connection.prepare(sql).unwrap();
            let records = records.query_map([kind], |row| row.get(0)).unwrap();
            records.map(Result::unwrap).collect()
        };
        let forms = Rc::new(SqliteForms::open(pack).unwrap());
        let mut config = HostConfig::new(scripts);
        config.memory_limit = 4 << 30;
        let host = PapyrusHost::new(config, forms).unwrap();
        let script_data = |record: u32, kind: &str| {
            let fields = facts.fields(record, kind).unwrap();
            fields.find(b"VMAD").map(<[u8]>::to_vec)
        };
        // What to run, and whether it could run at all.
        let mut lines: Vec<Box<dyn Fn() -> bool>> = Vec::new();
        for line in records("INFO") {
            let data = script_data(line, "INFO");
            let script =
                data.and_then(|data| crate::line_scripts::line_script(line, &data).unwrap());
            if let Some(script) = script {
                let host = &host;
                lines.push(Box::new(move || {
                    host.run_line(PLAYER_REFERENCE, &script).is_ok()
                }));
            }
        }
        let mut stages: Vec<Box<dyn Fn() -> bool>> = Vec::new();
        for quest in records("QUST") {
            let data = script_data(quest, "QUST");
            let functions = data.map(|data| stage_functions(quest, &data).unwrap());
            let functions = functions.into_iter().flatten();
            let numbers: BTreeSet<i64> = functions.map(|function| function.stage).collect();
            for stage in numbers {
                let host = &host;
                stages.push(Box::new(move || {
                    // The quest runs already, so that no other stage runs first.
                    let state = QuestState {
                        running: true,
                        ..QuestState::default()
                    };
                    host.world().quests.insert(quest, state);
                    host.set_stage(quest, stage)
                }));
            }
        }
        measure(&host, "lines", &lines);
        measure(&host, "stages", &stages);
    }

    /// Run each piece on its own and print the first problem of each, the most common ones first.
    fn measure(host: &PapyrusHost, name: &str, pieces: &[Box<dyn Fn() -> bool + '_>]) {
        let (mut whole, mut partly, mut failed) = (0, 0, 0);
        let mut missing: BTreeMap<String, u32> = BTreeMap::new();
        for run in pieces {
            host.begin_frame();
            *host.world() = WorldState::default();
            host.set_game_time(0.0, 8.0);
            for table in [
                "unbound",
                "fault_counts",
                "notes",
                "objects",
                "attach_asked",
            ] {
                let fresh = host.lua().create_table().unwrap();
                host.runtime().set(table, fresh).unwrap();
            }
            host.log.borrow_mut().clear();
            if !run() {
                failed += 1;
                continue;
            }
            let problems = host.log_lines().into_iter();
            let problems: Vec<_> = problems
                .filter(|line| line.level == "error" || line.level == "warn")
                .collect();
            if problems.is_empty() {
                whole += 1;
            } else {
                partly += 1;
                // The place in the script is not needed to count.
                let message = problems[0].message.lines().next();
                *missing.entry(message.unwrap().to_string()).or_default() += 1;
            }
        }
        println!("{name}: whole {whole}, partly {partly}, not at all {failed}");
        let mut missing: Vec<_> = missing.into_iter().collect();
        missing.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        for (message, count) in missing.iter().take(45) {
            println!("{count:5} {message}");
        }
    }

    fn class(name: &str, parent: &str, auto_state: &str, body: &str) -> String {
        format!(
            r#"local Script = {{}}
Script.__index = Script
Script.__name = "{name}"
Script.__parent = "{parent}"
Script.__autoState = "{auto_state}"
Script.__types = {{}}
function Script.new(runtime)
    local self = setmetatable({{ __runtime = runtime }}, Script)
    return self
end
{body}
return Script
"#
        )
    }

    /// A converted class whose functions are native wrappers, as the emitter writes them.
    fn natives(name: &str, parent: &str, functions: &[(&str, usize)]) -> String {
        let body: String = functions
            .iter()
            .map(|(function, arity)| {
                let params: Vec<String> = (0..*arity).map(|i| format!("p{i}")).collect();
                format!(
                    "Script[\"{function}\"] = function(self{}) local __rt = self.__runtime return __rt:native(self, \"{function}\", {{{}}}) end\n",
                    params.iter().map(|p| format!(", {p}")).collect::<String>(),
                    params.join(", ")
                )
            })
            .collect();
        class(name, parent, "", &body)
    }

    fn property(name: &str) -> String {
        format!(
            "Script[\"get_{name}\"] = function(self) return self[\"::{name}_var\"] end\n\
             Script[\"set_{name}\"] = function(self, value) self[\"::{name}_var\"] = value end\n"
        )
    }

    /// Hand-written classes in the shape the converter emits, for the engine classes the
    /// slice needs and for each slice script. Real converted scripts are checked by the
    /// `real_pack_slice` test when `MUDCRAB_PAPYRUS_SCRIPTS` names a pack's script folder.
    fn fixture_dir() -> TempDir {
        let dir = TempDir::new().unwrap();
        let write = |name: &str, text: String| {
            std::fs::write(dir.path().join(format!("{name}.luau")), text).unwrap();
        };
        write("form", natives("Form", "", &[("RegisterForUpdate", 1)]));
        write(
            "objectreference",
            natives(
                "ObjectReference",
                "Form",
                &[
                    ("Disable", 1),
                    ("Enable", 1),
                    ("IsDisabled", 0),
                    ("Lock", 2),
                    ("GetLinkedRef", 1),
                    ("PlayAnimation", 1),
                    ("AddItem", 3),
                    ("RemoveItem", 4),
                    ("GetItemCount", 1),
                    ("AddToMap", 1),
                ],
            ),
        );
        write(
            "actor",
            natives(
                "Actor",
                "ObjectReference",
                &[
                    ("IsInFaction", 1),
                    ("SetFactionRank", 2),
                    ("RemoveFromFaction", 1),
                ],
            ),
        );
        write(
            "quest",
            class(
                "Quest",
                "Form",
                "",
                &(natives_body(&[
                    ("Start", 0),
                    ("Stop", 0),
                    ("CompleteQuest", 0),
                    ("IsRunning", 0),
                    ("IsStageDone", 1),
                    ("GetCurrentStageID", 0),
                    ("SetCurrentStageID", 1),
                ]) + "Script[\"GetStage\"] = function(self) return self.__runtime:call_method(self, \"GetCurrentStageID\", {}) end\n\
                      Script[\"SetStage\"] = function(self, stage) self.__runtime:call_method(self, \"SetCurrentStageID\", {stage}) return true end\n\
                      Script[\"GetStageDone\"] = function(self, stage) return self.__runtime:call_method(self, \"IsStageDone\", {stage}) end\n"),
            ),
        );
        // Alias classes as the converter emits them: `Alias` has no parent, and
        // `ReferenceAlias` and `LocationAlias` extend it. `heroAlias` is an alias script.
        write("alias", natives("Alias", "", &[]));
        write(
            "referencealias",
            natives("ReferenceAlias", "Alias", &[("GetReference", 0)]),
        );
        write("locationalias", natives("LocationAlias", "Alias", &[]));
        write("heroalias", natives("heroAlias", "ReferenceAlias", &[]));
        // A reference script with alias-typed, array-of-alias and plain object properties.
        write(
            "aliasuser",
            class(
                "aliasUser",
                "ObjectReference",
                "",
                &("Script.__types[\"::Hero_var\"] = \"referencealias\"\n\
                   Script.__types[\"::Boss_var\"] = \"referencealias\"\n\
                   Script.__types[\"::Guards_var\"] = \"referencealias[]\"\n\
                   Script.__types[\"::Plain_var\"] = \"objectreference\"\n\
                   Script.__types[\"::Anyone_var\"] = \"alias\"\n\
                   Script.__types[\"::Place_var\"] = \"locationalias\"\n\
                   Script.__types[\"::Scripted_var\"] = \"heroalias\"\n"
                    .to_string()
                    + &property("Hero")
                    + &property("Boss")
                    + &property("Guards")
                    + &property("Plain")
                    + &property("Untyped")
                    + &property("Anyone")
                    + &property("Place")
                    + &property("Scripted")),
            ),
        );
        // A script whose properties have defaults, to show what a removed override leaves.
        write(
            "defaultsdemo",
            class(
                "defaultsDemo",
                "ObjectReference",
                "",
                &("function Script.new(runtime) \
                   local self = setmetatable({ __runtime = runtime }, Script) \
                   self[\"::level_var\"] = 42 self[\"::flag_var\"] = true return self end\n"
                    .to_string()
                    + &property("level")
                    + &property("flag")),
            ),
        );
        write("game", natives("Game", "", &[("GetPlayer", 0)]));
        let global = [("GetValue", 0), ("SetValue", 1)];
        write("globalvariable", natives("GlobalVariable", "Form", &global));
        write(
            "topicinfo",
            natives("TopicInfo", "Form", &[("GetOwningQuest", 0)]),
        );
        // What a line does most often: set a stage of its quest.
        write(
            "tif_test",
            class(
                "TIF_Test",
                "TopicInfo",
                "",
                "Script[\"Fragment_1\"] = function(self, p0) local __rt = self.__runtime \
                 __rt:call_method(__rt:call_method(self, \"GetOwningQuest\", {}), \"SetCurrentStageID\", {20}) end\n\
                 Script[\"Fragment_0\"] = function(self, p0) local __rt = self.__runtime \
                 __rt:call_method(p0, \"SetFactionRank\", {p0, 3}) end",
            ),
        );
        write("utility", natives("Utility", "", &[("Wait", 1)]));
        // Mixed-case parent names and lowercase method names, as in the converted pack.
        write(
            "defaultdisableonreset",
            class(
                "defaultDisableOnReset",
                "objectReference",
                "",
                "Script[\"OnReset\"] = function(self) local __rt = self.__runtime __rt:call_method(self, \"Disable\", {false}) end\n",
            ),
        );
        write(
            "defaultdisableselfonactivate",
            class(
                "defaultDisableSelfOnActivate",
                "ObjectReference",
                "WaitingToBeActivated",
                "Script[\"WaitingToBeActivated::OnActivate\"] = function(self, p0) local __rt = self.__runtime \
                 __rt:call_method(self, \"Disable\", {false}) __rt:call_method(self, \"GotoState\", {\"Disabled\"}) end\n",
            ),
        );
        write(
            "defaultunlockonload",
            class(
                "defaultUnlockOnLoad",
                "ObjectReference",
                "",
                &("Script[\"OnLoad\"] = function(self) local __rt = self.__runtime \
                   local done = __rt:call_method(self[\"::myQuest_var\"], \"GetStageDone\", {self[\"::unlockStage_var\"]}) \
                   if done then __rt:call_method(self, \"Lock\", {false, false}) end end\n"
                    .to_string()
                    + &property("myQuest")
                    + &property("unlockStage")),
            ),
        );
        write(
            "dundeadmensrotatingdoor",
            class(
                "dunDeadMensRotatingDoor",
                "ObjectReference",
                "",
                &("Script[\"onActivate\"] = function(self, p0) local __rt = self.__runtime \
                   if not self[\"::startOpen_var\"] then __rt:call_method(self, \"playAnimation\", {\"RotateClosed\"}) self[\"::startOpen_var\"] = true \
                   else __rt:call_method(self, \"playAnimation\", {\"RotateOpen\"}) self[\"::startOpen_var\"] = false end end\n\
                   Script[\"onLoad\"] = function(self) local __rt = self.__runtime \
                   if not self[\"::startOpen_var\"] then __rt:call_method(self, \"playAnimation\", {\"SnapOpen\"}) \
                   else __rt:call_method(self, \"playAnimation\", {\"SnapClosed\"}) end end\n"
                    .to_string()
                    + &property("startOpen")),
            ),
        );
        write(
            "dunpoidragonnotescript",
            class(
                "dunPOIDragonNoteScript",
                "ObjectReference",
                "",
                &("Script[\"OnActivate\"] = function(self, p0) local __rt = self.__runtime \
                   __rt:call_method(self[\"::mapMarker_var\"], \"addtoMap\", {false}) end\n"
                    .to_string()
                    + &property("mapMarker")),
            ),
        );
        write(
            "dbrecurringcontrolquestscript",
            class(
                "DBRecurringControlQuestScript",
                "Quest",
                "",
                &("Script[\"OnUpdate\"] = function(self) local __rt = self.__runtime \
                   if __rt:call_method(self[\"::DBRecurring_var\"], \"GetStage\", {}) >= 200 then \
                   __rt:call_static(\"utility\", \"Wait\", {2.0}) \
                   __rt:call_method(self[\"::DBRecurring_var\"], \"SetStage\", {10}) end end\n"
                    .to_string()
                    + &property("DBRecurring")),
            ),
        );
        dir
    }

    fn natives_body(functions: &[(&str, usize)]) -> String {
        let text = natives("X", "", functions);
        let start = text.find("Script[\"").unwrap();
        let end = text.rfind("return Script").unwrap();
        text[start..end].to_string()
    }

    fn base_forms() -> MemoryForms {
        let mut forms = MemoryForms::default();
        for (id, record) in [
            (REFERENCE, "REFR"),
            (QUEST, "QUST"),
            (MARKER, "REFR"),
            (CONTROL_QUEST, "QUST"),
            (PLAYER_REFERENCE, "ACHR"),
        ] {
            forms.records.insert(id, record.into());
        }
        forms
    }

    fn host_with(dir: &Path, forms: MemoryForms, strict: bool) -> PapyrusHost {
        let mut config = HostConfig::new(dir);
        config.strict_natives = strict;
        PapyrusHost::new(config, Rc::new(forms)).unwrap()
    }

    fn host_with_source(dir: &Path, forms: Rc<dyn FormSource>) -> PapyrusHost {
        PapyrusHost::new(HostConfig::new(dir), forms).unwrap()
    }

    fn attach(forms: &mut MemoryForms, form: u32, script: &str, props: Vec<ScriptProperty>) {
        forms
            .scripts
            .entry(form)
            .or_default()
            .push((script.into(), props));
    }

    fn errors(host: &PapyrusHost) -> Vec<String> {
        host.log_lines()
            .into_iter()
            .filter(|line| line.level == "error")
            .map(|line| line.message)
            .collect()
    }

    fn state_of(host: &PapyrusHost, form: u32) -> String {
        let object = host.object(form).unwrap();
        let call: Function = host.runtime().get("call_method").unwrap();
        let args = host.lua().create_table().unwrap();
        call.call((host.runtime().clone(), object, "GetState", args))
            .unwrap()
    }

    fn object_prop(name: &str, form_id: u32) -> ScriptProperty {
        ScriptProperty::edited(
            name,
            PropertyValue::Object {
                form_id,
                alias: Some(u16::MAX),
            },
        )
    }

    /// The slice assertions, shared by the hand-written fixtures and real converted scripts.
    fn exercise_slice(dir: &Path) {
        // defaultDisableSelfOnActivate: activate hides the reference once, then the Disabled
        // state has no OnActivate handler.
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "defaultDisableSelfOnActivate",
            vec![],
        );
        let mut host = host_with(dir, forms, true);
        let report = host.attach_reference(REFERENCE);
        assert_eq!(
            report.attached,
            vec!["defaultDisableSelfOnActivate"],
            "{report:?}"
        );
        assert_eq!(state_of(&host, REFERENCE), "WaitingToBeActivated");
        assert_eq!(host.activate(REFERENCE, PLAYER_REFERENCE), 1);
        assert_eq!(
            host.drain_effects(),
            vec![Effect::Disable {
                reference: REFERENCE
            }]
        );
        assert!(host.world().disabled.contains(&REFERENCE));
        assert_eq!(state_of(&host, REFERENCE), "Disabled");
        // The Disabled state has no OnActivate of its own. A real parent class declares an
        // empty one, so the handler count is not the check; the absence of effects is.
        host.activate(REFERENCE, PLAYER_REFERENCE);
        assert!(host.drain_effects().is_empty());
        assert_eq!(errors(&host), Vec::<String>::new());

        // defaultDisableOnReset: OnReset disables once.
        let mut forms = base_forms();
        attach(&mut forms, REFERENCE, "defaultDisableOnReset", vec![]);
        let mut host = host_with(dir, forms, true);
        host.attach_reference(REFERENCE);
        assert!(host.drain_effects().is_empty());
        host.send_to_form(REFERENCE, "OnReset", &[]);
        assert_eq!(
            host.drain_effects(),
            vec![Effect::Disable {
                reference: REFERENCE
            }]
        );
        host.send_to_form(REFERENCE, "OnReset", &[]);
        assert!(
            host.drain_effects().is_empty(),
            "a second Disable changes nothing"
        );

        // defaultUnlockOnLoad: unlocks only when the quest stage is done.
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "defaultUnlockOnLoad",
            vec![
                object_prop("myQuest", QUEST),
                ScriptProperty::edited("unlockStage", PropertyValue::Int(10)),
            ],
        );
        let mut host = host_with(dir, forms, true);
        host.attach_reference(REFERENCE);
        assert!(host.drain_effects().is_empty(), "stage 10 not done yet");
        host.world()
            .quests
            .entry(QUEST)
            .or_default()
            .stages_done
            .insert(10);
        host.attach_reference(REFERENCE);
        assert_eq!(
            host.drain_effects(),
            vec![Effect::Lock {
                reference: REFERENCE,
                locked: false
            }]
        );
        assert_eq!(host.world().locked.get(&REFERENCE), Some(&false));
        assert_eq!(errors(&host), Vec::<String>::new());

        // dunDeadMensRotatingDoor: load snaps the door, each activation rotates it the other way.
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "dunDeadMensRotatingDoor",
            vec![ScriptProperty::edited(
                "startOpen",
                PropertyValue::Bool(false),
            )],
        );
        let mut host = host_with(dir, forms, true);
        host.attach_reference(REFERENCE);
        let animation = |event: &str| Effect::PlayAnimation {
            reference: REFERENCE,
            event: event.into(),
        };
        assert_eq!(host.drain_effects(), vec![animation("SnapOpen")]);
        host.activate(REFERENCE, PLAYER_REFERENCE);
        host.activate(REFERENCE, PLAYER_REFERENCE);
        assert_eq!(
            host.drain_effects(),
            vec![animation("RotateClosed"), animation("RotateOpen")]
        );
        assert!(
            host.log_lines().iter().any(|line| line
                .message
                .contains("PlayAnimation has no animation graph")),
            "the partial native says so once"
        );

        // dunPOIDragonNoteScript: activating the note marks the map marker it links to.
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "dunPOIDragonNoteScript",
            vec![object_prop("mapMarker", MARKER)],
        );
        let mut host = host_with(dir, forms, true);
        host.attach_reference(REFERENCE);
        host.activate(REFERENCE, PLAYER_REFERENCE);
        assert_eq!(
            host.drain_effects(),
            vec![Effect::AddToMap { reference: MARKER }]
        );
        assert!(host.world().map_markers.contains(&MARKER));

        // DBRecurringControlQuestScript: OnUpdate waits two seconds, then sets stage 10.
        let mut forms = base_forms();
        attach(
            &mut forms,
            CONTROL_QUEST,
            "DBRecurringControlQuestScript",
            vec![object_prop("DBRecurring", QUEST)],
        );
        let mut host = host_with(dir, forms, true);
        host.attach_quest(CONTROL_QUEST);
        host.world().quests.entry(QUEST).or_default().stage = 200;
        host.send_to_form(CONTROL_QUEST, "OnUpdate", &[]);
        assert_eq!(host.world().quests[&QUEST].stage, 200, "still waiting");
        host.advance(1.0);
        assert_eq!(
            host.world().quests[&QUEST].stage,
            200,
            "one second is not two"
        );
        host.advance(1.0);
        assert_eq!(host.world().quests[&QUEST].stage, 10);
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn slice_scripts_run_against_hand_written_fixtures() {
        let dir = fixture_dir();
        exercise_slice(dir.path());
    }

    /// Runs the same assertions on real converted scripts. Set `MUDCRAB_PAPYRUS_SCRIPTS` to a
    /// pack's `scripts` folder; the test passes without running when it is unset.
    #[test]
    fn real_pack_slice() {
        let Some(dir) = std::env::var_os("MUDCRAB_PAPYRUS_SCRIPTS") else {
            return;
        };
        exercise_slice(Path::new(&dir));
    }

    /// The VMAD property rules on a real converted pack, which the test only reads. Set
    /// `MUDCRAB_PAPYRUS_PACK` to a pack folder. The form ids come from #1051, #1052 and
    /// that pack's database.
    #[test]
    fn real_pack_vmad_properties() {
        let Some(pack) = std::env::var_os("MUDCRAB_PAPYRUS_PACK") else {
            return;
        };
        let pack = Path::new(&pack);
        let forms = SqliteForms::open(&pack.join("skyrim_world.db")).unwrap();

        // #1095: no retail row is refused by the stricter reader.
        let (mut read, mut removed, mut aliased) = (0, 0, 0);
        let mut unreadable = Vec::new();
        for &form in &forms.scripted {
            for script in forms.script_names(form) {
                for property in forms.script_properties(form, &script) {
                    read += 1;
                    aliased += usize::from(property.value.has_alias_binding());
                    match property.status {
                        PropertyStatus::Edited => {}
                        PropertyStatus::Removed { fault } => {
                            removed += 1;
                            unreadable.extend(
                                fault.map(|reason| format!("{form:08X} {script} {reason}")),
                            );
                        }
                        PropertyStatus::Unreadable(reason) => {
                            unreadable.push(format!("{form:08X} {script} {reason}"));
                        }
                    }
                }
            }
        }
        println!("properties {read}, removed {removed}, with an alias binding {aliased}");
        assert!(read > 0);
        assert_eq!(unreadable, Vec::<String>::new());
        assert_eq!(forms.take_faults(), Vec::<String>::new());

        let mut host =
            PapyrusHost::new(HostConfig::new(pack.join("scripts")), Rc::new(forms)).unwrap();
        // The retail alias classes set no instance fields, which `alias_object` relies on.
        // This fails if `Alias` or a subtype gains one.
        let class_named: Function = host.runtime().get("class_named").unwrap();
        for name in BASE_ALIAS_TYPES {
            let class: Table = class_named.call((host.runtime().clone(), name)).unwrap();
            host.new_alias_instance(&class, name).unwrap();
        }

        let script_object = |host: &PapyrusHost, form: u32, script: &str| -> Table {
            let objects: Table = host.runtime().get("objects").unwrap();
            let list: Table = objects.get(form).unwrap();
            list.sequence_values::<Table>()
                .map(Result::unwrap)
                .find(|o| {
                    o.get::<String>("__name")
                        .unwrap()
                        .eq_ignore_ascii_case(script)
                })
                .unwrap_or_else(|| panic!("{script} is not attached to {form:08X}"))
        };

        // #1051: a scalar reference alias reads the fill, through the converted ReferenceAlias.
        host.attach_reference(0x0001_5514);
        let wizard = script_object(&host, 0x0001_5514, "dunMarkarthWizard_UpdateFactions");
        let actor: Table = wizard.get("::Actor1_var").unwrap();
        assert_eq!(actor.get::<String>("__name").unwrap(), "ReferenceAlias");
        assert_eq!(actor.get::<u32>("__form_id").unwrap(), 0x0008_7105);
        assert_eq!(actor.get::<u16>("__alias_id").unwrap(), 27);
        assert!(matches!(get_reference(&host, &actor), Value::Nil));
        host.world()
            .aliases
            .insert((0x0008_7105, 27), Some(0x0001_5514));
        assert!(matches!(get_reference(&host, &actor), Value::Table(_)));

        // #1051: a quest script's alias properties, reference and location aliases.
        host.attach_quest(0x0001_5D24);
        let quest = script_object(&host, 0x0001_5D24, "QF_TGRDU_00015D24");
        let vex: Table = quest.get("::Alias_VexAlias_var").unwrap();
        assert_eq!(vex.get::<u16>("__alias_id").unwrap(), 6);
        let city: Table = quest.get("::Alias_City_var").unwrap();
        assert_eq!(city.get::<String>("__name").unwrap(), "LocationAlias");

        // #1052: the reference removed `myHMface05`. Its row still names 0403913F, which is
        // not seeded, so the base record's 04037AE2 stays.
        host.attach_reference(0x0403_9140);
        let face = script_object(&host, 0x0403_9140, "DLC2HermaeusMoraFaceFXSCRIPT");
        let target: Table = face.get("::myHMface05_var").unwrap();
        assert_eq!(target.get::<u32>("__form_id").unwrap(), 0x0403_7AE2);

        let unreadable_lines: Vec<String> = errors(&host)
            .into_iter()
            .filter(|line| {
                ["is unreadable", "damaged value rows", "cannot be read"]
                    .iter()
                    .any(|mark| line.contains(mark))
            })
            .collect();
        assert_eq!(unreadable_lines, Vec::<String>::new());
    }

    #[test]
    fn inherited_natives_resolve_through_the_parent_chain_and_none_calls_continue() {
        let dir = fixture_dir();
        std::fs::write(
            dir.path().join("faulty.luau"),
            class(
                "Faulty",
                "Actor",
                "",
                "Script[\"OnActivate\"] = function(self, p0) local __rt = self.__runtime \
                 __rt:call_method(nil, \"Disable\", {false}) \
                 __rt:call_method(self, \"NoSuchMethod\", {}) \
                 __rt:call_static(\"nosuchclass\", \"X\", {}) \
                 self.after = __rt:call_method(self[\"::nothing\"], \"GetStage\", {}) == nil \
                 __rt:call_method(self, \"SetFactionRank\", {nil, 1}) end\n",
            ),
        )
        .unwrap();
        let mut forms = base_forms();
        attach(&mut forms, REFERENCE, "faulty", vec![]);
        let mut host = host_with(dir.path(), forms, false);
        host.attach_reference(REFERENCE);
        host.activate(REFERENCE, PLAYER_REFERENCE);
        let object = host.object(REFERENCE).unwrap();
        assert!(
            object.get::<bool>("after").unwrap(),
            "the script ran to the end"
        );
        let log = errors(&host).join("\n");
        for expected in [
            "call to Disable on None",
            "unknown Papyrus method: Faulty::NoSuchMethod",
            "unknown Papyrus class: nosuchclass",
            "call to GetStage on None",
        ] {
            assert!(log.contains(expected), "missing {expected:?} in:\n{log}");
        }
        // SetFactionRank on an Actor script found its native on Actor through the child class.
        assert!(!log.contains("unbound"), "{log}");
    }

    #[test]
    fn an_unbound_native_is_logged_with_its_class_and_counted_never_silent() {
        let dir = fixture_dir();
        std::fs::write(
            dir.path().join("callsunbound.luau"),
            class(
                "CallsUnbound",
                "ObjectReference",
                "",
                "Script[\"OnActivate\"] = function(self, p0) local __rt = self.__runtime \
                 self.result = __rt:call_method(self, \"GetLinkedRefChain\", {}) end\n\
                 Script[\"GetLinkedRefChain\"] = function(self) local __rt = self.__runtime \
                 return __rt:native(self, \"GetLinkedRefChain\", {}) end\n",
            ),
        )
        .unwrap();
        let mut forms = base_forms();
        attach(&mut forms, REFERENCE, "callsunbound", vec![]);
        let mut host = host_with(dir.path(), forms, false);
        host.attach_reference(REFERENCE);
        host.activate(REFERENCE, PLAYER_REFERENCE);
        host.activate(REFERENCE, PLAYER_REFERENCE);
        assert_eq!(
            host.unbound_natives(),
            vec![("CallsUnbound::GetLinkedRefChain".to_string(), 2)]
        );
        let log = errors(&host);
        assert_eq!(
            log.len(),
            1,
            "first call logs, later calls only count: {log:?}"
        );
        assert!(log[0].contains("unbound Papyrus native CallsUnbound::GetLinkedRefChain"));

        // Strict mode, for tests and CI, turns the same call into a script error.
        let mut forms = base_forms();
        attach(&mut forms, REFERENCE, "callsunbound", vec![]);
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        host.activate(REFERENCE, PLAYER_REFERENCE);
        assert!(
            errors(&host)
                .iter()
                .any(|line| line.contains("unbound Papyrus native"))
        );
    }

    #[test]
    fn a_wait_suspends_one_script_while_updates_and_other_scripts_keep_running() {
        let dir = fixture_dir();
        std::fs::write(
            dir.path().join("waiter.luau"),
            class(
                "Waiter",
                "ObjectReference",
                "",
                "Script[\"OnInit\"] = function(self) self.updates = 0 self.resumed = 0 \
                 self.__runtime:call_method(self, \"RegisterForUpdate\", {0.1}) end\n\
                 Script[\"OnUpdate\"] = function(self) self.updates = self.updates + 1 end\n\
                 Script[\"OnActivate\"] = function(self, p0) local __rt = self.__runtime \
                 __rt:call_static(\"utility\", \"Wait\", {0.5}) self.resumed = self.resumed + 1 \
                 self.resumed_at = __rt.clock end\n",
            ),
        )
        .unwrap();
        let mut forms = base_forms();
        attach(&mut forms, REFERENCE, "waiter", vec![]);
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        host.activate(REFERENCE, PLAYER_REFERENCE);
        let object = host.object(REFERENCE).unwrap();
        let mut seen_during_wait = 0;
        for tick in 1..=30 {
            host.advance(0.033);
            if tick == 14 {
                // 0.462 s: the wait has not finished, the updates have kept firing.
                assert_eq!(object.get::<i64>("resumed").unwrap(), 0);
                seen_during_wait = object.get::<i64>("updates").unwrap();
            }
        }
        assert!(
            seen_during_wait >= 4,
            "updates during the wait: {seen_during_wait}"
        );
        assert_eq!(
            object.get::<i64>("resumed").unwrap(),
            1,
            "the stack resumed exactly once"
        );
        let resumed_at: f64 = object.get("resumed_at").unwrap();
        assert!(
            (0.5..0.5 + 0.034).contains(&resumed_at),
            "resumed at {resumed_at}"
        );
        assert!(
            object.get::<i64>("updates").unwrap() >= 9,
            "about ten updates in a second"
        );
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn a_runaway_script_fails_alone_with_its_name_and_the_next_call_runs() {
        let dir = fixture_dir();
        std::fs::write(
            dir.path().join("spinner.luau"),
            class(
                "Spinner",
                "ObjectReference",
                "",
                "Script[\"OnActivate\"] = function(self, p0) while true do end end\n\
                 Script[\"OnReset\"] = function(self) self.ran = true end\n",
            ),
        )
        .unwrap();
        let mut forms = base_forms();
        attach(&mut forms, REFERENCE, "spinner", vec![]);
        let mut config = HostConfig::new(dir.path());
        config.call_budget = 5_000;
        let mut host = PapyrusHost::new(config, Rc::new(forms)).unwrap();
        host.attach_reference(REFERENCE);
        for _ in 0..3 {
            host.activate(REFERENCE, PLAYER_REFERENCE);
            host.send_to_form(REFERENCE, "OnReset", &[]);
            assert!(host.object(REFERENCE).unwrap().get::<bool>("ran").unwrap());
        }
        // Every runaway call failed and none poisoned the VM (`ran` was set each round), but
        // the log carries one line, with the count kept in the runtime.
        let failures: Vec<String> = errors(&host)
            .into_iter()
            .filter(|line| line.contains("budget exceeded"))
            .collect();
        assert_eq!(failures.len(), 1, "logged once: {failures:?}");
        assert!(
            failures[0].starts_with("Spinner::OnActivate:"),
            "{}",
            failures[0]
        );
        let counts: Table = host.runtime().get("fault_counts").unwrap();
        assert_eq!(counts.get::<i64>(failures[0].clone()).unwrap(), 3);
    }

    #[test]
    fn many_events_in_one_frame_share_a_total_and_a_new_frame_refills_it() {
        let dir = fixture_dir();
        std::fs::write(
            dir.path().join("burner.luau"),
            class(
                "Burner",
                "ObjectReference",
                "",
                "Script[\"OnActivate\"] = function(self, p0) local n = 0 for i = 1, 2000 do n = n + i end self.runs = (self.runs or 0) + 1 end\n",
            ),
        )
        .unwrap();
        let mut forms = base_forms();
        attach(&mut forms, REFERENCE, "burner", vec![]);
        // One entry costs roughly a few thousand interrupts; allow each 100,000 but the frame
        // only enough for about three.
        let mut config = HostConfig::new(dir.path());
        config.call_budget = 100_000;
        let mut host = PapyrusHost::new(config, Rc::new(forms)).unwrap();
        host.attach_reference(REFERENCE);
        host.begin_frame();
        host.budget().reset();
        let before = host.budget().frame_remaining();
        host.activate(REFERENCE, PLAYER_REFERENCE);
        let cost = before - host.budget().frame_remaining();
        // The cost is only known after the next refill charges it.
        host.budget().reset();
        let one = before - host.budget().frame_remaining();
        assert!(one > 0, "an entry costs something ({cost})");

        let mut config = HostConfig::new(dir.path());
        config.call_budget = 100_000;
        config.frame_budget = one * 3;
        let mut forms = base_forms();
        attach(&mut forms, REFERENCE, "burner", vec![]);
        let mut host = PapyrusHost::new(config, Rc::new(forms)).unwrap();
        host.attach_reference(REFERENCE);
        host.begin_frame();
        for _ in 0..10 {
            host.activate(REFERENCE, PLAYER_REFERENCE);
        }
        let runs = host
            .object(REFERENCE)
            .unwrap()
            .get::<i64>("runs")
            .unwrap_or(0);
        assert!(
            (1..10).contains(&runs),
            "some ran, the rest were cut off: {runs}"
        );
        let cut_off = errors(&host)
            .iter()
            .filter(|line| line.contains("budget exceeded"))
            .count();
        // Seven entries were cut off. Each distinct message logs once: the coroutine's own
        // error, and the host's notes when an argument or the scheduler could not even start.
        assert!(
            (1..=3).contains(&cut_off),
            "cut-off entries log once each kind: {cut_off}"
        );

        host.begin_frame();
        let before = host
            .object(REFERENCE)
            .unwrap()
            .get::<i64>("runs")
            .unwrap_or(0);
        host.activate(REFERENCE, PLAYER_REFERENCE);
        let after = host
            .object(REFERENCE)
            .unwrap()
            .get::<i64>("runs")
            .unwrap_or(0);
        assert_eq!(
            after,
            before + 1,
            "a new frame makes the budget whole again"
        );
    }

    #[test]
    fn a_fault_repeated_by_an_update_logs_once_and_is_counted() {
        let dir = fixture_dir();
        std::fs::write(
            dir.path().join("nagger.luau"),
            class(
                "Nagger",
                "ObjectReference",
                "",
                "Script[\"OnInit\"] = function(self) self.__runtime:call_method(self, \"RegisterForUpdate\", {0.1}) end\n\
                 Script[\"OnUpdate\"] = function(self) self.__runtime:call_method(nil, \"GetStage\", {}) end\n",
            ),
        )
        .unwrap();
        let mut forms = base_forms();
        attach(&mut forms, REFERENCE, "nagger", vec![]);
        let mut host = host_with(dir.path(), forms, false);
        host.attach_reference(REFERENCE);
        for _ in 0..30 {
            host.advance(0.1);
        }
        let lines = errors(&host);
        assert_eq!(lines.len(), 1, "one line, not one per tick: {lines:?}");
        let counts: Table = host.runtime().get("fault_counts").unwrap();
        assert!(counts.get::<i64>(lines[0].clone()).unwrap() >= 25);
    }

    #[test]
    fn a_legacy_reader_database_is_refused_and_an_in_house_one_opens() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("skyrim_world.db");
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE scripts(form_id INTEGER NOT NULL, script_name TEXT NOT NULL, \
                 vmad BLOB NOT NULL, properties_json TEXT);",
            )
            .unwrap();
        drop(connection);
        let error = SqliteForms::open(&path).err().expect("refused");
        assert!(error.contains("legacy record reader"), "{error}");

        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE script_properties(form_id INTEGER); \
                 CREATE TABLE script_property_values(form_id INTEGER);",
            )
            .unwrap();
        drop(connection);
        assert!(SqliteForms::open(&path).is_ok());
    }

    #[test]
    fn a_quest_script_does_not_attach_to_a_reference() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "DBRecurringControlQuestScript",
            vec![],
        );
        let mut host = host_with(dir.path(), forms, true);
        let report = host.attach_reference(REFERENCE);
        assert!(report.attached.is_empty());
        assert_eq!(report.skipped.len(), 1);
        assert!(
            report.skipped[0]
                .1
                .contains("does not extend ObjectReference")
        );
        assert!(host.object(REFERENCE).is_none());
    }

    #[test]
    fn base_properties_apply_first_and_the_reference_overrides_them() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        forms.bases.insert(REFERENCE, 0x9000);
        attach(
            &mut forms,
            0x9000,
            "defaultUnlockOnLoad",
            vec![ScriptProperty::edited("unlockStage", PropertyValue::Int(5))],
        );
        attach(
            &mut forms,
            REFERENCE,
            "defaultUnlockOnLoad",
            vec![ScriptProperty::edited("unlockStage", PropertyValue::Int(7))],
        );
        let mut host = host_with(dir.path(), forms, true);
        let report = host.attach_reference(REFERENCE);
        assert_eq!(report.attached.len(), 1, "one script, merged: {report:?}");
        let object = host.object(REFERENCE).unwrap();
        assert_eq!(object.get::<i64>("::unlockStage_var").unwrap(), 7);
    }

    // ---- #1052 removed properties, #1095 NULL columns, #1051 alias-bound objects ----------

    /// A value row with only the column that `kind` needs filled.
    fn filled_row(kind: i64) -> ValueRow {
        let mut row = ValueRow::default();
        match kind {
            VMAD_OBJECT => {
                row.object = Some(0x1234);
                row.alias = Some(i64::from(VMAD_NO_ALIAS));
            }
            VMAD_STRING => row.string = Some("text".into()),
            VMAD_INT => row.integer = Some(0),
            VMAD_FLOAT => row.float_bits = Some(i64::from(1.5_f32.to_bits())),
            VMAD_BOOL => row.boolean = Some(0),
            other => panic!("no fixture for type {other}"),
        }
        row
    }

    /// Number rows by position, as the converter writes `value_index`.
    fn indexed(rows: Vec<ValueRow>) -> Vec<ValueRow> {
        (0..)
            .zip(rows)
            .map(|(index, row)| ValueRow { index, ..row })
            .collect()
    }

    fn decoded(kind: i64, status: i64, count: i64, rows: Vec<ValueRow>) -> ScriptProperty {
        decode_property(
            "p".into(),
            kind,
            status,
            count,
            indexed(rows).into_iter().map(Ok).collect(),
        )
    }

    const REMOVED: PropertyStatus = PropertyStatus::Removed { fault: None };

    #[test]
    fn a_stored_zero_empty_string_or_false_is_data_and_stays() {
        // 0, "" and false are legitimate when the column holds them. Only NULL is absent.
        let mut row = filled_row(VMAD_STRING);
        row.string = Some(String::new());
        assert_eq!(
            decoded(VMAD_STRING, 1, 1, vec![row]).value,
            PropertyValue::Str(String::new())
        );
        assert_eq!(
            decoded(VMAD_INT, 1, 1, vec![filled_row(VMAD_INT)]).value,
            PropertyValue::Int(0)
        );
        assert_eq!(
            decoded(VMAD_BOOL, 1, 1, vec![filled_row(VMAD_BOOL)]).value,
            PropertyValue::Bool(false)
        );
        let mut row = filled_row(VMAD_FLOAT);
        row.float_bits = Some(0);
        assert_eq!(
            decoded(VMAD_FLOAT, 1, 1, vec![row]).value,
            PropertyValue::Float(0.0)
        );
    }

    #[test]
    fn a_null_value_column_is_unreadable_never_a_default_value() {
        for kind in [VMAD_OBJECT, VMAD_STRING, VMAD_INT, VMAD_FLOAT, VMAD_BOOL] {
            let mut row = filled_row(kind);
            match kind {
                VMAD_OBJECT => row.object = None,
                VMAD_STRING => row.string = None,
                VMAD_INT => row.integer = None,
                VMAD_FLOAT => row.float_bits = None,
                _ => row.boolean = None,
            }
            let property = decoded(kind, 1, 1, vec![row]);
            assert!(
                matches!(&property.status, PropertyStatus::Unreadable(reason) if reason.contains("NULL")),
                "type {kind}: {property:?}"
            );
            assert_eq!(property.value, PropertyValue::None, "type {kind}");
        }
        // The alias column of an object row is NULL-checked too.
        let mut row = filled_row(VMAD_OBJECT);
        row.alias = None;
        assert!(matches!(
            decoded(VMAD_OBJECT, 1, 1, vec![row]).status,
            PropertyStatus::Unreadable(_)
        ));
    }

    #[test]
    fn one_null_array_element_makes_the_whole_array_unreadable() {
        let mut hole = filled_row(VMAD_INT);
        hole.integer = None;
        let property = decoded(
            VMAD_INT + VMAD_ARRAY_OFFSET,
            1,
            3,
            vec![filled_row(VMAD_INT), hole, filled_row(VMAD_INT)],
        );
        assert!(
            matches!(&property.status, PropertyStatus::Unreadable(reason) if reason.contains("value row 1")),
            "{property:?}"
        );
        // An array of three fully filled rows reads as three elements.
        let property = decoded(
            VMAD_INT + VMAD_ARRAY_OFFSET,
            1,
            3,
            vec![
                filled_row(VMAD_INT),
                filled_row(VMAD_INT),
                filled_row(VMAD_INT),
            ],
        );
        assert_eq!(property.status, PropertyStatus::Edited);
        assert_eq!(
            property.value,
            PropertyValue::Array(vec![PropertyValue::Int(0); 3])
        );
        // An empty array is data, not corruption.
        assert_eq!(
            decoded(VMAD_INT + VMAD_ARRAY_OFFSET, 1, 0, vec![]).value,
            PropertyValue::Array(vec![])
        );
    }

    #[test]
    fn out_of_range_columns_and_wrong_counts_are_unreadable() {
        let mut row = filled_row(VMAD_OBJECT);
        row.object = Some(-1);
        assert!(matches!(
            decoded(VMAD_OBJECT, 1, 1, vec![row]).status,
            PropertyStatus::Unreadable(_)
        ));
        let mut row = filled_row(VMAD_OBJECT);
        row.alias = Some(0x1_0000);
        assert!(matches!(
            decoded(VMAD_OBJECT, 1, 1, vec![row]).status,
            PropertyStatus::Unreadable(_)
        ));
        let mut row = filled_row(VMAD_INT);
        row.integer = Some(i64::from(i32::MAX) + 1);
        assert!(matches!(
            decoded(VMAD_INT, 1, 1, vec![row]).status,
            PropertyStatus::Unreadable(_)
        ));
        let mut row = filled_row(VMAD_FLOAT);
        row.float_bits = Some(-1);
        assert!(matches!(
            decoded(VMAD_FLOAT, 1, 1, vec![row]).status,
            PropertyStatus::Unreadable(_)
        ));
        let mut row = filled_row(VMAD_BOOL);
        row.boolean = Some(2);
        assert!(matches!(
            decoded(VMAD_BOOL, 1, 1, vec![row]).status,
            PropertyStatus::Unreadable(_)
        ));
        // A scalar with no value row, and a header count that disagrees with the rows.
        assert!(matches!(
            decoded(VMAD_INT, 1, 1, vec![]).status,
            PropertyStatus::Unreadable(_)
        ));
        assert!(matches!(
            decoded(
                VMAD_INT + VMAD_ARRAY_OFFSET,
                1,
                2,
                vec![filled_row(VMAD_INT)]
            )
            .status,
            PropertyStatus::Unreadable(_)
        ));
        // A None property carries no value rows.
        assert_eq!(
            decoded(VMAD_NONE, 1, 0, vec![]).status,
            PropertyStatus::Edited
        );
        assert!(matches!(
            decoded(VMAD_NONE, 1, 1, vec![filled_row(VMAD_INT)]).status,
            PropertyStatus::Unreadable(_)
        ));
    }

    #[test]
    fn an_undefined_status_or_type_is_rejected_not_guessed() {
        for status in [0, 2, 4, -1, 255] {
            let property = decoded(VMAD_INT, status, 1, vec![filled_row(VMAD_INT)]);
            assert!(
                matches!(&property.status, PropertyStatus::Unreadable(reason) if reason.contains("status")),
                "status {status}: {property:?}"
            );
        }
        for kind in [6, 7, 9, 10, 16, 17, -1, 100] {
            let property = decoded(kind, 1, 1, vec![filled_row(VMAD_INT)]);
            assert!(
                matches!(&property.status, PropertyStatus::Unreadable(reason) if reason.contains("type")),
                "type {kind}: {property:?}"
            );
        }
    }

    #[test]
    fn a_removed_status_wins_over_whatever_the_row_holds() {
        // A removed property still carries a value (a bool false, an object id). It never
        // reaches the script.
        let property = decoded(
            VMAD_BOOL,
            VMAD_STATUS_REMOVED,
            1,
            vec![filled_row(VMAD_BOOL)],
        );
        assert_eq!(property.status, REMOVED);
        assert_eq!(property.value, PropertyValue::None);
        // Damage under a Removed property is reported, and the property stays Removed.
        let property = decode_property(
            "p".into(),
            VMAD_INT,
            VMAD_STATUS_REMOVED,
            1,
            vec![Err("not even readable".into())],
        );
        assert!(
            matches!(&property.status, PropertyStatus::Removed { fault: Some(fault) } if fault.contains("not even readable")),
            "{property:?}"
        );
        for (count, rows) in [
            (1, vec![ValueRow::default()]),
            (2, vec![filled_row(VMAD_INT)]),
        ] {
            let property = decoded(VMAD_INT, VMAD_STATUS_REMOVED, count, rows);
            assert!(
                matches!(&property.status, PropertyStatus::Removed { fault: Some(_) }),
                "{property:?}"
            );
        }
    }

    #[test]
    fn a_gap_or_repeat_in_value_indexes_is_unreadable() {
        for indexes in [[0, 2, 3], [1, 2, 3], [0, 0, 1], [0, 1, 1], [-1, 0, 1]] {
            let rows = indexes
                .into_iter()
                .map(|index| {
                    Ok(ValueRow {
                        index,
                        ..filled_row(VMAD_INT)
                    })
                })
                .collect();
            let property = decode_property(
                "p".into(),
                VMAD_INT + VMAD_ARRAY_OFFSET,
                VMAD_STATUS_EDITED,
                3,
                rows,
            );
            assert!(
                matches!(&property.status, PropertyStatus::Unreadable(reason) if reason.contains("value_index")),
                "{indexes:?}: {property:?}"
            );
        }
        // A scalar's single row must sit at index 0 too.
        let row = ValueRow {
            index: 1,
            ..filled_row(VMAD_INT)
        };
        assert!(matches!(
            decode_property("p".into(), VMAD_INT, VMAD_STATUS_EDITED, 1, vec![Ok(row)]).status,
            PropertyStatus::Unreadable(_)
        ));
    }

    /// A tiny deterministic generator, so a fuzz failure reproduces from its seed.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }

        /// A column value: NULL a third of the time, else a value that is sometimes out of range.
        fn column(&mut self) -> Option<i64> {
            match self.below(6) {
                0 | 1 => None,
                2 => Some(0),
                3 => Some(1),
                4 => Some(i64::try_from(self.below(70_000)).unwrap()),
                _ => Some(i64::try_from(self.next()).unwrap() - (1 << 30)),
            }
        }
    }

    /// The oracle: a row decodes only when the column its type needs is present and in range.
    fn oracle(kind: i64, row: &ValueRow) -> bool {
        match kind {
            VMAD_OBJECT => {
                row.object.is_some_and(|v| u32::try_from(v).is_ok())
                    && row.alias.is_some_and(|v| u16::try_from(v).is_ok())
            }
            VMAD_STRING => row.string.is_some(),
            VMAD_INT => row.integer.is_some_and(|v| i32::try_from(v).is_ok()),
            VMAD_FLOAT => row.float_bits.is_some_and(|v| u32::try_from(v).is_ok()),
            VMAD_BOOL => matches!(row.boolean, Some(0 | 1)),
            _ => false,
        }
    }

    fn random_row(rng: &mut Lcg) -> ValueRow {
        ValueRow {
            index: 0,
            object: rng.column(),
            alias: rng.column(),
            string: (rng.below(3) != 0).then(|| "s".to_string()),
            integer: rng.column(),
            float_bits: rng.column(),
            boolean: rng.column(),
        }
    }

    #[test]
    fn fuzz_decoding_never_turns_a_null_or_bad_column_into_data() {
        let mut rng = Lcg(0x1095);
        for case in 0..20_000 {
            let scalar = 1 + i64::try_from(rng.below(5)).unwrap();
            let array = rng.below(2) == 0;
            let kind = if array {
                scalar + VMAD_ARRAY_OFFSET
            } else {
                scalar
            };
            let rows: Vec<ValueRow> = (0..if array { rng.below(4) } else { 1 })
                .map(|_| random_row(&mut rng))
                .collect();
            let all_good = rows.iter().all(|row| oracle(scalar, row));
            let property = decoded(
                kind,
                VMAD_STATUS_EDITED,
                i64::try_from(rows.len()).unwrap(),
                rows.clone(),
            );
            match property.status {
                PropertyStatus::Edited => {
                    assert!(
                        all_good,
                        "case {case}: type {kind} accepted bad rows {rows:?}"
                    );
                    let expected = if array { rows.len() } else { 1 };
                    match (&property.value, array) {
                        (PropertyValue::Array(items), true) => assert_eq!(items.len(), expected),
                        (_, false) => {}
                        (other, true) => panic!("case {case}: array decoded as {other:?}"),
                    }
                }
                PropertyStatus::Unreadable(_) => {
                    assert!(
                        !all_good,
                        "case {case}: type {kind} refused good rows {rows:?}"
                    );
                    assert_eq!(property.value, PropertyValue::None);
                }
                PropertyStatus::Removed { .. } => {
                    panic!("case {case}: an Edited row came back Removed")
                }
            }
            // A header that disagrees with the rows is always refused.
            let wrong = decoded(
                kind,
                VMAD_STATUS_EDITED,
                i64::try_from(rows.len()).unwrap() + 1,
                rows,
            );
            assert!(
                matches!(wrong.status, PropertyStatus::Unreadable(_)),
                "case {case}"
            );
        }
    }

    fn property_database(dir: &Path) -> rusqlite::Connection {
        let connection = rusqlite::Connection::open(dir.join("skyrim_world.db")).unwrap();
        // The tables as `inhouse_script_properties.rs` creates them.
        connection
            .execute_batch(
                "CREATE TABLE scripts(form_id INTEGER NOT NULL, script_name TEXT NOT NULL, \
                 vmad BLOB NOT NULL, PRIMARY KEY(form_id, script_name)); \
                 CREATE TABLE script_properties(form_id INTEGER NOT NULL, script_name TEXT NOT NULL, \
                 property_index INTEGER NOT NULL, name TEXT NOT NULL, property_type INTEGER NOT NULL, \
                 status INTEGER NOT NULL, value_count INTEGER NOT NULL, \
                 PRIMARY KEY(form_id, script_name, property_index)) WITHOUT ROWID; \
                 CREATE TABLE script_property_values(form_id INTEGER NOT NULL, \
                 script_name TEXT NOT NULL, property_index INTEGER NOT NULL, \
                 value_index INTEGER NOT NULL, object_form_id INTEGER, alias_id INTEGER, \
                 string_value TEXT, integer_value INTEGER, float_bits INTEGER, boolean_value INTEGER, \
                 PRIMARY KEY(form_id, script_name, property_index, value_index)) WITHOUT ROWID;",
            )
            .unwrap();
        connection
            .execute("INSERT INTO scripts VALUES (?1, 'S', x'00')", [REFERENCE])
            .unwrap();
        connection
    }

    fn add_property(
        connection: &rusqlite::Connection,
        index: i64,
        name: &str,
        kind: i64,
        status: i64,
        rows: &[ValueRow],
    ) {
        connection
            .execute(
                "INSERT INTO script_properties VALUES (?1, 'S', ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    REFERENCE,
                    index,
                    name,
                    kind,
                    status,
                    i64::try_from(rows.len()).unwrap()
                ],
            )
            .unwrap();
        for (value_index, row) in rows.iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO script_property_values VALUES (?1, 'S', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    rusqlite::params![
                        REFERENCE,
                        index,
                        i64::try_from(value_index).unwrap(),
                        row.object,
                        row.alias,
                        row.string,
                        row.integer,
                        row.float_bits,
                        row.boolean
                    ],
                )
                .unwrap();
        }
    }

    #[test]
    fn the_sqlite_reader_keeps_null_absent_and_reports_the_row() {
        let dir = TempDir::new().unwrap();
        let connection = property_database(dir.path());
        let null = ValueRow::default();
        let empty = ValueRow {
            string: Some(String::new()),
            ..ValueRow::default()
        };
        let zero = filled_row(VMAD_INT);
        let false_value = filled_row(VMAD_BOOL);
        let null_alias = ValueRow {
            object: Some(0x2000),
            ..ValueRow::default()
        };
        let object = ValueRow {
            alias: Some(i64::from(VMAD_NO_ALIAS)),
            ..null_alias.clone()
        };
        let hole = [zero.clone(), null.clone(), zero.clone()];
        let cases: [(&str, i64, i64, &[ValueRow]); 14] = [
            (
                "nullInt",
                VMAD_INT,
                VMAD_STATUS_EDITED,
                std::slice::from_ref(&null),
            ),
            (
                "nullString",
                VMAD_STRING,
                VMAD_STATUS_EDITED,
                std::slice::from_ref(&null),
            ),
            ("emptyString", VMAD_STRING, VMAD_STATUS_EDITED, &[empty]),
            (
                "zeroInt",
                VMAD_INT,
                VMAD_STATUS_EDITED,
                std::slice::from_ref(&zero),
            ),
            (
                "falseBool",
                VMAD_BOOL,
                VMAD_STATUS_EDITED,
                std::slice::from_ref(&false_value),
            ),
            (
                "nullObject",
                VMAD_OBJECT,
                VMAD_STATUS_EDITED,
                std::slice::from_ref(&null),
            ),
            ("nullAlias", VMAD_OBJECT, VMAD_STATUS_EDITED, &[null_alias]),
            ("object", VMAD_OBJECT, VMAD_STATUS_EDITED, &[object]),
            (
                "removedBool",
                VMAD_BOOL,
                VMAD_STATUS_REMOVED,
                std::slice::from_ref(&false_value),
            ),
            ("removedNone", VMAD_OBJECT, VMAD_STATUS_REMOVED, &[]),
            (
                "holeArray",
                VMAD_INT + VMAD_ARRAY_OFFSET,
                VMAD_STATUS_EDITED,
                &hole,
            ),
            ("oddStatus", VMAD_INT, 2, std::slice::from_ref(&zero)),
            (
                "damagedRemoved",
                VMAD_INT,
                VMAD_STATUS_REMOVED,
                std::slice::from_ref(&null),
            ),
            (
                "gapArray",
                VMAD_INT + VMAD_ARRAY_OFFSET,
                VMAD_STATUS_EDITED,
                &[zero.clone(), zero.clone(), zero.clone()],
            ),
        ];
        for (index, (name, kind, status, rows)) in cases.into_iter().enumerate() {
            add_property(
                &connection,
                i64::try_from(index).unwrap(),
                name,
                kind,
                status,
                rows,
            );
        }
        // `gapArray` is the last case: move its rows to the indexes 0, 2 and 3.
        connection
            .execute_batch(
                "UPDATE script_property_values SET value_index = 3 \
                 WHERE property_index = 13 AND value_index = 2; \
                 UPDATE script_property_values SET value_index = 2 \
                 WHERE property_index = 13 AND value_index = 1;",
            )
            .unwrap();
        drop(connection);
        let forms = SqliteForms::open(&dir.path().join("skyrim_world.db")).unwrap();
        let properties = forms.script_properties(REFERENCE, "S");
        let by_name = |name: &str| properties.iter().find(|p| p.name == name).unwrap();
        let unreadable = |name: &str| {
            assert!(
                matches!(by_name(name).status, PropertyStatus::Unreadable(_)),
                "{name}: {:?}",
                by_name(name)
            );
            assert_eq!(by_name(name).value, PropertyValue::None, "{name}");
        };
        for name in [
            "nullInt",
            "nullString",
            "nullObject",
            "nullAlias",
            "holeArray",
            "oddStatus",
            "gapArray",
        ] {
            unreadable(name);
        }
        assert_eq!(
            by_name("emptyString"),
            &ScriptProperty::edited("emptyString", PropertyValue::Str(String::new()))
        );
        assert_eq!(
            by_name("zeroInt"),
            &ScriptProperty::edited("zeroInt", PropertyValue::Int(0))
        );
        assert_eq!(
            by_name("falseBool"),
            &ScriptProperty::edited("falseBool", PropertyValue::Bool(false))
        );
        assert_eq!(
            by_name("object"),
            &ScriptProperty::edited(
                "object",
                PropertyValue::Object {
                    form_id: 0x2000,
                    alias: Some(0xFFFF)
                }
            )
        );
        assert_eq!(by_name("removedBool").status, REMOVED);
        // An Object property with a count of 0 has no value row: damaged, and reported.
        assert!(matches!(
            &by_name("removedNone").status,
            PropertyStatus::Removed { fault: Some(_) }
        ));
        assert!(matches!(
            &by_name("damagedRemoved").status,
            PropertyStatus::Removed { fault: Some(fault) } if fault.contains("NULL")
        ));
        assert_eq!(properties.len(), 14, "no row is dropped: {properties:?}");
    }

    #[test]
    fn fuzz_the_sqlite_reader_against_the_decoder() {
        let mut rng = Lcg(0x1052);
        let dir = TempDir::new().unwrap();
        let connection = property_database(dir.path());
        let mut expected = Vec::new();
        for index in 0..400_i64 {
            let scalar = 1 + i64::try_from(rng.below(5)).unwrap();
            let array = rng.below(2) == 0;
            let kind = if array {
                scalar + VMAD_ARRAY_OFFSET
            } else {
                scalar
            };
            let status = [1, 1, 1, 3, 0, 2][usize::try_from(rng.below(6)).unwrap()];
            let count = if array { rng.below(4) } else { 1 };
            let rows: Vec<ValueRow> = (0..count).map(|_| random_row(&mut rng)).collect();
            let name = format!("p{index}");
            add_property(&connection, index, &name, kind, status, &rows);
            expected.push(decoded(kind, status, i64::try_from(count).unwrap(), rows));
            expected.last_mut().unwrap().name = name;
        }
        drop(connection);
        let forms = SqliteForms::open(&dir.path().join("skyrim_world.db")).unwrap();
        assert_eq!(forms.script_properties(REFERENCE, "S"), expected);
    }

    /// The seeded value of one property of the `defaultsDemo` script.
    fn level_of(host: &PapyrusHost) -> i64 {
        host.object(REFERENCE).unwrap().get("::level_var").unwrap()
    }

    #[test]
    fn a_removed_property_leaves_the_script_default() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "defaultsDemo",
            vec![
                ScriptProperty {
                    name: "level".into(),
                    value: PropertyValue::Int(0),
                    status: REMOVED,
                },
                ScriptProperty {
                    name: "flag".into(),
                    value: PropertyValue::Bool(false),
                    status: REMOVED,
                },
            ],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        assert_eq!(level_of(&host), 42, "the default stays");
        assert!(
            host.object(REFERENCE)
                .unwrap()
                .get::<bool>("::flag_var")
                .unwrap()
        );
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn a_removed_reference_override_keeps_the_base_value() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        forms.bases.insert(REFERENCE, 0x9000);
        attach(
            &mut forms,
            0x9000,
            "defaultsDemo",
            vec![ScriptProperty::edited("level", PropertyValue::Int(5))],
        );
        attach(
            &mut forms,
            REFERENCE,
            "defaultsDemo",
            vec![ScriptProperty {
                name: "level".into(),
                value: PropertyValue::Int(0),
                status: REMOVED,
            }],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        assert_eq!(
            level_of(&host),
            5,
            "the removed row does not clobber the base"
        );
    }

    #[test]
    fn an_edited_reference_override_still_wins_over_the_base() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        forms.bases.insert(REFERENCE, 0x9000);
        attach(
            &mut forms,
            0x9000,
            "defaultsDemo",
            vec![ScriptProperty::edited("level", PropertyValue::Int(5))],
        );
        attach(
            &mut forms,
            REFERENCE,
            "defaultsDemo",
            vec![ScriptProperty::edited("level", PropertyValue::Int(0))],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        assert_eq!(level_of(&host), 0, "a stored zero is a value");
    }

    #[test]
    fn an_unreadable_property_is_logged_and_sets_nothing() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        forms.bases.insert(REFERENCE, 0x9000);
        attach(
            &mut forms,
            0x9000,
            "defaultsDemo",
            vec![ScriptProperty::edited("level", PropertyValue::Int(5))],
        );
        attach(
            &mut forms,
            REFERENCE,
            "defaultsDemo",
            vec![ScriptProperty::unreadable("level", "integer_value is NULL")],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        assert_eq!(
            level_of(&host),
            5,
            "neither zero nor the default replaces the base"
        );
        let logged = errors(&host);
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].contains("level") && logged[0].contains("integer_value is NULL"));
    }

    fn alias_prop(name: &str, quest: u32, alias: u16) -> ScriptProperty {
        ScriptProperty::edited(
            name,
            PropertyValue::Object {
                form_id: quest,
                alias: Some(alias),
            },
        )
    }

    fn get_reference(host: &PapyrusHost, alias_object: &Table) -> Value {
        let call: Function = host.runtime().get("call_method").unwrap();
        let args = host.lua().create_table().unwrap();
        call.call((
            host.runtime().clone(),
            alias_object.clone(),
            "GetReference",
            args,
        ))
        .unwrap()
    }

    fn warnings(host: &PapyrusHost) -> Vec<String> {
        host.log_lines()
            .into_iter()
            .filter(|line| line.level == "warn")
            .map(|line| line.message)
            .collect()
    }

    #[test]
    fn an_alias_bound_property_holds_the_alias_and_reads_the_current_fill() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            // Alias id 0 is a real alias. Only 0xFFFF means "not bound".
            vec![alias_prop("Hero", QUEST, 0), alias_prop("Boss", QUEST, 3)],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let object = host.object(REFERENCE).unwrap();
        let hero: Table = object.get("::Hero_var").unwrap();
        let boss: Table = object.get("::Boss_var").unwrap();
        assert_eq!(hero.get::<u32>("__form_id").unwrap(), QUEST);
        assert_eq!(hero.get::<i64>("__alias_id").unwrap(), 0);
        assert_eq!(boss.get::<i64>("__alias_id").unwrap(), 3);
        assert_eq!(hero.get::<String>("__name").unwrap(), "ReferenceAlias");
        // Empty alias: GetReference gives None.
        assert!(matches!(get_reference(&host, &boss), Value::Nil));
        // The quest fills the alias later. The same property object now reads the new target.
        host.world().aliases.insert((QUEST, 3), Some(MARKER));
        let Value::Table(target) = get_reference(&host, &boss) else {
            panic!("a filled alias must give its reference");
        };
        assert_eq!(target.get::<u32>("__form_id").unwrap(), MARKER);
        assert!(
            matches!(get_reference(&host, &hero), Value::Nil),
            "alias 0 is still empty"
        );
        assert_eq!(warnings(&host), Vec::<String>::new());
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    fn call(host: &PapyrusHost, form: u32, class: &str, name: &str, args: &[Value]) -> Value {
        let runtime = host.runtime();
        let object = proxy(host.lua(), runtime, form, class).unwrap();
        let call: Function = runtime.get("call_method").unwrap();
        let args = host.lua().create_sequence_from(args.to_vec()).unwrap();
        call.call((runtime.clone(), object, name, args)).unwrap()
    }

    /// The start of a quest with a start-up stage 5, a shut-down stage 200 and [`MARKER`] in alias 3.
    fn quest_start(flags: u8) -> Rc<QuestStart> {
        let fields = [
            (*b"DNAM", vec![flags; 12]),
            (*b"INDX", vec![2, 0, 0, 0]),
            (*b"INDX", vec![5, 0, 2, 0]),
            (*b"INDX", vec![10, 0, 0, 0]),
            (*b"INDX", vec![200, 0, 4, 0]),
            (*b"ALST", vec![3, 0, 0, 0]),
            (*b"FNAM", vec![0, 2, 0, 0]),
            (*b"ALFR", MARKER.to_le_bytes().to_vec()),
            (*b"ALED", vec![]),
        ]
        .map(|(tag, data)| shared::records::ArchivedSubRecord { tag, data });
        Rc::new(QuestStart::read(&fields, |_, _| Some(MARKER)).unwrap())
    }

    #[test]
    fn a_script_removes_an_actor_from_a_faction() {
        const FACTION: u32 = 0x5000;
        let dir = fixture_dir();
        let mut forms = base_forms();
        forms.records.insert(FACTION, "FACT".into());
        forms.factions.insert((PLAYER_REFERENCE, FACTION), 0);
        let host = host_with(dir.path(), forms, true);
        let faction = proxy(host.lua(), host.runtime(), FACTION, "Form").unwrap();
        let on_player = |name: &str, more: &[Value]| {
            let args = [std::slice::from_ref(&faction), more].concat();
            call(&host, PLAYER_REFERENCE, "Actor", name, &args)
        };
        // The actor record names the faction.
        assert_eq!(on_player("IsInFaction", &[]), Value::Boolean(true));
        on_player("RemoveFromFaction", &[]);
        assert_eq!(on_player("IsInFaction", &[]), Value::Boolean(false));
        on_player("SetFactionRank", &[Value::Number(2.0)]);
        assert_eq!(on_player("IsInFaction", &[]), Value::Boolean(true));
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    /// A class, its parent, and its native functions with the number of their arguments.
    type ClassNatives<'a> = (&'a str, &'a str, &'a [(&'a str, usize)]);

    /// Add native functions to the classes of [`fixture_dir`].
    fn more_natives(dir: &Path, list: &[ClassNatives]) {
        for (name, parent, functions) in list {
            let path = dir.join(format!("{}.luau", name.to_lowercase()));
            std::fs::write(path, natives(name, parent, functions)).unwrap();
        }
    }

    #[test]
    fn scripts_change_actor_values() {
        let dir = fixture_dir();
        let functions = [
            ("GetActorValue", 1),
            ("GetBaseActorValue", 1),
            ("SetActorValue", 2),
            ("ModActorValue", 2),
            ("ForceActorValue", 2),
            ("GetLevel", 0),
            ("IsDead", 0),
        ];
        more_natives(dir.path(), &[("Actor", "ObjectReference", &functions)]);
        let mut forms = base_forms();
        forms.actor_values.insert((PLAYER_REFERENCE, 0), 2.0);
        forms.dead.insert(REFERENCE);
        let host = host_with(dir.path(), forms, false);
        let change = |name: &str, value: &str, amount: f64| {
            let value = Value::String(host.lua().create_string(value).unwrap());
            let args = [value, Value::Number(amount)];
            call(&host, PLAYER_REFERENCE, "Actor", name, &args);
        };
        let values = || {
            let value = Value::String(host.lua().create_string("aggression").unwrap());
            ["GetActorValue", "GetBaseActorValue"].map(|name| {
                let args = std::slice::from_ref(&value);
                number_arg(Some(&call(&host, PLAYER_REFERENCE, "Actor", name, args))).unwrap()
            })
        };
        assert_eq!(values(), [2.0, 2.0]);
        change("ModActorValue", "Aggression", 1.0);
        assert_eq!(values(), [3.0, 2.0]);
        // The base changes and the modifier stays.
        change("SetActorValue", "AGGRESSION", 0.0);
        assert_eq!(values(), [1.0, 0.0]);
        change("ForceActorValue", "aggression", 5.0);
        assert_eq!(values(), [5.0, 0.0]);
        for (actor, dead) in [(PLAYER_REFERENCE, false), (REFERENCE, true)] {
            let answer = call(&host, actor, "Actor", "IsDead", &[]);
            assert_eq!(answer, Value::Boolean(dead));
        }
        assert_eq!(errors(&host), Vec::<String>::new());
        change("SetActorValue", "VampirePerks", 1.0);
        let told = |text| {
            host.log_lines()
                .iter()
                .any(|line| line.message.contains(text))
        };
        assert!(told("cannot change VampirePerks yet"));
    }

    #[test]
    fn a_quest_keeps_its_objectives() {
        let dir = fixture_dir();
        let functions = [
            ("SetObjectiveDisplayed", 3),
            ("SetObjectiveCompleted", 2),
            ("IsObjectiveDisplayed", 1),
            ("IsObjectiveCompleted", 1),
            ("IsObjectiveFailed", 1),
            ("CompleteAllObjectives", 0),
        ];
        more_natives(dir.path(), &[("Quest", "Form", &functions)]);
        let mut forms = base_forms();
        let fields = [
            (*b"DNAM", vec![0, 0]),
            (*b"QOBJ", vec![10, 0]),
            (*b"QOBJ", vec![20, 0]),
        ]
        .map(|(tag, data)| shared::records::ArchivedSubRecord { tag, data });
        let start = QuestStart::read(&fields, |_, _| None).unwrap();
        forms.quest_starts.insert(QUEST, Rc::new(start));
        let host = host_with(dir.path(), forms, true);
        let ask = |name: &str, args: &[Value]| call(&host, QUEST, "Quest", name, args);
        let ten = || Value::Number(10.0);
        assert_eq!(ask("IsObjectiveDisplayed", &[ten()]), Value::Boolean(false));
        ask(
            "SetObjectiveDisplayed",
            &[ten(), Value::Boolean(true), Value::Boolean(false)],
        );
        assert_eq!(ask("IsObjectiveDisplayed", &[ten()]), Value::Boolean(true));
        assert_eq!(ask("IsObjectiveCompleted", &[ten()]), Value::Boolean(false));
        ask("CompleteAllObjectives", &[]);
        for number in [10.0, 20.0] {
            let args = [Value::Number(number)];
            assert_eq!(ask("IsObjectiveCompleted", &args), Value::Boolean(true));
        }
        ask("SetObjectiveCompleted", &[ten(), Value::Boolean(false)]);
        assert_eq!(ask("IsObjectiveCompleted", &[ten()]), Value::Boolean(false));
        assert_eq!(ask("IsObjectiveFailed", &[ten()]), Value::Boolean(false));
        // Only an objective on the screen tells the player something, and only once.
        let told = |number, change| Effect::Objective {
            quest: QUEST,
            number,
            change,
        };
        let effects = host.drain_effects();
        let expected = [ObjectiveChange::Shown, ObjectiveChange::Completed];
        assert_eq!(effects, expected.map(|change| told(10, change)));
        ask("SetObjectiveDisplayed", &[ten()]);
        assert_eq!(host.drain_effects(), []);
        let forced = [ten(), Value::Boolean(true), Value::Boolean(true)];
        ask("SetObjectiveDisplayed", &forced);
        assert_eq!(host.drain_effects(), [told(10, ObjectiveChange::Shown)]);
        ask("SetObjectiveDisplayed", &[Value::Number(30.0)]);
        assert_eq!(host.drain_effects(), []);
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn a_location_keeps_the_number_of_a_keyword() {
        let dir = fixture_dir();
        let functions = [("SetKeywordData", 2), ("GetKeywordData", 1)];
        more_natives(dir.path(), &[("Location", "Form", &functions)]);
        let host = host_with(dir.path(), base_forms(), true);
        let keyword = proxy(host.lua(), host.runtime(), 0x5001, "Form").unwrap();
        let ask = |name: &str, args: &[Value]| {
            let answer = call(&host, 0x5000, "Location", name, args);
            number_arg(Some(&answer))
        };
        assert_eq!(
            ask("GetKeywordData", std::slice::from_ref(&keyword)),
            Some(0.0)
        );
        ask("SetKeywordData", &[keyword.clone(), Value::Number(2.0)]);
        assert_eq!(ask("GetKeywordData", &[keyword]), Some(2.0));
        assert_eq!(host.world().keyword_data(0x5000, 0x5001), Some(2.0));
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn variables_start_with_the_default_of_their_type_or_the_value_of_the_parent() {
        let dir = fixture_dir();
        let write = |name: &str, parent: &str, types: &str, new: &str| {
            let body = format!(
                "Script.__types = {{{types}}}\n\
                 function Script.new(runtime) \
                 local self = setmetatable({{ __runtime = runtime }}, Script) {new} return self end\n"
            );
            let path = dir.path().join(format!("{}.luau", name.to_lowercase()));
            std::fs::write(path, class(name, parent, "", &body)).unwrap();
        };
        let types = "[\"::Count_var\"] = \"Int\", [\"::Size_var\"] = \"Int\"";
        write("Older", "Quest", types, "self[\"::Size_var\"] = 7");
        let types = "[\"::Ready_var\"] = \"Bool\", [\"::Word_var\"] = \"String\", [\"::Who_var\"] = \"actor\"";
        write("Younger", "Older", types, "");
        let host = host_with(dir.path(), base_forms(), true);
        let instantiate: Function = host.runtime().get("instantiate").unwrap();
        let object: Table = instantiate
            .call((host.runtime().clone(), "Younger", QUEST))
            .unwrap();
        let value = |name: &str| object.raw_get::<Value>(format!("::{name}_var")).unwrap();
        assert_eq!(int_arg(Some(&value("Count"))), Some(0));
        assert_eq!(int_arg(Some(&value("Size"))), Some(7));
        assert_eq!(value("Ready"), Value::Boolean(false));
        assert_eq!(value("Word").to_string().unwrap(), "");
        assert_eq!(value("Who"), Value::Nil);
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn a_script_waits_for_the_hours_of_the_game() {
        let dir = fixture_dir();
        more_natives(dir.path(), &[("Utility", "", &[("WaitGameTime", 1)])]);
        let host = host_with(dir.path(), base_forms(), true);
        let start = |name: &str, hours: f64| {
            let runtime = host.runtime().clone();
            let chunk = format!(
                "return function(rt) rt:spawn('{name}', function() \
                 rt:call_static('Utility', 'WaitGameTime', {{{hours}}}) \
                 rt.woke = (rt.woke or '') .. '{name}' end) end"
            );
            let spawn: Function = host.lua().load(chunk).eval().unwrap();
            spawn.call::<()>(runtime).unwrap();
        };
        let woke = || {
            let woke: Option<String> = host.runtime().get("woke").unwrap();
            woke.unwrap_or_default()
        };
        host.set_game_time(0.0, 23.5);
        start("b", 1.0);
        start("a", 0.75);
        // Real time does not count, and the clock of the game can stand still.
        host.advance(10_000.0);
        host.set_game_time(0.0, 23.5);
        assert_eq!(woke(), "");
        // The wait goes on after midnight.
        host.set_game_time(1.0, 0.25);
        assert_eq!(woke(), "a");
        host.set_game_time(1.0, 0.5);
        assert_eq!(woke(), "ab");
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn a_stopped_quest_keeps_no_timer() {
        for (restarts, timers) in [(false, 0), (true, 2)] {
            let dir = fixture_dir();
            let restart = match restarts {
                true => "self.__runtime:native(self, \"Start\", {})",
                false => "",
            };
            // Both the first event and the last stage set timers of the quest and of an alias, in real
            // time and in game time.
            let set = "local rt = self.__runtime \
                       rt.held = rt.held or { __form_id = self.__form_id, __alias_id = 3 } \
                       for _, target in ipairs({ self, rt.held }) do \
                       rt:register_update(target, 5, false) \
                       rt:register_update(target, 5, false, true) end";
            let more = format!(
                "Script[\"OnInit\"] = function(self) {set} end\n\
                 Script[\"End\"] = function(self) {restart} {set} end\n"
            );
            let forms = staged_quest(dir.path(), &[(200, "End", 9)], &more);
            let host = host_with(dir.path(), forms, true);
            host.set_game_time(1.0, 8.0);
            host.world().quests.insert(
                CONTROL_QUEST,
                QuestState {
                    running: true,
                    ..QuestState::default()
                },
            );
            call(&host, CONTROL_QUEST, "Quest", "Stop", &[]);
            for kind in ["updates", "game_updates"] {
                let updates: Table = host.runtime().get(kind).unwrap();
                assert_eq!(updates.pairs::<Value, Value>().count(), timers, "{kind}");
            }
            assert_eq!(errors(&host), Vec::<String>::new());
        }
    }

    #[test]
    fn a_quest_that_was_refused_attaches_later() {
        let dir = fixture_dir();
        let forms = staged_quest(dir.path(), &[], "");
        let host = host_with(dir.path(), forms, false);
        let quest = proxy(host.lua(), host.runtime(), CONTROL_QUEST, "Quest").unwrap();
        let note = || {
            let method: Function = host.runtime().get("call_method").unwrap();
            let args = host.lua().create_sequence_from([4]).unwrap();
            let call = (host.runtime().clone(), quest.clone(), "Note", args);
            method.call::<Value>(call).unwrap()
        };
        host.depth.set(MAX_STAGE_DEPTH);
        note();
        assert!(!host.is_attached(CONTROL_QUEST));
        host.depth.set(0);
        note();
        assert!(host.is_attached(CONTROL_QUEST));
    }

    #[test]
    fn timers_count_the_hours_of_the_game() {
        let dir = fixture_dir();
        let functions = [
            ("RegisterForUpdateGameTime", 1),
            ("RegisterForSingleUpdateGameTime", 1),
            ("UnregisterForUpdateGameTime", 0),
        ];
        more_natives(dir.path(), &[("Form", "", &functions)]);
        let host = host_with(dir.path(), base_forms(), false);
        let object = |form| {
            let Value::Table(object) =
                proxy(host.lua(), host.runtime(), form, "ObjectReference").unwrap()
            else {
                panic!("no object");
            };
            let count = "return function(self) self.count = (self.count or 0) + 1 end";
            let count: Function = host.lua().load(count).eval().unwrap();
            object.raw_set("OnUpdateGameTime", count).unwrap();
            object
        };
        let (once, often) = (object(REFERENCE), object(MARKER));
        let ask = |object: &Table, name: &str, hours: f64| {
            let call: Function = host.runtime().get("call_method").unwrap();
            let args = host.lua().create_sequence_from([hours]).unwrap();
            call.call::<Value>((host.runtime().clone(), object, name, args))
        };
        let counts = || [&once, &often].map(|object| object.raw_get::<Option<i32>>("count"));
        let counts = || counts().map(|count| count.unwrap().unwrap_or(0));
        // Before the first frame the time is not known.
        ask(&once, "RegisterForSingleUpdateGameTime", 2.0).unwrap();
        assert_eq!(errors(&host).len(), 1);
        host.set_game_time(0.0, 8.0);
        ask(&once, "RegisterForSingleUpdateGameTime", 2.0).unwrap();
        ask(&often, "RegisterForUpdateGameTime", 2.0).unwrap();
        host.set_game_time(0.0, 9.9);
        assert_eq!(counts(), [0, 0]);
        host.set_game_time(0.0, 10.0);
        assert_eq!(counts(), [1, 1]);
        // A night of sleep is one update.
        host.set_game_time(1.0, 8.0);
        host.set_game_time(1.0, 8.5);
        assert_eq!(counts(), [1, 2]);
        ask(&often, "UnregisterForUpdateGameTime", 0.0).unwrap();
        host.set_game_time(2.0, 8.0);
        assert_eq!(counts(), [1, 2]);
    }

    #[test]
    fn scripts_ask_about_forms_factions_and_chance() {
        const FACTION: u32 = 0x5000;
        const OTHER: u32 = 0x5001;
        let dir = fixture_dir();
        more_natives(
            dir.path(),
            &[
                ("Form", "", &[("HasKeyword", 1)]),
                (
                    "Faction",
                    "Form",
                    &[("SetAlly", 3), ("SetEnemy", 3), ("GetReaction", 1)],
                ),
                ("Game", "", &[("GetForm", 1)]),
                (
                    "Utility",
                    "",
                    &[
                        ("RandomInt", 2),
                        ("RandomFloat", 2),
                        ("GetCurrentGameTime", 0),
                    ],
                ),
            ],
        );
        let mut forms = base_forms();
        forms.records.insert(FACTION, "FACT".into());
        forms.keywords.insert((FACTION, OTHER));
        forms.globals.insert(GAME_DAYS_PASSED, 1.5);
        let host = host_with(dir.path(), forms, true);
        let form = |form| proxy(host.lua(), host.runtime(), form, "Faction").unwrap();
        let native = |class: &str, name: &str, args: &[Value]| {
            let function: Function = host.runtime().get("native").unwrap();
            let at = if class == "Game" { 0x5002 } else { 0x5003 };
            let object = proxy(host.lua(), host.runtime(), at, class).unwrap();
            let args = host.lua().create_sequence_from(args.to_vec()).unwrap();
            let args = (host.runtime().clone(), object, name, args);
            function.call::<Value>(args).unwrap()
        };
        let number = |value: f64| Value::Number(value);
        let ask = |form, name: &str, args: &[Value]| call(&host, form, "Faction", name, args);

        assert_eq!(
            ask(FACTION, "HasKeyword", &[form(OTHER)]),
            Value::Boolean(true)
        );
        assert_eq!(
            ask(OTHER, "HasKeyword", &[form(OTHER)]),
            Value::Boolean(false)
        );
        assert_eq!(
            ask(OTHER, "HasKeyword", &[Value::Nil]),
            Value::Boolean(false)
        );

        let args = [form(OTHER), Value::Boolean(false), Value::Boolean(true)];
        ask(FACTION, "SetAlly", &args);
        assert_eq!(
            int_arg(Some(&ask(FACTION, "GetReaction", &[form(OTHER)]))),
            Some(2)
        );
        assert_eq!(
            int_arg(Some(&ask(OTHER, "GetReaction", &[form(FACTION)]))),
            Some(3)
        );
        ask(FACTION, "SetEnemy", &args);
        assert_eq!(
            int_arg(Some(&ask(FACTION, "GetReaction", &[form(OTHER)]))),
            Some(1)
        );
        assert_eq!(
            int_arg(Some(&ask(OTHER, "GetReaction", &[form(FACTION)]))),
            Some(0)
        );

        let found = native("Game", "GetForm", &[number(f64::from(FACTION))]);
        assert_eq!(form_arg(Some(&found)), Some(FACTION));
        assert_eq!(native("Game", "GetForm", &[number(1.0)]), Value::Nil);

        let mut seen = BTreeSet::new();
        for _ in 0..200 {
            let dice = native("Utility", "RandomInt", &[number(-1.0), number(2.0)]);
            seen.insert(int_arg(Some(&dice)).unwrap());
            let part = native("Utility", "RandomFloat", &[number(3.0), number(4.0)]);
            assert!((3.0..4.0).contains(&number_arg(Some(&part)).unwrap()));
        }
        assert_eq!(seen, BTreeSet::from([-1, 0, 1, 2]));
        let time = native("Utility", "GetCurrentGameTime", &[]);
        assert_eq!(number_arg(Some(&time)), Some(1.5));
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn a_script_clears_an_alias_and_moves_a_location() {
        const TOWN: u32 = 0x5000;
        let dir = fixture_dir();
        let more = [("GetLocation", 0), ("ForceLocationTo", 1), ("Clear", 0)];
        more_natives(
            dir.path(),
            &[
                (
                    "ReferenceAlias",
                    "Alias",
                    &[("GetReference", 0), ("Clear", 0)],
                ),
                ("LocationAlias", "Alias", &more),
            ],
        );
        let field = |tag: &[u8; 4], data: &[u8]| shared::records::ArchivedSubRecord {
            tag: *tag,
            data: data.to_vec(),
        };
        // Alias 1 is a needed reference, 2 an optional one, 3 an optional location.
        let fields = [
            field(b"DNAM", &[1, 0]),
            field(b"ALST", &[1, 0, 0, 0]),
            field(b"FNAM", &[0, 2, 0, 0]),
            field(b"ALFR", &MARKER.to_le_bytes()),
            field(b"ALED", &[]),
            field(b"ALST", &[2, 0, 0, 0]),
            field(b"FNAM", &[10, 0, 0, 0]),
            field(b"ALFR", &MARKER.to_le_bytes()),
            field(b"ALED", &[]),
            field(b"ALLS", &[3, 0, 0, 0]),
            field(b"FNAM", &[2, 0, 0, 0]),
            field(b"ALFL", &TOWN.to_le_bytes()),
            field(b"ALED", &[]),
        ];
        let mut forms = base_forms();
        let start = QuestStart::read(&fields, |_, _| Some(MARKER)).unwrap();
        forms.quest_starts.insert(QUEST, Rc::new(start));
        let host = host_with(dir.path(), forms, true);
        let ask = |alias: u16, class: &str, name: &str, args: &[Value]| {
            let object = host.alias_object(QUEST, alias, class).unwrap().unwrap();
            let call: Function = host.runtime().get("call_method").unwrap();
            let args = host.lua().create_sequence_from(args.to_vec()).unwrap();
            call.call::<Value>((host.runtime().clone(), object, name, args))
        };
        let reference = |alias| {
            form_arg(Some(
                &ask(alias, "ReferenceAlias", "GetReference", &[]).unwrap(),
            ))
        };
        let location = || form_arg(Some(&ask(3, "LocationAlias", "GetLocation", &[]).unwrap()));
        assert_eq!([reference(1), reference(2)], [Some(MARKER); 2]);
        assert_eq!(location(), Some(TOWN));
        assert!(ask(1, "ReferenceAlias", "Clear", &[]).is_err());
        ask(2, "ReferenceAlias", "Clear", &[]).unwrap();
        assert_eq!([reference(1), reference(2)], [Some(MARKER), None]);
        let other = proxy(host.lua(), host.runtime(), TOWN + 1, "Form").unwrap();
        ask(3, "LocationAlias", "ForceLocationTo", &[other]).unwrap();
        assert_eq!(location(), Some(TOWN + 1));
        ask(3, "LocationAlias", "Clear", &[]).unwrap();
        assert_eq!(location(), None);
    }

    #[test]
    fn added_items_come_on_top_of_the_ones_from_the_record() {
        const ITEM: u32 = 0x5001;
        let dir = fixture_dir();
        let mut forms = base_forms();
        forms.records.insert(ITEM, "MISC".into());
        forms.items.insert((PLAYER_REFERENCE, ITEM), 10);
        let host = host_with(dir.path(), forms, true);
        let item = proxy(host.lua(), host.runtime(), ITEM, "Form").unwrap();
        let count = |reference| {
            let args = std::slice::from_ref(&item);
            call(&host, reference, "ObjectReference", "GetItemCount", args)
        };
        assert_eq!(count(PLAYER_REFERENCE), Value::Number(10.0));
        for reference in [PLAYER_REFERENCE, REFERENCE] {
            let args = [item.clone(), Value::Number(2.0), Value::Boolean(true)];
            call(&host, reference, "ObjectReference", "AddItem", &args);
        }
        assert_eq!(count(PLAYER_REFERENCE), Value::Number(12.0));
        assert_eq!(count(REFERENCE), Value::Number(2.0));
        assert!(
            host.log_lines()
                .iter()
                .any(|line| line.message.contains("counts only what scripts added"))
        );
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn scripts_see_the_quests_of_a_new_game() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        forms.quest_starts.insert(QUEST, quest_start(1));
        forms.quest_starts.insert(CONTROL_QUEST, quest_start(0));
        let forms: Rc<dyn FormSource> = Rc::new(forms);
        let host = PapyrusHost::new(
            HostConfig {
                strict_natives: true,
                ..HostConfig::new(dir.path())
            },
            forms.clone(),
        )
        .unwrap();
        let ask = |quest, name: &str, args: &[Value]| call(&host, quest, "Quest", name, args);
        let filled = |quest| alias_reference(&host.world(), &*forms, quest, 3);
        assert_eq!(ask(QUEST, "IsRunning", &[]), Value::Boolean(true));
        assert_eq!(ask(QUEST, "GetCurrentStageID", &[]), Value::Number(5.0));
        assert_eq!(filled(QUEST), Some(MARKER));
        assert_eq!(ask(CONTROL_QUEST, "IsRunning", &[]), Value::Boolean(false));
        assert_eq!(filled(CONTROL_QUEST), None);
        assert!(host.world().quests.is_empty(), "a question changes nothing");

        // Setting a stage starts the quest: the start-up stage runs and the alias is filled.
        ask(CONTROL_QUEST, "SetCurrentStageID", &[Value::Number(2.0)]);
        assert_eq!(ask(CONTROL_QUEST, "IsRunning", &[]), Value::Boolean(true));
        for (stage, done) in [(2.0, true), (5.0, true), (7.0, false)] {
            let answer = ask(CONTROL_QUEST, "IsStageDone", &[Value::Number(stage)]);
            assert_eq!(answer, Value::Boolean(done), "{stage}");
        }
        assert_eq!(filled(CONTROL_QUEST), Some(MARKER));

        // The first change keeps what the new game did.
        ask(QUEST, "SetCurrentStageID", &[Value::Number(10.0)]);
        ask(QUEST, "CompleteQuest", &[]);
        let state = host.world().quests[&QUEST].clone();
        assert_eq!(state.stages_done, BTreeSet::from([5, 10]));
        assert!(state.running && state.completed);
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    /// Write a quest script whose functions add their number to `Order` of the script `qHelper`.
    fn stage_script(dir: &Path, name: &str, functions: &[(&str, u32)], more: &str) {
        let body: String = functions
            .iter()
            .map(|(function, number)| {
                format!(
                    "Script[\"{function}\"] = function(self) local rt = self.__runtime \
                     rt:call_method(rt:cast(self, \"qhelper\"), \"Note\", {{{number}}}) end\n"
                )
            })
            .collect();
        let text = class(name, "Quest", "", &(body + more));
        std::fs::write(dir.join(format!("{}.luau", name.to_lowercase())), text).unwrap();
    }

    /// A quest with a helper script that counts, and with a function for each stage in `stages`.
    fn staged_quest(dir: &Path, stages: &[(i64, &str, u32)], more: &str) -> MemoryForms {
        let functions: Vec<_> = stages
            .iter()
            .map(|(_, name, number)| (*name, *number))
            .collect();
        stage_script(dir, "QF_Test", &functions, more);
        let helper = "Script[\"Note\"] = function(self, number) \
                      self.Order_var = (self.Order_var or 0) * 10 + number end\n\
                      Script[\"get_Order\"] = function(self) return self.Order_var end\n";
        std::fs::write(
            dir.join("qhelper.luau"),
            class("qHelper", "Quest", "", helper),
        )
        .unwrap();
        let mut forms = base_forms();
        forms.records.insert(CONTROL_QUEST, "QUST".into());
        forms.quest_starts.insert(CONTROL_QUEST, quest_start(0));
        attach(&mut forms, CONTROL_QUEST, "QF_Test", vec![]);
        attach(&mut forms, CONTROL_QUEST, "qHelper", vec![]);
        let function = |(stage, name, _): &(i64, &str, u32)| StageFunction {
            stage: *stage,
            entry: 0,
            script: "QF_Test".into(),
            function: (*name).into(),
        };
        let functions = stages.iter().map(function).collect();
        forms.stage_functions.insert(CONTROL_QUEST, functions);
        forms
    }

    #[test]
    fn a_stage_runs_its_functions_once_and_never_moves_back() {
        let dir = fixture_dir();
        let stages = [
            (2, "Two", 2),
            (5, "Start", 5),
            (10, "Ten", 1),
            (200, "End", 9),
        ];
        let forms = staged_quest(dir.path(), &stages, "");
        let host = host_with(dir.path(), forms, true);
        let ask = |name: &str, args: &[Value]| call(&host, CONTROL_QUEST, "Quest", name, args);
        let set = |stage: f64| ask("SetCurrentStageID", &[Value::Number(stage)]);
        let order = || {
            host.note_variables();
            host.world().variable(CONTROL_QUEST, "order_VAR")
        };
        // There is no such stage, so the quest does not even start.
        assert_eq!(set(7.0), Value::Boolean(false));
        assert_eq!(ask("IsRunning", &[]), Value::Boolean(false));
        // The start-up stage comes first.
        assert_eq!(set(10.0), Value::Boolean(true));
        assert_eq!(order(), Some(51.0));
        assert_eq!(set(10.0), Value::Boolean(false));
        assert_eq!(order(), Some(51.0));
        // A lower stage runs too, but the quest stays where it is.
        assert_eq!(set(2.0), Value::Boolean(true));
        assert_eq!(order(), Some(512.0));
        assert_eq!(ask("GetCurrentStageID", &[]), Value::Number(10.0));
        for _ in 0..2 {
            ask("Stop", &[]);
        }
        assert_eq!(order(), Some(5129.0));
        assert_eq!(ask("IsRunning", &[]), Value::Boolean(false));
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn a_quest_finds_the_script_that_is_meant() {
        let dir = fixture_dir();
        let more = "Script[\"get_Both\"] = function(self) return 1 end\n";
        let forms = staged_quest(dir.path(), &[], more);
        let text = class("other", "Quest", "", more);
        std::fs::write(dir.path().join("other.luau"), text).unwrap();
        let mut forms = forms;
        attach(&mut forms, CONTROL_QUEST, "other", vec![]);
        // The list of allowed scripts does not hold back what another script asks for.
        let config = HostConfig::new(dir.path()).allow_only(SLICE_SCRIPTS);
        let host = PapyrusHost::new(config, Rc::new(forms)).unwrap();
        let quest = proxy(host.lua(), host.runtime(), CONTROL_QUEST, "Quest").unwrap();
        assert!(!host.is_attached(CONTROL_QUEST));
        let method: Function = host.runtime().get("call_method").unwrap();
        let args = host.lua().create_sequence_from([4]).unwrap();
        let note = (host.runtime().clone(), quest.clone(), "Note", args);
        method.call::<()>(note).unwrap();
        let property: Function = host.runtime().get("get_property").unwrap();
        let read = |name: &str| -> Value {
            let ask = (host.runtime().clone(), quest.clone(), name);
            property.call(ask).unwrap()
        };
        assert_eq!(int_arg(Some(&read("Order"))), Some(4));
        assert_eq!(errors(&host), Vec::<String>::new());
        // Two scripts have this one, and the engine does not pick.
        assert_eq!(read("Both"), Value::Nil);
        assert!(errors(&host)[0].contains("two scripts of one form have get_Both"));
        // A write changes neither of them, and does not leave a value behind either.
        let write: Function = host.runtime().get("set_property").unwrap();
        for script in [2, 3] {
            let objects: Table = host.runtime().get("objects").unwrap();
            let scripts: Table = objects.get(CONTROL_QUEST).unwrap();
            let class: Table = scripts.get(script).unwrap();
            let setter = host.lua().create_function(|_, ()| Ok(())).unwrap();
            class.raw_set("set_Pair", setter).unwrap();
        }
        write
            .call::<()>((host.runtime().clone(), quest.clone(), "Pair", 7))
            .unwrap();
        assert_eq!(
            quest.as_table().unwrap().raw_get::<Value>("Pair").unwrap(),
            Value::Nil
        );
        // Which state is meant is not known either.
        let args = || host.lua().create_table().unwrap();
        let state = (host.runtime().clone(), quest.clone(), "GetState", args());
        assert_eq!(method.call::<Value>(state).unwrap(), Value::Nil);
        assert!(
            errors(&host)
                .iter()
                .any(|error| error.contains("name the script whose state"))
        );
        let again = proxy(host.lua(), host.runtime(), CONTROL_QUEST, "Quest").unwrap();
        assert_eq!(again, quest, "a quest stays the same object");
        // A script compares its quest with itself.
        let objects: Table = host.runtime().get("objects").unwrap();
        let scripts: Table = objects.get(CONTROL_QUEST).unwrap();
        let same: Function = host
            .lua()
            .load("local one, other = ... return one == other")
            .into_function()
            .unwrap();
        let other = proxy(host.lua(), host.runtime(), QUEST, "Quest").unwrap();
        for script in scripts.sequence_values::<Table>().map(Result::unwrap) {
            assert!(same.call::<bool>((script.clone(), quest.clone())).unwrap());
            assert!(!same.call::<bool>((script, other.clone())).unwrap());
        }
    }

    #[test]
    fn a_quest_with_one_script_has_the_state_of_the_script() {
        let dir = fixture_dir();
        let body = "Script[\"Ready\"] = function(self) return 1 end\n";
        let text = class("Alone", "Quest", "Busy", body);
        std::fs::write(dir.path().join("alone.luau"), text).unwrap();
        let mut forms = base_forms();
        forms.records.insert(CONTROL_QUEST, "QUST".into());
        attach(&mut forms, CONTROL_QUEST, "Alone", vec![]);
        let host = host_with(dir.path(), forms, true);
        let quest = proxy(host.lua(), host.runtime(), CONTROL_QUEST, "Quest").unwrap();
        let method: Function = host.runtime().get("call_method").unwrap();
        let ask = |target: &Value, name: &str, args: &[&str]| -> Option<String> {
            let args = host.lua().create_sequence_from(args.to_vec()).unwrap();
            let ask = (host.runtime().clone(), target.clone(), name, args);
            method.call(ask).unwrap()
        };
        assert_eq!(ask(&quest, "GetState", &[]).as_deref(), Some("Busy"));
        ask(&quest, "GoToState", &["Idle"]);
        let script = Value::Table(host.object(CONTROL_QUEST).unwrap());
        for target in [&quest, &script] {
            assert_eq!(ask(target, "GetState", &[]).as_deref(), Some("Idle"));
        }
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn a_stage_that_the_start_up_stage_sets_runs_once() {
        let dir = fixture_dir();
        let more = "Script[\"Start\"] = function(self) local rt = self.__runtime \
                    rt:call_method(rt:cast(self, \"qhelper\"), \"Note\", {5}) \
                    rt:native(self, \"SetCurrentStageID\", {10}) end\n";
        let forms = staged_quest(dir.path(), &[(5, "Start", 5), (10, "Ten", 1)], more);
        let host = host_with(dir.path(), forms, true);
        let ask = |name: &str, args: &[Value]| call(&host, CONTROL_QUEST, "Quest", name, args);
        let ten = [Value::Number(10.0)];
        let order = || {
            host.note_variables();
            host.world().variable(CONTROL_QUEST, "order_VAR")
        };
        assert_eq!(ask("SetCurrentStageID", &ten), Value::Boolean(true));
        assert_eq!(order(), Some(51.0));
        // The stage runs again when the quest does.
        ask("Stop", &[]);
        assert_eq!(ask("SetCurrentStageID", &ten), Value::Boolean(true));
        assert_eq!(order(), Some(5151.0));
        assert_eq!(errors(&host), Vec::<String>::new());
    }

    #[test]
    fn a_speaker_that_was_an_object_before_is_an_actor() {
        let scripts = fixture_dir();
        let mut forms = MemoryForms::default();
        forms.records.insert(REFERENCE, "ACHR".into());
        forms.links.insert((MARKER, None), REFERENCE);
        let host = host_with(scripts.path(), forms, true);
        let known = proxy(host.lua(), host.runtime(), REFERENCE, "ObjectReference").unwrap();
        let line = LineScript {
            line: 0x302,
            script: "TIF_Test".into(),
            functions: vec!["Fragment_0".into()],
        };
        assert_eq!(host.run_line(REFERENCE, &line), Ok(1));
        assert_eq!(host.world().factions[&(REFERENCE, REFERENCE)], Some(3));
        // It stays the same object, and does not become less.
        let linked = call(&host, MARKER, "ObjectReference", "GetLinkedRef", &[]);
        assert_eq!(linked, known);
        let Value::Table(linked) = linked else {
            panic!("a linked reference is an object");
        };
        assert_eq!(linked.get::<String>("__name").unwrap(), "Actor");
        proxy(host.lua(), host.runtime(), REFERENCE, "ObjectReference").unwrap();
        assert_eq!(linked.get::<String>("__name").unwrap(), "Actor");
    }

    #[test]
    fn a_line_finds_its_script_in_another_spelling() {
        let scripts = fixture_dir();
        let host = |names: &[&str]| {
            let mut forms = MemoryForms::default();
            forms.line_quests.insert(0x302, QUEST);
            for name in names {
                attach(&mut forms, 0x302, name, vec![]);
            }
            host_with(scripts.path(), forms, false)
        };
        let line = LineScript {
            line: 0x302,
            script: "tif_test".into(),
            functions: vec!["Fragment_1".into()],
        };
        assert_eq!(host(&["TIF_Test"]).run_line(REFERENCE, &line), Ok(1));
        let several = ["TIF_Test", "TIF_TEST"];
        assert!(host(&several).run_line(REFERENCE, &line).is_err());
        let exact = ["TIF_Test", "tif_test"];
        assert_eq!(host(&exact).run_line(REFERENCE, &line), Ok(1));
    }

    #[test]
    fn stages_that_set_each_other_come_to_an_end() {
        let dir = fixture_dir();
        let more = "Script[\"Loop\"] = function(self) \
                    self.__runtime:native(self, \"SetCurrentStageID\", {10}) end\n";
        let mut forms = staged_quest(dir.path(), &[(10, "Loop", 0)], more);
        let fields = [(*b"DNAM", vec![8, 0]), (*b"INDX", vec![10, 0, 0, 0])]
            .map(|(tag, data)| shared::records::ArchivedSubRecord { tag, data });
        let start = QuestStart::read(&fields, |_, _| None).unwrap();
        forms.quest_starts.insert(CONTROL_QUEST, Rc::new(start));
        let host = host_with(dir.path(), forms, true);
        let args = [Value::Number(10.0)];
        call(&host, CONTROL_QUEST, "Quest", "SetCurrentStageID", &args);
        let logged = errors(&host);
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].contains("runs inside 16 others"));
    }

    #[test]
    fn a_log_entry_runs_its_function_only_when_its_conditions_pass() {
        let dir = TempDir::new().unwrap();
        let connection = property_database(dir.path());
        connection
            .execute_batch(
                "CREATE TABLE records(form_id INTEGER PRIMARY KEY, record_type TEXT, data BLOB);
                 CREATE TABLE perks(id INTEGER PRIMARY KEY, conditions_complete INTEGER);
                 CREATE TABLE condition_lists(owner_id INTEGER, owner_kind TEXT,
                    parent_index INTEGER, after_tag TEXT, after_index INTEGER, complete INTEGER);
                 CREATE TABLE record_conditions(owner_id INTEGER, owner_kind TEXT,
                    parent_index INTEGER, position INTEGER, operator INTEGER, flags INTEGER,
                    comparison_value REAL, comparison_global_id INTEGER, function_index INTEGER,
                    param1_raw INTEGER, param1_form_id INTEGER, param1_string TEXT,
                    param2_raw INTEGER, param2_form_id INTEGER, param2_string TEXT,
                    run_on INTEGER, reference_id INTEGER, param3 INTEGER);",
            )
            .unwrap();
        let functions = [
            (10, 3, "Never"),
            (10, 1, "Done"),
            (5, 0, "Early"),
            (10, 0, "Plain"),
            (10, 2, "No"),
            (7, 0, "Lost"),
        ];
        let data = crate::line_scripts::test_stage_data("QF_Test", &functions);
        let entry = || (*b"QSDT", vec![0]);
        let subrecords = vec![
            (*b"VMAD", data),
            (*b"DNAM", vec![0, 0]),
            (*b"INDX", vec![7, 0, 0, 0]),
            (*b"INDX", vec![5, 0, 0, 0]),
            entry(),
            (*b"INDX", vec![10, 0, 0, 0]),
            entry(),
            entry(),
            entry(),
            entry(),
        ];
        let subrecords = subrecords.into_iter();
        let record = shared::records::ArchivedRecordData {
            subrecords: subrecords
                .map(|(tag, data)| shared::records::ArchivedSubRecord { tag, data })
                .collect(),
        };
        let data = rkyv::to_bytes::<rkyv::rancor::Error>(&record).unwrap();
        connection
            .execute(
                "INSERT INTO records VALUES (?1, 'QUST', ?2)",
                rusqlite::params![QUEST, data.as_slice()],
            )
            .unwrap();
        // Stage 10 is done, the stage is 99, and a function that nobody knows. The first number is
        // the one of the log entry in the whole record.
        for (entry, function, value) in [(2, 59, 1), (3, 58, 99), (4, 9999, 1)] {
            connection
                .execute_batch(&format!(
                    "INSERT INTO condition_lists VALUES ({QUEST}, 'QUST', {entry}, 'QSDT', {entry}, 1);
                     INSERT INTO record_conditions VALUES ({QUEST}, 'QUST', {entry}, 0, 0, 0, {value},
                        NULL, {function}, {QUEST}, {QUEST}, NULL, 10, NULL, NULL, 0, NULL, -1);"
                ))
                .unwrap();
        }
        drop(connection);
        let forms = SqliteForms::open(&dir.path().join("skyrim_world.db")).unwrap();
        let mut world = WorldState::default();
        let running = |stage| {
            let mut state = QuestState::default();
            state.start(&BTreeSet::from([stage]));
            state
        };
        let names = |world: &WorldState, stage| -> Vec<String> {
            let functions = forms.stage_functions(world, QUEST, stage).into_iter();
            functions.map(|function| function.function).collect()
        };
        world.quests.insert(QUEST, running(10));
        assert_eq!(names(&world, 10), ["Plain", "Done"]);
        let faults = forms.take_faults();
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert!(faults[0].contains("Never does not run"));
        // The running game answers as well: the weather, and who talked with the player.
        let database = rusqlite::Connection::open(dir.path().join("skyrim_world.db")).unwrap();
        let ask = |function: u16, more: &str| {
            let sql = format!(
                "UPDATE record_conditions SET function_index = {function}, {more} WHERE parent_index = 4"
            );
            assert_eq!(database.execute(&sql, []), Ok(1));
        };
        ask(149, "param1_raw = 119, param1_form_id = 119");
        let all = ["Plain", "Done", "Never"];
        assert_eq!(names(&world, 10), all[..2]);
        world.live.weather = Some(119);
        assert_eq!(names(&world, 10), all);
        ask(50, "run_on = 2, reference_id = 1280");
        assert_eq!(names(&world, 10), all[..2]);
        let mut memory = crate::dialogue_memory::DialogueMemory::default();
        memory.remember(1280, 0x302, None);
        memory.end_conversation(1280);
        world.live.memory = std::sync::Arc::new(memory);
        assert_eq!(names(&world, 10), all);
        forms.take_faults();
        world.quests.insert(QUEST, running(5));
        assert_eq!(names(&world, 10), ["Plain", "Never"]);
        world.live = LiveFacts::default();
        assert_eq!(names(&world, 10), ["Plain"]);
        assert_eq!(names(&world, 5), ["Early"]);
        // The stage is there, but not the log entry.
        assert_eq!(names(&world, 7), Vec::<String>::new());
        let faults = forms.take_faults();
        let missing = |fault: &String| fault.contains("has no log entry 0");
        assert!(faults.iter().any(missing), "{faults:?}");
        // A list with a lost condition holds back only its own entry.
        rusqlite::Connection::open(dir.path().join("skyrim_world.db"))
            .unwrap()
            .execute(
                "UPDATE condition_lists SET complete = 0 WHERE after_index = 2",
                [],
            )
            .unwrap();
        let forms = SqliteForms::open(&dir.path().join("skyrim_world.db")).unwrap();
        world.quests.insert(QUEST, running(10));
        let functions = forms.stage_functions(&world, QUEST, 10).into_iter();
        let functions: Vec<_> = functions.map(|function| function.function).collect();
        assert_eq!(functions, ["Plain"]);
        assert!(forms.quest_start(QUEST).is_none() && forms.quest_stages(QUEST).is_some());
        // A lost alias field says nothing about the stages. Without a stage field the entries are
        // counted wrong, so none of their functions runs.
        for (index, tag, count) in [(7, "ALFR", 1), (8, "QSDT", 0)] {
            let lost = format!(
                "INSERT INTO condition_lists VALUES ({QUEST}, 'QUST', {index}, '{tag}', NULL, 0)"
            );
            assert_eq!(database.execute(&lost, []), Ok(1));
            let forms = SqliteForms::open(&dir.path().join("skyrim_world.db")).unwrap();
            assert_eq!(forms.quest_stages(QUEST).is_some(), count == 1);
            assert_eq!(forms.stage_functions(&world, QUEST, 10).len(), count);
            assert_eq!(
                forms
                    .take_faults()
                    .iter()
                    .any(|fault| fault.contains("not known")),
                count == 0
            );
        }
        assert_eq!(
            database.execute(
                "DELETE FROM condition_lists WHERE after_index IS NULL AND after_tag IS NOT NULL",
                []
            ),
            Ok(2)
        );
        // A list that was lost with its place can belong to every entry without a list.
        let lost =
            format!("INSERT INTO condition_lists VALUES ({QUEST}, 'QUST', 9, NULL, NULL, 0)");
        assert_eq!(database.execute(&lost, []), Ok(1));
        let forms = SqliteForms::open(&dir.path().join("skyrim_world.db")).unwrap();
        for stage in [5, 10] {
            assert_eq!(forms.stage_functions(&world, QUEST, stage).len(), 0);
        }
        let faults = forms.take_faults();
        assert!(
            faults
                .iter()
                .any(|fault| fault.contains("lost condition fields; stage 5"))
        );
    }

    #[test]
    fn two_properties_bound_to_one_alias_share_one_object() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![alias_prop("Hero", QUEST, 7), alias_prop("Boss", QUEST, 7)],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let object = host.object(REFERENCE).unwrap();
        let hero: Table = object.get("::Hero_var").unwrap();
        let boss: Table = object.get("::Boss_var").unwrap();
        assert!(
            hero.equals(&boss).unwrap(),
            "Papyrus `==` on one alias is true"
        );
    }

    #[test]
    fn an_alias_typed_and_a_reference_alias_typed_property_share_one_object() {
        // Both attach orders: the shared object always ends with the subtype's class.
        for order in [["Anyone", "Hero"], ["Hero", "Anyone"]] {
            let dir = fixture_dir();
            let mut forms = base_forms();
            attach(
                &mut forms,
                REFERENCE,
                "aliasUser",
                order.map(|name| alias_prop(name, QUEST, 5)).to_vec(),
            );
            let mut host = host_with(dir.path(), forms, true);
            host.attach_reference(REFERENCE);
            let object = host.object(REFERENCE).unwrap();
            let anyone: Table = object.get("::Anyone_var").unwrap();
            let hero: Table = object.get("::Hero_var").unwrap();
            assert!(anyone.equals(&hero).unwrap(), "{order:?}");
            assert_eq!(hero.get::<String>("__name").unwrap(), "ReferenceAlias");
            host.world().aliases.insert((QUEST, 5), Some(MARKER));
            assert!(matches!(get_reference(&host, &hero), Value::Table(_)));
            assert_eq!(warnings(&host), Vec::<String>::new(), "{order:?}");
        }
    }

    #[test]
    fn one_alias_declared_as_two_unrelated_types_gives_the_second_property_none() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![alias_prop("Hero", QUEST, 6), alias_prop("Place", QUEST, 6)],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let object = host.object(REFERENCE).unwrap();
        assert!(object.get::<Option<Table>>("::Hero_var").unwrap().is_some());
        assert!(
            object
                .get::<Option<Table>>("::Place_var")
                .unwrap()
                .is_none()
        );
        let logged = warnings(&host);
        assert!(
            logged
                .iter()
                .any(|m| m.contains("Place") && m.contains("unrelated alias type")),
            "{logged:?}"
        );
    }

    #[test]
    fn an_alias_script_type_stays_none_instead_of_an_object_with_empty_variables() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![alias_prop("Scripted", QUEST, 2)],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let object = host.object(REFERENCE).unwrap();
        assert!(
            object
                .get::<Option<Table>>("::Scripted_var")
                .unwrap()
                .is_none()
        );
        let logged = warnings(&host);
        assert!(
            logged
                .iter()
                .any(|m| m.contains("Scripted") && m.contains("not attached yet")),
            "{logged:?}"
        );
    }

    #[test]
    fn a_replaced_alias_binding_does_not_fix_the_class_of_that_alias() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        forms.bases.insert(REFERENCE, 0x9000);
        attach(
            &mut forms,
            0x9000,
            "aliasUser",
            vec![alias_prop("Hero", QUEST, 5)],
        );
        // The reference moves `Hero` to alias 7, so alias 5 is free to be a location.
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![alias_prop("hero", QUEST, 7), alias_prop("Place", QUEST, 5)],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let object = host.object(REFERENCE).unwrap();
        let hero: Table = object.get("::Hero_var").unwrap();
        assert_eq!(hero.get::<i64>("__alias_id").unwrap(), 7);
        let place: Table = object.get("::Place_var").unwrap();
        assert_eq!(place.get::<String>("__name").unwrap(), "LocationAlias");
        assert_eq!(warnings(&host), Vec::<String>::new());
    }

    #[test]
    fn a_removed_or_unreadable_override_leaves_the_base_alias_binding() {
        for status in [REMOVED, PropertyStatus::Unreadable("damaged".into())] {
            let dir = fixture_dir();
            let mut forms = base_forms();
            forms.bases.insert(REFERENCE, 0x9000);
            attach(
                &mut forms,
                0x9000,
                "aliasUser",
                vec![alias_prop("Hero", QUEST, 5)],
            );
            attach(
                &mut forms,
                REFERENCE,
                "aliasUser",
                vec![ScriptProperty {
                    status,
                    ..alias_prop("Hero", QUEST, 7)
                }],
            );
            let mut host = host_with(dir.path(), forms, true);
            host.attach_reference(REFERENCE);
            let hero: Table = host.object(REFERENCE).unwrap().get("::Hero_var").unwrap();
            assert_eq!(hero.get::<i64>("__alias_id").unwrap(), 5);
        }
    }

    #[test]
    fn an_alias_class_with_its_own_instance_field_is_refused() {
        // `alias_object` changes an object's class by its metatable only. A class that sets a
        // field in `new` would leave that field out, so the host refuses it, in both orders.
        for (class_name, order) in [
            ("referencealias", ["Anyone", "Hero"]),
            ("referencealias", ["Hero", "Anyone"]),
            ("alias", ["Anyone", "Hero"]),
        ] {
            let dir = fixture_dir();
            let path = dir.path().join(format!("{class_name}.luau"));
            let source = std::fs::read_to_string(&path).unwrap().replace(
                "return self\nend",
                "self[\"::count_var\"] = 0\n    return self\nend",
            );
            std::fs::write(&path, source).unwrap();
            let mut forms = base_forms();
            attach(
                &mut forms,
                REFERENCE,
                "aliasUser",
                order.map(|name| alias_prop(name, QUEST, 5)).to_vec(),
            );
            let mut host = host_with(dir.path(), forms, true);
            host.attach_reference(REFERENCE);
            let logged = errors(&host);
            assert!(
                logged
                    .iter()
                    .any(|m| m.contains("sets the instance field ::count_var")),
                "{class_name} {order:?}: {logged:?}"
            );
        }
    }

    #[test]
    fn a_damaged_removed_property_is_logged_and_sets_nothing() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "defaultsDemo",
            vec![ScriptProperty {
                name: "level".into(),
                value: PropertyValue::None,
                status: PropertyStatus::Removed {
                    fault: Some("integer_value is NULL".into()),
                },
            }],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        assert_eq!(level_of(&host), 42);
        let logged = errors(&host);
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].contains("removed property level") && logged[0].contains("NULL"));
    }

    #[test]
    fn unreadable_script_rows_are_logged_and_the_readable_ones_still_attach() {
        let dir = fixture_dir();
        let connection = property_database(dir.path());
        connection
            .execute_batch(&format!(
                "CREATE TABLE records(form_id INTEGER PRIMARY KEY, record_type TEXT NOT NULL); \
                 CREATE TABLE \"references\"(id INTEGER PRIMARY KEY, base_form_id INTEGER, \
                 header_flags INTEGER); \
                 INSERT INTO scripts VALUES ({REFERENCE}, x'00ff', x'00'); \
                 INSERT INTO scripts VALUES ('not a form', 'S', x'00'); \
                 INSERT INTO scripts VALUES ({REFERENCE}, 'defaultsDemo', x'00');"
            ))
            .unwrap();
        drop(connection);
        let forms = SqliteForms::open(&dir.path().join("skyrim_world.db")).unwrap();
        let mut host = host_with_source(dir.path(), Rc::new(forms));
        let report = host.attach_reference(REFERENCE);
        assert!(
            report.attached.contains(&"defaultsDemo".to_string()),
            "{report:?}"
        );
        let logged = errors(&host);
        assert!(
            logged.iter().any(|m| m.contains("unreadable form_id")),
            "{logged:?}"
        );
        assert!(
            logged
                .iter()
                .any(|m| m.contains("a script name of 00001000 cannot be read")),
            "{logged:?}"
        );
    }

    #[test]
    fn a_rejected_reference_value_keeps_the_base_value() {
        let dir = fixture_dir();
        // A setter that refuses values above 6 before it stores them.
        std::fs::write(
            dir.path().join("picky.luau"),
            class(
                "picky",
                "ObjectReference",
                "",
                "Script[\"get_level\"] = function(self) return self[\"::level_var\"] end\n\
                 Script[\"set_level\"] = function(self, value) \
                 if value > 6 then error(\"level too high\") end \
                 self[\"::level_var\"] = value end\n",
            ),
        )
        .unwrap();
        let mut forms = base_forms();
        forms.bases.insert(REFERENCE, 0x9000);
        attach(
            &mut forms,
            0x9000,
            "picky",
            vec![ScriptProperty::edited("level", PropertyValue::Int(5))],
        );
        attach(
            &mut forms,
            REFERENCE,
            "picky",
            vec![ScriptProperty::edited("Level", PropertyValue::Int(7))],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        assert_eq!(level_of(&host), 5, "the base value stays");
        let logged = errors(&host);
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].contains("level too high"), "{logged:?}");
    }

    #[test]
    fn a_reference_value_that_cannot_be_built_keeps_the_base_value() {
        let dir = fixture_dir();
        let path = dir.path().join("referencealias.luau");
        let source = std::fs::read_to_string(&path).unwrap().replace(
            "return self\nend",
            "self[\"::count_var\"] = 0\n    return self\nend",
        );
        std::fs::write(&path, source).unwrap();
        let mut forms = base_forms();
        forms.bases.insert(REFERENCE, 0x9000);
        // The base names a plain form. The reference's alias row fails, because the host
        // refuses an alias class with an instance field.
        attach(
            &mut forms,
            0x9000,
            "aliasUser",
            vec![alias_prop("Hero", MARKER, u16::MAX)],
        );
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![alias_prop("Hero", QUEST, 5)],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let hero: Table = host.object(REFERENCE).unwrap().get("::Hero_var").unwrap();
        assert_eq!(hero.get::<u32>("__form_id").unwrap(), MARKER);
        let logged = errors(&host);
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].contains("could not be built"), "{logged:?}");
    }

    #[test]
    fn damaged_rows_are_logged_even_when_the_script_cannot_attach() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        forms.bases.insert(REFERENCE, 0x9000);
        forms.bases.insert(REFERENCE + 1, 0x9000);
        // No converted script has this name.
        attach(
            &mut forms,
            0x9000,
            "noSuchScript",
            vec![ScriptProperty::unreadable("level", "integer_value is NULL")],
        );
        let mut host = host_with(dir.path(), forms, true);
        let report = host.attach_reference(REFERENCE);
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        host.attach_reference(REFERENCE + 1);
        let faults: Vec<String> = errors(&host)
            .into_iter()
            .filter(|line| line.contains("is unreadable"))
            .collect();
        assert_eq!(faults.len(), 1, "one base record logs once: {faults:?}");
        assert!(
            faults[0].contains("00009000") && faults[0].contains("integer_value is NULL"),
            "{faults:?}"
        );
    }

    #[test]
    fn a_frozen_alias_object_is_reported_instead_of_a_panic() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![alias_prop("Anyone", QUEST, 5)],
        );
        attach(
            &mut forms,
            REFERENCE + 1,
            "aliasUser",
            vec![alias_prop("Hero", QUEST, 5)],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let anyone: Table = host.object(REFERENCE).unwrap().get("::Anyone_var").unwrap();
        // Script code in the sandbox can freeze a table it holds.
        host.lua()
            .load("local held = ... table.freeze(held)")
            .call::<()>(anyone.clone())
            .unwrap();
        assert!(anyone.is_readonly());
        // `Hero` asks for the subtype's class on the frozen object.
        host.attach_reference(REFERENCE + 1);
        let hero: Option<Table> = host
            .object(REFERENCE + 1)
            .unwrap()
            .get("::Hero_var")
            .unwrap();
        assert!(hero.is_none());
        let logged = errors(&host);
        assert!(
            logged.iter().any(|line| line.contains("read-only")),
            "{logged:?}"
        );
    }

    #[test]
    fn an_array_of_alias_bound_objects_holds_one_alias_object_per_element() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![ScriptProperty::edited(
                "Guards",
                PropertyValue::Array(vec![
                    PropertyValue::Object {
                        form_id: QUEST,
                        alias: Some(1),
                    },
                    PropertyValue::Object {
                        form_id: QUEST,
                        alias: Some(2),
                    },
                ]),
            )],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let guards: Table = host.object(REFERENCE).unwrap().get("::Guards_var").unwrap();
        assert_eq!(guards.raw_len(), 2);
        let first: Table = guards.get(1).unwrap();
        let second: Table = guards.get(2).unwrap();
        assert_eq!(first.get::<i64>("__alias_id").unwrap(), 1);
        assert_eq!(second.get::<i64>("__alias_id").unwrap(), 2);
        host.world().aliases.insert((QUEST, 2), Some(MARKER));
        assert!(matches!(get_reference(&host, &first), Value::Nil));
        assert!(matches!(get_reference(&host, &second), Value::Table(_)));
        assert_eq!(warnings(&host), Vec::<String>::new());
    }

    #[test]
    fn an_unbound_alias_slot_keeps_its_index_and_reads_as_none() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![ScriptProperty::edited(
                "Guards",
                PropertyValue::Array(vec![
                    PropertyValue::Object {
                        form_id: QUEST,
                        alias: Some(1),
                    },
                    PropertyValue::Object {
                        form_id: MARKER,
                        alias: Some(2),
                    },
                ]),
            )],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let guards: Table = host.object(REFERENCE).unwrap().get("::Guards_var").unwrap();
        host.lua()
            .load(
                r#"
                local rt, guards = ...
                assert(rt:array_length(guards) == 2)
                assert(rt:array_get(guards, 0).__alias_id == 1)
                assert(rt:array_get(guards, 1) == nil)
                assert(rt:array_find(guards, nil) == 1)
                "#,
            )
            .call::<()>((host.runtime.clone(), guards))
            .unwrap();
    }

    #[test]
    fn object_arrays_preserve_the_vanilla_vmad_lengths() {
        let dir = fixture_dir();
        let host = host_with(dir.path(), base_forms(), true);
        // The registered pack has five None slots in RefArray and thirteen in EnableList.
        // A single fixture reference stands in for the non-None objects.
        let ref_array = PropertyValue::Array(vec![PropertyValue::None; 5]);
        let enable_list = PropertyValue::Array(
            (0..224)
                .map(|index| {
                    if [21, 23, 25, 136, 138, 140, 142, 144, 146, 148, 150, 152, 154]
                        .contains(&index)
                    {
                        PropertyValue::Object {
                            form_id: 0,
                            alias: Some(VMAD_NO_ALIAS),
                        }
                    } else {
                        PropertyValue::Object {
                            form_id: MARKER,
                            alias: Some(VMAD_NO_ALIAS),
                        }
                    }
                })
                .collect(),
        );
        let ref_array = host
            .property_value(
                &ref_array,
                "DLC1ReferenceAliasArrayScript",
                "RefArray",
                None,
            )
            .unwrap();
        let enable_list = host
            .property_value(&enable_list, "BYOHHouseScript", "EnableList", None)
            .unwrap();
        host.lua()
            .load(
                r#"
                local rt, refs, enable = ...
                assert(rt:array_length(refs) == 5)
                assert(rt:array_find(refs, nil) == 0)
                assert(rt:array_rfind(refs, nil) == 4)
                assert(rt:array_length(enable) == 224)
                assert(rt:array_find(enable, nil) == 21)
                assert(rt:array_rfind(enable, nil) == 154)
                assert(rt:array_get(enable, 223) ~= nil)
                "#,
            )
            .call::<()>((host.runtime.clone(), ref_array, enable_list))
            .unwrap();
    }

    #[test]
    fn vmad_arrays_preserve_length_with_none_at_start_middle_end_and_all_none() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        let obj_none = || PropertyValue::Object {
            form_id: 0,
            alias: Some(VMAD_NO_ALIAS),
        };
        let obj_valid = || PropertyValue::Object {
            form_id: MARKER,
            alias: Some(VMAD_NO_ALIAS),
        };
        let alias_unbound = PropertyValue::Object {
            form_id: MARKER,
            alias: Some(1),
        };
        let alias_valid = PropertyValue::Object {
            form_id: QUEST,
            alias: Some(1),
        };
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![ScriptProperty::edited(
                "Guards",
                PropertyValue::Array(vec![alias_unbound, alias_valid]),
            )],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let guards: Table = host.object(REFERENCE).unwrap().get("::Guards_var").unwrap();

        let at_start = host
            .property_value(
                &PropertyValue::Array(vec![obj_none(), obj_valid(), obj_valid()]),
                "Test",
                "AtStart",
                None,
            )
            .unwrap();
        let in_middle = host
            .property_value(
                &PropertyValue::Array(vec![obj_valid(), obj_none(), obj_valid()]),
                "Test",
                "InMiddle",
                None,
            )
            .unwrap();
        let at_end = host
            .property_value(
                &PropertyValue::Array(vec![obj_valid(), obj_valid(), obj_none()]),
                "Test",
                "AtEnd",
                None,
            )
            .unwrap();
        let all_none = host
            .property_value(
                &PropertyValue::Array(vec![obj_none(), obj_none(), obj_none()]),
                "Test",
                "AllNone",
                None,
            )
            .unwrap();
        let empty = host
            .property_value(&PropertyValue::Array(vec![]), "Test", "Empty", None)
            .unwrap();

        host.lua()
            .load(
                r#"
                local rt, guards, at_start, in_middle, at_end, all_none, empty = ...
                assert(rt:array_length(guards) == 2)
                assert(rt:array_get(guards, 0) == nil)
                assert(rt:array_get(guards, 1).__alias_id == 1)
                assert(rt:array_find(guards, nil) == 0)
                assert(rt:array_rfind(guards, nil) == 0)

                assert(rt:array_length(at_start) == 3)
                assert(rt:array_get(at_start, 0) == nil and rt:array_get(at_start, 2) ~= nil)
                assert(rt:array_find(at_start, nil) == 0 and rt:array_rfind(at_start, nil) == 0)
                local marker = rt:array_get(at_start, 1)
                assert(rt:array_find(at_start, marker) == 1)
                assert(rt:array_rfind(at_start, marker) == 2)

                assert(rt:array_length(in_middle) == 3)
                assert(rt:array_get(in_middle, 1) == nil and rt:array_get(in_middle, 2) ~= nil)
                assert(rt:array_find(in_middle, nil) == 1 and rt:array_rfind(in_middle, nil) == 1)
                assert(rt:array_find(in_middle, marker, 1) == 2)
                assert(rt:array_rfind(in_middle, marker, 1) == 0)

                assert(rt:array_length(at_end) == 3)
                assert(rt:array_get(at_end, 2) == nil and rt:array_get(at_end, 0) ~= nil)
                assert(rt:array_find(at_end, nil) == 2 and rt:array_rfind(at_end, nil) == 2)

                assert(rt:array_length(all_none) == 3)
                assert(rt:array_find(all_none, nil) == 0 and rt:array_rfind(all_none, nil) == 2)
                assert(rt:array_find(all_none, marker) == -1 and rt:array_rfind(all_none, marker) == -1)

                assert(rt:array_length(empty) == 0)
                assert(rt:array_find(empty, nil) == -1 and rt:array_rfind(empty, nil) == -1)
                "#,
            )
            .call::<()>((
                host.runtime.clone(),
                guards,
                at_start,
                in_middle,
                at_end,
                all_none,
                empty,
            ))
            .unwrap();
    }

    #[test]
    fn an_unbound_object_property_still_resolves_to_the_form_not_an_alias() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![alias_prop("Plain", MARKER, u16::MAX)],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let plain: Table = host.object(REFERENCE).unwrap().get("::Plain_var").unwrap();
        assert_eq!(plain.get::<u32>("__form_id").unwrap(), MARKER);
        assert!(plain.get::<Option<i64>>("__alias_id").unwrap().is_none());
    }

    #[test]
    fn an_alias_binding_without_a_retail_backed_type_stays_none_and_says_why() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            // `Plain` is declared ObjectReference. `Untyped` has no backing variable type.
            vec![
                alias_prop("Plain", QUEST, 4),
                alias_prop("Untyped", QUEST, 4),
            ],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let object = host.object(REFERENCE).unwrap();
        assert!(
            object
                .get::<Option<Table>>("::Plain_var")
                .unwrap()
                .is_none()
        );
        assert!(
            object
                .get::<Option<Table>>("::Untyped_var")
                .unwrap()
                .is_none()
        );
        let logged = warnings(&host);
        assert!(
            logged
                .iter()
                .any(|m| m.contains("Plain") && m.contains("not an alias type")),
            "{logged:?}"
        );
        assert!(
            logged
                .iter()
                .any(|m| m.contains("Untyped") && m.contains("declares no type")),
            "{logged:?}"
        );
    }

    #[test]
    fn an_alias_on_a_form_that_is_not_a_quest_stays_none() {
        let dir = fixture_dir();
        let mut forms = base_forms();
        attach(
            &mut forms,
            REFERENCE,
            "aliasUser",
            vec![alias_prop("Hero", MARKER, 1)],
        );
        let mut host = host_with(dir.path(), forms, true);
        host.attach_reference(REFERENCE);
        let object = host.object(REFERENCE).unwrap();
        assert!(object.get::<Option<Table>>("::Hero_var").unwrap().is_none());
        assert!(warnings(&host).iter().any(|m| m.contains("not a quest")));
    }
}
