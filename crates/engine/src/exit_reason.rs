//! Shared exit-reason store that survives `App::run`.
//!
//! Bevy's `App::run` moves the populated `App` into its runner and replaces the caller's value
//! with `App::empty()`. Cloning [`ExitReason`] before calling `App::run` lets shutdown logging
//! read the reason recorded inside the runner-owned world.

use bevy::prelude::Resource;
use std::sync::{Arc, Mutex};

/// Recorded reason for an upcoming or completed `AppExit`.
#[derive(Resource, Default, Debug, Clone)]
pub struct ExitReason(Arc<Mutex<Option<String>>>);

impl ExitReason {
    /// Record the first exit reason for this run. Later calls keep the first reason.
    pub fn set(&self, reason: impl Into<String>) {
        let mut recorded = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if recorded.is_none() {
            *recorded = Some(reason.into());
        }
    }

    /// Return the recorded exit reason, if any.
    pub fn get(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::ExitReason;

    #[test]
    fn clones_share_the_first_recorded_reason() {
        let recorded = ExitReason::default();
        let observer = recorded.clone();
        assert_eq!(observer.get(), None);

        recorded.set("window close requested");
        recorded.set("later reason ignored");
        assert_eq!(observer.get().as_deref(), Some("window close requested"));
    }
}
