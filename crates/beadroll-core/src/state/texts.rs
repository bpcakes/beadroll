use crate::event::Field;
use crate::id::EventId;

use super::claim::Ended;

pub(crate) const TEXT_FIELDS: [Field; 4] = [
    Field::Description,
    Field::Design,
    Field::AcceptanceCriteria,
    Field::Notes,
];

pub fn is_text(field: Field) -> bool {
    TEXT_FIELDS.contains(&field)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextPlace {
    pub at: u64,
    pub len: u32,
    pub sum: [u8; 16],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    pub place: TextPlace,
    pub tags: Vec<(Field, Vec<EventId>)>,
    pub disputed: Vec<Field>,
    pub ended: Option<Ended>,
}

#[derive(Clone, Default)]
pub enum Texts {
    #[default]
    Here,
    Read(TextPlace),
    There(Box<Stored>),
}

impl Texts {
    pub fn here(&self) -> bool {
        !matches!(self, Texts::There(_))
    }
}

impl std::fmt::Debug for Texts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Texts::There(stored) => f.debug_tuple("There").field(stored).finish(),
            Texts::Here | Texts::Read(_) => f.write_str("Here"),
        }
    }
}

impl PartialEq for Texts {
    fn eq(&self, other: &Texts) -> bool {
        match (self, other) {
            (Texts::There(a), Texts::There(b)) => a == b,
            (Texts::There(_), _) | (_, Texts::There(_)) => false,
            _ => true,
        }
    }
}
