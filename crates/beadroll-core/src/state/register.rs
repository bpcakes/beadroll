use crate::event::{Field, REGISTERS, status};
use crate::id::EventId;
use crate::json::Value;

use super::small::{IdMap, room_for_one};

const _: () = assert!(Field::ALL.len() <= u32::BITS as usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ValueField(Field);

impl ValueField {
    pub const ASSIGNEE: Self = Self(Field::Assignee);

    pub const REGISTERS: [Self; 10] = [
        Self(Field::Title),
        Self(Field::Description),
        Self(Field::Design),
        Self(Field::AcceptanceCriteria),
        Self(Field::Notes),
        Self(Field::Priority),
        Self(Field::IssueType),
        Self(Field::Assignee),
        Self(Field::EstimatedMinutes),
        Self(Field::ExternalRef),
    ];

    pub const fn new(field: Field) -> Option<Self> {
        match field {
            Field::Status | Field::CreatedAt | Field::UpdatedAt | Field::CreatedBy => None,
            Field::Title
            | Field::Description
            | Field::Design
            | Field::AcceptanceCriteria
            | Field::Notes
            | Field::Priority
            | Field::IssueType
            | Field::Assignee
            | Field::EstimatedMinutes
            | Field::ExternalRef
            | Field::ClosedAt
            | Field::CloseReason => Some(Self(field)),
        }
    }

    pub const fn field(self) -> Field {
        self.0
    }
}

const _: () = {
    assert!(ValueField::REGISTERS.len() == REGISTERS.len());
    let mut at = 0;
    while at < REGISTERS.len() {
        assert!(ValueField::REGISTERS[at].0 as u8 == REGISTERS[at] as u8);
        assert!(ValueField::new(REGISTERS[at]).is_some());
        at += 1;
    }
    assert!(ValueField::new(Field::ClosedAt).is_some());
    assert!(ValueField::new(Field::CloseReason).is_some());
    assert!(ValueField::new(Field::Status).is_none());
    assert!(ValueField::new(Field::CreatedAt).is_none());
    assert!(ValueField::new(Field::UpdatedAt).is_none());
    assert!(ValueField::new(Field::CreatedBy).is_none());
};

#[derive(Clone, Debug, PartialEq)]
pub struct StatusEntry {
    pub status: Value,
    pub closed_at: Option<Value>,
    pub close_reason: Option<Value>,
}

impl StatusEntry {
    pub(crate) fn conflict_reason(&self) -> Option<&Value> {
        (self.status.as_str() == Some(status::CLOSED))
            .then_some(self.close_reason.as_ref())
            .flatten()
            .filter(|reason| reason.truthy())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Register {
    Value(ValueField, IdMap<Value>),
    Status(IdMap<StatusEntry>),
}

impl Register {
    pub const fn field(&self) -> Field {
        match self {
            Self::Value(field, _) => field.field(),
            Self::Status(_) => Field::Status,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Value(_, tags) => tags.len(),
            Self::Status(tags) => tags.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn as_values(&self) -> Option<&IdMap<Value>> {
        match self {
            Self::Value(_, tags) => Some(tags),
            Self::Status(_) => None,
        }
    }

    pub fn as_status(&self) -> Option<&IdMap<StatusEntry>> {
        match self {
            Self::Status(tags) => Some(tags),
            Self::Value(..) => None,
        }
    }

    pub fn ids(&self) -> RegisterIds<'_> {
        match self {
            Self::Value(_, tags) => RegisterIds::Value(tags.slice().iter()),
            Self::Status(tags) => RegisterIds::Status(tags.slice().iter()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Registers(Vec<Register>);

impl Registers {
    pub(crate) fn from_distinct(entries: Vec<Register>) -> Option<Self> {
        let mut seen: u32 = 0;
        for entry in &entries {
            let bit = 1_u32 << entry.field().index();
            if seen & bit != 0 {
                return None;
            }
            seen |= bit;
        }
        Some(Self(entries))
    }

    pub(crate) fn into_entries(self) -> Vec<Register> {
        self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Register> {
        self.0.iter()
    }

    pub fn get(&self, field: Field) -> Option<&Register> {
        self.0.iter().find(|entry| entry.field() == field)
    }

    pub fn values(&self, field: Field) -> Option<&IdMap<Value>> {
        let wanted = ValueField::new(field)?;
        self.0.iter().find_map(|entry| match entry {
            Register::Value(held, tags) if *held == wanted => Some(tags),
            Register::Value(..) | Register::Status(_) => None,
        })
    }

    pub fn status(&self) -> Option<&IdMap<StatusEntry>> {
        self.0.iter().find_map(Register::as_status)
    }

    pub(crate) fn insert_value(&mut self, field: ValueField, tags: IdMap<Value>) {
        for entry in &mut self.0 {
            if let Register::Value(held, slot) = entry
                && *held == field
            {
                *slot = tags;
                return;
            }
        }
        room_for_one(&mut self.0);
        self.0.push(Register::Value(field, tags));
    }

    pub(crate) fn with_value_mut(&mut self, field: ValueField, f: impl FnOnce(&mut IdMap<Value>)) {
        for entry in &mut self.0 {
            if let Register::Value(held, tags) = entry
                && *held == field
            {
                f(tags);
                return;
            }
        }
        let mut tags = IdMap::default();
        f(&mut tags);
        room_for_one(&mut self.0);
        self.0.push(Register::Value(field, tags));
    }

    pub(crate) fn insert_status(&mut self, tags: IdMap<StatusEntry>) {
        for entry in &mut self.0 {
            if let Register::Status(slot) = entry {
                *slot = tags;
                return;
            }
        }
        room_for_one(&mut self.0);
        self.0.push(Register::Status(tags));
    }

    pub(crate) fn with_status_mut(&mut self, f: impl FnOnce(&mut IdMap<StatusEntry>)) {
        for entry in &mut self.0 {
            if let Register::Status(tags) = entry {
                f(tags);
                return;
            }
        }
        let mut tags = IdMap::default();
        f(&mut tags);
        room_for_one(&mut self.0);
        self.0.push(Register::Status(tags));
    }
}

impl<'a> IntoIterator for &'a Registers {
    type Item = &'a Register;
    type IntoIter = std::slice::Iter<'a, Register>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

pub enum RegisterIds<'a> {
    Value(std::slice::Iter<'a, (EventId, Value)>),
    Status(std::slice::Iter<'a, (EventId, StatusEntry)>),
}

impl Iterator for RegisterIds<'_> {
    type Item = EventId;

    fn next(&mut self) -> Option<EventId> {
        match self {
            RegisterIds::Value(iter) => iter.next().map(|(id, _)| *id),
            RegisterIds::Status(iter) => iter.next().map(|(id, _)| *id),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            RegisterIds::Value(iter) => iter.size_hint(),
            RegisterIds::Status(iter) => iter.size_hint(),
        }
    }
}

impl ExactSizeIterator for RegisterIds<'_> {}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64) -> EventId {
        EventId::parse(&beadroll_test_support::events::id_at(0x0190_0000_0000, n)).unwrap()
    }

    #[test]
    fn registers_preserve_first_seen_order_and_reject_duplicate_fields() {
        for excluded in [
            Field::Status,
            Field::CreatedAt,
            Field::UpdatedAt,
            Field::CreatedBy,
        ] {
            assert_eq!(ValueField::new(excluded), None, "{excluded:?}");
        }
        let title = ValueField::new(Field::Title).unwrap();
        let priority = ValueField::new(Field::Priority).unwrap();

        let mut registers = Registers::default();
        registers.with_value_mut(title, |tags| tags.insert(id(1), Value::from("a")));
        registers.with_status_mut(|tags| {
            tags.insert(
                id(2),
                StatusEntry {
                    status: Value::from("open"),
                    closed_at: None,
                    close_reason: None,
                },
            );
        });
        registers.with_value_mut(priority, |tags| tags.insert(id(3), Value::from(1)));
        registers.with_value_mut(title, |tags| tags.insert(id(4), Value::from("b")));

        let fields: Vec<Field> = registers.iter().map(Register::field).collect();
        assert_eq!(fields, [Field::Title, Field::Status, Field::Priority]);
        assert_eq!(registers.values(Field::Status), None);
        assert_eq!(registers.values(Field::Title).map(IdMap::len), Some(2));
        assert_eq!(registers.status().map(IdMap::len), Some(1));

        let duplicated = vec![
            Register::Value(title, IdMap::of(id(1), Value::from("a"))),
            Register::Value(title, IdMap::of(id(2), Value::from("b"))),
        ];
        assert!(Registers::from_distinct(duplicated).is_none());

        let duplicated_status = vec![
            Register::Status(IdMap::default()),
            Register::Status(IdMap::default()),
        ];
        assert!(Registers::from_distinct(duplicated_status).is_none());
    }
}
