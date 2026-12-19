mod writer;

use std::sync::Arc;

use crate::id::EventId;
use crate::json::{Int, Object, Value};
use crate::op::OpName;
use crate::state::{ContentSum, Target};

#[cfg(test)]
pub(super) use writer::bytes_of;
pub(crate) use writer::{TabledWriter, TrailerWriter, Writer};

pub(crate) const NESTING: usize = 512 + 8;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unreadable projection: {0}")]
pub struct Unreadable(pub(crate) &'static str);

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Table {
    pub(crate) names: Vec<Arc<str>>,
    pub(crate) values: Vec<Arc<Value>>,
}

pub(crate) enum ReadInterning<'a> {
    Inline(Table),
    Fixed(std::borrow::Cow<'a, Table>, usize),
}

#[derive(Clone, Copy)]
pub(super) struct GroupTable<'a> {
    table: &'a Table,
    bytes: usize,
}

impl<'a> GroupTable<'a> {
    fn fork(self) -> std::borrow::Cow<'a, Table> {
        // Keep frequent reference-count updates local, but never duplicate a large table.
        if self.bytes > 16 * 1024 {
            return std::borrow::Cow::Borrowed(self.table);
        }
        std::borrow::Cow::Owned(Table {
            names: self
                .table
                .names
                .iter()
                .map(|name| Arc::from(name.as_ref()))
                .collect(),
            values: self
                .table
                .values
                .iter()
                .map(|value| Arc::new(value.as_ref().clone()))
                .collect(),
        })
    }
}

pub(crate) struct Reader<'a, I = ReadInterning<'a>> {
    bytes: &'a [u8],
    at: usize,
    value_slots_left: usize,
    interning: I,
    base: usize,
}

pub(crate) type TrailerReader<'a> = Reader<'a, ()>;

pub(crate) struct Tabled<'a> {
    pub(crate) records: Reader<'a>,
    pub(crate) trailer: TrailerReader<'a>,
    pub(crate) table: Table,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Reader<'a> {
        Reader {
            bytes,
            at: 0,
            value_slots_left: bytes.len(),
            interning: ReadInterning::Inline(Table::default()),
            base: 0,
        }
    }

    pub(super) fn fixed(bytes: &'a [u8], table: GroupTable<'a>) -> Self {
        Self {
            bytes,
            at: 0,
            value_slots_left: bytes.len(),
            interning: ReadInterning::Fixed(table.fork(), table.bytes),
            base: 0,
        }
    }

    pub(super) fn table(&self) -> Result<GroupTable<'_>, Unreadable> {
        match &self.interning {
            ReadInterning::Fixed(table, bytes) => Ok(GroupTable {
                table,
                bytes: *bytes,
            }),
            ReadInterning::Inline(_) => Err(Unreadable("a fixed table")),
        }
    }

    pub(crate) fn tabled(bytes: &'a [u8]) -> Result<Tabled<'a>, Unreadable> {
        let head: [u8; 8] = (bytes.get(..8))
            .and_then(|head| head.try_into().ok())
            .ok_or(Unreadable("cut short"))?;
        let at = usize::try_from(u64::from_le_bytes(head)).map_err(|_| Unreadable("a table"))?;
        let (records, after) = (bytes.get(8..at), bytes.get(at..));
        let (Some(records), Some(after)) = (records, after) else {
            return Err(Unreadable("a table"));
        };
        let mut trailer = Reader {
            bytes: after,
            at: 0,
            value_slots_left: after.len(),
            interning: (),
            base: at,
        };
        let mut table = Table::default();
        for _ in 0..trailer.count()? {
            table.names.push(Arc::from(trailer.text()?));
        }
        for _ in 0..trailer.count()? {
            table.values.push(Arc::new(trailer.value()?));
        }
        let records = Reader {
            bytes: records,
            at: 0,
            value_slots_left: records.len(),
            interning: ReadInterning::Fixed(std::borrow::Cow::Owned(table.clone()), trailer.at),
            base: 8,
        };
        Ok(Tabled {
            records,
            trailer,
            table,
        })
    }
}

impl<'a, I> Reader<'a, I> {
    pub(crate) fn at(&self) -> usize {
        self.base + self.at
    }

    pub(super) fn remaining(&self) -> Result<&'a [u8], Unreadable> {
        self.bytes
            .get(self.at..)
            .ok_or(Unreadable("past record data"))
    }

    pub(crate) fn done(self) -> Result<(), Unreadable> {
        if self.at == self.bytes.len() {
            Ok(())
        } else {
            Err(Unreadable("bytes after the end"))
        }
    }

    pub(super) fn take(&mut self, n: usize) -> Result<&'a [u8], Unreadable> {
        let end = self.at.checked_add(n).ok_or(Unreadable("a length"))?;
        let taken = self
            .bytes
            .get(self.at..end)
            .ok_or(Unreadable("cut short"))?;
        self.at = end;
        Ok(taken)
    }

    pub(crate) fn byte(&mut self) -> Result<u8, Unreadable> {
        Ok(self.take(1)?.first().copied().unwrap_or_default())
    }

    pub(crate) fn flag(&mut self) -> Result<bool, Unreadable> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Unreadable("a flag")),
        }
    }

    pub(crate) fn number(&mut self) -> Result<u64, Unreadable> {
        let mut n: u64 = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            if shift == 63 && byte > 1 {
                return Err(Unreadable("a number"));
            }
            n |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(n);
            }
        }
        Err(Unreadable("a number"))
    }

    pub(crate) fn small(&mut self) -> Result<u32, Unreadable> {
        u32::try_from(self.number()?).map_err(|_| Unreadable("a position"))
    }

    pub(crate) fn index(&mut self) -> Result<usize, Unreadable> {
        usize::try_from(self.number()?).map_err(|_| Unreadable("an index"))
    }

    pub(super) fn variant<T: Copy>(
        &mut self,
        options: &[T],
        expected: &'static str,
    ) -> Result<T, Unreadable> {
        options
            .get(self.index()?)
            .copied()
            .ok_or(Unreadable(expected))
    }

    pub(crate) fn count(&mut self) -> Result<usize, Unreadable> {
        let n = usize::try_from(self.number()?).map_err(|_| Unreadable("a count"))?;
        if n > self.bytes.len() - self.at {
            return Err(Unreadable("a count"));
        }
        Ok(n)
    }

    pub(crate) fn list<T>(
        &mut self,
        mut read: impl FnMut(&mut Self) -> Result<T, Unreadable>,
    ) -> Result<Vec<T>, Unreadable> {
        self.list_with_previous(|r, _| read(r))
    }

    pub(crate) fn list_with_previous<T>(
        &mut self,
        mut read: impl FnMut(&mut Self, Option<&T>) -> Result<T, Unreadable>,
    ) -> Result<Vec<T>, Unreadable> {
        // Reserve short lists exactly. A damaged count can be as large as the bytes left.
        let count = self.count()?;
        let mut items = Vec::with_capacity(count.min(8));
        for _ in 0..count {
            items.push(read(self, items.last())?);
        }
        Ok(items)
    }

    pub(crate) fn text(&mut self) -> Result<String, Unreadable> {
        let n = self.count()?;
        let bytes = self.take(n)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| Unreadable("a text"))
    }

    pub(crate) fn id(&mut self) -> Result<EventId, Unreadable> {
        let bytes: [u8; 16] = self.take(16)?.try_into().map_err(|_| Unreadable("an id"))?;
        Ok(EventId::from_u128(u128::from_be_bytes(bytes)))
    }

    pub(crate) fn content_sum(&mut self) -> Result<ContentSum, Unreadable> {
        let bytes: [u8; 16] = self.take(16)?.try_into().map_err(|_| Unreadable("a sum"))?;
        Ok(ContentSum::from_bytes(bytes))
    }

    pub(crate) fn ids(&mut self) -> Result<Vec<EventId>, Unreadable> {
        self.list(Self::id)
    }

    pub(crate) fn optional<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, Unreadable>,
    ) -> Result<Option<T>, Unreadable> {
        self.flag()?.then(|| read(self)).transpose()
    }

    pub(crate) fn optional_id(&mut self) -> Result<Option<EventId>, Unreadable> {
        self.optional(Self::id)
    }

    pub(crate) fn op_name(&mut self) -> Result<OpName, Unreadable> {
        self.variant(&OpName::ALL, "an operation")
    }

    pub(crate) fn target(&mut self) -> Result<Target, Unreadable> {
        match self.byte()? {
            0 => Ok(Target::Id(self.id()?)),
            1 => Target::text(self.text()?).ok_or(Unreadable("a target")),
            _ => Err(Unreadable("a target")),
        }
    }

    pub(crate) fn optional_target(&mut self) -> Result<Option<Target>, Unreadable> {
        self.optional(Self::target)
    }

    pub(crate) fn optional_text(&mut self) -> Result<Option<String>, Unreadable> {
        self.optional(Self::text)
    }
}

impl Reader<'_> {
    fn interned<T: ?Sized>(
        &mut self,
        what: &'static str,
        entries: fn(&Table) -> &[Arc<T>],
        add: fn(&mut Table, Arc<T>),
        read: impl FnOnce(&mut Self) -> Result<Arc<T>, Unreadable>,
    ) -> Result<Arc<T>, Unreadable> {
        let n = self.number()?;
        if n == 0 {
            if matches!(self.interning, ReadInterning::Fixed(..)) {
                return Err(Unreadable(what));
            }
            let value = read(self)?;
            if let ReadInterning::Inline(table) = &mut self.interning {
                add(table, Arc::clone(&value));
            }
            return Ok(value);
        }
        let table = match &self.interning {
            ReadInterning::Fixed(t, _) => t.as_ref(),
            ReadInterning::Inline(t) => t,
        };
        usize::try_from(n - 1)
            .ok()
            .and_then(|at| entries(table).get(at))
            .cloned()
            .ok_or(Unreadable(what))
    }

    pub(crate) fn name(&mut self) -> Result<Arc<str>, Unreadable> {
        self.interned(
            "a name",
            |t| &t.names,
            |t, name| t.names.push(name),
            |r| r.text().map(Arc::from),
        )
    }

    pub(crate) fn optional_name(&mut self) -> Result<Option<Arc<str>>, Unreadable> {
        self.optional(Self::name)
    }

    pub(crate) fn shared(&mut self) -> Result<Arc<Value>, Unreadable> {
        self.interned(
            "a shared value",
            |t| &t.values,
            |t, value| t.values.push(value),
            |r| r.value().map(Arc::new),
        )
    }

    pub(crate) fn optional_shared(&mut self) -> Result<Option<Arc<Value>>, Unreadable> {
        self.optional(Self::shared)
    }
}

impl<I> Reader<'_, I> {
    pub(crate) fn value(&mut self) -> Result<Value, Unreadable> {
        self.value_within(NESTING)
    }

    fn container_count(&mut self) -> Result<usize, Unreadable> {
        let count = self.count()?;
        self.value_slots_left = self
            .value_slots_left
            .checked_sub(count)
            .ok_or(Unreadable("value container counts"))?;
        Ok(count)
    }

    fn value_within(&mut self, depth: usize) -> Result<Value, Unreadable> {
        Ok(match self.byte()? {
            0 => Value::Null,
            1 => Value::Bool(false),
            2 => Value::Bool(true),
            3 => {
                let n = self.number()?;
                Value::Int(Int::from(((n >> 1) as i64) ^ -((n & 1) as i64)))
            }
            4 => Value::Int(Int::parse(&self.text()?).ok_or(Unreadable("an integer"))?),
            5 => {
                let bytes: [u8; 8] = self
                    .take(8)?
                    .try_into()
                    .map_err(|_| Unreadable("a float"))?;
                Value::Float(f64::from_bits(u64::from_be_bytes(bytes)))
            }
            6 => Value::Str(self.text()?),
            7 => {
                let depth = depth.checked_sub(1).ok_or(Unreadable("nesting"))?;
                let n = self.container_count()?;
                let mut items = Vec::new();
                items
                    .try_reserve_exact(n)
                    .map_err(|_| Unreadable("an array allocation"))?;
                for _ in 0..n {
                    items.push(self.value_within(depth)?);
                }
                Value::Array(items)
            }
            8 => {
                let depth = depth.checked_sub(1).ok_or(Unreadable("nesting"))?;
                Value::from(self.object_within(depth)?)
            }
            _ => return Err(Unreadable("a value")),
        })
    }

    pub(crate) fn object(&mut self) -> Result<Object, Unreadable> {
        self.object_within(NESTING)
    }

    fn object_within(&mut self, depth: usize) -> Result<Object, Unreadable> {
        let n = self.container_count()?;
        let mut members = Object::new();
        members
            .try_reserve_exact(n)
            .map_err(|_| Unreadable("an object allocation"))?;
        for _ in 0..n {
            let key = self.text()?;
            let value = self.value_within(depth)?;
            members.insert(key, value);
        }
        Ok(members)
    }

    pub(crate) fn optional_value(&mut self) -> Result<Option<Value>, Unreadable> {
        self.optional(Self::value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_id_lists_fit_exactly_and_longer_ones_still_check_every_id() {
        for count in [0_u8, 1, 2, 8, 9, 100] {
            let mut bytes = vec![count];
            for id in 0..u128::from(count) {
                bytes.extend_from_slice(&id.to_be_bytes());
            }
            let mut reader = Reader::new(&bytes);
            let ids = reader.ids().unwrap();
            if count <= 8 {
                assert_eq!(ids.capacity(), usize::from(count));
            }
            assert!(
                ids.into_iter()
                    .map(EventId::as_u128)
                    .eq(0..u128::from(count))
            );
            reader.done().unwrap();
            bytes.pop();
            assert!(Reader::new(&bytes).ids().is_err());
        }
    }
}
