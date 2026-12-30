//! Condition lists over fake facts.

use std::cell::RefCell;
use std::collections::HashMap;

use condition_rules::{
    Call, Comparison, ConditionItem, Facts, Flags, FormId, Operator, Parameter, RunOn, Scope,
    UnknownReason, UnknownReport, Verdict, evaluate, evaluate_until_failed,
};

/// A function that the fake facts answer with [`Fake::answer`].
const KNOWN: u16 = 72;
/// A function that the fake facts do not implement.
const UNKNOWN: u16 = 9999;

const SUBJECT: FormId = FormId(0x14);
const TARGET: FormId = FormId(0x20);
const OTHER: FormId = FormId(0x30);
const QUEST: FormId = FormId(0x40);
const BOTH: Scope = Scope {
    subject: Some(SUBJECT),
    target: Some(TARGET),
    quest: Some(QUEST),
    package: None,
};

/// Fake game state that remembers which references the function was asked about.
#[derive(Default)]
struct Fake {
    answer: f32,
    globals: HashMap<FormId, f32>,
    combat_target: Option<Option<FormId>>,
    asked: RefCell<Vec<Scope>>,
}

impl Facts for Fake {
    fn function(&self, call: Call<'_>) -> Result<f32, UnknownReason> {
        if call.item.function != KNOWN {
            return Err(UnknownReason::Function);
        }
        self.asked.borrow_mut().push(call.scope);
        Ok(self.answer)
    }

    fn global(&self, global: FormId) -> Option<f32> {
        self.globals.get(&global).copied()
    }

    fn run_on(&self, call: Call<'_>) -> Result<Option<FormId>, UnknownReason> {
        match (call.item.run_on, self.combat_target) {
            (RunOn::CombatTarget, Some(found)) => Ok(found),
            _ => Err(UnknownReason::RunOn(call.item.run_on)),
        }
    }
}

/// Fake facts whose function answers `answer`.
fn answering(answer: f32) -> Fake {
    Fake {
        answer,
        ..Fake::default()
    }
}

/// `function == 1`, run on the subject.
fn condition(function: u16) -> ConditionItem {
    ConditionItem {
        function,
        parameters: [Parameter::default(), Parameter::default()],
        operator: Operator::Equal,
        comparison: Comparison::Value(1.0),
        flags: Flags::default(),
        run_on: RunOn::Subject,
        reference: None,
        run_on_argument: -1,
    }
}

/// The only reason in the result of a single condition.
fn reason(item: ConditionItem, scope: Scope, facts: &Fake) -> UnknownReason {
    let result = evaluate(&[item], scope, facts);
    assert_eq!(result.verdict, Verdict::Unknown);
    assert_eq!(result.unknowns.len(), 1);
    result.unknowns[0].reason
}

#[test]
fn a_known_function_is_answered_and_an_unknown_one_is_reported() {
    let facts = answering(1.0);
    let result = evaluate(&[condition(KNOWN), condition(UNKNOWN)], BOTH, &facts);
    assert_eq!(result.verdict, Verdict::Unknown);
    assert_eq!(result.unknowns.len(), 1);
    assert_eq!(
        (result.unknowns[0].position, result.unknowns[0].function),
        (1, UNKNOWN)
    );
    assert_eq!(result.unknowns[0].reason, UnknownReason::Function);
    assert_eq!(
        evaluate(&[condition(KNOWN)], BOTH, &facts).strict(),
        Ok(true)
    );
}

#[test]
fn an_unknown_is_reported_even_when_the_others_decide() {
    let failing = evaluate(
        &[condition(KNOWN), condition(UNKNOWN)],
        BOTH,
        &answering(0.0),
    );
    assert_eq!(
        (failing.verdict, failing.unknowns.len()),
        (Verdict::False, 1)
    );

    let mut either = condition(KNOWN);
    either.flags = Flags::OR;
    let passing = evaluate(&[either, condition(UNKNOWN)], BOTH, &answering(1.0));
    assert_eq!(
        (passing.verdict, passing.unknowns.len()),
        (Verdict::True, 1)
    );

    let message = passing.strict().expect_err("strict accepts no unknown");
    assert!(message.to_string().contains("function 9999"), "{message}");
}

#[test]
fn stopping_at_a_failure_gives_the_same_verdict() {
    // Each condition passes, fails or has no answer, alone or joined to the next one with "or".
    let conditions: Vec<_> = [(KNOWN, 1.0), (KNOWN, 0.0), (UNKNOWN, 1.0)]
        .into_iter()
        .flat_map(|(function, value)| {
            [Flags(0), Flags::OR].map(|flags| ConditionItem {
                flags,
                comparison: Comparison::Value(value),
                ..condition(function)
            })
        })
        .collect();
    let facts = answering(1.0);
    for number in 0..conditions.len().pow(4) {
        let list: Vec<_> = (0..4)
            .map(|place| number / conditions.len().pow(place) % conditions.len())
            .map(|which| conditions[which].clone())
            .collect();
        let all = evaluate(&list, BOTH, &facts);
        let some = evaluate_until_failed(&list, BOTH, &facts);
        assert_eq!(some.verdict, all.verdict, "{list:?}");
        if all.verdict != Verdict::False {
            assert_eq!(some, all);
        }
    }
    assert_eq!(
        evaluate_until_failed(&[], BOTH, &facts).verdict,
        Verdict::True
    );
}

#[test]
fn every_operator_compares_the_answer_with_the_value() {
    // Results for an answer below, equal to and above the value.
    for (number, expected) in [
        (0, [false, true, false]),
        (1, [true, false, true]),
        (2, [false, false, true]),
        (3, [false, true, true]),
        (4, [true, false, false]),
        (5, [true, true, false]),
    ] {
        let mut item = condition(KNOWN);
        item.operator = Operator::from_number(number);
        let results = [0.0, 1.0, 2.0]
            .map(|answer| evaluate(std::slice::from_ref(&item), BOTH, &answering(answer)).strict());
        assert_eq!(results, expected.map(Ok), "operator {number}");
    }
    for number in [6, 7] {
        let mut item = condition(KNOWN);
        item.operator = Operator::from_number(number);
        assert_eq!(
            reason(item, BOTH, &answering(1.0)),
            UnknownReason::Operator(number)
        );
    }
}

#[test]
fn the_or_flag_reaches_the_grouping() {
    // (known OR known) with one passing value each way, then an AND that fails.
    let mut either = condition(KNOWN);
    either.flags = Flags::OR;
    let mut two = condition(KNOWN);
    two.comparison = Comparison::Value(2.0);
    let facts = answering(2.0);
    let passes = |list: &[ConditionItem]| evaluate(list, BOTH, &facts).strict();
    assert_eq!(passes(&[either.clone(), two.clone()]), Ok(true));
    assert_eq!(passes(&[either, two, condition(KNOWN)]), Ok(false));
}

#[test]
fn a_global_supplies_the_comparison_value() {
    let global = FormId(0x5000);
    let mut item = condition(KNOWN);
    item.comparison = Comparison::Global(global);
    let mut facts = answering(3.0);
    assert_eq!(
        reason(item.clone(), BOTH, &facts),
        UnknownReason::Global(global)
    );
    facts.globals.insert(global, 3.0);
    assert_eq!(
        evaluate(std::slice::from_ref(&item), BOTH, &facts).strict(),
        Ok(true)
    );
    facts.globals.insert(global, 4.0);
    assert_eq!(evaluate(&[item], BOTH, &facts).strict(), Ok(false));
}

#[test]
fn a_comparison_value_lost_in_conversion_is_not_zero() {
    let mut item = condition(KNOWN);
    item.comparison = Comparison::Missing;
    assert_eq!(
        reason(item, BOTH, &answering(0.0)),
        UnknownReason::ComparisonMissing
    );
}

#[test]
fn run_on_and_swap_choose_the_references() {
    let combat = |found| Fake {
        combat_target: Some(found),
        ..answering(1.0)
    };
    for (run_on, swap, facts, subject, target) in [
        (0, false, answering(1.0), Some(SUBJECT), Some(TARGET)),
        (0, true, answering(1.0), Some(TARGET), Some(SUBJECT)),
        (1, false, answering(1.0), Some(TARGET), Some(SUBJECT)),
        (1, true, answering(1.0), Some(SUBJECT), Some(TARGET)),
        (2, false, answering(1.0), Some(OTHER), Some(TARGET)),
        (3, false, combat(Some(OTHER)), Some(OTHER), Some(TARGET)),
        (3, false, combat(None), None, Some(TARGET)),
    ] {
        let mut item = condition(KNOWN);
        item.run_on = RunOn::from_number(run_on);
        item.reference = Some(OTHER);
        if swap {
            item.flags = Flags::SWAP_SUBJECT_TARGET;
        }
        assert_eq!(evaluate(&[item], BOTH, &facts).strict(), Ok(true));
        assert_eq!(
            facts.asked.into_inner(),
            [Scope {
                subject,
                target,
                quest: Some(QUEST),
                package: None,
            }],
            "run-on {run_on}, swap {swap}"
        );
    }
}

#[test]
fn a_reference_that_cannot_be_found_is_reported() {
    for number in 3..=8 {
        let mut item = condition(KNOWN);
        item.run_on = RunOn::from_number(number);
        let expected = UnknownReason::RunOn(item.run_on);
        assert_eq!(reason(item, BOTH, &answering(1.0)), expected);
    }
    let mut unnamed = condition(KNOWN);
    unnamed.run_on = RunOn::Reference;
    assert_eq!(
        reason(unnamed, BOTH, &answering(1.0)),
        UnknownReason::ReferenceMissing
    );
}

#[test]
fn a_missing_target_stops_a_swap_but_not_a_plain_call() {
    let alone = Scope {
        subject: Some(SUBJECT),
        target: None,
        quest: None,
        package: None,
    };
    let facts = answering(1.0);
    assert_eq!(
        evaluate(&[condition(KNOWN)], alone, &facts).strict(),
        Ok(true)
    );
    assert_eq!(facts.asked.borrow()[..], [alone]);
    let mut swapped = condition(KNOWN);
    swapped.flags = Flags::SWAP_SUBJECT_TARGET;
    assert_eq!(
        reason(swapped, alone, &facts),
        UnknownReason::SwapWithoutBoth
    );
}

#[test]
fn swap_with_a_subject_replacing_run_on_is_unsettled() {
    for run_on in [
        RunOn::Reference,
        RunOn::CombatTarget,
        RunOn::LinkedReference,
        RunOn::QuestAlias,
        RunOn::PackageData,
        RunOn::EventData,
    ] {
        let mut item = condition(KNOWN);
        item.run_on = run_on;
        item.reference = Some(OTHER);
        item.flags = Flags::SWAP_SUBJECT_TARGET;
        let facts = answering(1.0);
        assert_eq!(
            reason(item, BOTH, &facts),
            UnknownReason::Unsettled("whether the swap applies before or after run-on"),
            "run-on {run_on:?}"
        );
        assert!(facts.asked.borrow().is_empty());
    }
}

#[test]
fn an_unrecognized_run_on_is_reported_as_that_also_with_a_swap() {
    let mut item = condition(KNOWN);
    item.run_on = RunOn::Unrecognized(8);
    item.flags = Flags::SWAP_SUBJECT_TARGET;
    assert_eq!(
        reason(item, BOTH, &answering(1.0)),
        UnknownReason::RunOn(RunOn::Unrecognized(8))
    );
}

#[test]
fn a_value_that_is_not_finite_has_no_comparison() {
    let global = FormId(0x5000);
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for operator in (0..=5).map(Operator::from_number) {
            let mut item = condition(KNOWN);
            item.operator = operator;
            assert_eq!(
                reason(item.clone(), BOTH, &answering(value)),
                UnknownReason::Fact("a finite answer")
            );
            item.comparison = Comparison::Global(global);
            let mut facts = answering(1.0);
            facts.globals.insert(global, value);
            assert_eq!(
                reason(item, BOTH, &facts),
                UnknownReason::Fact("a finite comparison value")
            );
        }
    }
}

#[test]
fn an_empty_list_passes_without_asking() {
    let facts = answering(0.0);
    assert_eq!(evaluate(&[], Scope::default(), &facts).strict(), Ok(true));
    assert!(facts.asked.borrow().is_empty());
}

#[test]
fn the_report_ranks_the_most_frequent_gap_first() {
    let mut report = UnknownReport::default();
    assert!(report.is_empty());
    let facts = answering(1.0);
    for functions in [
        &[UNKNOWN, 5][..],
        &[UNKNOWN, KNOWN][..],
        &[UNKNOWN, UNKNOWN][..],
    ] {
        let list: Vec<_> = functions.iter().map(|number| condition(*number)).collect();
        report.record(&evaluate(&list, BOTH, &facts));
    }
    let ranked: Vec<_> = report
        .ranked()
        .into_iter()
        .map(|(key, count)| (key.function, count))
        .collect();
    assert_eq!(ranked, [(UNKNOWN, 4), (5, 1)]);
}

#[test]
fn facts_work_behind_a_trait_object() {
    let facts: Box<dyn Facts> = Box::new(answering(1.0));
    assert_eq!(
        evaluate(&[condition(KNOWN)], BOTH, &*facts).strict(),
        Ok(true)
    );
}
