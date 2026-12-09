use std::collections::HashMap;
use std::sync::Arc;

use crate::id::EventId;
use crate::json::{Int, Object, Value};
use crate::op::OpName;
use crate::order::position;
use crate::state::{ContentSum, Target};

pub(crate) const NESTING: usize = 512 + 8;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unreadable projection: {0}")]
pub struct Unreadable(pub(crate) &'static str);

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Table {
    pub(crate) names: Vec<Arc<str>>,
    pub(crate) values: Vec<Arc<Value>>,
}

#[derive(Default)]
struct Numbering {
    table: Table,
    names: HashMap<Arc<str>, u32>,
    addresses: HashMap<usize, u32>,
    contents: Option<HashMap<Vec<u8>, u32>>,
}

impl Numbering {
    fn of(table: Table) -> Numbering {
        let names = (table.names.iter().enumerate())
            .map(|(n, name)| (Arc::clone(name), position(n)))
            .collect();
        let addresses = (table.values.iter().enumerate())
            .map(|(n, value)| (Arc::as_ptr(value) as usize, position(n)))
            .collect();
        Numbering {
            table,
            names,
            addresses,
            contents: None,
        }
    }

    fn name(&mut self, name: &Arc<str>) -> u32 {
        if let Some(number) = self.names.get(name) {
            return *number;
        }
        let number = position(self.table.names.len());
        self.table.names.push(Arc::clone(name));
        self.names.insert(Arc::clone(name), number);
        number
    }

    fn value(&mut self, value: &Arc<Value>) -> u32 {
        let address = Arc::as_ptr(value) as usize;
        if let Some(number) = self.addresses.get(&address) {
            return *number;
        }
        let values = &self.table.values;
        let contents = self.contents.get_or_insert_with(|| {
            (values.iter().enumerate())
                .map(|(n, value)| (bytes_of(value), position(n)))
                .collect()
        });
        let bytes = bytes_of(value);
        let number = match contents.get(&bytes) {
            Some(number) => *number,
            None => {
                let number = position(self.table.values.len());
                contents.insert(bytes, number);
                self.table.values.push(Arc::clone(value));
                number
            }
        };
        self.addresses.insert(address, number);
        number
    }
}

pub(super) fn bytes_of(value: &Value) -> Vec<u8> {
    let mut w = Writer::default();
    w.value(value);
    w.finish()
}

enum WriteMode {
    Inline {
        names: HashMap<Arc<str>, u32>,
        shared: HashMap<usize, u32>,
    },
    Tabled(Numbering),
}

impl Default for WriteMode {
    fn default() -> WriteMode {
        WriteMode::Inline {
            names: HashMap::new(),
            shared: HashMap::new(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Writer {
    out: Vec<u8>,
    mode: WriteMode,
}

pub(crate) struct TabledWriter {
    writer: Writer,
}

impl TabledWriter {
    pub(crate) fn new(table: Table, capacity: usize) -> TabledWriter {
        let mut out = Vec::with_capacity(capacity);
        out.extend_from_slice(&[0; 8]);
        TabledWriter {
            writer: Writer {
                out,
                mode: WriteMode::Tabled(Numbering::of(table)),
            },
        }
    }

    pub(crate) fn records(&mut self) -> &mut Writer {
        &mut self.writer
    }

    pub(crate) fn write_table(self) -> (TrailerWriter, Table) {
        let mut out = self.writer.out;
        let at = (out.len() as u64).to_le_bytes();
        if let Some(head) = out.get_mut(..8) {
            head.copy_from_slice(&at);
        }
        let table = match self.writer.mode {
            WriteMode::Tabled(numbering) => numbering.table,
            WriteMode::Inline { .. } => Table::default(),
        };
        let mut writer = Writer {
            out,
            mode: WriteMode::default(),
        };
        writer.count(table.names.len());
        for name in &table.names {
            writer.text(name);
        }
        writer.count(table.values.len());
        for value in &table.values {
            writer.value(value);
        }
        (TrailerWriter { out: writer.out }, table)
    }
}

pub(crate) struct TrailerWriter {
    out: Vec<u8>,
}

impl TrailerWriter {
    pub(crate) fn copy(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    pub(crate) fn number(&mut self, n: u64) {
        write_number(&mut self.out, n);
    }

    pub(crate) fn count(&mut self, n: usize) {
        self.number(n as u64);
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.out
    }
}

fn write_number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push((n as u8) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

impl Writer {
    pub(crate) fn copy(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.out
    }

    pub(crate) fn byte(&mut self, byte: u8) {
        self.out.push(byte);
    }

    pub(crate) fn number(&mut self, n: u64) {
        write_number(&mut self.out, n);
    }

    pub(crate) fn count(&mut self, n: usize) {
        self.number(n as u64);
    }

    pub(crate) fn text(&mut self, text: &str) {
        self.count(text.len());
        self.out.extend_from_slice(text.as_bytes());
    }

    pub(crate) fn id(&mut self, id: EventId) {
        self.out.extend_from_slice(&id.as_u128().to_be_bytes());
    }

    pub(crate) fn content_sum(&mut self, sum: ContentSum) {
        self.out.extend_from_slice(sum.as_bytes());
    }

    pub(crate) fn ids<'a>(&mut self, ids: impl ExactSizeIterator<Item = &'a EventId>) {
        self.count(ids.len());
        for id in ids {
            self.id(*id);
        }
    }

    pub(crate) fn optional_id(&mut self, id: Option<EventId>) {
        self.byte(u8::from(id.is_some()));
        if let Some(id) = id {
            self.id(id);
        }
    }

    pub(crate) fn op_name(&mut self, op: OpName) {
        self.count(op.index());
    }

    pub(crate) fn target(&mut self, to: &Target) {
        match to {
            Target::Id(id) => {
                self.byte(0);
                self.id(*id);
            }
            Target::Text(text) => {
                self.byte(1);
                self.text(text);
            }
        }
    }

    pub(crate) fn optional_target(&mut self, to: Option<&Target>) {
        self.byte(u8::from(to.is_some()));
        if let Some(to) = to {
            self.target(to);
        }
    }

    pub(crate) fn optional_text(&mut self, text: Option<&str>) {
        self.byte(u8::from(text.is_some()));
        if let Some(text) = text {
            self.text(text);
        }
    }

    pub(crate) fn name(&mut self, name: &Arc<str>) {
        match &mut self.mode {
            WriteMode::Tabled(table) => {
                let number = table.name(name);
                write_number(&mut self.out, u64::from(number) + 1);
            }
            WriteMode::Inline { names, .. } => match names.get(name) {
                Some(number) => write_number(&mut self.out, u64::from(*number) + 1),
                None => {
                    let number = position(names.len());
                    names.insert(Arc::clone(name), number);
                    write_number(&mut self.out, 0);
                    self.text(name);
                }
            },
        }
    }

    pub(crate) fn optional_name(&mut self, name: Option<&Arc<str>>) {
        self.byte(u8::from(name.is_some()));
        if let Some(name) = name {
            self.name(name);
        }
    }

    pub(crate) fn shared(&mut self, value: &Arc<Value>) {
        match &mut self.mode {
            WriteMode::Tabled(table) => {
                let number = table.value(value);
                write_number(&mut self.out, u64::from(number) + 1);
            }
            WriteMode::Inline { shared, .. } => {
                let address = Arc::as_ptr(value) as usize;
                match shared.get(&address) {
                    Some(number) => write_number(&mut self.out, u64::from(*number) + 1),
                    None => {
                        let number = position(shared.len());
                        shared.insert(address, number);
                        write_number(&mut self.out, 0);
                        self.value(value);
                    }
                }
            }
        }
    }

    pub(crate) fn optional_shared(&mut self, value: Option<&Arc<Value>>) {
        self.byte(u8::from(value.is_some()));
        if let Some(value) = value {
            self.shared(value);
        }
    }

    pub(crate) fn value(&mut self, value: &Value) {
        match value {
            Value::Null => self.byte(0),
            Value::Bool(false) => self.byte(1),
            Value::Bool(true) => self.byte(2),
            Value::Int(n) => match n.as_i64() {
                Some(small) => {
                    self.byte(3);
                    self.number(((small << 1) ^ (small >> 63)) as u64);
                }
                None => {
                    self.byte(4);
                    self.text(&n.to_string());
                }
            },
            Value::Float(x) => {
                self.byte(5);
                self.out.extend_from_slice(&x.to_bits().to_be_bytes());
            }
            Value::Str(text) => {
                self.byte(6);
                self.text(text);
            }
            Value::Array(items) => {
                self.byte(7);
                self.count(items.len());
                for item in items {
                    self.value(item);
                }
            }
            Value::Object(members) => {
                self.byte(8);
                self.object(members);
            }
        }
    }

    pub(crate) fn object(&mut self, members: &Object) {
        self.count(members.len());
        for (key, value) in members {
            self.text(key);
            self.value(value);
        }
    }

    pub(crate) fn optional_value(&mut self, value: Option<&Value>) {
        self.byte(u8::from(value.is_some()));
        if let Some(value) = value {
            self.value(value);
        }
    }
}

pub(crate) enum ReadInterning {
    Inline {
        names: Vec<Arc<str>>,
        shared: Vec<Arc<Value>>,
    },
    Fixed {
        names: Vec<Arc<str>>,
        shared: Vec<Arc<Value>>,
    },
}

pub(crate) struct Reader<'a, I = ReadInterning> {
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
            interning: ReadInterning::Inline {
                names: Vec::new(),
                shared: Vec::new(),
            },
            base: 0,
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
            interning: ReadInterning::Fixed {
                names: table.names.clone(),
                shared: table.values.clone(),
            },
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

    pub(crate) fn done(self) -> Result<(), Unreadable> {
        if self.at == self.bytes.len() {
            Ok(())
        } else {
            Err(Unreadable("bytes after the end"))
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Unreadable> {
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

    pub(crate) fn count(&mut self) -> Result<usize, Unreadable> {
        let n = usize::try_from(self.number()?).map_err(|_| Unreadable("a count"))?;
        if n > self.bytes.len() - self.at {
            return Err(Unreadable("a count"));
        }
        Ok(n)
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
        let n = self.count()?;
        (0..n).map(|_| self.id()).collect()
    }

    pub(crate) fn optional_id(&mut self) -> Result<Option<EventId>, Unreadable> {
        self.flag()?.then(|| self.id()).transpose()
    }

    pub(crate) fn op_name(&mut self) -> Result<OpName, Unreadable> {
        OpName::ALL
            .get(self.index()?)
            .copied()
            .ok_or(Unreadable("an operation"))
    }

    pub(crate) fn target(&mut self) -> Result<Target, Unreadable> {
        match self.byte()? {
            0 => Ok(Target::Id(self.id()?)),
            1 => Target::text(self.text()?).ok_or(Unreadable("a target")),
            _ => Err(Unreadable("a target")),
        }
    }

    pub(crate) fn optional_target(&mut self) -> Result<Option<Target>, Unreadable> {
        self.flag()?.then(|| self.target()).transpose()
    }

    pub(crate) fn optional_text(&mut self) -> Result<Option<String>, Unreadable> {
        self.flag()?.then(|| self.text()).transpose()
    }
}

impl Reader<'_> {
    pub(crate) fn name(&mut self) -> Result<Arc<str>, Unreadable> {
        match self.number()? {
            0 => {
                if !matches!(self.interning, ReadInterning::Inline { .. }) {
                    return Err(Unreadable("a name"));
                }
                let name: Arc<str> = Arc::from(self.text()?);
                if let ReadInterning::Inline { names, .. } = &mut self.interning {
                    names.push(Arc::clone(&name));
                }
                Ok(name)
            }
            n => {
                let names = match &self.interning {
                    ReadInterning::Inline { names, .. } | ReadInterning::Fixed { names, .. } => {
                        names
                    }
                };
                (usize::try_from(n - 1).ok())
                    .and_then(|at| names.get(at))
                    .cloned()
                    .ok_or(Unreadable("a name"))
            }
        }
    }

    pub(crate) fn optional_name(&mut self) -> Result<Option<Arc<str>>, Unreadable> {
        self.flag()?.then(|| self.name()).transpose()
    }

    pub(crate) fn shared(&mut self) -> Result<Arc<Value>, Unreadable> {
        match self.number()? {
            0 => {
                if !matches!(self.interning, ReadInterning::Inline { .. }) {
                    return Err(Unreadable("a shared value"));
                }
                let value = Arc::new(self.value()?);
                if let ReadInterning::Inline { shared, .. } = &mut self.interning {
                    shared.push(Arc::clone(&value));
                }
                Ok(value)
            }
            n => {
                let shared = match &self.interning {
                    ReadInterning::Inline { shared, .. } | ReadInterning::Fixed { shared, .. } => {
                        shared
                    }
                };
                (usize::try_from(n - 1).ok())
                    .and_then(|at| shared.get(at))
                    .cloned()
                    .ok_or(Unreadable("a shared value"))
            }
        }
    }

    pub(crate) fn optional_shared(&mut self) -> Result<Option<Arc<Value>>, Unreadable> {
        self.flag()?.then(|| self.shared()).transpose()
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
        self.flag()?.then(|| self.value()).transpose()
    }
}
