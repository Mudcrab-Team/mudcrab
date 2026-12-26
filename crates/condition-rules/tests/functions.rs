//! The first ten condition functions over a fake game state.

use std::collections::HashMap;

use condition_rules::{
    Call, Comparison, ConditionFunction, ConditionItem, Facts, Flags, FormId, Functions, GameState,
    ItemCount, Operator, Parameter, RunOn, Scope, UnknownReason, evaluate,
};

const ACTOR: FormId = FormId(0x100);
const QUEST: FormId = FormId(0x200);
/// The record that a test asks about.
const RECORD: FormId = FormId(0x300);
const OTHER: FormId = FormId(0x301);
/// A form list with [`RECORD`] and [`OTHER`].
const LIST: FormId = FormId(0x400);

const SCOPE: Scope = Scope {
    subject: Some(ACTOR),
    target: None,
    quest: Some(QUEST),
};

/// Facts about [`ACTOR`] and [`QUEST`]. An absent entry is a fact that is not available.
#[derive(Default)]
struct Game {
    base: Option<FormId>,
    ranks: HashMap<FormId, Option<i8>>,
    voice: Option<Option<FormId>>,
    keywords: HashMap<FormId, bool>,
    items: HashMap<FormId, ItemCount>,
    stage: Option<u16>,
    stages_done: HashMap<i32, bool>,
    aliases: HashMap<i32, Option<FormId>>,
    variables: HashMap<String, f32>,
    globals: HashMap<FormId, f32>,
}

impl GameState for Game {
    fn base_record(&self, reference: FormId) -> Option<FormId> {
        self.base.filter(|_| reference == ACTOR)
    }
    fn faction_rank(&self, reference: FormId, faction: FormId) -> Option<Option<i8>> {
        let rank = self.ranks.get(&faction).copied();
        rank.filter(|_| reference == ACTOR)
    }
    fn voice_type(&self, reference: FormId) -> Option<Option<FormId>> {
        self.voice.filter(|_| reference == ACTOR)
    }
    fn has_keyword(&self, reference: FormId, keyword: FormId) -> Option<bool> {
        let has = self.keywords.get(&keyword).copied();
        has.filter(|_| reference == ACTOR)
    }
    fn item_count(&self, reference: FormId, item: FormId) -> Option<ItemCount> {
        let count = self.items.get(&item).copied();
        count.filter(|_| reference == ACTOR)
    }
    fn form_list(&self, record: FormId) -> Option<Vec<FormId>> {
        Some(if record == LIST {
            vec![RECORD, OTHER]
        } else {
            vec![record]
        })
    }
    fn quest_stage(&self, quest: FormId) -> Option<u16> {
        self.stage.filter(|_| quest == QUEST)
    }
    fn quest_stage_done(&self, quest: FormId, stage: i32) -> Option<bool> {
        let done = self.stages_done.get(&stage).copied();
        done.filter(|_| quest == QUEST)
    }
    fn alias_reference(&self, quest: FormId, alias: i32) -> Option<Option<FormId>> {
        let filled = self.aliases.get(&alias).copied();
        filled.filter(|_| quest == QUEST)
    }
    fn quest_variable(&self, quest: FormId, name: &str) -> Option<f32> {
        let value = self.variables.get(name).copied();
        value.filter(|_| quest == QUEST)
    }
    fn global_value(&self, global: FormId) -> Option<f32> {
        self.globals.get(&global).copied()
    }
}

/// A game state that has no answers at all.
struct Empty;
impl GameState for Empty {}

fn form(id: FormId) -> Parameter {
    Parameter {
        raw: Some(id.0),
        form: Some(id),
        text: None,
    }
}

fn number(value: i32) -> Parameter {
    Parameter {
        raw: Some(value.cast_unsigned()),
        ..Parameter::default()
    }
}

fn text(value: &str) -> Parameter {
    Parameter {
        text: Some(value.to_owned()),
        ..Parameter::default()
    }
}

fn condition(function: u16, first: Parameter, second: Parameter) -> ConditionItem {
    ConditionItem {
        function,
        parameters: [first, second],
        operator: Operator::Equal,
        comparison: Comparison::Value(1.0),
        flags: Flags::default(),
        run_on: RunOn::Subject,
        reference: None,
        run_on_argument: -1,
    }
}

/// Answer of a function with one parameter.
fn ask(game: &Game, function: u16, first: Parameter) -> Result<f32, UnknownReason> {
    ask_both(game, function, first, Parameter::default())
}

fn ask_both(
    game: &Game,
    function: u16,
    first: Parameter,
    second: Parameter,
) -> Result<f32, UnknownReason> {
    let item = condition(function, first, second);
    Functions(game).function(Call {
        item: &item,
        scope: SCOPE,
    })
}

/// One well-formed condition for each of the ten functions.
fn all_ten() -> Vec<ConditionItem> {
    let none = Parameter::default;
    vec![
        condition(47, form(RECORD), none()),
        condition(58, form(QUEST), none()),
        condition(59, form(QUEST), number(10)),
        condition(71, form(RECORD), none()),
        condition(72, form(RECORD), none()),
        condition(74, form(RECORD), none()),
        condition(426, form(RECORD), none()),
        condition(560, form(RECORD), none()),
        condition(566, number(3), none()),
        condition(629, form(QUEST), text("::Ready_var")),
    ]
}

#[test]
fn get_is_id_compares_the_base_record() {
    let game = Game {
        base: Some(RECORD),
        ..Game::default()
    };
    assert_eq!(ask(&game, 72, form(RECORD)), Ok(1.0));
    assert_eq!(ask(&game, 72, form(OTHER)), Ok(0.0));
    // The reference itself is not its base record.
    assert_eq!(ask(&game, 72, form(ACTOR)), Ok(0.0));
}

#[test]
fn get_stage_and_get_stage_done_read_the_quest() {
    let game = Game {
        stage: Some(200),
        stages_done: HashMap::from([(10, true), (20, false)]),
        ..Game::default()
    };
    assert_eq!(ask(&game, 58, form(QUEST)), Ok(200.0));
    assert_eq!(ask_both(&game, 59, form(QUEST), number(10)), Ok(1.0));
    // Stage 20 was skipped, although the quest is past it.
    assert_eq!(ask_both(&game, 59, form(QUEST), number(20)), Ok(0.0));
}

#[test]
fn get_in_faction_accepts_rank_zero_and_reports_a_negative_rank() {
    let game = Game {
        ranks: HashMap::from([(RECORD, Some(0)), (OTHER, None), (LIST, Some(-1))]),
        ..Game::default()
    };
    assert_eq!(ask(&game, 71, form(RECORD)), Ok(1.0));
    assert_eq!(ask(&game, 71, form(OTHER)), Ok(0.0));
    assert!(matches!(
        ask(&game, 71, form(LIST)),
        Err(UnknownReason::Unsettled(_))
    ));
}

#[test]
fn get_global_value_reads_the_global() {
    let game = Game {
        globals: HashMap::from([(RECORD, 2.5)]),
        ..Game::default()
    };
    assert_eq!(ask(&game, 74, form(RECORD)), Ok(2.5));
    assert_eq!(
        ask(&game, 74, form(OTHER)),
        Err(UnknownReason::Global(OTHER))
    );
}

#[test]
fn get_is_voice_type_accepts_one_type_or_a_list() {
    let speaking = |voice| Game {
        voice: Some(voice),
        ..Game::default()
    };
    assert_eq!(ask(&speaking(Some(OTHER)), 426, form(OTHER)), Ok(1.0));
    assert_eq!(ask(&speaking(Some(OTHER)), 426, form(RECORD)), Ok(0.0));
    assert_eq!(ask(&speaking(Some(OTHER)), 426, form(LIST)), Ok(1.0));
    assert_eq!(ask(&speaking(Some(QUEST)), 426, form(LIST)), Ok(0.0));
    assert_eq!(ask(&speaking(None), 426, form(LIST)), Ok(0.0));
}

#[test]
fn has_keyword_answers_yes_and_no() {
    let game = Game {
        keywords: HashMap::from([(RECORD, true), (OTHER, false)]),
        ..Game::default()
    };
    assert_eq!(ask(&game, 560, form(RECORD)), Ok(1.0));
    assert_eq!(ask(&game, 560, form(OTHER)), Ok(0.0));
}

#[test]
fn get_item_count_adds_up_a_list_and_reports_worn_items() {
    let count = |carried, worn| ItemCount { carried, worn };
    let mut game = Game {
        items: HashMap::from([(RECORD, count(3, 0)), (OTHER, count(4, 0))]),
        ..Game::default()
    };
    assert_eq!(ask(&game, 47, form(RECORD)), Ok(3.0));
    assert_eq!(ask(&game, 47, form(LIST)), Ok(7.0));
    game.items.insert(OTHER, count(4, 1));
    assert_eq!(ask(&game, 47, form(RECORD)), Ok(3.0));
    assert!(matches!(
        ask(&game, 47, form(LIST)),
        Err(UnknownReason::Unsettled(_))
    ));
}

#[test]
fn get_is_alias_ref_compares_the_filled_reference() {
    let game = Game {
        aliases: HashMap::from([(0, Some(ACTOR)), (1, Some(OTHER)), (2, None)]),
        ..Game::default()
    };
    assert_eq!(ask(&game, 566, number(0)), Ok(1.0));
    assert_eq!(ask(&game, 566, number(1)), Ok(0.0));
    assert_eq!(ask(&game, 566, number(2)), Ok(0.0));
}

#[test]
fn get_vm_quest_variable_passes_the_authored_name() {
    let game = Game {
        variables: HashMap::from([("::Ready_var".to_owned(), 4.0)]),
        ..Game::default()
    };
    assert_eq!(
        ask_both(&game, 629, form(QUEST), text("::Ready_var")),
        Ok(4.0)
    );
    assert!(matches!(
        ask_both(&game, 629, form(QUEST), text("Other")),
        Err(UnknownReason::Fact(_))
    ));
}

#[test]
fn a_missing_fact_is_never_answered_as_zero() {
    let items = all_ten();
    let result = evaluate(&items, SCOPE, &Functions(&Empty));
    assert_eq!(result.unknowns.len(), items.len());
    for unknown in result.unknowns {
        assert!(
            matches!(
                unknown.reason,
                UnknownReason::Fact(_) | UnknownReason::Global(_)
            ),
            "{unknown:?}"
        );
    }
}

#[test]
fn a_missing_parameter_is_reported() {
    for mut item in all_ten() {
        // The answer must name the slot that was emptied.
        for slot in 0..2 {
            let used = item.parameters[slot] != Parameter::default();
            let kept = std::mem::take(&mut item.parameters[slot]);
            let result = Functions(&Empty).function(Call {
                item: &item,
                scope: SCOPE,
            });
            if used {
                assert_eq!(result, Err(UnknownReason::ParameterMissing(slot)));
            }
            item.parameters[slot] = kept;
        }
    }
}

#[test]
fn a_missing_subject_or_quest_is_reported() {
    let nobody = Scope {
        subject: None,
        ..SCOPE
    };
    let no_quest = Scope {
        quest: None,
        ..SCOPE
    };
    for item in &all_ten() {
        let about_subject = [47, 71, 72, 426, 560, 566].contains(&item.function);
        let answer = Functions(&Empty).function(Call {
            item,
            scope: nobody,
        });
        assert_eq!(answer == Err(UnknownReason::NoSubject), about_subject);
        let answer = Functions(&Empty).function(Call {
            item,
            scope: no_quest,
        });
        assert_eq!(
            answer == Err(UnknownReason::NoQuest),
            item.function == 566,
            "{item:?}"
        );
    }
}

#[test]
fn the_alias_and_package_data_flags_are_reported() {
    for flags in [Flags::USE_ALIASES, Flags::USE_PACKAGE_DATA] {
        for mut item in all_ten() {
            item.flags = flags;
            let answer = Functions(&Empty).function(Call {
                item: &item,
                scope: SCOPE,
            });
            assert!(matches!(answer, Err(UnknownReason::Unsettled(_))));
        }
    }
}

#[test]
fn exactly_ten_functions_are_answered() {
    let known: Vec<u16> = (0..=u16::MAX)
        .filter(|function| ConditionFunction::from_number(*function).is_some())
        .collect();
    let tested: Vec<u16> = all_ten().iter().map(|item| item.function).collect();
    assert_eq!(known, tested);
    assert_eq!(
        ask(&Game::default(), 73, form(RECORD)),
        Err(UnknownReason::Function)
    );
}

#[test]
fn a_list_uses_the_functions_and_a_global_comparison() {
    let game = Game {
        base: Some(RECORD),
        stage: Some(30),
        globals: HashMap::from([(OTHER, 20.0)]),
        ..Game::default()
    };
    let is_id = condition(72, form(RECORD), Parameter::default());
    let mut past_stage = condition(58, form(QUEST), Parameter::default());
    past_stage.operator = Operator::GreaterOrEqual;
    past_stage.comparison = Comparison::Global(OTHER);
    let result = evaluate(&[is_id, past_stage], SCOPE, &Functions(&game));
    assert_eq!(result.strict(), Ok(true));
}
