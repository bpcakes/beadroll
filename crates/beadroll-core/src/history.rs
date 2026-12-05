use crate::id::EventId;
use crate::journal::Event;
use crate::json::Value;
use crate::op::Op;
use crate::projection::Unreadable;
use crate::projection::codec::{Reader, Writer};

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    pub id: EventId,
    pub machine: String,
    pub agent: Value,
    pub thread: Value,
    pub name: Value,
    pub operation: String,
    pub issue: Option<String>,
    pub branch: Value,
    pub changed_fields: Vec<String>,
    pub takeover_of: Option<String>,
}

impl From<&Event> for HistoryEntry {
    fn from(event: &Event) -> Self {
        let actor = |key: &str| {
            event
                .actor()
                .and_then(|a| a.get(key))
                .cloned()
                .unwrap_or(Value::Null)
        };
        Self {
            id: event.id(),
            machine: event.replica().to_owned(),
            agent: actor("agent"),
            thread: actor("thread"),
            name: actor("name"),
            operation: event.op_name().to_owned(),
            issue: event.issue().map(str::to_owned),
            branch: event
                .place()
                .and_then(|p| p.get("branch"))
                .cloned()
                .unwrap_or(Value::Null),
            changed_fields: match event.op() {
                Op::Set(fields) => fields
                    .iter()
                    .map(|(field, _)| field.name().to_owned())
                    .collect(),
                _ => Vec::new(),
            },
            takeover_of: match event.op() {
                Op::Claim(claim) => claim.takeover_of().map(str::to_owned),
                _ => None,
            },
        }
    }
}

impl HistoryEntry {
    pub fn cached(&self) -> Value {
        Value::Array(vec![
            Value::from(self.id.to_string()),
            Value::from(self.machine.as_str()),
            self.agent.clone(),
            self.thread.clone(),
            self.name.clone(),
            Value::from(self.operation.as_str()),
            Value::from(self.issue.as_deref()),
            self.branch.clone(),
            Value::Array(
                self.changed_fields
                    .iter()
                    .map(|field| Value::from(field.as_str()))
                    .collect(),
            ),
            Value::from(self.takeover_of.as_deref()),
        ])
    }

    pub fn from_cached(value: &Value) -> Option<Self> {
        let [
            id,
            machine,
            agent,
            thread,
            name,
            operation,
            issue,
            branch,
            fields,
            takeover_of,
        ] = value.as_array()?
        else {
            return None;
        };
        let text_or_null = |value: &Value| match value {
            Value::Null => Some(None),
            Value::Str(text) => Some(Some(text.clone())),
            _ => None,
        };
        let issue = text_or_null(issue)?;
        let takeover_of = text_or_null(takeover_of)?;
        Some(Self {
            id: EventId::parse(id.as_str()?)?,
            machine: machine.as_str()?.to_owned(),
            agent: agent.clone(),
            thread: thread.clone(),
            name: name.clone(),
            operation: operation.as_str()?.to_owned(),
            issue,
            branch: branch.clone(),
            changed_fields: fields
                .as_array()?
                .iter()
                .map(|field| field.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
            takeover_of,
        })
    }
}

pub fn cached(entries: &[HistoryEntry]) -> Option<Vec<u8>> {
    let mut w = Writer::default();
    w.count(entries.len());
    for entry in entries {
        entry.write(&mut w)?;
    }
    Some(w.finish())
}

const ENTRY_BYTES: usize = 16 + 9;

pub fn from_cached(bytes: &[u8]) -> Option<Vec<HistoryEntry>> {
    read_cache(bytes).ok()
}

fn read_cache(bytes: &[u8]) -> Result<Vec<HistoryEntry>, Unreadable> {
    let mut r = Reader::new(bytes);
    let count = r.count()?;
    if count > (bytes.len() - r.at()) / ENTRY_BYTES {
        return Err(Unreadable("a history entry count"));
    }
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(count)
        .map_err(|_| Unreadable("history entry allocation"))?;
    for _ in 0..count {
        entries.push(HistoryEntry::read(&mut r)?);
    }
    r.done()?;
    Ok(entries)
}

impl HistoryEntry {
    fn write(&self, w: &mut Writer) -> Option<()> {
        w.id(self.id);
        w.text(&self.machine);
        w.checked_value(&self.agent)?;
        w.checked_value(&self.thread)?;
        w.checked_value(&self.name)?;
        w.text(&self.operation);
        w.optional_text(self.issue.as_deref());
        w.checked_value(&self.branch)?;
        w.count(self.changed_fields.len());
        for field in &self.changed_fields {
            w.text(field);
        }
        w.optional_text(self.takeover_of.as_deref());
        Some(())
    }

    fn read(r: &mut Reader<'_>) -> Result<HistoryEntry, Unreadable> {
        Ok(HistoryEntry {
            id: r.id()?,
            machine: r.text()?,
            agent: r.value()?,
            thread: r.value()?,
            name: r.value()?,
            operation: r.text()?,
            issue: r.optional_text()?,
            branch: r.value()?,
            changed_fields: (0..r.count()?)
                .map(|_| r.text())
                .collect::<Result<_, _>>()?,
            takeover_of: r.optional_text()?,
        })
    }
}

#[cfg(test)]
mod tests;
