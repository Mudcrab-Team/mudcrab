//! Counts of the conditions that could not be answered.

use std::collections::BTreeMap;

use crate::evaluate::{Evaluation, UnknownReason};

/// What an [`UnknownReport`] counts: a function together with the reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnknownKey {
    /// Number of the condition function.
    pub function: u16,
    /// What was missing.
    pub reason: UnknownReason,
}

/// Running count of unanswered conditions over many lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnknownReport {
    counts: BTreeMap<UnknownKey, u64>,
}

impl UnknownReport {
    /// Add the unanswered conditions of one list.
    pub fn record(&mut self, evaluation: &Evaluation) {
        for unknown in &evaluation.unknowns {
            let key = UnknownKey {
                function: unknown.function,
                reason: unknown.reason,
            };
            *self.counts.entry(key).or_insert(0) += 1;
        }
    }

    /// The counts, highest first. Equal counts are ordered by function number and reason.
    pub fn ranked(&self) -> Vec<(UnknownKey, u64)> {
        let mut ranked: Vec<_> = self
            .counts
            .iter()
            .map(|(key, count)| (*key, *count))
            .collect();
        ranked.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        ranked
    }

    /// True when every condition so far had an answer.
    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }
}
