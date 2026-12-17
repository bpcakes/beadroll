use std::hash::{DefaultHasher, Hasher as _};

use crate::event::Field;
use crate::id::EventId;

use super::claim::Ended;

fn pass(bytes: &[u8], start: u8) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write_u8(start);
    hasher.write(bytes);
    hasher.finish()
}

fn sum_bytes(bytes: &[u8]) -> [u8; 16] {
    let half = |start: u8| pass(bytes, start);
    let mut out = [0; 16];
    let halves = (half(0).to_le_bytes().into_iter()).chain(half(1).to_le_bytes());
    for (slot, byte) in out.iter_mut().zip(halves) {
        *slot = byte;
    }
    out
}

/// ```compile_fail,E0308
/// use beadroll_core::state::{TextPlace, TextsGeneration};
/// let _ = TextPlace {
///     at: 0,
///     len: 0,
///     sum: TextsGeneration::ZERO,
/// };
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ContentSum([u8; 16]);

impl ContentSum {
    pub fn passes(bytes: &[u8]) -> [impl Fn() -> u64 + Copy + Send + Sync + '_; 2] {
        [0, 1].map(|start| move || pass(bytes, start))
    }

    pub fn from_passes(low: u64, high: u64) -> Self {
        Self((u128::from(low) | (u128::from(high) << 64)).to_le_bytes())
    }
}

/// ```compile_fail,E0308
/// use beadroll_core::{projection::sum, state::State};
/// fn pass_checksum_as_generation(state: &mut State) {
///     state.set_texts_file(Some(sum(b"texts")));
/// }
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextsGeneration([u8; 16]);

macro_rules! checksum_methods {
    ($name:ident) => {
        impl $name {
            pub const ZERO: Self = Self([0; 16]);

            pub fn of(bytes: &[u8]) -> Self {
                Self(sum_bytes(bytes))
            }

            pub const fn from_bytes(bytes: [u8; 16]) -> Self {
                Self(bytes)
            }

            pub const fn as_bytes(&self) -> &[u8; 16] {
                &self.0
            }

            pub const fn into_bytes(self) -> [u8; 16] {
                self.0
            }
        }
    };
}

checksum_methods!(ContentSum);
checksum_methods!(TextsGeneration);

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
    pub sum: ContentSum,
}

impl TextPlace {
    pub fn bytes_in(self, file: &[u8]) -> Option<&[u8]> {
        let start = usize::try_from(self.at).ok()?;
        file.get(start..)?.get(..self.len as usize)
    }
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
