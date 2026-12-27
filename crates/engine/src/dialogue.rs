//! What an actor can talk about, from the dialogue records and the condition lists.
//!
//! [`Dialogue`] finds the topics that an actor offers to the player, the lines that can answer a
//! topic and the topics that follow a line. The console command `Topics` shows them. There is no
//! dialogue menu, voice or state of a conversation yet. See `docs/specs/engine/dialogue.md`.

use std::cell::RefCell;
use std::collections::HashMap;

use bevy::prelude::*;
use condition_rules::{
    Choice, FormId, Functions, GameState, LineFlags, Scope, Verdict, choose_line,
    evaluate_until_failed,
};

use crate::conditions::{EngineFacts, Fields, load_lists, with_facts};
use crate::console::{AppConsoleExt, ConsoleCommand};

const PLAYER: FormId = FormId(0x14);
/// Flags in `DLBR/DNAM`. A branch without them is only reached from other lines.
const TOP_LEVEL: u32 = 1;
const BLOCKING: u32 = 2;
/// Offset of the priority in `QUST/DNAM`.
const QUEST_PRIORITY: usize = 2;
/// The kinds of topic in `DIAL/SNAM` that an actor says without being asked.
const HELLO: [u8; 4] = *b"HELO";
const FAREWELL: [u8; 4] = *b"GBYE";
/// Flags in `INFO/ENAM`.
const GOODBYE: u16 = 0x1;
const RANDOM: u16 = 0x2;
const RANDOM_END: u16 = 0x20;
const WALK_AWAY_INVISIBLE: u16 = 0x100;
/// The subrecords that can come before the dialogue conditions of a quest. The conditions for its
/// event follow `NEXT`, and the others belong to stages, objectives and aliases.
const BEFORE_QUEST_CONDITIONS: [&str; 4] = ["DNAM", "ENAM", "QTGL", "FLTR"];

/// A condition list without an answer that decides whether a topic is offered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
    /// The line with the conditions.
    pub line: u32,
    /// What is missing.
    pub reason: String,
}

/// What an actor can answer to a topic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Nothing,
    /// The lines that can be said. More than one means a random pick.
    Lines(Vec<u32>),
    Unknown(Open),
}

/// A topic that the player can choose.
#[derive(Clone, Debug, PartialEq)]
pub struct Topic {
    pub id: u32,
    pub priority: f32,
    /// The text in the menu. The one of the line wins over the one of the topic.
    pub prompt: Option<String>,
    /// The lines that can answer it.
    pub lines: Vec<u32>,
}

/// The topics that an actor offers at the start of a conversation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Menu {
    /// The topic that replaces all others.
    pub blocking: Option<Topic>,
    /// Topics that would replace all others, if their conditions pass.
    pub maybe_blocking: Vec<(u32, Open)>,
    /// The topics of the list, the highest priority first.
    pub topics: Vec<Topic>,
    /// Topics that would be in the list, if their conditions pass.
    pub maybe: Vec<(u32, Open)>,
}

/// A line that an actor says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    /// The sentences in their order.
    pub responses: Vec<String>,
    /// The conversation ends after the line.
    pub goodbye: bool,
    /// The topics that can follow, in the order of the links.
    pub links: Vec<u32>,
}

/// The dialogue of one actor with the player.
pub struct Dialogue<'a> {
    facts: EngineFacts<'a>,
    speaker: FormId,
    /// Whether the dialogue of a quest can be used. The text says what is missing.
    quests: RefCell<HashMap<u32, (Verdict, String)>>,
}

impl<'a> Dialogue<'a> {
    /// Ask about an actor that is in a conversation with the player.
    pub fn new(facts: EngineFacts<'a>, speaker: FormId) -> Self {
        Self {
            facts: facts.with_conversation(speaker),
            speaker,
            quests: RefCell::default(),
        }
    }

    /// The errors since the last call.
    pub fn take_faults(&self) -> Vec<String> {
        self.facts.take_faults()
    }

    /// The topics at the start of a conversation.
    pub fn menu(&self) -> Result<Menu, String> {
        let mut blocking: Vec<(u8, Topic)> = Vec::new();
        let mut maybe_blocking = Vec::new();
        let mut menu = Menu::default();
        for branch in self.ids("SELECT form_id FROM records WHERE record_type = 'DLBR'", [])? {
            let Some(fields) = self.facts.fields(branch, "DLBR") else {
                continue;
            };
            let flags = word(&fields, b"DNAM").ok_or_else(|| damaged(branch))?;
            let is_blocking = flags & BLOCKING != 0;
            // The other category is for commands to followers.
            let is_talk = word(&fields, b"TNAM") == Some(0);
            if !is_talk || !(is_blocking || flags & TOP_LEVEL != 0) {
                continue;
            }
            let start = fields.link(b"SNAM").ok_or_else(|| damaged(branch))?;
            match (self.answer(start)?, is_blocking) {
                (Answer::Nothing, _) => {}
                (Answer::Lines(lines), false) => menu.topics.push(self.topic(start, lines)?),
                (Answer::Unknown(open), false) => menu.maybe.push((start, open)),
                (Answer::Lines(lines), true) => {
                    let priority = self.quest_priority(start)?;
                    blocking.push((priority, self.topic(start, lines)?));
                }
                (Answer::Unknown(open), true) => {
                    maybe_blocking.push((self.quest_priority(start)?, (start, open)));
                }
            }
        }
        // A stable sort: which of two equal topics comes first is not known.
        menu.topics
            .sort_by(|one, other| other.priority.total_cmp(&one.priority));
        // The quest with the highest priority wins, and the first one of several that are equal.
        blocking.sort_by_key(|(priority, _)| std::cmp::Reverse(*priority));
        let winner = blocking.into_iter().next();
        let to_beat = winner.as_ref().map(|(priority, _)| *priority);
        menu.maybe_blocking = maybe_blocking
            .into_iter()
            .filter(|(priority, _)| to_beat.is_none_or(|to_beat| *priority >= to_beat))
            .map(|(_, maybe)| maybe)
            .collect();
        menu.blocking = winner.map(|(_, topic)| topic);
        Ok(menu)
    }

    /// What the actor says when the player starts the conversation with this menu.
    pub fn greeting(&self, menu: &Menu) -> Result<Answer, String> {
        // The line of a blocking topic is the greeting too.
        Ok(match (menu.maybe_blocking.first(), &menu.blocking) {
            (Some((_, open)), _) => Answer::Unknown(open.clone()),
            (None, Some(topic)) => Answer::Lines(topic.lines.clone()),
            (None, None) => self.unasked(HELLO)?,
        })
    }

    /// What the actor says when the player ends the conversation.
    pub fn farewell(&self) -> Result<Answer, String> {
        self.unasked(FAREWELL)
    }

    /// Pick from the lines of all topics of a kind, those of the highest quest priority first.
    fn unasked(&self, kind: [u8; 4]) -> Result<Answer, String> {
        let mut topics = Vec::new();
        // The search in the data only leaves out most of the other topics.
        for topic in self.ids(
            "SELECT form_id FROM records WHERE record_type = 'DIAL' AND instr(data, ?1)",
            [kind.as_slice()],
        )? {
            if self.record(topic, "DIAL")?.find(b"SNAM") == Some(kind.as_slice()) {
                topics.push((self.quest_priority(topic)?, topic));
            }
        }
        // A stable sort: which of two quests with the same priority comes first is not known.
        topics.sort_by_key(|(priority, _)| std::cmp::Reverse(*priority));
        let topics: Vec<_> = topics.into_iter().map(|(_, topic)| topic).collect();
        self.choose(&topics)
    }

    /// The lines that can answer a topic.
    pub fn answer(&self, topic: u32) -> Result<Answer, String> {
        self.choose(&[topic])
    }

    /// The lines that can be said from some topics, whose lines are asked one after another.
    fn choose(&self, topics: &[u32]) -> Result<Answer, String> {
        let mut stacks = Vec::new();
        for topic in topics {
            let quest = self.record(*topic, "DIAL")?.link(b"QNAM");
            let quest = quest.ok_or_else(|| damaged(*topic))?;
            let (usable, missing) = self.quest_dialogue(quest)?;
            if usable != Verdict::False {
                stacks.push((quest, usable, missing, self.facts.topic_lines(*topic)?));
            }
        }
        let lines = stacks.iter().flat_map(|(quest, usable, missing, lines)| {
            let lines = lines.iter();
            lines.map(move |line| (line, (*quest, *usable, missing)))
        });
        let mut asked = Vec::new();
        let mut fault = None;
        let mut reason = String::new();
        let choice = choose_line(lines.map_while(|(line, (quest, usable, missing))| {
            asked.push(line.id);
            let (verdict, open) = self.passes(line.conditions.as_deref(), quest);
            // Most lines fail, and what they are does not matter then.
            if verdict == Verdict::False {
                return Some((verdict, LineFlags::default()));
            }
            reason = join(missing, &open);
            let flags = self.flags(line.id);
            let found = flags.map(|flags| (verdict.and(usable), flags));
            found.map_err(|error| fault = Some(error)).ok() // silent-ok: the error is returned below.
        }));
        if let Some(fault) = fault {
            return Err(fault);
        }
        Ok(match choice {
            Choice::Nothing => Answer::Nothing,
            Choice::OneOf(picked) => {
                Answer::Lines(picked.into_iter().map(|at| asked[at]).collect())
            }
            Choice::Unknown(at) => Answer::Unknown(Open {
                line: asked[at],
                reason,
            }),
        })
    }

    /// The menu entry of a topic with known lines.
    pub fn topic(&self, id: u32, lines: Vec<u32>) -> Result<Topic, String> {
        let fields = self.record(id, "DIAL")?;
        let own = lines
            .first()
            .map(|line| self.record(*line, "INFO"))
            .transpose()?
            .and_then(|line| line.find(b"RNAM").and_then(text));
        // silent-ok: a missing number is an error below.
        let priority = fields.find(b"PNAM").and_then(|data| data.try_into().ok());
        Ok(Topic {
            id,
            priority: priority
                .map(f32::from_le_bytes)
                .ok_or_else(|| damaged(id))?,
            prompt: own.or_else(|| fields.find(b"FULL").and_then(text)),
            lines,
        })
    }

    /// What an actor says in a line, and what can follow.
    pub fn line(&self, id: u32) -> Result<Line, String> {
        let fields = self.record(id, "INFO")?;
        let flags = self.flags_of(&fields);
        // A line can use the responses of another one.
        let shared = fields
            .link(b"DNAM")
            .map(|shared| self.record(shared, "INFO"))
            .transpose()?;
        let source = shared.as_ref().unwrap_or(&fields); // silent-ok: a line that shares nothing has its own responses.
        let hidden = (flags & WALK_AWAY_INVISIBLE != 0)
            .then(|| fields.link(b"TWAT"))
            .flatten();
        // silent-ok: a link of another size names nothing.
        let links = fields.all(b"TCLT").filter_map(|data| data.try_into().ok());
        Ok(Line {
            responses: source.all(b"NAM1").filter_map(text).collect(),
            goodbye: flags & GOODBYE != 0,
            links: links
                .map(u32::from_le_bytes)
                .filter(|topic| *topic != 0 && Some(*topic) != hidden)
                .collect(),
        })
    }

    /// Answer a condition list for the speaker, with the player as the target.
    fn passes(
        &self,
        items: Option<&[condition_rules::ConditionItem]>,
        quest: u32,
    ) -> (Verdict, String) {
        let Some(items) = items else {
            return (Verdict::Unknown, "a condition could not be decoded".into());
        };
        let scope = Scope {
            quest: Some(FormId(quest)),
            subject: Some(self.speaker),
            target: Some(PLAYER),
            package: None,
        };
        let evaluation = evaluate_until_failed(items, scope, &Functions(&self.facts));
        if evaluation.verdict != Verdict::Unknown {
            return (evaluation.verdict, String::new());
        }
        let missing = evaluation
            .unknowns
            .iter()
            .map(|unknown| format!("function {}: {}", unknown.function, unknown.reason));
        (evaluation.verdict, missing.collect::<Vec<_>>().join(", "))
    }

    /// Whether a quest runs and its dialogue conditions pass.
    fn quest_dialogue(&self, quest: u32) -> Result<(Verdict, String), String> {
        if let Some(known) = self.quests.borrow().get(&quest) {
            return Ok(known.clone());
        }
        let mut answer = match self.facts.is_quest_running(FormId(quest)) {
            Some(running) => (Verdict::from(running), String::new()),
            None => (
                Verdict::Unknown,
                format!("whether quest {quest:08X} is running is not available"),
            ),
        };
        if answer.0 != Verdict::False {
            for list in load_lists(self.facts.connection(), quest)? {
                let after = list.after.as_ref().map(|(tag, _)| tag.as_str());
                if after.is_some_and(|tag| BEFORE_QUEST_CONDITIONS.contains(&tag)) {
                    let (verdict, missing) = self.passes(list.items.as_deref(), quest);
                    answer = (answer.0.and(verdict), join(&answer.1, &missing));
                }
            }
        }
        self.quests.borrow_mut().insert(quest, answer.clone());
        Ok(answer)
    }

    fn quest_priority(&self, topic: u32) -> Result<u8, String> {
        let quest = self.record(topic, "DIAL")?.link(b"QNAM");
        let quest = quest.ok_or_else(|| damaged(topic))?;
        let fields = self.record(quest, "QUST")?;
        let data = fields
            .find(b"DNAM")
            .and_then(|data| data.get(QUEST_PRIORITY));
        data.copied().ok_or_else(|| damaged(quest))
    }

    fn flags(&self, line: u32) -> Result<LineFlags, String> {
        let flags = self.flags_of(&self.record(line, "INFO")?);
        Ok(LineFlags {
            random: flags & RANDOM != 0,
            random_end: flags & RANDOM_END != 0,
        })
    }

    /// The flags of a line. One without the subrecord has none.
    fn flags_of(&self, line: &Fields) -> u16 {
        match line.find(b"ENAM") {
            Some([low, high, ..]) => u16::from_le_bytes([*low, *high]),
            _ => 0,
        }
    }

    fn record(&self, id: u32, record_type: &str) -> Result<Fields, String> {
        self.facts
            .fields(id, record_type)
            .ok_or_else(|| format!("{id:08X} is no {record_type} that can be read"))
    }

    fn ids(&self, sql: &str, of: impl rusqlite::Params) -> Result<Vec<u32>, String> {
        let read = || {
            let mut statement = self.facts.connection().prepare_cached(sql)?;
            let rows = statement.query_map(of, |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<u32>>>()
        };
        read().map_err(|error| {
            format!("cannot read the dialogue (a pack from an older converter has none): {error}")
        })
    }
}

/// Two texts about what is missing. Each can be empty.
fn join(one: &str, other: &str) -> String {
    let separator = if one.is_empty() || other.is_empty() {
        ""
    } else {
        ", "
    };
    [one, other].join(separator)
}

fn damaged(record: u32) -> String {
    format!("{record:08X} lacks a subrecord that every record of its type has")
}

fn word(fields: &Fields, tag: &[u8; 4]) -> Option<u32> {
    let data = fields.find(tag)?.try_into().ok()?; // silent-ok: the caller reports a missing number.
    Some(u32::from_le_bytes(data))
}

/// The text of a subrecord. `None` for an empty one.
fn text(data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(data);
    let text = text.trim_end_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Add `Topics` to the console registry.
pub fn register_dialogue_commands(app: &mut App) {
    app.add_console_command(topics_command());
}

const TOPICS_USAGE: &str = "Topics <actor reference id> [topic id] (hex)";

fn topics_command() -> ConsoleCommand {
    ConsoleCommand::new(
        "Topics",
        TOPICS_USAGE,
        "list what an actor can talk about, or its answer to a topic",
        |world, args| {
            let usage = || format!("usage: {TOPICS_USAGE}");
            let id = |text: &str| u32::from_str_radix(text, 16).map_err(|_| usage());
            let (speaker, topic) = match args {
                [speaker] => (id(speaker)?, None),
                [speaker, topic] => (id(speaker)?, Some(id(topic)?)),
                _ => return Err(usage()),
            };
            with_facts(world, |facts| {
                let speaker = FormId(speaker);
                if facts.record_type(speaker.0).as_deref() != Some("ACHR") {
                    return Err(format!("{:08X} is no placed actor", speaker.0));
                }
                let dialogue = Dialogue::new(facts, speaker);
                let mut lines = match topic {
                    None => describe(&dialogue)?,
                    Some(topic) => describe_answer(&dialogue, topic)?,
                };
                let faults = dialogue.take_faults().into_iter();
                lines.extend(faults.map(|fault| format!("error: {fault}")));
                Ok(lines.join("\n"))
            })
        },
    )
}

fn describe(dialogue: &Dialogue<'_>) -> Result<Vec<String>, String> {
    let menu = dialogue.menu()?;
    let mut lines = describe_unasked(dialogue, "greeting", dialogue.greeting(&menu)?)?;
    lines.extend(describe_menu(&menu));
    lines.extend(describe_unasked(
        dialogue,
        "farewell",
        dialogue.farewell()?,
    )?);
    Ok(lines)
}

fn describe_unasked(
    dialogue: &Dialogue<'_>,
    kind: &str,
    answer: Answer,
) -> Result<Vec<String>, String> {
    let picked = match answer {
        Answer::Nothing => return Ok(vec![format!("{kind}: nothing")]),
        Answer::Unknown(Open { line, reason }) => {
            return Ok(vec![format!("{kind} unknown, line {line:08X}: {reason}")]);
        }
        Answer::Lines(lines) => lines.into_iter(),
    };
    let lines = picked.map(|id| {
        let responses = dialogue.line(id)?.responses;
        Ok(format!("{kind} {id:08X}: {}", responses.join(" ")))
    });
    lines.collect()
}

fn describe_menu(menu: &Menu) -> Vec<String> {
    let entry = |topic: &Topic| {
        let prompt = topic.prompt.as_deref().unwrap_or("(no text)"); // silent-ok: the menu says that the text is missing.
        format!("{:08X} {prompt}", topic.id)
    };
    let open = |kind: &str, topics: &[(u32, Open)]| {
        let topics = topics.iter();
        let lines = topics.map(|(topic, open)| {
            let Open { line, reason } = open;
            format!("{kind} {topic:08X}, line {line:08X}: {reason}")
        });
        lines.collect::<Vec<_>>()
    };
    let mut lines = open("maybe instead of all others:", &menu.maybe_blocking);
    match &menu.blocking {
        Some(topic) => lines.push(format!("instead of all others: {}", entry(topic))),
        None if menu.topics.is_empty() => lines.push("no topics".into()),
        None => {}
    }
    lines.extend(menu.topics.iter().map(entry));
    lines.extend(open("maybe", &menu.maybe));
    lines
}

fn describe_answer(dialogue: &Dialogue<'_>, topic: u32) -> Result<Vec<String>, String> {
    let picked = match dialogue.answer(topic)? {
        Answer::Nothing => return Ok(vec!["no answer".into()]),
        Answer::Unknown(Open { line, reason }) => {
            return Ok(vec![format!("unknown, line {line:08X}: {reason}")]);
        }
        Answer::Lines(lines) => lines,
    };
    let mut lines = Vec::new();
    for id in picked {
        let line = dialogue.line(id)?;
        let end = if line.goodbye { " (goodbye)" } else { "" };
        lines.push(format!("{id:08X}{end}: {}", line.responses.join(" ")));
        for next in line.links {
            let text = match dialogue.answer(next)? {
                Answer::Nothing => continue,
                Answer::Unknown(open) => format!("maybe: {}", open.reason),
                Answer::Lines(lines) => {
                    let prompt = dialogue.topic(next, lines)?.prompt;
                    prompt.unwrap_or_else(|| "(no text)".into()) // silent-ok: the list says that the text is missing.
                }
            };
            lines.push(format!("  {next:08X} {text}"));
        }
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, OpenFlags, params};
    use shared::records::{ArchivedRecordData, ArchivedSubRecord};

    /// A placed actor and its record.
    const ACTOR: u32 = 0x200;
    const ACTOR_RECORD: u32 = 0x201;
    /// A quest that runs from the start, one that never started and one nobody can tell about.
    const RUNNING: u32 = 0x100;
    const STOPPED: u32 = 0x101;
    const DOUBTFUL: u32 = 0x102;

    /// Condition functions: a constant answer, one that nobody has and the conversation itself.
    const GET_IS_ID: u16 = 72;
    const NO_FUNCTION: u16 = 9999;
    const IN_DIALOGUE: u16 = 249;

    struct Pack(Connection);

    impl Pack {
        fn new() -> Self {
            let connection = Connection::open_in_memory().unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE records(form_id INTEGER PRIMARY KEY, record_type TEXT, data BLOB);
                     CREATE TABLE \"references\"(id INTEGER PRIMARY KEY, base_form_id INTEGER);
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
                     INSERT INTO \"references\" VALUES (512, 513);",
                )
                .unwrap();
            let pack = Self(connection);
            pack.record(ACTOR, "ACHR", vec![]);
            pack.record(ACTOR_RECORD, "NPC_", vec![(*b"ACBS", vec![0; 24])]);
            pack.quest(RUNNING, 1, 50, vec![]);
            pack.quest(STOPPED, 0, 50, vec![]);
            // An alias that has to be filled with a new object.
            let alias = vec![
                (*b"ALST", vec![0; 4]),
                (*b"FNAM", vec![0; 4]),
                (*b"ALCO", link(ACTOR_RECORD)),
                (*b"ALED", vec![]),
            ];
            pack.quest(DOUBTFUL, 1, 50, alias);
            pack
        }

        fn record(&self, id: u32, record_type: &str, fields: Vec<([u8; 4], Vec<u8>)>) {
            let fields = fields.into_iter();
            let record = ArchivedRecordData {
                subrecords: fields
                    .map(|(tag, data)| ArchivedSubRecord { tag, data })
                    .collect(),
            };
            let data = rkyv::to_bytes::<rkyv::rancor::Error>(&record).unwrap();
            let sql = "INSERT INTO records VALUES (?1, ?2, ?3)";
            let row = params![id, record_type, data.as_slice()];
            self.0.execute(sql, row).unwrap();
        }

        fn quest(&self, id: u32, flags: u8, priority: u8, more: Vec<([u8; 4], Vec<u8>)>) {
            let mut general = vec![0; 12];
            general[0] = flags;
            general[QUEST_PRIORITY] = priority;
            self.record(id, "QUST", [vec![(*b"DNAM", general)], more].concat());
        }

        /// A branch at `id` with the starting topic at `id + 1`.
        fn branch(&self, id: u32, flags: u32, quest: u32, priority: f32) {
            let branch = vec![
                (*b"TNAM", vec![0; 4]),
                (*b"DNAM", link(flags)),
                (*b"SNAM", link(id + 1)),
            ];
            self.record(id, "DLBR", branch);
            let topic = vec![
                (*b"FULL", format!("Topic {id:X}\0").into_bytes()),
                (*b"PNAM", priority.to_le_bytes().to_vec()),
                (*b"QNAM", link(quest)),
            ];
            self.record(id + 1, "DIAL", topic);
        }

        fn line(&self, id: u32, topic: u32, position: u32, more: Vec<([u8; 4], Vec<u8>)>) {
            self.record(id, "INFO", more);
            let sql = "INSERT INTO info_topics VALUES (?1, ?2, ?3)";
            self.0.execute(sql, [id, topic, position]).unwrap();
        }

        /// A list with one condition: the function gives the number.
        fn condition(&self, owner: (u32, &str), after: &str, function: u16, form: u32, is: f32) {
            let (owner, kind) = owner;
            let count = "SELECT COUNT(*) FROM condition_lists WHERE owner_id = ?1";
            let index: u32 = self.0.query_row(count, [owner], |row| row.get(0)).unwrap();
            self.0
                .execute(
                    "INSERT INTO condition_lists VALUES (?1, ?2, ?3, ?4, 0, 1)",
                    params![owner, kind, index, after],
                )
                .unwrap();
            self.0
                .execute(
                    "INSERT INTO record_conditions VALUES (?1, ?2, ?3, 0, 0, 0, ?4, NULL, ?5, ?6,
                        ?6, NULL, 0, NULL, NULL, 0, NULL, -1)",
                    params![owner, kind, index, is, function, form],
                )
                .unwrap();
        }

        /// Whether the speaker is the actor of the pack.
        fn passes(&self, line: u32, passes: bool) {
            let is = if passes { 1.0 } else { 0.0 };
            self.condition((line, "INFO"), "ENAM", GET_IS_ID, ACTOR_RECORD, is);
        }

        fn ask<T>(&self, ask: impl FnOnce(&Dialogue<'_>) -> Result<T, String>) -> T {
            let facts = EngineFacts::new(&self.0, None, None);
            let dialogue = Dialogue::new(facts, FormId(ACTOR));
            let answer = ask(&dialogue).unwrap();
            assert_eq!(dialogue.take_faults(), Vec::<String>::new());
            answer
        }

        fn topics(&self) -> Vec<u32> {
            let menu = self.ask(|dialogue| dialogue.menu());
            assert_eq!(menu.maybe, []);
            menu.topics.iter().map(|topic| topic.id).collect()
        }
    }

    fn link(id: u32) -> Vec<u8> {
        id.to_le_bytes().to_vec()
    }

    fn flags(flags: u16) -> Vec<([u8; 4], Vec<u8>)> {
        let [low, high] = flags.to_le_bytes();
        vec![(*b"ENAM", vec![low, high, 0, 0])]
    }

    #[test]
    fn the_menu_has_the_top_level_topics_with_an_answer() {
        let pack = Pack::new();
        for (branch, kind, priority) in [
            (0x300, TOP_LEVEL, 50.0),
            (0x310, TOP_LEVEL, 90.0),
            // Only reached from other lines.
            (0x320, 0, 99.0),
            // Its line does not pass.
            (0x330, TOP_LEVEL, 99.0),
        ] {
            pack.branch(branch, kind, RUNNING, priority);
            pack.line(branch + 2, branch + 1, 0, vec![]);
            pack.passes(branch + 2, branch != 0x330);
        }
        // A topic without lines.
        pack.branch(0x340, TOP_LEVEL, RUNNING, 99.0);
        assert_eq!(pack.topics(), [0x311, 0x301]);
    }

    #[test]
    fn the_quest_must_run_and_its_dialogue_conditions_must_pass() {
        let pack = Pack::new();
        for (branch, quest) in [(0x300, RUNNING), (0x310, STOPPED)] {
            pack.branch(branch, TOP_LEVEL, quest, 50.0);
            pack.line(branch + 2, branch + 1, 0, vec![]);
        }
        assert_eq!(pack.topics(), [0x301]);
        // The conditions of a stage say nothing about the dialogue.
        pack.condition((RUNNING, "QUST"), "QSDT", GET_IS_ID, ACTOR_RECORD, 0.0);
        assert_eq!(pack.topics(), [0x301]);
        pack.condition((RUNNING, "QUST"), "DNAM", GET_IS_ID, ACTOR_RECORD, 0.0);
        assert!(pack.topics().is_empty());

        pack.branch(0x320, TOP_LEVEL, DOUBTFUL, 50.0);
        pack.line(0x322, 0x321, 0, vec![]);
        let menu = pack.ask(|dialogue| dialogue.menu());
        let [(0x321, open)] = menu.maybe.as_slice() else {
            panic!("{menu:?}")
        };
        assert_eq!(open.line, 0x322);
        assert!(open.reason.contains("00000102"), "{}", open.reason);
        // Nobody needs to know whether the quest runs when the line cannot pass.
        pack.passes(0x322, false);
        assert_eq!(pack.ask(|dialogue| dialogue.menu()).maybe, []);
    }

    #[test]
    fn a_blocking_topic_replaces_the_others() {
        let pack = Pack::new();
        pack.quest(0x110, 1, 90, vec![]);
        pack.branch(0x300, TOP_LEVEL, RUNNING, 50.0);
        pack.branch(0x310, BLOCKING, RUNNING, 99.0);
        pack.branch(0x320, BLOCKING, 0x110, 10.0);
        pack.branch(0x330, BLOCKING, RUNNING, 10.0);
        for branch in [0x300, 0x310, 0x320, 0x330] {
            pack.line(branch + 2, branch + 1, 0, vec![]);
        }
        pack.condition((0x332, "INFO"), "ENAM", NO_FUNCTION, 0, 1.0);
        // The priority of the quest decides, not the one of the topic.
        let menu = pack.ask(|dialogue| dialogue.menu());
        assert_eq!(menu.blocking.map(|topic| topic.id), Some(0x321));
        // A quest with a lower priority could not win anyway.
        assert_eq!(menu.maybe_blocking, []);
        pack.condition((0x322, "INFO"), "ENAM", GET_IS_ID, ACTOR_RECORD, 0.0);
        let menu = pack.ask(|dialogue| dialogue.menu());
        assert_eq!(menu.blocking.map(|topic| topic.id), Some(0x311));
        assert_eq!(menu.maybe_blocking.len(), 1);
    }

    #[test]
    fn a_greeting_comes_from_the_quest_with_the_highest_priority() {
        let pack = Pack::new();
        pack.quest(0x110, 1, 90, vec![]);
        let hello = |id, quest, line| {
            let kind = (*b"SNAM", HELLO.to_vec());
            pack.record(id, "DIAL", vec![(*b"QNAM", link(quest)), kind]);
            pack.line(line, id, 0, flags(RANDOM));
        };
        hello(0x400, RUNNING, 0x402);
        hello(0x410, 0x110, 0x412);
        hello(0x420, STOPPED, 0x422);
        let greeting = || pack.ask(|dialogue| dialogue.greeting(&dialogue.menu()?));
        // Random lines are collected through the whole stack.
        assert_eq!(greeting(), Answer::Lines(vec![0x412, 0x402]));
        assert_eq!(pack.ask(|dialogue| dialogue.farewell()), Answer::Nothing);
        pack.passes(0x412, false);
        assert_eq!(greeting(), Answer::Lines(vec![0x402]));
        pack.branch(0x300, BLOCKING, RUNNING, 50.0);
        pack.line(0x302, 0x301, 0, vec![]);
        assert_eq!(greeting(), Answer::Lines(vec![0x302]));
        pack.condition((0x302, "INFO"), "ENAM", NO_FUNCTION, 0, 1.0);
        assert!(matches!(greeting(), Answer::Unknown(open) if open.line == 0x302));
    }

    #[test]
    fn the_lines_of_a_topic_are_asked_in_their_order() {
        let pack = Pack::new();
        pack.branch(0x300, TOP_LEVEL, RUNNING, 50.0);
        pack.line(0x309, 0x301, 0, flags(RANDOM));
        pack.line(0x303, 0x301, 1, flags(RANDOM));
        pack.line(0x308, 0x301, 2, flags(RANDOM | RANDOM_END));
        pack.line(0x302, 0x301, 3, vec![]);
        pack.passes(0x303, false);
        let answer = |pack: &Pack| pack.ask(|dialogue| dialogue.answer(0x301));
        assert_eq!(answer(&pack), Answer::Lines(vec![0x309, 0x308]));
        pack.condition((0x309, "INFO"), "ENAM", NO_FUNCTION, 0, 1.0);
        let Answer::Unknown(open) = answer(&pack) else {
            panic!("the first line has no answer")
        };
        assert_eq!(open.line, 0x309);
        assert_eq!(
            open.reason,
            "function 9999: the function is not implemented"
        );
    }

    #[test]
    fn the_actor_is_in_a_conversation_with_the_player() {
        let pack = Pack::new();
        pack.branch(0x300, TOP_LEVEL, RUNNING, 50.0);
        pack.line(0x302, 0x301, 0, vec![]);
        pack.condition((0x302, "INFO"), "ENAM", IN_DIALOGUE, 0, 1.0);
        assert_eq!(pack.topics(), [0x301]);
    }

    #[test]
    fn a_line_has_its_own_or_shared_responses_and_the_topics_that_follow() {
        let pack = Pack::new();
        pack.branch(0x300, TOP_LEVEL, RUNNING, 50.0);
        let mut own = flags(GOODBYE | WALK_AWAY_INVISIBLE);
        own.extend([
            (*b"TCLT", link(0x311)),
            (*b"TCLT", link(0x321)),
            (*b"NAM1", b"Hello.\0".to_vec()),
            (*b"NAM1", "Übel.\0".as_bytes().to_vec()),
            (*b"RNAM", b"Another text\0".to_vec()),
            (*b"TWAT", link(0x321)),
        ]);
        pack.line(0x302, 0x301, 0, own);
        pack.line(0x303, 0x301, 1, vec![(*b"DNAM", link(0x302))]);
        let line = |id| pack.ask(|dialogue| dialogue.line(id));
        let expected = Line {
            responses: vec!["Hello.".into(), "Übel.".into()],
            goodbye: true,
            links: vec![0x311],
        };
        assert_eq!(line(0x302), expected);
        let expected = Line {
            goodbye: false,
            links: vec![],
            ..expected
        };
        assert_eq!(line(0x303), expected);

        let prompt = |line| {
            let topic = pack.ask(|dialogue| dialogue.topic(0x301, vec![line]));
            topic.prompt
        };
        assert_eq!(prompt(0x302).as_deref(), Some("Another text"));
        assert_eq!(prompt(0x303).as_deref(), Some("Topic 300"));
    }

    /// Print the menu of one actor, and how many menus of named actors are certain.
    /// `MUDCRAB_CONDITION_PACK` names the `skyrim_world.db`, `MUDCRAB_CONDITION_SUBJECT` the
    /// reference in hexadecimal.
    #[test]
    #[ignore = "needs a converted pack"]
    fn the_topics_of_a_real_pack() {
        let path = std::env::var("MUDCRAB_CONDITION_PACK").unwrap();
        let subject = std::env::var("MUDCRAB_CONDITION_SUBJECT").unwrap();
        let connection =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let cache = std::rc::Rc::default();
        let dialogue = |speaker| {
            let facts = EngineFacts::new(&connection, None, Some(12.0))
                .with_days(Some(0.0))
                .with_random_numbers(1)
                .with_cache(std::rc::Rc::clone(&cache));
            Dialogue::new(facts, FormId(speaker))
        };
        let started = std::time::Instant::now();
        let speaker = u32::from_str_radix(&subject, 16).unwrap();
        let first = dialogue(speaker);
        println!("{}", describe(&first).unwrap().join("\n"));
        println!("{:?}, errors {:?}", started.elapsed(), first.take_faults());
        let actors = first
            .ids(
                "SELECT id FROM \"references\" JOIN records ON form_id = id
                 WHERE record_type = 'ACHR' ORDER BY id % 9973 LIMIT ?1",
                [400],
            )
            .unwrap();
        // An actor from a leveled list has no known record.
        let is_known = |actor: &u32| first.facts.base_record(FormId(*actor)).is_some();
        let actors: Vec<_> = actors.into_iter().filter(is_known).take(40).collect();
        let (mut certain, mut offered, mut open, mut blocked) = (0, 0, 0, 0);
        let mut greeted = [0; 3];
        let mut reasons = HashMap::<String, usize>::new();
        for actor in &actors {
            let dialogue = dialogue(*actor);
            let menu = dialogue.menu().unwrap();
            certain += usize::from(menu.maybe.is_empty() && menu.maybe_blocking.is_empty());
            offered += menu.topics.len();
            blocked += usize::from(menu.blocking.is_some());
            open += menu.maybe.len() + menu.maybe_blocking.len();
            for answer in [dialogue.greeting(&menu), dialogue.farewell()] {
                match answer.unwrap() {
                    Answer::Nothing => greeted[0] += 1,
                    Answer::Lines(_) => greeted[1] += 1,
                    Answer::Unknown(open) => {
                        greeted[2] += 1;
                        *reasons.entry(open.reason).or_default() += 1;
                    }
                }
            }
            for (_, unknown) in menu.maybe.iter().chain(&menu.maybe_blocking) {
                *reasons.entry(unknown.reason.clone()).or_default() += 1;
            }
            assert_eq!(dialogue.take_faults(), Vec::<String>::new());
        }
        println!(
            "{} actors, {certain} with a certain menu, {blocked} with a blocking topic, {offered} \
             topics, {open} open, {:?}",
            actors.len(),
            started.elapsed()
        );
        println!("greetings and farewells: nothing, known, unknown {greeted:?}");
        let mut reasons: Vec<_> = reasons.into_iter().collect();
        reasons.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        for (reason, count) in reasons.iter().take(25) {
            println!("{count:6} {reason}");
        }
    }
}
