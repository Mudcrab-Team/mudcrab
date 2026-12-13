//! Buffered startup log diagnostics captured before `LogPlugin` installs (#1121).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupLogLevel {
    Debug,
    Info,
    Warn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupDiagnostic {
    pub level: StartupLogLevel,
    pub message: String,
}

/// Ordered startup diagnostics recorded before tracing initializes and flushed in `Startup`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupDiagnostics {
    entries: Vec<StartupDiagnostic>,
}

impl StartupDiagnostics {
    pub fn debug(&mut self, message: impl Into<String>) {
        self.push(StartupLogLevel::Debug, message);
    }

    pub fn info(&mut self, message: impl Into<String>) {
        self.push(StartupLogLevel::Info, message);
    }

    pub fn warn(&mut self, message: impl Into<String>) {
        self.push(StartupLogLevel::Warn, message);
    }

    pub fn push(&mut self, level: StartupLogLevel, message: impl Into<String>) {
        self.entries.push(StartupDiagnostic {
            level,
            message: message.into(),
        });
    }

    #[cfg(test)]
    pub fn entries(&self) -> &[StartupDiagnostic] {
        &self.entries
    }

    pub fn emit(&self) {
        for entry in &self.entries {
            emit_entry(entry.level, &entry.message);
        }
    }
}

pub fn record_or_emit(
    diagnostics: Option<&mut StartupDiagnostics>,
    level: StartupLogLevel,
    message: impl Into<String>,
) {
    let message = message.into();
    if let Some(diagnostics) = diagnostics {
        diagnostics.push(level, message);
    } else {
        emit_entry(level, &message);
    }
}

fn emit_entry(level: StartupLogLevel, message: &str) {
    match level {
        StartupLogLevel::Debug => bevy::log::debug!("{message}"),
        StartupLogLevel::Info => bevy::log::info!("{message}"),
        StartupLogLevel::Warn => bevy::log::warn!("{message}"),
    }
}
