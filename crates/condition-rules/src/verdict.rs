//! The three-valued result, and how the conditions of a list combine.

/// Result of one condition or of a whole list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// The conditions pass.
    True,
    /// The conditions fail.
    False,
    /// A missing fact decides the result, so neither answer is safe.
    Unknown,
}

impl Verdict {
    /// Both must pass. One failure decides, even when the other side is unknown.
    pub fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
        }
    }

    /// One must pass. One pass decides, even when the other side is unknown.
    pub fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
        }
    }
}

impl From<bool> for Verdict {
    fn from(passes: bool) -> Self {
        if passes { Self::True } else { Self::False }
    }
}

/// Combine the verdicts of a list. Each comes with the state of its OR flag.
///
/// An OR flag joins a condition to the next one. Joined conditions form a block, a block passes when
/// one of its conditions passes, and the list passes when every block does. So `A AND B OR C AND D`
/// means `A AND (B OR C) AND D`. An OR flag on the last condition has nothing to join and changes
/// nothing. An empty list passes.
///
/// Source: the Creation Kit wiki, <https://ck.uesp.net/wiki/Condition>, which gives OR precedence
/// over AND. This is not yet confirmed by an in-game test, so the rule lives in this one function.
pub fn combine(verdicts: impl IntoIterator<Item = (Verdict, bool)>) -> Verdict {
    let mut list = Verdict::True;
    let mut block: Option<Verdict> = None;
    for (verdict, or_next) in verdicts {
        let joined = block.map_or(verdict, |earlier| earlier.or(verdict));
        if or_next {
            block = Some(joined);
        } else {
            list = list.and(joined);
            block = None;
        }
    }
    block.map_or(list, |open| list.and(open))
}

#[cfg(test)]
mod tests {
    use super::Verdict::{False, True, Unknown};
    use super::combine;

    const AND: bool = false;
    const OR: bool = true;

    #[test]
    fn unknown_yields_only_to_a_deciding_side() {
        for (left, right, and, or) in [
            (True, True, True, True),
            (True, False, False, True),
            (True, Unknown, Unknown, True),
            (False, False, False, False),
            (False, Unknown, False, Unknown),
            (Unknown, Unknown, Unknown, Unknown),
        ] {
            assert_eq!(left.and(right), and, "{left:?} and {right:?}");
            assert_eq!(right.and(left), and, "{right:?} and {left:?}");
            assert_eq!(left.or(right), or, "{left:?} or {right:?}");
            assert_eq!(right.or(left), or, "{right:?} or {left:?}");
        }
    }

    #[test]
    fn an_or_block_binds_tighter_than_and() {
        // True AND (False OR True) AND True. Read from left to right it would pass as well, so the
        // next two cases tell the orders apart.
        assert_eq!(
            combine([(True, AND), (False, OR), (True, AND), (True, AND)]),
            True
        );
        // False AND (False OR True): from left to right, (False AND False) OR True would pass.
        assert_eq!(combine([(False, AND), (False, OR), (True, AND)]), False);
        // (True OR False) AND False: with AND first, True OR (False AND False) would pass.
        assert_eq!(combine([(True, OR), (False, AND), (False, AND)]), False);
    }

    #[test]
    fn two_or_blocks_must_both_pass() {
        let list = |last| combine([(True, OR), (False, AND), (False, OR), (last, AND)]);
        assert_eq!(list(True), True);
        assert_eq!(list(False), False);
        assert_eq!(list(Unknown), Unknown);
    }

    #[test]
    fn an_or_flag_on_the_last_condition_changes_nothing() {
        for verdict in [True, False, Unknown] {
            assert_eq!(combine([(verdict, OR)]), verdict);
            assert_eq!(combine([(True, AND), (verdict, OR)]), verdict);
        }
    }

    #[test]
    fn an_empty_list_passes() {
        assert_eq!(combine([]), True);
    }
}
