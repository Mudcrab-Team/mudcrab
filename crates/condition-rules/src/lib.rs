//! Pure evaluation of Skyrim condition lists (`CTDA`).
//!
//! [`evaluate`] takes a decoded condition list, the references it is about and a source of game
//! facts ([`Facts`]). It answers true, false or unknown ([`Verdict`]). [`Functions`] is such a
//! source: it answers the functions of [`ConditionFunction`] from plain questions about the game
//! ([`GameState`]).
//!
//! **Nothing is guessed.** A condition function that no provider implements, a global that cannot
//! be read or a reference that cannot be found gives [`Verdict::Unknown`] and an entry in
//! [`Evaluation::unknowns`]. It never becomes 0 or false. [`UnknownReport`] counts the entries, so
//! that the most frequent gaps can be closed first. [`Evaluation::strict`] turns any gap into an
//! error, for tests.
//!
//! [`choose_line`] uses the verdicts to find the line that an actor says about a topic.
//!
//! Issues: Mudcrab-Team/mudcrab#580 and Mudcrab-Team/mudcrab#648.

#![forbid(unsafe_code)]
#![warn(missing_docs, clippy::wildcard_enum_match_arm)]

mod dialogue;
mod evaluate;
mod functions;
mod item;
mod report;
mod verdict;

pub use dialogue::{Choice, LineFlags, choose_line};
pub use evaluate::{
    Call, Evaluation, Facts, Scope, Strict, Unknown, UnknownReason, evaluate, evaluate_until_failed,
};
pub use functions::{
    Activity, ConditionFunction, Crimes, Functions, GameState, ItemCount, LifeState, RuntimeQuery,
    Sex, WeatherKind,
};
pub use item::{Comparison, ConditionItem, Flags, FormId, Operator, Parameter, RunOn};
pub use report::{UnknownKey, UnknownReport};
pub use verdict::{Verdict, combine};
