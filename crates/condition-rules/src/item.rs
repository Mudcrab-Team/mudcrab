//! One decoded condition. The values follow the `CTDA` schema in
//! `crates/converter/src/records/families/conditions.json`.

/// Id of a record in the converted world database. It is unique across the load order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FormId(pub u32);

/// How the answer of the function is compared with the authored value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operator {
    /// `==`
    Equal,
    /// `!=`
    NotEqual,
    /// `>`
    Greater,
    /// `>=`
    GreaterOrEqual,
    /// `<`
    Less,
    /// `<=`
    LessOrEqual,
    /// 6 or 7, which have no known meaning.
    Unrecognized(u8),
}

impl Operator {
    /// Read the operator number: the upper three bits of the first `CTDA` byte, shifted down.
    pub fn from_number(number: u8) -> Self {
        match number {
            0 => Self::Equal,
            1 => Self::NotEqual,
            2 => Self::Greater,
            3 => Self::GreaterOrEqual,
            4 => Self::Less,
            5 => Self::LessOrEqual,
            other => Self::Unrecognized(other),
        }
    }

    /// Compare `answer` with `expected`. The error is the number of an operator that has no known
    /// meaning. The comparison is exact; whether retail allows a small difference is unverified.
    #[allow(
        clippy::float_cmp,
        reason = "authored conditions compare flags and whole numbers for equality"
    )]
    pub fn compare(self, answer: f32, expected: f32) -> Result<bool, u8> {
        match self {
            Self::Equal => Ok(answer == expected),
            Self::NotEqual => Ok(answer != expected),
            Self::Greater => Ok(answer > expected),
            Self::GreaterOrEqual => Ok(answer >= expected),
            Self::Less => Ok(answer < expected),
            Self::LessOrEqual => Ok(answer <= expected),
            Self::Unrecognized(number) => Err(number),
        }
    }
}

/// The low five bits of the first `CTDA` byte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Flags(pub u8);

impl Flags {
    /// This condition and the next one belong to the same OR block.
    pub const OR: Self = Self(1);
    /// Reference parameters name an alias of the quest instead of a record.
    pub const USE_ALIASES: Self = Self(2);
    /// The comparison value is a global.
    pub const USE_GLOBAL: Self = Self(4);
    /// Reference parameters name an entry of the package data instead of a record.
    pub const USE_PACKAGE_DATA: Self = Self(8);
    /// Subject and target change places.
    pub const SWAP_SUBJECT_TARGET: Self = Self(16);

    /// True when every bit of `other` is set.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Which reference the function is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RunOn {
    /// The subject of the list.
    Subject,
    /// The target of the list.
    Target,
    /// The reference that the condition names.
    Reference,
    /// Whoever the subject is fighting.
    CombatTarget,
    /// A reference linked to the subject.
    LinkedReference,
    /// The reference that fills an alias of the quest.
    QuestAlias,
    /// A reference from the package data.
    PackageData,
    /// A reference from the story event.
    EventData,
    /// A number with no known meaning.
    Unrecognized(u32),
}

impl RunOn {
    /// Read the authored number.
    pub fn from_number(number: u32) -> Self {
        match number {
            0 => Self::Subject,
            1 => Self::Target,
            2 => Self::Reference,
            3 => Self::CombatTarget,
            4 => Self::LinkedReference,
            5 => Self::QuestAlias,
            6 => Self::PackageData,
            7 => Self::EventData,
            other => Self::Unrecognized(other),
        }
    }
}

/// The value that the answer of the function is compared with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Comparison {
    /// A fixed number.
    Value(f32),
    /// The current value of a global.
    Global(FormId),
    /// The converter could not keep the authored value, for example because the global is missing.
    Missing,
}

/// One parameter of a condition function. Its meaning depends on the function and on
/// [`Flags::USE_ALIASES`] and [`Flags::USE_PACKAGE_DATA`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Parameter {
    /// The authored word. `None` when it named a record that does not exist.
    pub raw: Option<u32>,
    /// The record, when the word names one.
    pub form: Option<FormId>,
    /// The text, for functions that take one.
    pub text: Option<String>,
}

/// One condition of a list.
#[derive(Clone, Debug, PartialEq)]
pub struct ConditionItem {
    /// Number of the condition function.
    pub function: u16,
    /// The two parameters of the function.
    pub parameters: [Parameter; 2],
    /// How the answer is compared.
    pub operator: Operator,
    /// What the answer is compared with.
    pub comparison: Comparison,
    /// Flag bits.
    pub flags: Flags,
    /// Which reference the function is about.
    pub run_on: RunOn,
    /// The named reference, for [`RunOn::Reference`].
    pub reference: Option<FormId>,
    /// The third parameter, for example the alias number for [`RunOn::QuestAlias`].
    pub run_on_argument: i32,
}
