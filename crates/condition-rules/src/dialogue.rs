//! Which line of a dialogue topic an actor says.

use crate::verdict::Verdict;

/// The flags of a line that change how a topic is searched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineFlags {
    /// The line is one of several, and the game picks one at random.
    pub random: bool,
    /// The line is the last one of such a group.
    pub random_end: bool,
}

/// The result of a search through the lines of a topic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// No line passes, so the actor has nothing to say about the topic.
    Nothing,
    /// The positions of the lines that can be said. More than one means a random pick.
    OneOf(Vec<usize>),
    /// The line at this position has conditions without an answer, and they decide the result.
    Unknown(usize),
}

/// Search the lines of a topic in their order. Later lines are not asked for once the result is
/// certain.
///
/// The first line that passes is said. A passing line with the random flag starts a group instead:
/// every line that passes joins it, up to and including the first one that is not random or that
/// ends the group. Lines that do not pass change nothing, whatever their flags are.
///
/// Source: the Creation Kit wiki, <https://ck.uesp.net/wiki/Topic> (revision 26287) and
/// <https://ck.uesp.net/wiki/Topic_Info> (revision 23817). Not confirmed by an in-game test.
pub fn choose_line(lines: impl IntoIterator<Item = (Verdict, LineFlags)>) -> Choice {
    let mut group = Vec::new();
    for (position, (verdict, flags)) in lines.into_iter().enumerate() {
        match verdict {
            Verdict::False => {}
            Verdict::Unknown => return Choice::Unknown(position),
            Verdict::True => {
                group.push(position);
                if !flags.random || flags.random_end {
                    break;
                }
            }
        }
    }
    if group.is_empty() {
        Choice::Nothing
    } else {
        Choice::OneOf(group)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Verdict::{False, True, Unknown};

    const PLAIN: LineFlags = LineFlags {
        random: false,
        random_end: false,
    };
    const RANDOM: LineFlags = LineFlags {
        random: true,
        random_end: false,
    };
    const LAST: LineFlags = LineFlags {
        random: true,
        random_end: true,
    };

    #[test]
    fn the_first_line_that_passes_is_said() {
        assert_eq!(choose_line([]), Choice::Nothing);
        assert_eq!(choose_line([(False, PLAIN)]), Choice::Nothing);
        let lines = [(False, PLAIN), (True, PLAIN), (True, PLAIN)];
        assert_eq!(choose_line(lines), Choice::OneOf(vec![1]));
    }

    #[test]
    fn random_lines_form_a_group() {
        // The line that is not random joins the group and ends it.
        let lines = [(True, RANDOM), (False, LAST), (True, RANDOM), (True, PLAIN)];
        assert_eq!(
            choose_line(lines.into_iter().chain([(True, PLAIN)])),
            Choice::OneOf(vec![0, 2, 3])
        );
        let lines = [(True, RANDOM), (True, LAST), (True, RANDOM)];
        assert_eq!(choose_line(lines), Choice::OneOf(vec![0, 1]));
        // The topic can end before the group does.
        assert_eq!(choose_line([(True, RANDOM)]), Choice::OneOf(vec![0]));
    }

    #[test]
    fn an_unknown_line_counts_only_before_the_result_is_certain() {
        let lines = [(False, PLAIN), (Unknown, PLAIN), (True, PLAIN)];
        assert_eq!(choose_line(lines), Choice::Unknown(1));
        assert_eq!(
            choose_line([(True, RANDOM), (Unknown, RANDOM)]),
            Choice::Unknown(1)
        );
        assert_eq!(
            choose_line([(True, PLAIN), (Unknown, PLAIN)]),
            Choice::OneOf(vec![0])
        );
    }

    #[test]
    fn later_lines_are_not_asked_for() {
        let mut asked = 0;
        let lines = [True, True].map(|verdict| (verdict, PLAIN));
        choose_line(lines.into_iter().inspect(|_| asked += 1));
        assert_eq!(asked, 1);
    }
}
