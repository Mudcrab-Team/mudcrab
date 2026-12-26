//! The first ten condition functions, over plain questions about the game state.
//!
//! They answer 69.63% of the 118,971 conditions that Mudcrab-Team/mudcrab#648 counted in the
//! vanilla records. Every other function is reported as [`UnknownReason::Function`].
//!
//! The rules follow web search summaries of the Creation Kit wiki pages of the functions, listed at
//! <https://ck.uesp.net/wiki/Condition_Functions>. No summary was found for `GetInFaction`; its
//! rule is taken from its name. All of them are unverified: none has been compared with the running
//! game. Cases that the sources leave open answer with [`UnknownReason::Unsettled`].

use crate::evaluate::{Call, Facts, UnknownReason};
use crate::item::{Flags, FormId, Parameter};

/// A condition function that [`Functions`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConditionFunction {
    /// Number of items in the inventory of the subject.
    GetItemCount,
    /// Highest stage that the quest has reached.
    GetStage,
    /// Whether a stage of the quest has been done.
    GetStageDone,
    /// Whether the subject is in a faction.
    GetInFaction,
    /// Whether the subject has a base record.
    GetIsID,
    /// Value of a global.
    GetGlobalValue,
    /// Whether the subject has a voice type, or one of a list.
    GetIsVoiceType,
    /// Whether the subject has a keyword.
    HasKeyword,
    /// Whether the subject fills an alias of the quest that owns the conditions.
    GetIsAliasRef,
    /// Value of a script variable of a quest.
    GetVMQuestVariable,
}

impl ConditionFunction {
    /// Find the function by its number in the `CTDA` data.
    pub fn from_number(number: u16) -> Option<Self> {
        Some(match number {
            47 => Self::GetItemCount,
            58 => Self::GetStage,
            59 => Self::GetStageDone,
            71 => Self::GetInFaction,
            72 => Self::GetIsID,
            74 => Self::GetGlobalValue,
            426 => Self::GetIsVoiceType,
            560 => Self::HasKeyword,
            566 => Self::GetIsAliasRef,
            629 => Self::GetVMQuestVariable,
            _ => return None,
        })
    }
}

/// Items of one kind in an inventory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ItemCount {
    /// Items that are carried but not worn.
    pub carried: u32,
    /// Items that are worn.
    pub worn: u32,
}

/// Questions about the game state. The engine implements them, and tests use a fake one.
///
/// The outer `None` always means "not available", and the condition is then reported as unknown. So
/// an engine can implement only the systems that it has, and the defaults answer nothing.
pub trait GameState {
    /// The base record of a reference. For an actor from a leveled list this is the actor record
    /// that was picked.
    fn base_record(&self, _reference: FormId) -> Option<FormId> {
        None
    }

    /// The rank of a reference in a faction. `Some(None)` when the faction is not in its list.
    fn faction_rank(&self, _reference: FormId, _faction: FormId) -> Option<Option<i8>> {
        None
    }

    /// The voice type of a reference. `Some(None)` when it has none.
    fn voice_type(&self, _reference: FormId) -> Option<Option<FormId>> {
        None
    }

    /// Whether the base record of a reference has a keyword. Whether an actor also gets the
    /// keywords of its race is unverified, so return `None` when only the race has it.
    fn has_keyword(&self, _reference: FormId, _keyword: FormId) -> Option<bool> {
        None
    }

    /// How many items of one kind a reference has. The item is never a form list.
    fn item_count(&self, _reference: FormId, _item: FormId) -> Option<ItemCount> {
        None
    }

    /// The entries of a form list, or the record itself when it is no form list.
    fn form_list(&self, _record: FormId) -> Option<Vec<FormId>> {
        None
    }

    /// The highest stage that a quest has reached. A lower stage that is set later does not change
    /// it.
    fn quest_stage(&self, _quest: FormId) -> Option<u16> {
        None
    }

    /// Whether a stage was set at some time. A stage that was skipped is not done.
    fn quest_stage_done(&self, _quest: FormId, _stage: i32) -> Option<bool> {
        None
    }

    /// The reference that fills an alias of a quest. `Some(None)` when the alias is empty.
    fn alias_reference(&self, _quest: FormId, _alias: i32) -> Option<Option<FormId>> {
        None
    }

    /// The value of a script variable of a quest. The name is passed on exactly as authored.
    fn quest_variable(&self, _quest: FormId, _name: &str) -> Option<f32> {
        None
    }

    /// The current value of a global.
    fn global_value(&self, _global: FormId) -> Option<f32> {
        None
    }

    /// Find the reference for a run-on, as [`Facts::run_on`] describes.
    fn run_on(&self, call: Call<'_>) -> Result<Option<FormId>, UnknownReason> {
        Err(UnknownReason::RunOn(call.item.run_on))
    }
}

/// Answers the functions of [`ConditionFunction`] from a [`GameState`].
#[derive(Clone, Copy, Debug)]
pub struct Functions<'a, G: ?Sized>(pub &'a G);

impl<G: GameState + ?Sized> Facts for Functions<'_, G> {
    fn function(&self, call: Call<'_>) -> Result<f32, UnknownReason> {
        let game = self.0;
        let function =
            ConditionFunction::from_number(call.item.function).ok_or(UnknownReason::Function)?;
        let flags = call.item.flags;
        if flags.contains(Flags::USE_ALIASES) || flags.contains(Flags::USE_PACKAGE_DATA) {
            return Err(UnknownReason::Unsettled(
                "whether the alias and package data flags change this function",
            ));
        }
        match function {
            ConditionFunction::GetItemCount => {
                let subject = subject(call)?;
                let mut total = 0_u64;
                for item in expand(game, record(call, 0)?)? {
                    let count = fact(game.item_count(subject, item), "the item count")?;
                    if count.worn > 0 {
                        return Err(UnknownReason::Unsettled("whether worn items are counted"));
                    }
                    total += u64::from(count.carried);
                }
                Ok(whole_number(total))
            }
            ConditionFunction::GetStage => {
                fact(game.quest_stage(record(call, 0)?), "the quest stage").map(f32::from)
            }
            ConditionFunction::GetStageDone => {
                let stage = number(call, 1)?;
                fact(
                    game.quest_stage_done(record(call, 0)?, stage),
                    "whether the quest stage is done",
                )
                .map(truth)
            }
            ConditionFunction::GetInFaction => {
                let rank = game.faction_rank(subject(call)?, record(call, 0)?);
                match fact(rank, "the faction rank")? {
                    Some(rank) if rank < 0 => Err(UnknownReason::Unsettled(
                        "whether a negative rank is membership",
                    )),
                    rank => Ok(truth(rank.is_some())),
                }
            }
            ConditionFunction::GetIsID => {
                let expected = record(call, 0)?;
                let base = fact(game.base_record(subject(call)?), "the base record")?;
                Ok(truth(base == expected))
            }
            ConditionFunction::GetGlobalValue => {
                let global = record(call, 0)?;
                game.global_value(global)
                    .ok_or(UnknownReason::Global(global))
            }
            ConditionFunction::GetIsVoiceType => {
                let expected = record(call, 0)?;
                let voice = fact(game.voice_type(subject(call)?), "the voice type")?;
                let accepted = expand(game, expected)?;
                Ok(truth(voice.is_some_and(|voice| accepted.contains(&voice))))
            }
            ConditionFunction::HasKeyword => fact(
                game.has_keyword(subject(call)?, record(call, 0)?),
                "whether the subject has the keyword",
            )
            .map(truth),
            ConditionFunction::GetIsAliasRef => {
                let quest = call.scope.quest.ok_or(UnknownReason::NoQuest)?;
                let subject = subject(call)?;
                let filled = fact(
                    game.alias_reference(quest, number(call, 0)?),
                    "the reference in the quest alias",
                )?;
                Ok(truth(filled == Some(subject)))
            }
            ConditionFunction::GetVMQuestVariable => {
                let name = parameter(call, 1)
                    .text
                    .as_deref()
                    .ok_or(UnknownReason::ParameterMissing(1))?;
                fact(
                    game.quest_variable(record(call, 0)?, name),
                    "the quest variable",
                )
            }
        }
    }

    fn global(&self, global: FormId) -> Option<f32> {
        self.0.global_value(global)
    }

    fn run_on(&self, call: Call<'_>) -> Result<Option<FormId>, UnknownReason> {
        self.0.run_on(call)
    }
}

/// Name a fact that is not available.
fn fact<T>(answer: Option<T>, name: &'static str) -> Result<T, UnknownReason> {
    answer.ok_or(UnknownReason::Fact(name))
}

/// The reference that the function is about.
fn subject(call: Call<'_>) -> Result<FormId, UnknownReason> {
    call.scope.subject.ok_or(UnknownReason::NoSubject)
}

/// Parameter 0 or 1.
fn parameter(call: Call<'_>, slot: usize) -> &Parameter {
    &call.item.parameters[slot]
}

/// The record that a parameter names.
fn record(call: Call<'_>, slot: usize) -> Result<FormId, UnknownReason> {
    parameter(call, slot)
        .form
        .ok_or(UnknownReason::ParameterMissing(slot))
}

/// The signed number in a parameter.
fn number(call: Call<'_>, slot: usize) -> Result<i32, UnknownReason> {
    parameter(call, slot)
        .raw
        .map(u32::cast_signed)
        .ok_or(UnknownReason::ParameterMissing(slot))
}

/// The records that a parameter stands for: itself, or the entries of a form list.
fn expand(game: &(impl GameState + ?Sized), record: FormId) -> Result<Vec<FormId>, UnknownReason> {
    fact(game.form_list(record), "the form list")
}

/// Condition functions answer yes with 1 and no with 0.
fn truth(yes: bool) -> f32 {
    f32::from(u8::from(yes))
}

/// The comparison is made on 32-bit floats, so a count above 2^24 is rounded.
#[expect(
    clippy::cast_precision_loss,
    reason = "the comparison value is a 32-bit float as well"
)]
fn whole_number(count: u64) -> f32 {
    count as f32
}
