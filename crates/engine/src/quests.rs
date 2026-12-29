//! What a quest record says about the start of its quest: whether it starts with a new game, which
//! stages run then and what fills its aliases.
//!
//! The script host and the condition functions share this. It covers the simple cases and leaves the
//! others unknown. See `docs/specs/engine/quests.md` for the rules and their sources.

use std::collections::{BTreeMap, BTreeSet};

use shared::records::ArchivedSubRecord;

use crate::papyrus_host::QuestState;

/// `QUST/DNAM` flag of a quest that starts with a new game.
const START_GAME_ENABLED: u16 = 0x1;
/// `INDX` flag of a stage that runs each time the quest starts.
const START_UP_STAGE: u8 = 0x2;
/// The stage runs when the quest stops.
const SHUT_DOWN_STAGE: u8 = 0x4;
/// The stages of the quest can run more than once.
const REPEATED_STAGES: u16 = 0x8;
/// `QSDT` flags of a stage item that completes or fails the quest. A failed quest counts as
/// completed as well (Creation Kit wiki, GetQuestCompleted, revision 24120).
const ENDS_QUEST: u8 = 0x1 | 0x2;

/// The subrecords that say how an alias is filled. `CTDA` holds the match conditions.
const FILL_TAGS: [[u8; 4]; 10] = [
    *b"ALFR", *b"ALUA", *b"ALFL", *b"ALFA", *b"ALEQ", *b"ALCO", *b"ALNA", *b"ALFE", *b"KNAM",
    *b"CTDA",
];

/// The `FNAM` flags of an alias.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AliasFlags(pub u16);

impl AliasFlags {
    const OPTIONAL: u16 = 0x2;
    const ALLOW_REUSE: u16 = 0x8;
    const ALLOW_DEAD: u16 = 0x10;
    const ESSENTIAL: u16 = 0x40;
    const ALLOW_DISABLED: u16 = 0x80;
    const PROTECTED: u16 = 0x400;
    const ALLOW_RESERVED: u16 = 0x200;

    fn has(self, flag: u16) -> bool {
        self.0 & flag != 0
    }

    pub fn allows_dead(self) -> bool {
        self.has(Self::ALLOW_DEAD)
    }

    pub fn allows_disabled(self) -> bool {
        self.has(Self::ALLOW_DISABLED)
    }
}

/// The record that an alias names for its fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Candidate {
    /// A reference.
    Reference(u32),
    /// The actor record of a unique actor. Its placed reference fills the alias.
    UniqueActor(u32),
    /// The reference of this type in a location.
    InLocation { location: u32, kind: u32 },
    /// Like [`Candidate::InLocation`], but with several references that can all fill the alias. The
    /// answer is their number.
    SeveralInLocation { location: u32, kind: u32 },
    /// A new object of this record.
    NewObject(u32),
}

/// What an alias holds after the quest started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fill {
    Empty,
    Reference(u32),
    Location(u32),
    /// A reference that the quest created.
    Created,
    /// One of several references. The engine cannot tell which one.
    OneOfSeveral,
    /// The engine cannot tell.
    Unknown,
}

/// Who gets what an alias gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    Reference(u32),
    /// A placed reference of this actor record.
    Actor(u32),
    /// A reference that passes the match conditions of the alias.
    Matching,
    /// The engine cannot tell.
    Anyone,
}

/// What an alias gives to the reference in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Gift {
    Faction(u32),
    Keyword(u32),
    Item(u32),
    Spell(u32),
    /// The actor cannot be killed.
    Essential,
    /// The actor gains protection while holding this alias.
    Protected,
}

/// The start of one quest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuestStart {
    with_game: bool,
    /// Whether every alias that the quest needs is known to be filled.
    unmet: Vec<Option<u16>>,
    stages: BTreeSet<i64>,
    /// The stages that run when the quest stops.
    last_stages: BTreeSet<i64>,
    /// The log entries of every stage, numbered through the whole record.
    entries: BTreeMap<i64, Vec<u32>>,
    repeats: bool,
    objectives: BTreeSet<i64>,
    /// The aliases that may stay empty.
    optional: BTreeSet<u16>,
    aliases: BTreeMap<u16, Fill>,
    /// Aliases whose fill accepts disabled references (named `ALFR` or `ALLOW_DISABLED`).
    allows_disabled: BTreeSet<u16>,
    /// The aliases for a location.
    location_aliases: BTreeSet<u16>,
    /// Stages with an item that completes the quest, and whether that item has conditions.
    ending: Vec<(i64, bool)>,
    gifts: Vec<(u16, Gift, Holder)>,
    /// Who can be in each alias, if the quest runs. `None` for no placed reference.
    holders: BTreeMap<u16, Option<Holder>>,
}

/// An alias while its subrecords are read.
struct Alias {
    id: Option<u16>,
    is_location: bool,
    flags: AliasFlags,
    /// Tag and number of each fill subrecord. A tag that names no record keeps no number.
    fills: Vec<([u8; 4], Option<u32>)>,
    /// The location reference type of `ALFA`.
    kind: Option<u32>,
    /// The alias where `ALCO` creates its object.
    create_at: Option<u16>,
    forces: Option<u16>,
    gifts: Vec<Gift>,
}

impl Alias {
    /// Who can be in the alias when its fill is not certain. `None` for a reference that the quest
    /// creates, because no placed reference is in the alias then.
    fn possible_holder(&self) -> Option<Holder> {
        let fills = self.fills.iter().map(|(tag, record)| (tag, record));
        let mut fills = fills.filter(|(tag, _)| *tag != b"CTDA");
        match (fills.next(), fills.next()) {
            (Some((b"ALFR", Some(reference))), None) => Some(Holder::Reference(*reference)),
            (Some((b"ALUA", Some(actor))), None) => Some(Holder::Actor(*actor)),
            (Some((b"ALCO", _)), None) => None,
            (None, None) if !self.fills.is_empty() => Some(Holder::Matching),
            _ => Some(Holder::Anyone),
        }
    }
}

/// The number in a subrecord of four bytes.
fn number(data: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(data.try_into().ok()?)) // silent-ok: a number of another size cannot be read, and the alias or stage stays unknown.
}

fn alias_id(data: &[u8]) -> Option<u16> {
    u16::try_from(number(data)?).ok() // silent-ok: no alias has such a number.
}

/// The subrecord in front of the match conditions of an alias, and how many of the same tag come
/// before it. `None` for an alias without match conditions.
pub fn matches_follow(fields: &[ArchivedSubRecord], alias: u16) -> Option<(String, u32)> {
    let mut seen = BTreeMap::<[u8; 4], u32>::new();
    let mut before = None;
    let mut is_inside = false;
    for field in fields {
        match &field.tag {
            b"ALST" | b"ALLS" => is_inside = alias_id(&field.data) == Some(alias),
            b"ALED" => is_inside = false,
            b"CTDA" if is_inside => return before,
            _ => {}
        }
        let count = seen.entry(field.tag).or_default();
        before = Some((String::from_utf8_lossy(&field.tag).into_owned(), *count));
        *count += 1;
    }
    None
}

impl QuestStart {
    /// Read the record. `find` gives the reference for a candidate, or `None` when it is not certain
    /// that the candidate can fill the alias. `None` for a record without quest data.
    pub fn read(
        fields: &[ArchivedSubRecord],
        find: impl Fn(Candidate, AliasFlags) -> Option<u32>,
    ) -> Option<Self> {
        let general = fields.iter().find(|field| field.tag == *b"DNAM")?;
        let &[low, high, ..] = general.data.as_slice() else {
            return None;
        };
        // Only the Story Manager starts a quest with an event (Creation Kit wiki, Quest Data Tab,
        // revision 14621). No event is 0.
        let has_event = fields
            .iter()
            .any(|field| field.tag == *b"ENAM" && field.data.iter().any(|byte| *byte != 0));
        let mut start = Self {
            with_game: !has_event && u16::from_le_bytes([low, high]) & START_GAME_ENABLED != 0,
            repeats: u16::from_le_bytes([low, high]) & REPEATED_STAGES != 0,
            ..Self::default()
        };
        let mut stage = None;
        let mut entry = 0;
        let mut in_ending = false;
        let mut alias: Option<Alias> = None;
        let mut aliases = Vec::new();
        for field in fields {
            let data = field.data.as_slice();
            if let Some(open) = &mut alias {
                match &field.tag {
                    b"ALED" => {
                        if let Some(alias) = alias.take() {
                            start.fill(&alias, &find);
                            aliases.push(alias);
                        }
                    }
                    b"FNAM" => {
                        if let &[low, high, ..] = data {
                            open.flags = AliasFlags(u16::from_le_bytes([low, high]));
                        }
                    }
                    // No alias is -1.
                    b"ALFI" => open.forces = alias_id(data),
                    b"ALRT" => open.kind = number(data),
                    // The upper half says whether the object goes into the inventory.
                    b"ALCA" => {
                        open.create_at = data.first_chunk().map(|id| u16::from_le_bytes(*id))
                    }
                    b"ALSP" => open.gifts.extend(number(data).map(Gift::Spell)),
                    b"ALFC" => open.gifts.extend(number(data).map(Gift::Faction)),
                    b"KWDA" => {
                        let (keywords, _) = data.as_chunks::<4>();
                        let ids = keywords.iter().map(|id| u32::from_le_bytes(*id));
                        open.gifts.extend(ids.map(Gift::Keyword));
                    }
                    // The item and its count.
                    b"CNTO" => {
                        let item = data.first_chunk::<4>().map(|id| u32::from_le_bytes(*id));
                        open.gifts.extend(item.map(Gift::Item));
                    }
                    tag if FILL_TAGS.contains(tag) => open.fills.push((*tag, number(data))),
                    _ => {}
                }
                continue;
            }
            match &field.tag {
                b"INDX" => {
                    in_ending = false;
                    stage = None;
                    if let &[low, high, flags, ..] = data {
                        let index = i64::from(u16::from_le_bytes([low, high]));
                        stage = Some(index);
                        start.entries.entry(index).or_default();
                        if flags & SHUT_DOWN_STAGE != 0 {
                            start.last_stages.insert(index);
                        }
                        if flags & START_UP_STAGE != 0 {
                            start.stages.insert(index);
                        }
                    }
                }
                b"QSDT" => {
                    if let Some(entries) = stage.and_then(|stage| start.entries.get_mut(&stage)) {
                        entries.push(entry);
                    }
                    entry += 1;
                    in_ending = data.first().is_some_and(|flags| flags & ENDS_QUEST != 0);
                    if let Some(stage) = stage.filter(|_| in_ending) {
                        start.ending.push((stage, false));
                    }
                }
                b"CTDA" if in_ending => {
                    if let Some((_, conditional)) = start.ending.last_mut() {
                        *conditional = true;
                    }
                }
                // The objectives follow the stages.
                b"QOBJ" => {
                    in_ending = false;
                    // silent-ok: a damaged objective has no number to complete it by.
                    if let Some(number) = field.data.first_chunk::<2>() {
                        let number = i64::from(u16::from_le_bytes(*number));
                        start.objectives.insert(number);
                    }
                }
                tag @ (b"ALST" | b"ALLS") => {
                    in_ending = false;
                    alias = Some(Alias {
                        id: alias_id(data),
                        is_location: tag == b"ALLS",
                        flags: AliasFlags::default(),
                        fills: Vec::new(),
                        kind: None,
                        create_at: None,
                        forces: None,
                        gifts: Vec::new(),
                    });
                }
                _ => {}
            }
        }
        // An alias can be filled by a later one, so the needs are checked at the end.
        start.check_needs(fields);
        start.collect_gifts(&aliases);
        Some(start)
    }

    /// Fill one alias. The game fills them in the order of the record.
    fn fill(&mut self, alias: &Alias, find: &impl Fn(Candidate, AliasFlags) -> Option<u32>) {
        let Some(id) = alias.id else {
            return;
        };
        if alias.is_location {
            self.location_aliases.insert(id);
        }
        let fill = match alias.fills.as_slice() {
            // Nothing fills it, unless an earlier alias was forced into it.
            [] => self.aliases.get(&id).copied().unwrap_or(Fill::Empty), // silent-ok: an alias that nothing filled is empty.
            _ if self.aliases.contains_key(&id) => Fill::Unknown,
            // This is the number of an alias, and 0 is one.
            [(tag, Some(source))] if tag == b"ALFA" && !alias.is_location => {
                self.in_location(*source, alias, find)
            }
            [(tag, Some(record))] if *record != 0 => match (tag, alias.is_location) {
                (b"ALFL", true) => Fill::Location(*record),
                (b"ALFR", false) => self.reference(Candidate::Reference(*record), alias, find),
                (b"ALUA", false) => self.reference(Candidate::UniqueActor(*record), alias, find),
                (b"ALCO", false) => self.created(*record, alias, find),
                _ => Fill::Unknown,
            },
            _ => Fill::Unknown,
        };
        let named_ref = matches!(
            alias.fills.as_slice(),
            [(tag, Some(record))] if tag == b"ALFR" && !alias.is_location && *record != 0
        );
        // An alias without a fill of its own keeps what was forced into it, as it was allowed there.
        let kept = alias.fills.is_empty() && self.allows_disabled.contains(&id);
        let allows_disabled = named_ref || kept || alias.flags.allows_disabled();
        self.put(id, fill, allows_disabled);
        if let Some(target) = alias.forces
            && fill != Fill::Empty
        {
            self.put(target, fill, allows_disabled);
        }
    }

    /// Put something into an alias. It replaces an earlier fill together with what that one allowed.
    fn put(&mut self, alias: u16, fill: Fill, allows_disabled: bool) {
        self.aliases.insert(alias, fill);
        if allows_disabled && matches!(fill, Fill::Reference(_)) {
            self.allows_disabled.insert(alias);
        } else {
            self.allows_disabled.remove(&alias);
        }
    }

    /// A new object. It needs the reference in the other alias as its place.
    fn created(
        &self,
        object: u32,
        alias: &Alias,
        find: &impl Fn(Candidate, AliasFlags) -> Option<u32>,
    ) -> Fill {
        let place = alias.create_at.and_then(|place| self.aliases.get(&place));
        let is_placed = matches!(
            place,
            Some(Fill::Reference(_) | Fill::Created | Fill::OneOfSeveral)
        );
        if is_placed && find(Candidate::NewObject(object), alias.flags).is_some() {
            Fill::Created
        } else {
            Fill::Unknown
        }
    }

    /// The reference of a type in the location of an earlier alias.
    fn in_location(
        &self,
        source: u32,
        alias: &Alias,
        find: &impl Fn(Candidate, AliasFlags) -> Option<u32>,
    ) -> Fill {
        let source = u16::try_from(source).ok(); // silent-ok: no alias has such a number, and the fill stays unknown.
        let location = source.and_then(|source| self.aliases.get(&source));
        match (location, alias.kind) {
            (Some(Fill::Location(location)), Some(kind)) => {
                let location = *location;
                match self.reference(Candidate::InLocation { location, kind }, alias, find) {
                    Fill::Unknown => {
                        let several = Candidate::SeveralInLocation { location, kind };
                        self.one_of_several(several, alias, find)
                    }
                    fill => fill,
                }
            }
            _ => Fill::Unknown,
        }
    }

    /// Whether one of several references is left for an alias, whatever the earlier ones took.
    fn one_of_several(
        &self,
        candidate: Candidate,
        alias: &Alias,
        find: &impl Fn(Candidate, AliasFlags) -> Option<u32>,
    ) -> Fill {
        let is_free = self.with_game || alias.flags.has(AliasFlags::ALLOW_RESERVED);
        // silent-ok: a count outside the range is no answer.
        match find(candidate, alias.flags).and_then(|count| usize::try_from(count).ok()) {
            Some(count) if is_free && count > self.aliases.len() => Fill::OneOfSeveral,
            _ => Fill::Unknown,
        }
    }

    fn reference(
        &self,
        candidate: Candidate,
        alias: &Alias,
        find: &impl Fn(Candidate, AliasFlags) -> Option<u32>,
    ) -> Fill {
        // Another quest can have reserved the reference. The quests of a new game ignore that.
        if !self.with_game && !alias.flags.has(AliasFlags::ALLOW_RESERVED) {
            return Fill::Unknown;
        }
        let Some(reference) = find(candidate, alias.flags) else {
            return Fill::Unknown;
        };
        let fill = Fill::Reference(reference);
        // The wiki names the unique actor as a fill that may use a reference twice.
        let may_repeat = matches!(candidate, Candidate::UniqueActor(_))
            || alias.flags.has(AliasFlags::ALLOW_REUSE);
        if !may_repeat
            && self
                .aliases
                .values()
                .any(|other| *other == fill || matches!(other, Fill::OneOfSeveral | Fill::Unknown))
        {
            return Fill::Unknown;
        }
        fill
    }

    /// Creation Kit wiki, Quest Alias Tab (revision 26283): the reference in an alias counts as a
    /// member of its factions, has its keywords and gets its items.
    fn collect_gifts(&mut self, aliases: &[Alias]) {
        for alias in aliases {
            let Some(id) = alias.id else { continue };
            let forced = aliases.iter().any(|other| other.forces == Some(id));
            let holder = match self.aliases.get(&id) {
                Some(Fill::Reference(reference)) => Some(Holder::Reference(*reference)),
                Some(Fill::Unknown | Fill::OneOfSeveral) | None if forced => Some(Holder::Anyone),
                Some(Fill::Unknown | Fill::OneOfSeveral) | None => alias.possible_holder(),
                Some(Fill::Empty | Fill::Location(_) | Fill::Created) => None,
            };
            self.holders.insert(id, holder);
            if let Some(holder) = holder {
                let gifts = alias.gifts.iter().map(|gift| (id, *gift, holder));
                self.gifts.extend(gifts);
                if alias.flags.has(AliasFlags::PROTECTED) {
                    self.gifts.push((id, Gift::Protected, holder));
                }
                if alias.flags.has(AliasFlags::ESSENTIAL) {
                    self.gifts.push((id, Gift::Essential, holder));
                }
            }
            // The quest can create the object in the inventory of another alias.
            let created = alias.fills.iter().filter(|(tag, _)| tag == b"ALCO");
            for object in created.filter_map(|(_, object)| *object) {
                self.gifts.push((id, Gift::Item(object), Holder::Anyone));
            }
        }
    }

    /// Who can be in an alias, whether the quest runs or not. The outer `None` when the quest has no
    /// such alias, the inner one when no placed reference can be in it.
    pub fn holder(&self, alias: u16) -> Option<Option<Holder>> {
        self.holders.get(&alias).copied()
    }

    /// What the aliases give, with the alias and who may get it.
    pub fn gifts(&self) -> &[(u16, Gift, Holder)] {
        &self.gifts
    }

    /// A quest does not start when an alias that is not optional stays empty.
    fn check_needs(&mut self, fields: &[ArchivedSubRecord]) {
        // The open alias, and whether it is optional. One without flags is not.
        let mut open = None;
        for field in fields {
            match &field.tag {
                b"ALST" | b"ALLS" => {
                    self.check_need(open.replace((alias_id(&field.data), false)));
                }
                b"FNAM" => {
                    // `FNAM` of an objective comes before the aliases.
                    if let Some((_, optional)) = &mut open {
                        *optional = field.data.first().is_some_and(|flags| {
                            AliasFlags(u16::from(*flags)).has(AliasFlags::OPTIONAL)
                        });
                    }
                }
                b"ALED" => self.check_need(open.take()),
                _ => {}
            }
        }
        self.check_need(open);
    }

    fn check_need(&mut self, alias: Option<(Option<u16>, bool)>) {
        let Some((id, optional)) = alias else { return };
        let fill = id.and_then(|id| self.aliases.get(&id));
        let filled = !matches!(fill, None | Some(Fill::Empty | Fill::Unknown));
        if optional {
            self.optional.extend(id);
        }
        // One without a number is missing even when it is optional.
        if id.is_none() || !(optional || filled) {
            self.unmet.push(id);
        }
    }

    /// The aliases that must be filled but may be empty. `None` for one without a number.
    pub fn unmet(&self) -> &[Option<u16>] {
        &self.unmet
    }

    /// Whether the quest starts with a new game.
    pub fn starts_with_game(&self) -> bool {
        self.with_game
    }

    /// The state in a new game before any script ran. `None` when the engine cannot tell whether the
    /// quest starts.
    pub fn new_game(&self) -> Option<QuestState> {
        if !self.with_game {
            return Some(QuestState::default());
        }
        self.unmet.is_empty().then(|| {
            let mut state = QuestState::default();
            self.begin(&mut state);
            state
        })
    }

    /// Start the quest: run the start-up stages.
    pub fn begin(&self, state: &mut QuestState) {
        state.start(&self.stages);
    }

    /// What an alias holds after the start. `None` when the quest has no such alias.
    pub fn alias(&self, alias: u16) -> Option<Fill> {
        self.aliases.get(&alias).copied()
    }

    /// Whether an alias may stay empty.
    pub fn is_optional(&self, alias: u16) -> bool {
        self.optional.contains(&alias)
    }

    /// The numbers of the objectives.
    pub fn objectives(&self) -> &BTreeSet<i64> {
        &self.objectives
    }

    /// The aliases with a known location.
    pub fn filled_locations(&self) -> impl Iterator<Item = (u16, u32)> {
        self.aliases.iter().filter_map(|(alias, fill)| match fill {
            Fill::Location(location) => Some((*alias, *location)),
            _ => None,
        })
    }

    /// The aliases that are known to stay empty, and whether each one is for a location.
    pub fn empty_aliases(&self) -> impl Iterator<Item = (u16, bool)> + '_ {
        self.aliases
            .iter()
            .filter(|(_, fill)| **fill == Fill::Empty)
            .map(|(alias, _)| (*alias, self.location_aliases.contains(alias)))
    }

    /// The aliases with a known reference, and whether each alias accepts a disabled reference.
    pub fn filled_references(&self) -> impl Iterator<Item = (u16, u32, bool)> + '_ {
        self.aliases.iter().filter_map(|(alias, fill)| match fill {
            Fill::Reference(reference) => {
                Some((*alias, *reference, self.allows_disabled.contains(alias)))
            }
            _ => None,
        })
    }

    /// Whether the stages that were set complete the quest. `None` when an item with conditions
    /// decides it.
    pub fn completed_by(&self, stages: &BTreeSet<i64>) -> Option<bool> {
        let mut answer = Some(false);
        for (_, conditional) in self
            .ending
            .iter()
            .filter(|(stage, _)| stages.contains(stage))
        {
            if !conditional {
                return Some(true);
            }
            answer = None;
        }
        answer
    }

    /// The log entries of a stage, as numbers in the whole record. `None` when the quest has no such
    /// stage.
    pub fn entries(&self, stage: i64) -> Option<&[u32]> {
        self.entries.get(&stage).map(Vec::as_slice)
    }

    /// Whether a stage runs again when it is set again.
    pub fn repeats_stages(&self) -> bool {
        self.repeats
    }

    /// The stages that run when the quest stops.
    pub fn shut_down_stages(&self) -> &BTreeSet<i64> {
        &self.last_stages
    }

    /// The stages that run when the quest starts.
    pub fn start_up_stages(&self) -> &BTreeSet<i64> {
        &self.stages
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLACED: u32 = 0x200;
    const ACTOR: u32 = 0x300;
    const TOWN: u32 = 0x400;

    fn field(tag: &[u8; 4], data: &[u8]) -> ArchivedSubRecord {
        ArchivedSubRecord {
            tag: *tag,
            data: data.to_vec(),
        }
    }

    fn quest(flags: u16) -> Vec<ArchivedSubRecord> {
        let mut data = flags.to_le_bytes().to_vec();
        data.resize(12, 0);
        vec![field(b"DNAM", &data)]
    }

    fn stage(index: u16, flags: u8) -> ArchivedSubRecord {
        let [low, high] = index.to_le_bytes();
        field(b"INDX", &[low, high, flags, 0])
    }

    /// An alias with its flags and one more subrecord for each entry.
    fn alias(id: u32, flags: u16, more: &[(&[u8; 4], u32)]) -> Vec<ArchivedSubRecord> {
        let mut fields = vec![
            field(b"ALST", &id.to_le_bytes()),
            field(b"FNAM", &u32::from(flags).to_le_bytes()),
        ];
        fields.extend(more.iter().map(|(tag, id)| field(tag, &id.to_le_bytes())));
        fields.push(field(b"ALED", &[]));
        fields
    }

    fn read(fields: &[ArchivedSubRecord]) -> QuestStart {
        QuestStart::read(fields, |candidate, flags| match candidate {
            Candidate::Reference(id) => (id != 0x999 || flags.allows_disabled()).then_some(id),
            Candidate::UniqueActor(ACTOR) => Some(PLACED),
            Candidate::UniqueActor(_) => None,
            Candidate::InLocation { location, kind } => {
                (location == TOWN && kind != 0x203).then_some(kind)
            }
            Candidate::SeveralInLocation { location, kind } => {
                (location == TOWN && kind == 0x203).then_some(3)
            }
            Candidate::NewObject(object) => (object != 0x998).then_some(object),
        })
        .unwrap()
    }

    #[test]
    fn only_a_start_enabled_quest_runs_in_a_new_game() {
        let mut fields = quest(0x110);
        fields.extend([stage(0, 0x2), stage(10, 0)]);
        assert_eq!(read(&fields).new_game(), Some(QuestState::default()));

        fields[0] = quest(0x111).remove(0);
        fields.push(field(b"ENAM", b"SCPT"));
        assert!(!read(&fields).starts_with_game());
        fields.pop();
        fields.push(field(b"ENAM", &[0; 4]));

        let state = read(&fields).new_game().unwrap();
        assert!(state.running);
        assert_eq!(state.stages_done, BTreeSet::from([0]));
        assert_eq!(state.highest_stage(), 0);
        assert_eq!(QuestStart::read(&fields[1..], |_, _| None), None);
    }

    #[test]
    fn aliases_take_the_records_that_they_name() {
        let mut fields = quest(1);
        fields.extend(alias(0, 0, &[(b"ALFR", PLACED)]));
        fields.extend(alias(1, 0, &[(b"ALUA", ACTOR)]));
        fields.extend(alias(2, 0x2, &[]));
        // A spell of the alias is no fill.
        fields.extend(alias(3, 0x2, &[(b"ALSP", 5)]));
        fields.extend(alias(4, 0x2, &[(b"ALFR", 0x201), (b"CTDA", 0)]));
        fields.push(field(b"ALLS", &5_u32.to_le_bytes()));
        fields.push(field(b"FNAM", &[0; 4]));
        fields.push(field(b"ALFL", &TOWN.to_le_bytes()));
        fields.push(field(b"ALED", &[]));
        let start = read(&fields);
        assert_eq!(start.alias(0), Some(Fill::Reference(PLACED)));
        assert_eq!(start.alias(1), Some(Fill::Reference(PLACED)));
        assert_eq!(start.alias(2), Some(Fill::Empty));
        assert_eq!(start.alias(3), Some(Fill::Empty));
        assert_eq!(start.alias(4), Some(Fill::Unknown));
        assert_eq!(start.alias(5), Some(Fill::Location(TOWN)));
        assert_eq!(start.alias(6), None);
        assert!(start.new_game().unwrap().running);
        assert_eq!(
            start.filled_references().collect::<Vec<_>>(),
            [(0, PLACED, true), (1, PLACED, false)]
        );
    }

    #[test]
    fn a_needed_alias_without_a_known_fill_leaves_the_start_unknown() {
        for needed in [
            alias(0, 0, &[]),
            alias(0, 0, &[(b"ALCO", 5)]),
            alias(0, 0, &[(b"ALFR", 0x999)]),
            alias(0, 0, &[(b"ALUA", 0x301)]),
            alias(0x1_0000, 0, &[(b"ALFR", PLACED)]),
        ] {
            let mut fields = quest(1);
            fields.extend(needed);
            assert_eq!(read(&fields).new_game(), None);
        }
        let mut fields = quest(1);
        fields.extend(alias(0, 0x80, &[(b"ALFR", 0x999)]));
        assert!(read(&fields).new_game().is_some());
    }

    #[test]
    fn an_alias_can_depend_on_an_earlier_one() {
        for town in [0_u32, 7] {
            let boss = || alias(1, 0, &[(b"ALFA", town), (b"ALRT", 0x202)]);
            // The object goes into the inventory of the boss.
            let letter = |object| alias(2, 0, &[(b"ALCO", object), (b"ALCA", 0x8000_0001)]);
            let mut fields = quest(1);
            fields.push(field(b"ALLS", &town.to_le_bytes()));
            fields.push(field(b"FNAM", &[0; 4]));
            fields.push(field(b"ALFL", &TOWN.to_le_bytes()));
            fields.push(field(b"ALED", &[]));
            fields.extend(boss());
            fields.extend(letter(5));
            let start = read(&fields);
            assert_eq!(start.alias(1), Some(Fill::Reference(0x202)));
            assert_eq!(start.alias(2), Some(Fill::Created));
            assert!(start.new_game().is_some());

            // The object can come from a list that gives nothing.
            fields.truncate(fields.len() - letter(5).len());
            fields.extend(letter(0x998));
            assert_eq!(read(&fields).new_game(), None);

            // The earlier alias is missing.
            for needed in [boss(), letter(5)] {
                let mut fields = quest(1);
                fields.extend(needed);
                assert_eq!(read(&fields).new_game(), None);
            }
        }
    }

    #[test]
    fn one_of_several_references_fills_an_alias_while_enough_are_left() {
        let mut fields = quest(1);
        fields.push(field(b"ALLS", &[0; 4]));
        fields.push(field(b"FNAM", &[0; 4]));
        fields.push(field(b"ALFL", &TOWN.to_le_bytes()));
        fields.push(field(b"ALED", &[]));
        for id in 1..3 {
            fields.extend(alias(id, 0, &[(b"ALFA", 0), (b"ALRT", 0x203)]));
        }
        let start = read(&fields);
        assert_eq!(start.alias(2), Some(Fill::OneOfSeveral));
        assert_eq!(start.filled_references().count(), 0);
        assert!(start.new_game().is_some());
        // The earlier aliases can hold all three.
        fields.extend(alias(3, 0, &[(b"ALFA", 0), (b"ALRT", 0x203)]));
        assert_eq!(read(&fields).new_game(), None);
    }

    #[test]
    fn a_reference_is_used_once_unless_the_alias_allows_it() {
        for (flags, expected) in [(0x2, Fill::Unknown), (0x2 | 0x8, Fill::Reference(PLACED))] {
            let mut fields = quest(1);
            fields.extend(alias(0, 0, &[(b"ALFR", PLACED)]));
            fields.extend(alias(1, flags, &[(b"ALFR", PLACED)]));
            assert_eq!(read(&fields).alias(1), Some(expected));
        }
    }

    #[test]
    fn an_alias_can_be_forced_into_another_one() {
        let mut fields = quest(1);
        // The target comes later and needs a fill.
        fields.extend(alias(0, 0, &[(b"ALFI", 1), (b"ALFR", PLACED)]));
        fields.extend(alias(1, 0, &[]));
        // The target came earlier. The last one that fills it wins.
        fields.extend(alias(2, 0x2, &[(b"ALFI", 1), (b"ALFR", 0x201)]));
        fields.extend(alias(3, 0x2, &[(b"ALFI", u32::MAX)]));
        let start = read(&fields);
        assert_eq!(start.alias(1), Some(Fill::Reference(0x201)));
        assert!(start.new_game().is_some());
    }

    #[test]
    fn a_forced_fill_brings_its_own_leave_for_disabled_references() {
        let unique = (b"ALUA", ACTOR);
        let named = (b"ALFR", 0x201);
        // The named reference may be disabled, the unique actor may not.
        for (sources, expected) in [
            ([named, unique], (1, PLACED, false)),
            ([unique, named], (1, 0x201, true)),
        ] {
            let mut fields = quest(1);
            for (id, source) in [0, 2].into_iter().zip(sources) {
                fields.extend(alias(id, 0, &[(b"ALFI", 1), source]));
            }
            // It keeps the last fill, and what that one allowed.
            fields.extend(alias(1, 0, &[]));
            let start = read(&fields);
            assert_eq!(
                start.filled_references().find(|(id, ..)| *id == 1),
                Some(expected)
            );
        }
    }

    #[test]
    fn an_alias_without_flags_needs_a_fill() {
        for more in [vec![], vec![field(b"FNAM", &[0; 4])]] {
            let mut fields = quest(1);
            fields.push(field(b"ALST", &[0; 4]));
            fields.extend(more);
            // The end of the record ends the alias too.
            assert_eq!(read(&fields).new_game(), None);
            fields.push(field(b"ALED", &[]));
            assert_eq!(read(&fields).new_game(), None);
        }
    }

    #[test]
    fn aliases_give_factions_keywords_and_items() {
        let mut fields = quest(1);
        fields.extend(alias(
            0,
            0,
            &[(b"ALFR", PLACED), (b"ALFC", 1), (b"KWDA", 2)],
        ));
        fields.extend(alias(
            1,
            0x442,
            &[(b"ALUA", 0x301), (b"CNTO", 3), (b"ALSP", 8)],
        ));
        fields.extend(alias(2, 0x2, &[(b"CTDA", 0), (b"ALFC", 4)]));
        fields.extend(alias(3, 0x2, &[(b"ALCO", 5), (b"ALFC", 6)]));
        fields.extend(alias(4, 0x2, &[(b"ALFC", 7)]));
        assert_eq!(
            read(&fields).gifts(),
            [
                (0, Gift::Faction(1), Holder::Reference(PLACED)),
                (0, Gift::Keyword(2), Holder::Reference(PLACED)),
                (1, Gift::Item(3), Holder::Actor(0x301)),
                (1, Gift::Spell(8), Holder::Actor(0x301)),
                (1, Gift::Protected, Holder::Actor(0x301)),
                (1, Gift::Essential, Holder::Actor(0x301)),
                (2, Gift::Faction(4), Holder::Matching),
                (3, Gift::Item(5), Holder::Anyone),
            ]
        );
    }

    #[test]
    fn another_quest_can_reserve_what_a_later_quest_wants() {
        for (flags, expected) in [(0, Fill::Unknown), (0x200, Fill::Reference(PLACED))] {
            let mut fields = quest(0);
            fields.extend(alias(0, flags, &[(b"ALFR", PLACED)]));
            assert_eq!(read(&fields).alias(0), Some(expected));
        }
    }

    #[test]
    fn stage_items_complete_the_quest() {
        let mut fields = quest(0);
        fields.extend([
            stage(10, 0),
            field(b"QSDT", &[0]),
            field(b"CTDA", &[]),
            stage(20, 0),
            field(b"QSDT", &[1]),
            field(b"CTDA", &[]),
            stage(30, 0),
            field(b"QSDT", &[2]),
            field(b"QOBJ", &[0, 0]),
            field(b"CTDA", &[]),
        ]);
        let start = read(&fields);
        let after = |stages: &[i64]| start.completed_by(&stages.iter().copied().collect());
        assert_eq!(after(&[10]), Some(false));
        assert_eq!(after(&[10, 20]), None);
        assert_eq!(after(&[20, 30]), Some(true));
    }
}
