use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use super::Table;
use crate::id::EventId;
use crate::json::{Object, Value};
use crate::op::OpName;
use crate::order::position;
use crate::state::{ContentSum, Target};

#[derive(Default)]
pub(crate) struct Numbering {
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

pub(in super::super) fn bytes_of(value: &Value) -> Vec<u8> {
    let mut w = Writer::default();
    w.value(value);
    w.finish()
}

pub(crate) enum WriteMode {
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
pub(crate) struct Encoder<M> {
    out: Vec<u8>,
    mode: M,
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
        (
            TrailerWriter {
                out: writer.out,
                mode: (),
            },
            table,
        )
    }
}

pub(crate) type Writer = Encoder<WriteMode>;
pub(crate) type TrailerWriter = Encoder<()>;

impl<M> Encoder<M> {
    pub(in super::super) fn sections(
        &mut self,
        count: usize,
        mut write: impl FnMut(&mut Self, usize),
    ) {
        let start = self.out.len();
        self.out.resize(start + count * 8, 0);
        for i in 0..count {
            let at = self.out.len();
            write(self, i);
            let len = (self.out.len() - at) as u64;
            let offset = start + i * 8;
            self.out[offset..offset + 8].copy_from_slice(&len.to_le_bytes());
        }
    }

    pub(crate) fn copy(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    pub(crate) fn number(&mut self, mut n: u64) {
        while n >= 0x80 {
            self.out.push((n as u8) | 0x80);
            n >>= 7;
        }
        self.out.push(n as u8);
    }

    pub(crate) fn count(&mut self, n: usize) {
        self.number(n as u64);
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.out
    }
}

fn intern<K: Clone + Eq + Hash>(index: &mut HashMap<K, u32>, key: &K) -> Option<u32> {
    if let Some(number) = index.get(key) {
        return Some(*number);
    }
    index.insert(key.clone(), position(index.len()));
    None
}

impl Writer {
    pub(crate) fn byte(&mut self, byte: u8) {
        self.out.push(byte);
    }

    pub(in super::super) fn optional<T>(
        &mut self,
        value: Option<T>,
        write: impl FnOnce(&mut Self, T),
    ) {
        self.byte(u8::from(value.is_some()));
        if let Some(value) = value {
            write(self, value);
        }
    }

    fn reference<T>(&mut self, number: Option<u32>, value: T, write: impl FnOnce(&mut Self, T)) {
        if let Some(number) = number {
            self.number(u64::from(number) + 1);
        } else {
            self.number(0);
            write(self, value);
        }
    }

    pub(crate) fn text(&mut self, text: &str) {
        self.count(text.len());
        self.copy(text.as_bytes());
    }

    pub(crate) fn id(&mut self, id: EventId) {
        self.copy(&id.as_u128().to_be_bytes());
    }

    pub(crate) fn content_sum(&mut self, sum: ContentSum) {
        self.copy(sum.as_bytes());
    }

    pub(crate) fn ids<'a>(&mut self, ids: impl ExactSizeIterator<Item = &'a EventId>) {
        self.count(ids.len());
        for id in ids {
            self.id(*id);
        }
    }

    pub(crate) fn optional_id(&mut self, id: Option<EventId>) {
        self.optional(id, Self::id);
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
        self.optional(to, Self::target);
    }

    pub(crate) fn optional_text(&mut self, text: Option<&str>) {
        self.optional(text, Self::text);
    }

    pub(crate) fn name(&mut self, name: &Arc<str>) {
        let number = match &mut self.mode {
            WriteMode::Tabled(table) => Some(table.name(name)),
            WriteMode::Inline { names, .. } => intern(names, name),
        };
        self.reference(number, name.as_ref(), Self::text);
    }

    pub(crate) fn optional_name(&mut self, name: Option<&Arc<str>>) {
        self.optional(name, Self::name);
    }

    pub(crate) fn shared(&mut self, value: &Arc<Value>) {
        let number = match &mut self.mode {
            WriteMode::Tabled(table) => Some(table.value(value)),
            WriteMode::Inline { shared, .. } => intern(shared, &(Arc::as_ptr(value) as usize)),
        };
        self.reference(number, value.as_ref(), Self::value);
    }

    pub(crate) fn optional_shared(&mut self, value: Option<&Arc<Value>>) {
        self.optional(value, Self::shared);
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
                self.copy(&x.to_bits().to_be_bytes());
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
        self.optional(value, Self::value);
    }
}

#[cfg(test)]
mod tests {
    use crate::json::Value;

    #[test]
    fn inline_names_and_shared_values_count_references_separately() {
        use std::sync::Arc;

        use super::super::{Reader, Unreadable, Writer};
        let label: Arc<str> = Arc::from("a");
        let payload = Arc::new(Value::Bool(true));
        let mut writer = Writer::default();
        writer.name(&label);
        writer.shared(&payload);
        writer.name(&Arc::from("a"));
        writer.shared(&payload);
        writer.optional_name(None);
        writer.optional_shared(None);
        let bytes = writer.finish();
        assert_eq!(bytes, [0, 1, b'a', 0, 2, 1, 1, 0, 0]);
        let mut reader = Reader::new(&bytes);
        let name = reader.name().unwrap();
        let value = reader.shared().unwrap();
        assert!(Arc::ptr_eq(&name, &reader.name().unwrap()));
        assert!(Arc::ptr_eq(&value, &reader.shared().unwrap()));
        assert_eq!(reader.optional_name().unwrap(), None);
        assert_eq!(reader.optional_shared().unwrap(), None);
        reader.done().unwrap();

        let mut bad = Reader::new(&[0, 1, b'a', 1]);
        bad.name().unwrap();
        assert_eq!(bad.shared(), Err(Unreadable("a shared value")));
        assert_eq!(Reader::new(&[1]).name(), Err(Unreadable("a name")));
    }
}
