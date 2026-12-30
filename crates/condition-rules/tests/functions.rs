//! The condition functions over a fake game state.

use std::collections::HashMap;

use condition_rules::{
    Activity, Call, Comparison, ConditionFunction, ConditionItem, Crimes, Facts, Flags, FormId,
    Functions, GameState, ItemCount, LifeState, Operator, Parameter, RunOn, Scope, Sex,
    UnknownReason, WeatherKind, evaluate,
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
    package: Some(RECORD),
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

/// One well-formed condition for each function, by number.
fn every_function() -> Vec<ConditionItem> {
    let none = Parameter::default;
    vec![
        condition(682, form(RECORD), none()),
        condition(722, form(RECORD), none()),
        condition(117, form(RECORD), none()),
        condition(132, form(RECORD), none()),
        condition(444, form(RECORD), none()),
        condition(699, form(RECORD), none()),
        condition(223, form(RECORD), none()),
        condition(604, number(1), number(0)),
        condition(278, form(RECORD), none()),
        condition(611, number(1), none()),
        condition(432, number(31), none()),
        condition(555, none(), none()),
        condition(391, none(), none()),
        condition(616, none(), none()),
        condition(487, none(), none()),
        condition(99, form(OTHER), none()),
        condition(584, form(OTHER), number(i32::from(b'Z'))),
        condition(180, form(OTHER), number(0)),
        condition(639, form(OTHER), number(1)),
        condition(6, number(90), none()),
        condition(353, none(), none()),
        condition(641, none(), none()),
        condition(698, none(), none()),
        condition(731, none(), none()),
        condition(5, none(), none()),
        condition(157, none(), none()),
        condition(491, none(), none()),
        condition(203, none(), none()),
        condition(470, none(), none()),
        condition(323, none(), none()),
        condition(589, none(), none()),
        condition(513, none(), none()),
        condition(707, form(RECORD), none()),
        condition(627, none(), none()),
        condition(499, none(), none()),
        condition(91, none(), none()),
        condition(274, none(), none()),
        condition(226, none(), none()),
        condition(227, none(), none()),
        condition(706, none(), none()),
        condition(108, none(), none()),
        condition(398, none(), none()),
        condition(644, none(), none()),
        condition(163, form(RECORD), none()),
        condition(162, form(OTHER), none()),
        condition(408, form(OTHER), none()),
        condition(1, form(RECORD), none()),
        condition(14, number(1), none()),
        condition(18, none(), none()),
        condition(35, none(), none()),
        condition(46, none(), none()),
        condition(47, form(RECORD), none()),
        condition(48, none(), none()),
        condition(56, form(RECORD), none()),
        condition(58, form(RECORD), none()),
        condition(59, form(QUEST), number(10)),
        condition(67, form(RECORD), none()),
        condition(69, form(RECORD), none()),
        condition(70, number(1), none()),
        condition(71, form(RECORD), none()),
        condition(72, form(RECORD), none()),
        condition(73, form(RECORD), none()),
        condition(74, form(RECORD), none()),
        condition(77, none(), none()),
        condition(80, none(), none()),
        condition(84, form(RECORD), none()),
        condition(130, form(RECORD), none()),
        condition(131, number(1), none()),
        condition(136, form(RECORD), none()),
        condition(159, none(), none()),
        condition(145, none(), none()),
        condition(161, form(RECORD), none()),
        condition(185, none(), none()),
        condition(214, form(RECORD), none()),
        condition(255, none(), none()),
        condition(277, number(1), none()),
        condition(503, none(), none()),
        condition(563, form(RECORD), none()),
        condition(591, form(RECORD), form(OTHER)),
        condition(592, form(RECORD), form(OTHER)),
        condition(600, number(1), form(OTHER)),
        condition(601, number(1), form(OTHER)),
        condition(631, none(), none()),
        condition(640, number(24), none()),
        condition(704, none(), none()),
        condition(715, none(), none()),
        condition(125, none(), none()),
        condition(596, number(0), form(RECORD)),
        condition(613, number(1), none()),
        condition(630, form(RECORD), text("::Open_var")),
        condition(181, number(1), number(0)),
        condition(182, form(RECORD), none()),
        condition(237, none(), none()),
        condition(249, none(), none()),
        condition(258, form(OTHER), form(RECORD)),
        condition(259, form(OTHER), none()),
        condition(264, form(RECORD), none()),
        condition(300, none(), none()),
        condition(310, form(RECORD), none()),
        condition(354, none(), none()),
        condition(359, form(RECORD), none()),
        condition(360, number(1), none()),
        condition(362, number(0), none()),
        condition(365, none(), none()),
        condition(372, form(RECORD), none()),
        condition(403, form(RECORD), none()),
        condition(426, form(RECORD), none()),
        condition(448, form(RECORD), number(0)),
        condition(543, form(RECORD), none()),
        condition(550, form(RECORD), number(2)),
        condition(560, form(RECORD), none()),
        condition(561, form(RECORD), none()),
        condition(562, form(RECORD), none()),
        condition(565, form(RECORD), none()),
        condition(566, number(1), none()),
        condition(567, number(1), none()),
        condition(576, number(1), none()),
        condition(579, form(RECORD), none()),
        condition(597, number(1), none()),
        condition(605, number(1), form(RECORD)),
        condition(606, form(RECORD), form(OTHER)),
        condition(610, number(1), form(RECORD)),
        condition(629, form(QUEST), text("::Ready_var")),
        condition(650, form(OTHER), number(0)),
        condition(651, form(RECORD), none()),
        condition(659, none(), none()),
        condition(32, form(OTHER), none()),
        condition(62, none(), none()),
        condition(75, none(), none()),
        condition(149, form(RECORD), none()),
        condition(248, form(RECORD), none()),
        condition(266, none(), none()),
        condition(289, number(1), none()),
        condition(375, number(0), none()),
        condition(376, form(RECORD), none()),
        condition(459, form(RECORD), none()),
        condition(720, form(OTHER), none()),
        condition(0, none(), none()),
        condition(25, none(), none()),
        condition(49, none(), none()),
        condition(50, none(), none()),
        condition(61, none(), none()),
        condition(101, none(), none()),
        condition(127, none(), none()),
        condition(144, none(), none()),
        condition(244, none(), none()),
        condition(263, none(), none()),
        condition(286, none(), none()),
        condition(313, none(), none()),
        condition(314, none(), none()),
        condition(327, none(), none()),
        condition(329, none(), none()),
        condition(402, none(), none()),
        condition(415, none(), none()),
        condition(453, none(), none()),
        condition(568, none(), none()),
        condition(569, none(), none()),
        condition(574, none(), none()),
        condition(580, none(), none()),
        condition(590, none(), none()),
        condition(594, none(), none()),
        condition(632, none(), none()),
        condition(633, none(), none()),
        condition(635, none(), none()),
        condition(656, none(), none()),
        condition(672, none(), none()),
        condition(673, none(), none()),
        condition(700, none(), none()),
        condition(701, none(), none()),
        condition(702, none(), none()),
        condition(714, none(), none()),
        condition(730, none(), none()),
        condition(102, none(), none()),
        condition(103, none(), none()),
        condition(288, none(), none()),
        condition(358, none(), none()),
        condition(430, none(), none()),
        condition(570, number(0), none()),
        condition(612, number(3), none()),
        condition(623, none(), none()),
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
    let items = every_function();
    let result = evaluate(&items, SCOPE, &Functions(&Empty));
    // GetIsReference compares two known references, so it needs no fact.
    assert_eq!(result.unknowns.len(), items.len() - 1);
    assert!(result.unknowns.iter().all(|gap| gap.function != 136));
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
    for mut item in every_function() {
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
    for item in &every_function() {
        let about_subject = ![
            18, 56, 58, 59, 62, 74, 75, 77, 84, 130, 131, 149, 248, 266, 543, 550, 576, 605, 606,
            610, 629, 659, 591, 592, 600, 601, 630, 358, 612, 117, 132, 391,
        ]
        .contains(&item.function);
        let answer = Functions(&Empty).function(Call {
            item,
            scope: nobody,
        });
        assert_eq!(
            answer == Err(UnknownReason::NoSubject),
            about_subject,
            "{item:?}"
        );
        let answer = Functions(&Empty).function(Call {
            item,
            scope: no_quest,
        });
        assert_eq!(
            answer == Err(UnknownReason::NoQuest),
            [181, 360, 566, 567, 600, 601, 604, 605, 610].contains(&item.function),
            "{item:?}"
        );
    }
}

#[test]
fn the_alias_and_package_data_flags_are_reported() {
    for flags in [Flags::USE_ALIASES, Flags::USE_PACKAGE_DATA] {
        for mut item in every_function() {
            item.flags = flags;
            let answer = Functions(&Empty).function(Call {
                item: &item,
                scope: SCOPE,
            });
            // The flags change a reference parameter. They cannot matter without a parameter, or
            // for one that is the number of an alias anyway. For the others their effect is open.
            let named = [1, 32, 99, 180, 584, 136, 258, 259, 403, 630, 639, 650, 720];
            let without = [46, 391, 555, 616, 487, 255, 566, 604, 605];
            if named.contains(&item.function) || without.contains(&item.function) {
                assert!(matches!(answer, Err(UnknownReason::Fact(_))), "{item:?}");
            } else {
                assert!(
                    matches!(answer, Err(UnknownReason::Unsettled(_))),
                    "{item:?}"
                );
            }
        }
    }
}

#[test]
fn exactly_the_tested_functions_are_answered() {
    let known: Vec<u16> = (0..=u16::MAX)
        .filter(|function| ConditionFunction::from_number(*function).is_some())
        .collect();
    let mut tested: Vec<u16> = every_function().iter().map(|item| item.function).collect();
    tested.sort_unstable();
    assert_eq!(known, tested);
    assert_eq!(
        ask(&Game::default(), 9999, form(RECORD)),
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

/// Facts about [`ACTOR`] for the functions after the first ten.
struct World;

impl GameState for World {
    fn alias_reference(&self, quest: FormId, alias: i32) -> Option<Option<FormId>> {
        (quest == QUEST).then_some(match alias {
            1 => Some(ACTOR),
            2 => Some(OTHER),
            _ => None,
        })
    }
    fn alias_location(&self, quest: FormId, alias: i32) -> Option<Option<FormId>> {
        (quest == QUEST).then_some(match alias {
            1 => Some(RECORD),
            2 => Some(OTHER),
            _ => None,
        })
    }
    fn form_list(&self, record: FormId) -> Option<Vec<FormId>> {
        Game::default().form_list(record)
    }
    fn faction_rank(&self, reference: FormId, faction: FormId) -> Option<Option<i8>> {
        (reference == ACTOR).then_some((faction == RECORD).then_some(3))
    }
    fn distance(&self, from: FormId, to: FormId) -> Option<f32> {
        (from == ACTOR && to == OTHER).then_some(128.5)
    }
    fn actor_value(&self, reference: FormId, value: i32) -> Option<f32> {
        (reference == ACTOR && value == 24).then_some(75.0)
    }
    fn hour(&self) -> Option<f32> {
        Some(13.5)
    }
    fn random_percent(&self) -> Option<f32> {
        Some(42.0)
    }
    fn is_disabled(&self, reference: FormId) -> Option<bool> {
        Some(reference != ACTOR)
    }
    fn is_dead(&self, reference: FormId) -> Option<bool> {
        Some(reference == ACTOR)
    }
    fn race(&self, reference: FormId) -> Option<Option<FormId>> {
        (reference == ACTOR).then_some(Some(RECORD))
    }
    fn sex(&self, reference: FormId) -> Option<Sex> {
        match reference {
            ACTOR => Some(Sex::Male),
            FormId(0x14) => Some(Sex::Female),
            _ => None,
        }
    }
    fn sitting(&self, reference: FormId) -> Option<u8> {
        (reference == ACTOR).then_some(3)
    }
    fn is_talking_to_player(&self, reference: FormId) -> Option<bool> {
        Some(reference == ACTOR)
    }
    fn cell(&self, reference: FormId) -> Option<FormId> {
        (reference == ACTOR).then_some(RECORD)
    }
    fn worldspace(&self, reference: FormId) -> Option<Option<FormId>> {
        (reference == ACTOR).then_some(Some(OTHER))
    }
    fn is_in_location(&self, reference: FormId, location: FormId) -> Option<bool> {
        (reference == ACTOR).then_some(location == RECORD)
    }
    fn is_placed_in_location(&self, reference: FormId, location: FormId) -> Option<bool> {
        (reference == ACTOR).then_some(location == OTHER)
    }
    fn location_has_keyword(&self, reference: FormId, keyword: FormId) -> Option<bool> {
        (reference == ACTOR).then_some(keyword == RECORD)
    }
    fn location_keyword_data(&self, location: FormId, keyword: FormId) -> Option<f32> {
        (location == RECORD && keyword == OTHER).then_some(7.0)
    }
    fn has_reference_type(&self, reference: FormId, kind: FormId) -> Option<bool> {
        (reference == ACTOR).then_some(kind == RECORD)
    }
    fn is_equipped(&self, reference: FormId, item: FormId) -> Option<bool> {
        (reference == ACTOR).then_some(item == OTHER)
    }
    fn equipped_item_type(&self, reference: FormId, source: i32) -> Option<u8> {
        (reference == ACTOR && source == 1).then_some(5)
    }
    fn equipped_shout(&self, reference: FormId) -> Option<Option<FormId>> {
        (reference == ACTOR).then_some(Some(RECORD))
    }
    fn has_spell(&self, reference: FormId, spell: FormId) -> Option<bool> {
        (reference == ACTOR).then_some(spell == RECORD)
    }
    fn has_perk(&self, reference: FormId, perk: FormId) -> Option<bool> {
        (reference == ACTOR).then_some(perk == RECORD)
    }
    fn relationship_rank(&self, reference: FormId, other: FormId) -> Option<i8> {
        (reference == ACTOR && other == OTHER).then_some(-4)
    }
    fn is_quest_running(&self, quest: FormId) -> Option<bool> {
        Some(quest == QUEST)
    }
    fn is_quest_completed(&self, quest: FormId) -> Option<bool> {
        Some(quest != QUEST)
    }
    fn is_scene_action_complete(&self, scene: FormId, action: i32) -> Option<bool> {
        (scene == RECORD).then_some(action == 2)
    }
    fn is_tempering_enchanted_item(&self) -> Option<bool> {
        Some(true)
    }
    fn event_data(&self, parameters: &[Parameter; 2]) -> Option<f32> {
        (parameters[1].form == Some(OTHER)).then_some(1.0)
    }
}

fn ask_world(item: &ConditionItem) -> Result<f32, UnknownReason> {
    Functions(&World).function(Call { item, scope: SCOPE })
}

#[test]
fn every_later_function_passes_its_own_fact_through() {
    let none = Parameter::default;
    let vectors = [
        (1, form(OTHER), none(), 128.5),
        (14, number(24), none(), 75.0),
        (18, none(), none(), 13.5),
        (35, none(), none(), 0.0),
        (46, none(), none(), 1.0),
        (56, form(QUEST), none(), 1.0),
        (56, form(OTHER), none(), 0.0),
        (67, form(RECORD), none(), 1.0),
        (67, form(OTHER), none(), 0.0),
        (69, form(RECORD), none(), 1.0),
        (69, form(OTHER), none(), 0.0),
        (70, number(0), none(), 1.0),
        (70, number(1), none(), 0.0),
        (73, form(RECORD), none(), 3.0),
        // Not in the faction.
        (73, form(OTHER), none(), -1.0),
        (77, none(), none(), 42.0),
        // The player is asked, not the subject.
        (131, number(1), none(), 1.0),
        (131, number(0), none(), 0.0),
        (136, form(ACTOR), none(), 1.0),
        (136, form(OTHER), none(), 0.0),
        (159, none(), none(), 3.0),
        (182, form(OTHER), none(), 1.0),
        (182, form(RECORD), none(), 0.0),
        (182, form(LIST), none(), 1.0),
        (249, none(), none(), 1.0),
        (264, form(RECORD), none(), 1.0),
        (264, form(OTHER), none(), 0.0),
        (310, form(OTHER), none(), 1.0),
        (310, form(RECORD), none(), 0.0),
        (310, form(LIST), none(), 1.0),
        (359, form(RECORD), none(), 1.0),
        (359, form(OTHER), none(), 0.0),
        (360, number(1), none(), 1.0),
        (360, number(2), none(), 0.0),
        (403, form(OTHER), none(), -4.0),
        (448, form(RECORD), number(0), 1.0),
        (448, form(OTHER), number(0), 0.0),
        (543, form(QUEST), none(), 0.0),
        (550, form(RECORD), number(2), 1.0),
        (550, form(RECORD), number(3), 0.0),
        (561, form(RECORD), none(), 1.0),
        (562, form(RECORD), none(), 1.0),
        (562, form(OTHER), none(), 0.0),
        (567, number(1), none(), 0.0),
        (567, number(2), none(), 1.0),
        (576, number(1), form(OTHER), 1.0),
        (579, form(RECORD), none(), 1.0),
        (579, form(OTHER), none(), 0.0),
        // No shout is named, so any shout counts.
        (579, number(0), none(), 1.0),
        (597, number(1), none(), 5.0),
        (606, form(RECORD), form(OTHER), 7.0),
        (659, none(), none(), 1.0),
    ];
    for (function, first, second, expected) in vectors {
        let item = condition(function, first, second);
        assert_eq!(ask_world(&item), Ok(expected), "{item:?}");
    }
}

#[test]
fn an_alias_can_name_the_reference_parameter() {
    for (alias, expected) in [(1, 1.0), (2, 0.0)] {
        let mut item = condition(136, number(alias), Parameter::default());
        item.flags = Flags::USE_ALIASES;
        assert_eq!(ask_world(&item), Ok(expected));
    }
    let mut distance = condition(1, number(2), Parameter::default());
    distance.flags = Flags::USE_ALIASES;
    assert_eq!(ask_world(&distance), Ok(128.5));
}

#[test]
fn open_cases_are_reported_as_unsettled() {
    let none = Parameter::default;
    let mut empty_alias = condition(1, number(9), none());
    empty_alias.flags = Flags::USE_ALIASES;
    for item in [
        empty_alias,
        condition(70, number(2), none()),
        condition(448, form(RECORD), number(1)),
    ] {
        assert!(
            matches!(ask_world(&item), Err(UnknownReason::Unsettled(_))),
            "{item:?}"
        );
    }
}

/// A town in a hold. The actor stands in the town and was placed there, the other one in the hold.
struct Places;

const TOWN: FormId = FormId(0x500);
const HOLD: FormId = FormId(0x501);
const OF_HOLDS: FormId = FormId(0x502);
/// A reference outside of every location.
const LOST: FormId = FormId(0x503);

impl GameState for Places {
    fn placed_location(&self, reference: FormId) -> Option<Option<FormId>> {
        match reference {
            ACTOR => Some(Some(TOWN)),
            OTHER => Some(Some(HOLD)),
            LOST => Some(None),
            _ => None,
        }
    }
    fn location(&self, reference: FormId) -> Option<Option<FormId>> {
        self.placed_location(reference)
    }
    fn enclosing_location(&self, _location: FormId, keyword: FormId) -> Option<Option<FormId>> {
        Some((keyword == OF_HOLDS).then_some(HOLD))
    }
    fn is_location_of_kind(&self, location: FormId, keyword: FormId) -> Option<bool> {
        Some(location == HOLD && keyword == OF_HOLDS)
    }
    fn is_placed_in_location(&self, _reference: FormId, location: FormId) -> Option<bool> {
        Some(location == TOWN || location == HOLD)
    }
    fn location_keyword_data(&self, location: FormId, _keyword: FormId) -> Option<f32> {
        Some(if location == TOWN { 3.0 } else { 0.0 })
    }
    fn alias_location(&self, _quest: FormId, alias: i32) -> Option<Option<FormId>> {
        match alias {
            0 => Some(Some(HOLD)),
            1 => Some(None),
            _ => None,
        }
    }
    fn alias_reference(&self, _quest: FormId, alias: i32) -> Option<Option<FormId>> {
        match alias {
            0 => Some(Some(OTHER)),
            1 => Some(None),
            2 => Some(Some(ACTOR)),
            _ => None,
        }
    }
    fn linked_reference(&self, _: FormId, keyword: Option<FormId>) -> Option<Option<FormId>> {
        Some(keyword.is_none().then_some(OTHER))
    }
    fn race(&self, reference: FormId) -> Option<Option<FormId>> {
        (reference == FormId(0x14)).then_some(Some(RECORD))
    }
    fn base_record(&self, _reference: FormId) -> Option<FormId> {
        Some(RECORD)
    }
    fn form_list(&self, record: FormId) -> Option<Vec<FormId>> {
        Some(if record == LIST { vec![RECORD] } else { vec![] })
    }
    fn item_count(&self, _reference: FormId, item: FormId) -> Option<ItemCount> {
        (item == FormId(0xF)).then_some(ItemCount {
            carried: 25,
            worn: 0,
        })
    }
    fn has_any_association(&self, actor: FormId, kind: Option<FormId>) -> Option<bool> {
        Some(actor == ACTOR && kind != Some(RECORD))
    }
    fn has_association(&self, _: FormId, other: FormId, kind: Option<FormId>) -> Option<bool> {
        Some(other == OTHER && kind.is_none_or(|kind| kind == RECORD))
    }
}

#[test]
fn only_a_known_empty_actor_alias_searches_all_associations() {
    let ask = |id, alias, kind| {
        let mut item = condition(id, number(alias), kind);
        item.flags = Flags::USE_ALIASES;
        ask_places(ACTOR, &item)
    };
    assert_eq!(ask(259, 1, Parameter::default()), Ok(1.0));
    assert_eq!(ask(258, 1, form(RECORD)), Ok(0.0));
    assert_eq!(ask(258, 1, form(OTHER)), Ok(1.0));
    assert_eq!(ask(258, 0, form(RECORD)), Ok(1.0));
    assert_eq!(ask(259, 2, Parameter::default()), Ok(0.0));
    assert_eq!(
        ask(258, 1, Parameter::default()),
        Err(UnknownReason::ParameterMissing(1))
    );
    assert!(ask(259, 3, Parameter::default()).is_err());
}

fn ask_places(subject: FormId, item: &ConditionItem) -> Result<f32, UnknownReason> {
    let scope = Scope {
        subject: Some(subject),
        ..SCOPE
    };
    Functions(&Places).function(Call { item, scope })
}

#[test]
fn functions_about_places_links_and_relationships() {
    let none = Parameter::default;
    let vectors = [
        (180, form(OTHER), number(0), 0.0),
        (180, form(OTHER), form(OF_HOLDS), 1.0),
        (181, number(0), number(0), 0.0),
        (181, number(2), number(0), 1.0),
        (181, number(0), form(OF_HOLDS), 1.0),
        (181, number(1), number(0), 0.0),
        (605, number(0), form(HOLD), 1.0),
        (605, number(0), form(TOWN), 0.0),
        (605, number(1), form(HOLD), 0.0),
        (610, number(0), form(OF_HOLDS), 1.0),
        (610, number(1), form(OF_HOLDS), 0.0),
        (565, form(TOWN), none(), 1.0),
        (565, form(LOST), none(), 0.0),
        (651, form(RECORD), none(), 3.0),
        // The alias is empty, and the actor is in a location.
        (360, number(1), none(), 0.0),
        (567, number(1), none(), 0.0),
        (362, number(0), none(), 1.0),
        (362, form(RECORD), none(), 0.0),
        (650, form(OTHER), number(0), 1.0),
        (650, form(LOST), number(0), 0.0),
        (650, form(OTHER), form(RECORD), 0.0),
        (130, form(RECORD), none(), 1.0),
        (130, form(OTHER), none(), 0.0),
        (372, form(LIST), none(), 1.0),
        (372, form(OTHER), none(), 0.0),
        (48, none(), none(), 25.0),
        (259, form(OTHER), none(), 1.0),
        (258, form(OTHER), form(RECORD), 1.0),
        (258, form(OTHER), form(OTHER), 0.0),
    ];
    for (function, first, second, expected) in vectors {
        let item = condition(function, first, second);
        assert_eq!(ask_places(ACTOR, &item), Ok(expected), "{item:?}");
    }
    // Nowhere, there is no keyword that could have data.
    let data = condition(651, form(RECORD), none());
    assert_eq!(ask_places(LOST, &data), Ok(0.0));
}

#[test]
fn two_missing_locations_are_not_compared() {
    let none = Parameter::default;
    for item in [
        condition(360, number(1), none()),
        condition(567, number(1), none()),
        condition(181, number(1), number(0)),
    ] {
        let answer = ask_places(LOST, &item);
        assert!(
            matches!(answer, Err(UnknownReason::Unsettled(_))),
            "{item:?}"
        );
    }
}

#[test]
fn linked_alias_equality_distinguishes_absent_from_unobserved_references() {
    for (alias, keyword, expected) in [
        (0, number(0), 1.0),
        (0, form(RECORD), 0.0),
        (1, number(0), 0.0),
        (1, form(RECORD), 1.0),
        (2, number(0), 0.0),
    ] {
        let mut item = condition(650, number(alias), keyword);
        item.flags = Flags::USE_ALIASES;
        assert_eq!(ask_places(ACTOR, &item), Ok(expected));
    }

    let mut item = condition(650, number(3), form(RECORD));
    item.flags = Flags::USE_ALIASES;
    assert!(ask_places(ACTOR, &item).is_err());
    item.parameters[0] = number(1);
    let mut game = Game::default();
    game.aliases.insert(1, None);
    assert!(
        Functions(&game)
            .function(Call {
                item: &item,
                scope: SCOPE
            })
            .is_err()
    );
    for scope in [
        Scope {
            subject: None,
            ..SCOPE
        },
        Scope {
            quest: None,
            ..SCOPE
        },
    ] {
        assert!(
            Functions(&Places)
                .function(Call { item: &item, scope })
                .is_err()
        );
    }
    item.parameters[1] = Parameter::default();
    assert!(ask_places(ACTOR, &item).is_err());
}

#[test]
fn the_subject_is_not_an_empty_alias() {
    let mut item = condition(136, number(1), Parameter::default());
    item.flags = Flags::USE_ALIASES;
    assert_eq!(ask_places(ACTOR, &item), Ok(0.0));
}

/// The actor is undead, stands in a camp and is under the effect [`RECORD`].
struct Camp;

impl GameState for Camp {
    fn base_actor_value(&self, _reference: FormId, value: i32) -> Option<f32> {
        (value == 1).then_some(4.0)
    }
    fn actor_value_part(&self, _reference: FormId, value: i32) -> Option<f32> {
        (value == 24).then_some(0.5)
    }
    fn is_undead(&self, _reference: FormId) -> Option<bool> {
        Some(true)
    }
    fn has_magic_effect(&self, _reference: FormId, effect: FormId) -> Option<bool> {
        Some(effect == RECORD)
    }
    fn package(&self, _reference: FormId) -> Option<Option<FormId>> {
        Some(Some(RECORD))
    }
    fn is_guard(&self, reference: FormId) -> Option<bool> {
        Some(reference == ACTOR)
    }
    fn equipped_spell_has_keyword(&self, _: FormId, source: i32, keyword: FormId) -> Option<bool> {
        Some(source == 1 && keyword == RECORD)
    }
    fn has_equipped_spell(&self, _reference: FormId, source: i32) -> Option<bool> {
        Some(source == 1)
    }
    fn is_player_changing_place(&self) -> Option<bool> {
        Some(true)
    }
    fn package_number(&self, package: FormId, input: i32) -> Option<f32> {
        (package == RECORD && input == 3).then_some(2.5)
    }
    fn package_reference(&self, scope: Scope, input: i32) -> Option<Option<FormId>> {
        match input {
            4 => scope.subject.map(Some),
            5 => Some(None),
            _ => None,
        }
    }
    fn script_variable(&self, reference: FormId, name: &str) -> Option<f32> {
        (reference == OTHER && name == "::Open_var").then_some(2.0)
    }
    fn sitting(&self, reference: FormId) -> Option<u8> {
        Some(if reference == ACTOR { 0 } else { 3 })
    }
    fn allows_world_interactions(&self, _reference: FormId) -> Option<bool> {
        Some(true)
    }
    fn location_has_reference_type(&self, _subject: FormId, kind: FormId) -> Option<bool> {
        Some(kind == RECORD)
    }
    fn reference_count(&self, location: FormId, kind: FormId, state: LifeState) -> Option<u32> {
        let dead = u32::from(state == LifeState::Dead);
        (location == TOWN && kind == RECORD).then_some(3 + dead)
    }
    fn alias_location(&self, _quest: FormId, alias: i32) -> Option<Option<FormId>> {
        match alias {
            1 => Some(Some(TOWN)),
            2 => Some(None),
            _ => None,
        }
    }
}

#[test]
fn functions_about_an_actor_and_its_camp() {
    let none = Parameter::default;
    let ask = |subject, function, first, second| {
        let item = condition(function, first, second);
        let scope = Scope {
            subject: Some(subject),
            ..SCOPE
        };
        Functions(&Camp).function(Call { item: &item, scope })
    };
    for (function, first, second, expected) in [
        (277, number(1), none(), 4.0),
        (640, number(24), none(), 0.5),
        (715, none(), none(), 1.0),
        (430, none(), none(), 0.5),
        (570, number(0), none(), 0.0),
        (358, none(), none(), 1.0),
        (612, number(3), none(), 2.5),
        (125, none(), none(), 1.0),
        (596, number(1), form(RECORD), 1.0),
        (596, number(0), form(RECORD), 0.0),
        (613, number(1), none(), 0.0),
        (630, form(OTHER), text("::Open_var"), 2.0),
        (214, form(RECORD), none(), 1.0),
        (214, form(OTHER), none(), 0.0),
        (161, form(RECORD), none(), 1.0),
        (161, form(OTHER), none(), 0.0),
        (503, none(), none(), 1.0),
        (563, form(RECORD), none(), 1.0),
        (563, form(OTHER), none(), 0.0),
        (592, form(TOWN), form(RECORD), 3.0),
        (591, form(TOWN), form(RECORD), 4.0),
        (601, number(1), form(RECORD), 3.0),
        (600, number(1), form(RECORD), 4.0),
    ] {
        let answer = ask(ACTOR, function, first, second);
        assert_eq!(answer, Ok(expected), "{function}");
    }
    // The player never counts as undead.
    assert_eq!(ask(FormId(0x14), 715, none(), none()), Ok(0.0));
    let which = ask(ACTOR, 570, number(1), none());
    assert!(matches!(which, Err(UnknownReason::Unsettled(_))));
    let seated = ask(OTHER, 613, number(1), none());
    assert!(matches!(seated, Err(UnknownReason::Unsettled(_))));
    for function in [600, 601] {
        assert_eq!(ask(ACTOR, function, number(2), form(RECORD)), Ok(0.0));
        assert!(ask(ACTOR, function, number(3), form(RECORD)).is_err());
        assert!(ask(ACTOR, function, number(1), form(OTHER)).is_err());
        assert_eq!(
            ask(ACTOR, function, number(2), none()),
            Err(UnknownReason::ParameterMissing(1))
        );
        let item = condition(function, number(2), form(RECORD));
        let scope = Scope {
            quest: None,
            ..SCOPE
        };
        assert_eq!(
            Functions(&Camp).function(Call { item: &item, scope }),
            Err(UnknownReason::NoQuest)
        );
    }
}

#[test]
fn package_data_can_name_the_reference() {
    let ask = |input, change: fn(&mut ConditionItem, &mut Scope)| {
        let mut item = condition(136, number(input), Parameter::default());
        item.flags = Flags::USE_PACKAGE_DATA;
        let mut scope = SCOPE;
        change(&mut item, &mut scope);
        Functions(&Camp).function(Call { item: &item, scope })
    };
    assert_eq!(ask(4, |_, _| {}), Ok(1.0));
    assert_eq!(ask(5, |_, _| {}), Ok(0.0));
    assert_eq!(
        ask(5, |_, scope| scope.subject = None),
        Err(UnknownReason::NoSubject)
    );
    assert!(matches!(ask(6, |_, _| {}), Err(UnknownReason::Fact(_))));
    let mut distance = condition(1, number(5), Parameter::default());
    distance.flags = Flags::USE_PACKAGE_DATA;
    assert!(matches!(
        Functions(&Camp).function(Call {
            item: &distance,
            scope: SCOPE
        }),
        Err(UnknownReason::Unsettled(_))
    ));
    // The subject is not the actor that runs the package.
    let other = ask(4, |item, _| item.run_on = RunOn::Target);
    assert!(matches!(other, Err(UnknownReason::Fact(_))));
    let nothing = ask(4, |_, scope| scope.package = None);
    assert!(matches!(nothing, Err(UnknownReason::Fact(_))));
}

/// The actor stands at a marker in the town and wears two pieces with the keyword.
struct Yard;

impl GameState for Yard {
    fn loaded_3d(&self, reference: FormId) -> Option<bool> {
        Some(reference == ACTOR)
    }
    fn first_person(&self) -> Option<bool> {
        Some(false)
    }
    fn lowest_relationship_rank(&self, _reference: FormId) -> Option<i8> {
        Some(-2)
    }
    fn direct_owner(&self, reference: FormId) -> Option<Option<FormId>> {
        Some((reference == ACTOR).then_some(RECORD))
    }
    fn null_package_data(&self, _scope: Scope, input: i32) -> Option<bool> {
        Some(input == 1)
    }
    fn object_type(&self, reference: FormId) -> Option<i32> {
        Some(if reference == ACTOR { 31 } else { 43 })
    }
    fn angles(&self, reference: FormId) -> Option<[f32; 3]> {
        Some(if reference == ACTOR {
            [85.0, 120.0, 0.0]
        } else {
            [90.0, 115.0, 0.0]
        })
    }
    fn horizontal_offset(&self, _from: FormId, to: FormId) -> Option<[f32; 2]> {
        Some(if to == OTHER {
            [-1.0, 0.0]
        } else {
            [0.0, -1.0]
        })
    }
    fn worn_with_keyword(&self, _reference: FormId, keyword: FormId) -> Option<u32> {
        Some(if keyword == RECORD { 2 } else { 0 })
    }
    fn is_cell_in_region(&self, reference: FormId, region: FormId) -> Option<bool> {
        Some(reference == FormId(0x14) && region == RECORD)
    }
    fn faction_rank(&self, reference: FormId, _faction: FormId) -> Option<Option<i8>> {
        Some((reference == FormId(0x14)).then_some(1))
    }
    fn form_list(&self, record: FormId) -> Option<Vec<FormId>> {
        Game::default().form_list(record)
    }
    fn is_in_location(&self, _reference: FormId, location: FormId) -> Option<bool> {
        (location != HOLD).then_some(location == OTHER)
    }
    fn location(&self, reference: FormId) -> Option<Option<FormId>> {
        Some((reference == ACTOR).then_some(TOWN))
    }
    fn alias_reference(&self, _quest: FormId, alias: i32) -> Option<Option<FormId>> {
        Some(Some(if alias == 1 { ACTOR } else { OTHER }))
    }
    fn distance(&self, _from: FormId, to: FormId) -> Option<f32> {
        (to == OTHER).then_some(100.0)
    }
    fn package_number(&self, _package: FormId, input: i32) -> Option<f32> {
        (input == 10).then_some(150.0)
    }
    fn package_reference(&self, _scope: Scope, _input: i32) -> Option<Option<FormId>> {
        Some(Some(OTHER))
    }
    fn place(&self, _reference: FormId) -> Option<[f32; 3]> {
        Some([1.0, 2.0, 3.0])
    }
    fn is_actor(&self, reference: FormId) -> Option<bool> {
        Some(reference == ACTOR)
    }
    fn is_unique(&self, _reference: FormId) -> Option<bool> {
        Some(true)
    }
    fn may_fly(&self, _reference: FormId) -> Option<bool> {
        Some(false)
    }
    fn has_flight_heights(&self, _reference: FormId) -> Option<bool> {
        Some(true)
    }
    fn has_magic_effect_keyword(&self, _reference: FormId, keyword: FormId) -> Option<bool> {
        Some(keyword == RECORD)
    }
    fn is_spell_target(&self, _reference: FormId, spell: FormId) -> Option<bool> {
        Some(spell == RECORD)
    }
    fn is_locked(&self, _reference: FormId) -> Option<bool> {
        Some(true)
    }
    fn open_state(&self, _reference: FormId) -> Option<u8> {
        Some(3)
    }
    fn map_marker(&self, _reference: FormId) -> Option<u8> {
        Some(2)
    }
    fn destruction_stage(&self, reference: FormId) -> Option<u8> {
        Some(if reference == ACTOR { 0 } else { 1 })
    }
}

#[test]
fn functions_about_clothes_places_and_doors() {
    let none = Parameter::default;
    let ask = |function, first, second| {
        let item = condition(function, first, second);
        Functions(&Yard).function(Call {
            item: &item,
            scope: SCOPE,
        })
    };
    let limit = |distance: f32| Parameter {
        raw: Some(distance.to_bits()),
        ..Parameter::default()
    };
    for (function, first, second, expected) in [
        (682, form(RECORD), none(), 1.0),
        (682, form(OTHER), none(), 0.0),
        (722, form(OTHER), none(), 0.0),
        (117, form(RECORD), none(), 1.0),
        (117, form(OTHER), none(), 0.0),
        (132, form(RECORD), none(), 1.0),
        (71, form(RECORD), none(), 0.0),
        (444, form(LIST), none(), 1.0),
        (444, form(RECORD), none(), 0.0),
        (604, number(1), number(0), 1.0),
        (604, number(2), number(0), 0.0),
        (278, form(RECORD), none(), 1.0),
        (278, number(0), none(), 0.0),
        (611, number(1), none(), 1.0),
        (611, number(2), none(), 0.0),
        (432, number(31), none(), 1.0),
        (432, number(43), none(), 0.0),
        (555, none(), none(), 1.0),
        (391, none(), none(), 0.0),
        (616, none(), none(), -2.0),
        (487, none(), none(), 1.0),
        (99, form(OTHER), none(), -90.0),
        (584, form(OTHER), number(i32::from(b'X')), 355.0),
        (584, form(OTHER), number(i32::from(b'Y')), 5.0),
        (639, form(OTHER), limit(100.5), 1.0),
        (639, form(OTHER), limit(100.0), 0.0),
        (6, number(i32::from(b'X')), none(), 1.0),
        (6, number(i32::from(b'Z')), none(), 3.0),
        (353, none(), none(), 1.0),
        (641, none(), none(), 1.0),
        (698, none(), none(), 0.0),
        (731, none(), none(), 1.0),
        (699, form(RECORD), none(), 1.0),
        (223, form(OTHER), none(), 0.0),
        (5, none(), none(), 1.0),
        (157, none(), none(), 3.0),
        (491, none(), none(), 2.0),
        (203, none(), none(), 0.0),
        (470, none(), none(), 0.0),
    ] {
        let answer = ask(function, first, second);
        assert_eq!(answer, Ok(expected), "{function}");
    }
    assert!(matches!(
        ask(99, form(RECORD), none()),
        Err(UnknownReason::Unsettled(_))
    ));
    assert!(matches!(
        ask(584, form(OTHER), number(0)),
        Err(UnknownReason::Unsettled(_))
    ));
    // Only here an empty reference is the target.
    let angle = condition(584, number(0), number(i32::from(b'X')));
    let turned = |target| {
        let scope = Scope { target, ..SCOPE };
        Functions(&Yard).function(Call {
            item: &angle,
            scope,
        })
    };
    assert_eq!(turned(Some(OTHER)), Ok(355.0));
    assert!(matches!(turned(None), Err(UnknownReason::Unsettled(_))));
    // Both changes together leave the actor that runs the package.
    let mut input = condition(611, number(1), none());
    let scope = Scope {
        package: Some(RECORD),
        ..SCOPE
    };
    for (run_on, flags, known) in [
        (RunOn::Subject, Flags(0), true),
        (RunOn::Target, Flags::SWAP_SUBJECT_TARGET, true),
        (RunOn::Target, Flags(0), false),
        (RunOn::Subject, Flags::SWAP_SUBJECT_TARGET, false),
    ] {
        (input.run_on, input.flags) = (run_on, flags);
        let item = &input;
        let answer = Functions(&Yard).function(Call { item, scope });
        assert_eq!(answer.is_ok(), known, "{run_on:?} {flags:?}");
    }
    let item = condition(487, none(), none());
    assert_eq!(
        Functions(&Yard).function(Call {
            item: &item,
            scope: Scope {
                subject: Some(OTHER),
                ..SCOPE
            }
        }),
        Ok(0.0)
    );
    // Two pieces have the keyword, but a shield would not count.
    let pieces = ask(722, form(RECORD), none());
    assert!(matches!(pieces, Err(UnknownReason::Unsettled(_))));
    let axis = ask(6, number(1), none());
    assert!(matches!(axis, Err(UnknownReason::Unsettled(_))));
    // One location of a list without an answer leaves it open.
    let place = ask(444, form(HOLD), none());
    assert!(matches!(place, Err(UnknownReason::Fact(_))));
}

/// Every distance is the number inside.
struct Apart(f32);

impl GameState for Apart {
    fn distance(&self, _from: FormId, _to: FormId) -> Option<f32> {
        Some(self.0)
    }
    fn package_number(&self, _package: FormId, _input: i32) -> Option<f32> {
        Some(f32::NAN)
    }
}

#[test]
fn a_distance_or_limit_that_is_not_finite_has_no_answer() {
    let ask = |distance: f32, limit: f32| {
        let limit = Parameter {
            raw: Some(limit.to_bits()),
            ..Parameter::default()
        };
        let item = condition(639, form(OTHER), limit);
        Functions(&Apart(distance)).function(Call {
            item: &item,
            scope: SCOPE,
        })
    };
    assert_eq!(ask(10.0, 20.0), Ok(1.0));
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(matches!(ask(10.0, value), Err(UnknownReason::Fact(_))));
        assert!(matches!(ask(value, 20.0), Err(UnknownReason::Fact(_))));
    }
}

#[test]
fn a_distance_can_come_from_package_data() {
    let mut item = condition(639, number(14), number(10));
    item.flags = Flags::USE_PACKAGE_DATA;
    let ask = |scope| Functions(&Yard).function(Call { item: &item, scope });
    assert_eq!(ask(SCOPE), Ok(1.0));
    let package = None;
    let nothing = ask(Scope { package, ..SCOPE });
    assert!(matches!(nothing, Err(UnknownReason::Fact(_))));
}

#[test]
fn an_empty_reference_is_not_taken_for_the_target() {
    let item = condition(1, number(0), Parameter::default());
    let ask = |target| {
        let scope = Scope { target, ..SCOPE };
        Functions(&Yard).function(Call { item: &item, scope })
    };
    for target in [Some(OTHER), None] {
        assert!(matches!(ask(target), Err(UnknownReason::Unsettled(_))));
    }
}

#[test]
fn the_flags_for_references_do_not_matter_without_one() {
    let mut item = condition(566, number(1), Parameter::default());
    item.flags = Flags::USE_ALIASES;
    let ask = |item: &ConditionItem| Functions(&Yard).function(Call { item, scope: SCOPE });
    assert_eq!(ask(&item), Ok(1.0));
    item.function = 117;
    assert!(matches!(ask(&item), Err(UnknownReason::Unsettled(_))));
}

/// The actor fights and sneaks, and it rains.
struct Fight;

impl GameState for Fight {
    fn activity(&self, reference: FormId, activity: Activity) -> Option<f32> {
        (reference == ACTOR).then_some(match activity {
            Activity::InCombat | Activity::Sneaking => 1.0,
            Activity::Attack => 2.0,
            _ => 0.0,
        })
    }
    fn activity_with(&self, reference: FormId, _: Activity, about: FormId) -> Option<f32> {
        (reference == ACTOR).then_some(f32::from(u8::from(about == RECORD)))
    }
    fn weather(&self) -> Option<FormId> {
        Some(RECORD)
    }
    fn weather_share(&self, kind: WeatherKind) -> Option<f32> {
        Some(if kind == WeatherKind::Rainy {
            0.25
        } else {
            0.0
        })
    }
    fn is_scene_playing(&self, scene: FormId) -> Option<bool> {
        Some(scene == RECORD)
    }
    fn crime_gold(&self, _: FormId, faction: Option<FormId>, crimes: Crimes) -> Option<u32> {
        Some(match (faction, crimes) {
            (Some(_), _) => 0,
            (None, Crimes::All) => 40,
            (None, Crimes::Violent) => 30,
            (None, Crimes::Nonviolent) => 10,
        })
    }
    fn cell(&self, reference: FormId) -> Option<FormId> {
        Some(if reference == RECORD { TOWN } else { HOLD })
    }
    fn height_difference(&self, _reference: FormId, _other: FormId) -> Option<f32> {
        Some(-8.0)
    }
}

#[test]
fn functions_about_the_moment() {
    let none = Parameter::default;
    let ask = |function, first| {
        let item = condition(function, first, none());
        Functions(&Fight).function(Call {
            item: &item,
            scope: SCOPE,
        })
    };
    for (function, first, expected) in [
        (286, none(), 1.0),
        (289, number(0), 1.0),
        (574, none(), 2.0),
        (580, none(), 0.0),
        (149, form(RECORD), 1.0),
        (149, form(OTHER), 0.0),
        (62, none(), 0.25),
        (75, none(), 0.0),
        (266, none(), 0.0),
        (248, form(RECORD), 1.0),
        (248, form(OTHER), 0.0),
        (459, number(0), 40.0),
        (375, number(0), 30.0),
        (376, number(0), 10.0),
        (459, form(OTHER), 0.0),
        (32, form(OTHER), 1.0),
        (32, form(RECORD), 0.0),
        (720, form(OTHER), -8.0),
    ] {
        assert_eq!(ask(function, first), Ok(expected), "{function}");
    }
    // These ask about one reference or record, which has to be there.
    for function in [162, 163, 408, 707] {
        assert_eq!(ask(function, form(OTHER)), Ok(0.0), "{function}");
        assert_eq!(ask(function, form(RECORD)), Ok(1.0), "{function}");
        assert_eq!(
            ask(function, none()),
            Err(UnknownReason::ParameterMissing(0)),
            "{function}"
        );
    }
    // The actor may ignore this fight, and then it would not count.
    assert!(matches!(ask(289, number(1)), Err(UnknownReason::Fact(_))));
}
