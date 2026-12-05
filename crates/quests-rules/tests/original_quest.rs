use quests_rules::{QuestCheckpoint, QuestDefinition, QuestError, Stage, Transition};

const QUEST: &str = "test.harbor:signal-lamp";
const STAGES: &[Stage<'_>] = &[
    Stage {
        id: "waiting",
        terminal: false,
    },
    Stage {
        id: "meeting",
        terminal: false,
    },
    Stage {
        id: "lamp-lit",
        terminal: true,
    },
    Stage {
        id: "watch-notified",
        terminal: true,
    },
];
const TRANSITIONS: &[Transition<'_>] = &[
    Transition {
        from: "waiting",
        event: "speak-to-keeper",
        to: "meeting",
    },
    Transition {
        from: "meeting",
        event: "repair-lamp",
        to: "lamp-lit",
    },
    Transition {
        from: "meeting",
        event: "alert-watch",
        to: "watch-notified",
    },
];

fn fixture() -> QuestDefinition {
    QuestDefinition::new(QUEST, 1, "waiting", STAGES, TRANSITIONS).unwrap()
}

#[test]
fn original_quest_branches_after_reloading_its_checkpoint() {
    let checkpoint = {
        let definition = fixture();
        let mut quest = definition.start();
        assert_eq!(quest.advance("repair-lamp"), None);
        assert_eq!(quest.stage(), "waiting");
        assert_eq!(quest.advance("speak-to-keeper"), Some("meeting"));
        assert_eq!(quest.advance("speak-to-keeper"), None);
        assert!(!quest.is_finished());
        quest.checkpoint()
    };
    let definition = fixture();
    let mut repair = definition.restore(&checkpoint).unwrap();
    assert_eq!(repair.advance("repair-lamp"), Some("lamp-lit"));
    assert!(repair.is_finished());
    assert_eq!(repair.advance("alert-watch"), None);
    let completed = repair.checkpoint();
    assert!(definition.restore(&completed).unwrap().is_finished());

    let mut alert = definition.restore(&checkpoint).unwrap();
    assert_eq!(alert.advance("alert-watch"), Some("watch-notified"));
    assert!(alert.is_finished());
    assert_eq!(alert.stage(), "watch-notified");
}

#[test]
fn definition_rejects_ambiguous_events_and_missing_targets() {
    let mut transitions = TRANSITIONS.to_vec();
    transitions.push(Transition {
        from: "meeting",
        event: "alert-watch",
        to: "lamp-lit",
    });
    assert!(matches!(
        QuestDefinition::new(QUEST, 1, "waiting", STAGES, &transitions),
        Err(QuestError::AmbiguousEvent { .. })
    ));
    transitions[3].to = "unknown";
    assert!(matches!(
        QuestDefinition::new(QUEST, 1, "waiting", STAGES, &transitions),
        Err(QuestError::UnknownStage(stage)) if stage == "unknown"
    ));
}

#[test]
fn definition_rejects_terminal_exits_and_dead_end_active_stages() {
    let mut transitions = TRANSITIONS.to_vec();
    transitions.push(Transition {
        from: "lamp-lit",
        event: "restart",
        to: "waiting",
    });
    assert!(matches!(
        QuestDefinition::new(QUEST, 1, "waiting", STAGES, &transitions),
        Err(QuestError::TerminalTransition(stage)) if stage == "lamp-lit"
    ));
    assert!(matches!(
        QuestDefinition::new(QUEST, 1, "waiting", STAGES, &TRANSITIONS[..1]),
        Err(QuestError::StageWithoutExit(stage)) if stage == "meeting"
    ));
}

#[test]
fn a_cycle_needs_an_exit_to_a_terminal_stage() {
    let retry = Transition {
        from: "meeting",
        event: "try-again",
        to: "waiting",
    };
    assert!(matches!(
        QuestDefinition::new(QUEST, 1, "waiting", STAGES, &[TRANSITIONS[0], retry]),
        Err(QuestError::StageWithoutEnding(_))
    ));

    let transitions = [TRANSITIONS[0], TRANSITIONS[1], retry];
    let definition = QuestDefinition::new(QUEST, 1, "waiting", STAGES, &transitions).unwrap();
    let mut quest = definition.start();
    assert_eq!(quest.advance("speak-to-keeper"), Some("meeting"));
    assert_eq!(quest.advance("try-again"), Some("waiting"));
    assert_eq!(quest.advance("speak-to-keeper"), Some("meeting"));
    assert_eq!(quest.advance("repair-lamp"), Some("lamp-lit"));
}

#[test]
fn checkpoint_must_match_identity_revision_and_stage() {
    let definition = fixture();
    let mut checkpoint = QuestCheckpoint {
        quest: QUEST.into(),
        revision: 2,
        stage: "meeting".into(),
    };
    assert!(matches!(
        definition.restore(&checkpoint),
        Err(QuestError::CheckpointMismatch)
    ));
    checkpoint.revision = 1;
    checkpoint.quest = "test.harbor:another-job".into();
    assert!(matches!(
        definition.restore(&checkpoint),
        Err(QuestError::CheckpointMismatch)
    ));
    checkpoint.quest = QUEST.into();
    checkpoint.stage = "removed-stage".into();
    assert!(matches!(
        definition.restore(&checkpoint),
        Err(QuestError::UnknownStage(_))
    ));
}
