//! The scripts of dialogue lines and quest stages: which functions run when an actor says a line or
//! when a quest gets to a stage.
//!
//! They are at the end of the script data of the record, after the scripts with their properties. In
//! the measured pack all 7,545 lines and all 1,179 quests with such functions read to their exact end
//! this way. See `docs/specs/engine/dialogue.md` and `docs/specs/engine/quests.md`.

use bevy::prelude::*;

/// Which functions a line has.
const BEGIN: u8 = 1;
const END: u8 = 2;
/// The flag that a later format gives every script and property.
const WITH_STATUS: i16 = 4;
/// Property types from here on are lists of the type that is this much lower.
const LISTS: u8 = 10;

/// What runs when an actor says a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineScript {
    pub line: u32,
    pub script: String,
    /// The function for the begin of the line and the one for its end, as far as there are any.
    pub functions: Vec<String>,
}

/// An actor said a line with a script, which has to run.
#[derive(Message, Clone, Debug)]
pub struct LineSaid {
    /// The reference of the actor.
    pub speaker: u32,
    pub script: LineScript,
}

impl LineSaid {
    pub fn new(speaker: u32, script: LineScript) -> Self {
        Self { speaker, script }
    }
}

/// Read the functions of a line from its script data. `None` when it has scripts without functions
/// for the line.
pub fn line_script(line: u32, data: &[u8]) -> Result<Option<LineScript>, String> {
    let mut reader = Reader(data);
    let read = reader.line_script(line);
    match read {
        Some(script) if reader.0.is_empty() => Ok(script),
        _ => Err(format!(
            "the script data of line {line:08X} cannot be read; its scripts do not run"
        )),
    }
}

/// A function that runs when a quest gets to a stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageFunction {
    pub stage: i64,
    /// Number of the log entry in the stage. Its conditions decide whether the function runs.
    pub entry: usize,
    pub script: String,
    pub function: String,
}

/// Read the functions of the stages of a quest from its script data.
pub fn stage_functions(quest: u32, data: &[u8]) -> Result<Vec<StageFunction>, String> {
    let mut reader = Reader(data);
    let read = reader.stage_functions();
    match read {
        Some(functions) if reader.0.is_empty() => Ok(functions),
        _ => Err(format!(
            "the script data of quest {quest:08X} cannot be read; its stages run no scripts"
        )),
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn byte(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }

    fn short(&mut self) -> Option<u16> {
        let bytes = self.take(2)?.try_into().ok()?; // silent-ok: two bytes always fit.
        Some(u16::from_le_bytes(bytes))
    }

    fn text(&mut self) -> Option<String> {
        let length = self.short()?;
        let text = self.take(usize::from(length))?;
        Some(String::from_utf8_lossy(text).into_owned())
    }

    fn skip_value(&mut self, kind: u8) -> Option<()> {
        match kind {
            0 => {}
            1 => drop(self.take(8)?),
            2 => drop(self.text()?),
            3 | 4 => drop(self.take(4)?),
            5 => drop(self.byte()?),
            11..=15 => {
                let count = self.take(4)?.try_into().ok()?; // silent-ok: four bytes always fit.
                for _ in 0..u32::from_le_bytes(count) {
                    self.skip_value(kind - LISTS)?;
                }
            }
            _ => return None,
        }
        Some(())
    }

    /// Skip the versions and the scripts with their properties.
    fn skip_scripts(&mut self) -> Option<()> {
        let version = i16::from_le_bytes(self.take(2)?.try_into().ok()?); // silent-ok: two bytes always fit.
        let status = usize::from(version >= WITH_STATUS);
        let _object_format = self.short()?;
        for _ in 0..self.short()? {
            self.text()?;
            self.take(status)?;
            for _ in 0..self.short()? {
                self.text()?;
                let kind = self.byte()?;
                self.take(status)?;
                self.skip_value(kind)?;
            }
        }
        Some(())
    }

    fn stage_functions(&mut self) -> Option<Vec<StageFunction>> {
        self.skip_scripts()?;
        let mut functions = Vec::new();
        if self.0.is_empty() {
            return Some(functions);
        }
        let _format = self.byte()?;
        let count = self.short()?;
        let _script = self.text()?;
        for _ in 0..count {
            let stage = i64::from(self.short()?);
            let _unknown = self.short()?;
            let entry = u32::from_le_bytes(self.take(4)?.try_into().ok()?); // silent-ok: four bytes always fit.
            let _unknown = self.byte()?;
            functions.push(StageFunction {
                stage,
                entry: usize::try_from(entry).ok()?, // silent-ok: the caller reports the record.
                script: self.text()?,
                function: self.text()?,
            });
        }
        // The scripts of the aliases.
        for _ in 0..self.short()? {
            self.take(8)?;
            self.skip_scripts()?;
        }
        Some(functions)
    }

    fn line_script(&mut self, line: u32) -> Option<Option<LineScript>> {
        self.skip_scripts()?;
        if self.0.is_empty() {
            return Some(None);
        }
        let _format = self.byte()?;
        let flags = self.byte()?;
        let script = self.text()?;
        let mut functions = Vec::new();
        for _ in [BEGIN, END].iter().filter(|flag| flags & **flag != 0) {
            let _unknown = self.byte()?;
            if !self.text()?.eq_ignore_ascii_case(&script) {
                return None;
            }
            functions.push(self.text()?);
        }
        Some(Some(LineScript {
            line,
            script,
            functions,
        }))
    }
}

/// Script data with a list property and both functions, for tests.
#[cfg(test)]
pub(crate) fn test_script_data(script: &str, functions: [&str; 2]) -> Vec<u8> {
    let text = |text: &str| {
        let length = u16::try_from(text.len()).unwrap().to_le_bytes();
        [length.as_slice(), text.as_bytes()].concat()
    };
    let numbers = [2_u32.to_le_bytes(), [7; 4], [8; 4]].concat();
    let mut data = vec![5, 0, 2, 0, 1, 0];
    data.extend([text(script), vec![0, 1, 0]].concat());
    data.extend([text("Numbers"), vec![13, 1], numbers].concat());
    data.extend([vec![2, BEGIN | END], text(script)].concat());
    for function in functions {
        data.extend([vec![1], text(script), text(function)].concat());
    }
    data
}

/// Script data of a quest whose stages run functions, and an alias with a script, for tests.
#[cfg(test)]
pub(crate) fn test_stage_data(script: &str, functions: &[(u16, u32, &str)]) -> Vec<u8> {
    let text = |text: &str| {
        let length = u16::try_from(text.len()).unwrap().to_le_bytes();
        [length.as_slice(), text.as_bytes()].concat()
    };
    let one = [vec![5, 0, 2, 0, 1, 0], text(script), vec![0, 0, 0]].concat();
    let mut data = [one.clone(), vec![2]].concat();
    data.extend(u16::try_from(functions.len()).unwrap().to_le_bytes());
    data.extend(text(script));
    for (stage, entry, function) in functions {
        data.extend(stage.to_le_bytes());
        data.extend([0, 0]);
        data.extend(entry.to_le_bytes());
        data.extend([vec![1], text(script), text(function)].concat());
    }
    data.extend([vec![1, 0], vec![0; 8], one].concat());
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_functions_of_stages_come_before_the_scripts_of_aliases() {
        let data = test_stage_data("QF_1", &[(10, 0, "Fragment_1"), (300, 2, "Fragment_4")]);
        let functions = stage_functions(1, &data).unwrap();
        assert_eq!((functions[0].stage, functions[0].entry), (10, 0));
        assert_eq!((functions[1].stage, functions[1].entry), (300, 2));
        assert_eq!(functions[1].script, "QF_1");
        assert_eq!(functions[1].function, "Fragment_4");
        assert!(stage_functions(1, &data[..data.len() - 1]).is_err());
        assert!(stage_functions(1, &[data, vec![0]].concat()).is_err());
        assert_eq!(stage_functions(1, &[5, 0, 2, 0, 0, 0]), Ok(vec![]));
    }

    #[test]
    fn the_functions_come_after_the_scripts() {
        let data = test_script_data("TIF__01", ["Fragment_1", "Fragment_0"]);
        let script = line_script(1, &data).unwrap().unwrap();
        assert_eq!((script.line, script.script.as_str()), (1, "TIF__01"));
        assert_eq!(script.functions, ["Fragment_1", "Fragment_0"]);
        // Neither less nor more than that.
        assert!(line_script(1, &data[..data.len() - 1]).is_err());
        assert!(line_script(1, &[data, vec![0]].concat()).is_err());
    }

    #[test]
    fn a_script_without_functions_for_the_line_runs_nothing() {
        assert_eq!(line_script(1, &[5, 0, 2, 0, 0, 0]), Ok(None));
        assert!(line_script(1, &[]).is_err());
    }
}
