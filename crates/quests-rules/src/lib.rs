//! Deterministic rules and checkpoint data for native quests.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stage<'a> {
    pub id: &'a str,
    pub terminal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition<'a> {
    pub from: &'a str,
    pub event: &'a str,
    pub to: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestError {
    InvalidIdentity,
    InvalidStage(String),
    DuplicateStage(String),
    UnknownStage(String),
    StageWithoutExit(String),
    StageWithoutEnding(String),
    MissingEnding,
    InvalidEvent(String),
    TerminalTransition(String),
    AmbiguousEvent { stage: String, event: String },
    CheckpointMismatch,
}

impl fmt::Display for QuestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidIdentity => {
                f.write_str("a quest needs a nonempty identity and a positive revision")
            }
            Self::InvalidStage(stage) => write!(f, "invalid quest stage {stage:?}"),
            Self::DuplicateStage(stage) => write!(f, "duplicate quest stage {stage:?}"),
            Self::UnknownStage(stage) => write!(f, "unknown quest stage {stage:?}"),
            Self::StageWithoutExit(stage) => write!(f, "active quest stage {stage:?} has no exit"),
            Self::StageWithoutEnding(stage) => {
                write!(f, "quest stage {stage:?} has no path to an ending")
            }
            Self::MissingEnding => f.write_str("a quest needs at least one ending"),
            Self::InvalidEvent(event) => write!(f, "invalid quest event {event:?}"),
            Self::TerminalTransition(stage) => {
                write!(f, "ending {stage:?} has an outgoing transition")
            }
            Self::AmbiguousEvent { stage, event } => {
                write!(
                    f,
                    "quest event {event:?} has multiple transitions from {stage:?}"
                )
            }
            Self::CheckpointMismatch => {
                f.write_str("checkpoint belongs to another quest or revision")
            }
        }
    }
}

impl Error for QuestError {}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name == name.trim() && !name.chars().any(char::is_control)
}

#[derive(Debug)]
struct StageRules {
    terminal: bool,
    exits: BTreeMap<String, String>,
}

#[derive(Debug)]
pub struct QuestDefinition {
    id: String,
    revision: u32,
    initial: String,
    stages: BTreeMap<String, StageRules>,
}

impl QuestDefinition {
    /// Validate a definition before any events can mutate its state.
    pub fn new(
        id: &str,
        revision: u32,
        initial: &str,
        stages: &[Stage<'_>],
        transitions: &[Transition<'_>],
    ) -> Result<Self, QuestError> {
        if !valid_name(id) || revision == 0 {
            return Err(QuestError::InvalidIdentity);
        }
        let mut rules = BTreeMap::new();
        for Stage { id, terminal } in stages {
            if !valid_name(id) {
                return Err(QuestError::InvalidStage((*id).into()));
            }
            let stage = StageRules {
                terminal: *terminal,
                exits: BTreeMap::new(),
            };
            if rules.insert((*id).to_owned(), stage).is_some() {
                return Err(QuestError::DuplicateStage((*id).into()));
            }
        }
        if !rules.contains_key(initial) {
            return Err(QuestError::UnknownStage(initial.into()));
        }
        for &Transition { from, event, to } in transitions {
            if !valid_name(event) {
                return Err(QuestError::InvalidEvent(event.into()));
            }
            if !rules.contains_key(to) {
                return Err(QuestError::UnknownStage(to.into()));
            }
            let source = rules
                .get_mut(from)
                .ok_or_else(|| QuestError::UnknownStage(from.into()))?;
            if source.terminal {
                return Err(QuestError::TerminalTransition(from.into()));
            }
            if source.exits.insert(event.into(), to.into()).is_some() {
                return Err(QuestError::AmbiguousEvent {
                    stage: from.into(),
                    event: event.into(),
                });
            }
        }
        if !rules.values().any(|stage| stage.terminal) {
            return Err(QuestError::MissingEnding);
        }
        for (id, stage) in &rules {
            if !stage.terminal && stage.exits.is_empty() {
                return Err(QuestError::StageWithoutExit(id.clone()));
            }
        }
        validate_endings(&rules)?;
        Ok(Self {
            id: id.into(),
            revision,
            initial: initial.into(),
            stages: rules,
        })
    }

    pub fn start(&self) -> QuestRun<'_> {
        QuestRun {
            definition: self,
            stage: &self.initial,
        }
    }

    /// Reopen a checkpoint using its stable quest, revision and stage identifiers.
    pub fn restore(&self, checkpoint: &QuestCheckpoint) -> Result<QuestRun<'_>, QuestError> {
        if checkpoint.quest != self.id || checkpoint.revision != self.revision {
            return Err(QuestError::CheckpointMismatch);
        }
        let (stage, _) = self
            .stages
            .get_key_value(checkpoint.stage.as_str())
            .ok_or_else(|| QuestError::UnknownStage(checkpoint.stage.clone()))?;
        Ok(QuestRun {
            definition: self,
            stage,
        })
    }
}

fn validate_endings(stages: &BTreeMap<String, StageRules>) -> Result<(), QuestError> {
    let mut incoming = BTreeMap::<&str, Vec<&str>>::new();
    let mut frontier = Vec::new();
    for (id, stage) in stages {
        if stage.terminal {
            frontier.push(id.as_str());
        }
        for target in stage.exits.values() {
            incoming.entry(target).or_default().push(id);
        }
    }
    let mut can_finish = BTreeSet::new();
    while let Some(stage) = frontier.pop() {
        if can_finish.insert(stage)
            && let Some(previous) = incoming.get(stage)
        {
            frontier.extend(previous);
        }
    }
    if let Some(stage) = stages.keys().find(|stage| !can_finish.contains(stage.as_str())) {
        return Err(QuestError::StageWithoutEnding(stage.clone()));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestCheckpoint {
    pub quest: String,
    pub revision: u32,
    pub stage: String,
}

#[derive(Debug)]
pub struct QuestRun<'a> {
    definition: &'a QuestDefinition,
    stage: &'a str,
}

impl<'a> QuestRun<'a> {
    pub fn stage(&self) -> &'a str {
        self.stage
    }

    pub fn is_finished(&self) -> bool {
        self.definition.stages[self.stage].terminal
    }

    /// Apply one event and return the resulting stage if the event was accepted.
    pub fn advance(&mut self, event: &str) -> Option<&'a str> {
        let target = self.definition.stages[self.stage].exits.get(event)?;
        self.stage = target.as_str();
        Some(self.stage)
    }

    pub fn checkpoint(&self) -> QuestCheckpoint {
        QuestCheckpoint {
            quest: self.definition.id.clone(),
            revision: self.definition.revision,
            stage: self.stage.into(),
        }
    }
}
