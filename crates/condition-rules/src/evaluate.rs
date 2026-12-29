//! Evaluation of a condition list over a source of facts.

use std::fmt;

use crate::item::{Comparison, ConditionItem, Flags, FormId, RunOn};
use crate::verdict::{Verdict, combine};

/// What a condition list is about. `None` means that there is none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    /// The quest that owns the conditions. Alias numbers belong to it.
    pub quest: Option<FormId>,
    /// The reference that the conditions are checked for.
    pub subject: Option<FormId>,
    /// The other reference, for example the one that a spell hits.
    pub target: Option<FormId>,
    /// The package that owns the conditions. The numbers of package data belong to it.
    pub package: Option<FormId>,
}

/// One question to the game: the answer of a condition function.
#[derive(Clone, Copy, Debug)]
pub struct Call<'a> {
    /// The condition. Its flags tell how to read the parameters: a provider that does not handle
    /// [`Flags::USE_ALIASES`] or [`Flags::USE_PACKAGE_DATA`] must answer with an
    /// [`UnknownReason`] when one is set.
    pub item: &'a ConditionItem,
    /// The references after run-on and swap. What a missing one means depends on the function.
    pub scope: Scope,
}

/// Source of game facts. The engine implements it, and tests use a fake one.
///
/// An implementation that has no answer returns an [`UnknownReason`]. It must not make up a number.
pub trait Facts {
    /// Answer a condition function. Return [`UnknownReason::Function`] for one that is not
    /// implemented.
    fn function(&self, call: Call<'_>) -> Result<f32, UnknownReason>;

    /// Read the current value of a global. `None` when it cannot be read.
    fn global(&self, global: FormId) -> Option<f32>;

    /// Find the reference for a run-on other than subject, target and reference, which the
    /// evaluator resolves itself. `Ok(None)` states that there is none, for example that the
    /// subject has no combat target. The default finds nothing and says so.
    fn run_on(&self, call: Call<'_>) -> Result<Option<FormId>, UnknownReason> {
        Err(UnknownReason::RunOn(call.item.run_on))
    }
}

/// Why a condition has no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UnknownReason {
    /// No provider implements the function.
    Function,
    /// The function is implemented, but this fact is not available. The text names the fact.
    Fact(&'static str),
    /// The function needs a subject, but there is none. The retail result is unverified, so none is
    /// assumed.
    NoSubject,
    /// The function needs the quest that owns the conditions, but there is none.
    NoQuest,
    /// This parameter, 0 or 1, did not survive conversion.
    ParameterMissing(usize),
    /// The facts are available, but the rule for this case is unverified. The text names the open
    /// question.
    Unsettled(&'static str),
    /// A global, in the comparison or asked for by the function, cannot be read.
    Global(FormId),
    /// The authored comparison value did not survive conversion.
    ComparisonMissing,
    /// The comparison operator has no known meaning.
    Operator(u8),
    /// The reference that the condition runs on cannot be determined.
    RunOn(RunOn),
    /// The condition names a reference that did not survive conversion.
    ReferenceMissing,
    /// Subject and target change places, but one of them is missing. The retail result is
    /// unverified, so none is assumed.
    SwapWithoutBoth,
}

impl fmt::Display for UnknownReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Function => write!(f, "the function is not implemented"),
            Self::Fact(fact) => write!(f, "{fact} is not available"),
            Self::NoSubject => write!(f, "there is no subject"),
            Self::NoQuest => write!(f, "there is no quest that owns the conditions"),
            Self::ParameterMissing(slot) => write!(f, "parameter {slot} is missing"),
            Self::Unsettled(question) => write!(f, "it is not settled {question}"),
            Self::Global(FormId(id)) => write!(f, "global {id:08X} cannot be read"),
            Self::ComparisonMissing => write!(f, "the comparison value is missing"),
            Self::Operator(number) => write!(f, "comparison operator {number} is not known"),
            Self::RunOn(run_on) => write!(f, "run-on {run_on:?} cannot be resolved"),
            Self::ReferenceMissing => write!(f, "the named reference is missing"),
            Self::SwapWithoutBoth => write!(f, "swap without both a subject and a target"),
        }
    }
}

/// One condition that could not be answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Unknown {
    /// Position of the condition in its list, from 0.
    pub position: usize,
    /// Number of the condition function.
    pub function: u16,
    /// What was missing.
    pub reason: UnknownReason,
}

/// Result of a condition list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evaluation {
    /// Whether the list passes.
    pub verdict: Verdict,
    /// Every condition without an answer, also when the others decide the verdict.
    pub unknowns: Vec<Unknown>,
}

/// Error of [`Evaluation::strict`]: a list with conditions that could not be answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Strict(pub Vec<Unknown>);

impl fmt::Display for Strict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "conditions without an answer:")?;
        for unknown in &self.0 {
            write!(
                f,
                " [{}] function {}: {};",
                unknown.position, unknown.function, unknown.reason
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for Strict {}

impl Evaluation {
    /// The plain answer, for tests. Fails on any unanswered condition, also on one that did not
    /// change the verdict.
    pub fn strict(self) -> Result<bool, Strict> {
        match self.verdict {
            Verdict::True if self.unknowns.is_empty() => Ok(true),
            Verdict::False if self.unknowns.is_empty() => Ok(false),
            Verdict::True | Verdict::False | Verdict::Unknown => Err(Strict(self.unknowns)),
        }
    }
}

/// Evaluate a condition list. An empty list passes.
///
/// Every condition is asked, also when an earlier one already decides the list, so that the report
/// of unknown conditions is complete.
pub fn evaluate(list: &[ConditionItem], scope: Scope, facts: &(impl Facts + ?Sized)) -> Evaluation {
    let mut unknowns = Vec::new();
    let verdict = combine(list.iter().enumerate().map(|(position, item)| {
        let verdict = match check(item, scope, facts) {
            Ok(passes) => Verdict::from(passes),
            Err(reason) => {
                unknowns.push(Unknown {
                    position,
                    function: item.function,
                    reason,
                });
                Verdict::Unknown
            }
        };
        (verdict, item.flags.contains(Flags::OR))
    }));
    Evaluation { verdict, unknowns }
}

/// Evaluate a condition list up to the first block that certainly fails.
///
/// The verdict is the one of [`evaluate`]. A list that fails has an incomplete report: it is for
/// callers that ask many lists, most of which fail.
pub fn evaluate_until_failed(
    list: &[ConditionItem],
    scope: Scope,
    facts: &(impl Facts + ?Sized),
) -> Evaluation {
    let mut whole = Evaluation {
        verdict: Verdict::True,
        unknowns: Vec::new(),
    };
    let mut asked = 0;
    for block in list.split_inclusive(|item| !item.flags.contains(Flags::OR)) {
        let Evaluation { verdict, unknowns } = evaluate(block, scope, facts);
        whole.verdict = whole.verdict.and(verdict);
        whole
            .unknowns
            .extend(unknowns.into_iter().map(|unknown| Unknown {
                position: asked + unknown.position,
                ..unknown
            }));
        if verdict == Verdict::False {
            break;
        }
        asked += block.len();
    }
    whole
}

/// Answer one condition.
fn check(
    item: &ConditionItem,
    scope: Scope,
    facts: &(impl Facts + ?Sized),
) -> Result<bool, UnknownReason> {
    let scope = resolve_scope(item, scope, facts)?;
    // The function comes first, so that one without a provider is always reported as that.
    let answer = facts.function(Call { item, scope })?;
    let expected = match item.comparison {
        Comparison::Value(value) => value,
        Comparison::Global(global) => facts.global(global).ok_or(UnknownReason::Global(global))?,
        Comparison::Missing => return Err(UnknownReason::ComparisonMissing),
    };
    // A script can store NaN or infinity in a global. NaN differs from every number, so comparing it
    // would give a definite answer that nobody wrote.
    if !answer.is_finite() {
        return Err(UnknownReason::Fact("a finite answer"));
    }
    if !expected.is_finite() {
        return Err(UnknownReason::Fact("a finite comparison value"));
    }
    item.operator
        .compare(answer, expected)
        .map_err(UnknownReason::Operator)
}

/// Apply run-on and swap.
///
/// Run-on target makes the target the subject and the subject the target. Every other run-on
/// replaces only the subject. Combining swap with a subject-replacing run-on is unsettled because
/// no in-game test has confirmed whether swap applies before or after run-on.
fn resolve_scope(
    item: &ConditionItem,
    scope: Scope,
    facts: &(impl Facts + ?Sized),
) -> Result<Scope, UnknownReason> {
    if item.flags.contains(Flags::SWAP_SUBJECT_TARGET)
        && !matches!(
            item.run_on,
            RunOn::Subject | RunOn::Target | RunOn::Unrecognized(_)
        )
    {
        return Err(UnknownReason::Unsettled(
            "whether the swap applies before or after run-on",
        ));
    }
    let resolved = match item.run_on {
        RunOn::Subject => scope,
        RunOn::Target => Scope {
            subject: scope.target,
            target: scope.subject,
            ..scope
        },
        RunOn::Reference => Scope {
            subject: Some(item.reference.ok_or(UnknownReason::ReferenceMissing)?),
            ..scope
        },
        RunOn::CombatTarget
        | RunOn::LinkedReference
        | RunOn::QuestAlias
        | RunOn::PackageData
        | RunOn::EventData => Scope {
            subject: facts.run_on(Call { item, scope })?,
            ..scope
        },
        RunOn::Unrecognized(_) => return Err(UnknownReason::RunOn(item.run_on)),
    };
    if !item.flags.contains(Flags::SWAP_SUBJECT_TARGET) {
        return Ok(resolved);
    }
    match resolved {
        Scope {
            subject: Some(subject),
            target: Some(target),
            ..
        } => Ok(Scope {
            subject: Some(target),
            target: Some(subject),
            ..resolved
        }),
        Scope { .. } => Err(UnknownReason::SwapWithoutBoth),
    }
}
