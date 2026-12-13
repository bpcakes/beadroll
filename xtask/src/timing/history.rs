use std::collections::BTreeSet;

use beadroll_core::json::{Format, Object, Value, write};
use beadroll_test_support::events::Event;
pub(crate) use beadroll_test_support::events::id_at as stamped;
use beadroll_test_support::json;
use beadroll_test_support::values::Draws;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Shape {
    #[default]
    Plain,
    Ownership,
    Churn,
    Text,
}

impl Shape {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Shape::Plain => "plain",
            Shape::Ownership => "ownership",
            Shape::Churn => "churn",
            Shape::Text => "text",
        }
    }

    pub(super) fn label(self, measure: &str, count: usize, label: Option<&str>) -> String {
        label.map_or_else(
            || format!("{measure} of {count} {}", self.events()),
            str::to_owned,
        )
    }

    pub(crate) fn events(self) -> &'static str {
        match self {
            Shape::Plain => "events",
            Shape::Ownership => "ownership-heavy events",
            Shape::Churn => "events on a thousand issues",
            Shape::Text => "text-heavy events",
        }
    }
}

pub(crate) const CHURN_ISSUES: usize = 1000;

pub(crate) struct Files {
    pub(crate) replica: String,
    pub(crate) segment: Vec<u8>,
    pub(crate) attempts: Vec<(String, Vec<u8>)>,
}

#[cfg(test)]
pub(super) fn attempt_events(files: &[Files]) -> usize {
    files
        .iter()
        .flat_map(|machine| &machine.attempts)
        .map(|(_, data)| data.iter().filter(|b| **b == b'\n').count())
        .sum()
}

pub(crate) const ROTATE_BYTES: usize = 256 * 1024;

pub(crate) fn segments(journal: &[u8], rotate: usize) -> Vec<&[u8]> {
    let mut cuts: Vec<&[u8]> = Vec::new();
    let mut start = 0;
    for (at, byte) in journal.iter().enumerate() {
        if *byte == b'\n' && at + 1 - start >= rotate {
            cuts.push(&journal[start..=at]);
            start = at + 1;
        }
    }
    if start < journal.len() {
        cuts.push(&journal[start..]);
    }
    cuts
}

pub(crate) fn history(count: usize, shape: Shape) -> Vec<Files> {
    let mut writer = Writer::new();
    if count > 0 {
        writer.append(0, "init", None, init());
    }
    match shape {
        Shape::Plain | Shape::Text => plain(&mut writer, count, shape),
        Shape::Ownership => ownership(&mut writer, count),
        Shape::Churn => churn(&mut writer, count),
    }
    writer.files
}

pub(crate) fn id(n: u64) -> String {
    stamped(1_791_558_245_123 + n, n)
}

pub(crate) fn event(
    id: String,
    machine: &str,
    deps: Vec<String>,
    op: &str,
    issue: &str,
    data: Value,
) -> Value {
    record(&id, machine, deps, op, issue, data)
        .actor(json!({"agent": "timing", "thread": machine}))
        .json()
}

pub(super) fn compact_line(value: &Value) -> String {
    let mut line = write(value, Format::COMPACT).unwrap_or_default();
    line.push('\n');
    line
}

fn record(id: &str, machine: &str, deps: Vec<String>, op: &str, issue: &str, data: Value) -> Event {
    Event::new(id, op)
        .replica(machine)
        .with(
            "deps",
            Value::Array(deps.into_iter().map(Value::from).collect()),
        )
        .issue(issue)
        .data(data)
}

pub(crate) fn event_id(n: usize) -> String {
    id(u64::try_from(n).unwrap_or(0))
}

struct Writer {
    draws: Draws,
    files: Vec<Files>,
    heads: Vec<Vec<String>>,
    written: usize,
}

impl Writer {
    fn new() -> Writer {
        let files: Vec<Files> = (0..6)
            .map(|n| Files {
                replica: format!("{n:08x}"),
                segment: Vec::new(),
                attempts: Vec::new(),
            })
            .collect();
        Writer {
            draws: Draws::new(0x5EED),
            heads: vec![Vec::new(); files.len()],
            files,
            written: 0,
        }
    }

    fn id(&self) -> String {
        event_id(self.written)
    }

    fn next_machine(&mut self) -> usize {
        let m = self.draws.below(self.files.len());
        if self.draws.below(10) == 0 {
            let other = self.draws.below(self.files.len());
            self.sync(m, other);
        }
        m
    }

    fn sync(&mut self, m: usize, other: usize) {
        let union: Vec<String> = self.heads[m]
            .iter()
            .chain(&self.heads[other])
            .cloned()
            .collect();
        self.heads[m] = union;
    }

    fn fetch(&mut self, m: usize) {
        let all: BTreeSet<String> = self.heads.iter().flatten().cloned().collect();
        self.heads[m] = all.into_iter().collect();
    }

    fn event(&mut self, m: usize, id: &str, op: &str, issue: &str, data: Value) -> Vec<u8> {
        let deps = std::mem::replace(&mut self.heads[m], vec![id.to_owned()]);
        let event = record(id, &self.files[m].replica, deps, op, issue, data)
            .actor(json!({"agent": "claude", "thread": (format!("t{m}"))}))
            .json();
        self.written += 1;
        compact_line(&event).into_bytes()
    }

    fn append(&mut self, m: usize, op: &str, issue: Option<&str>, data: Value) -> String {
        let id = self.id();
        let line = self.event(m, &id, op, issue.unwrap_or(&id), data);
        self.files[m].segment.extend(line);
        id
    }

    fn attempt(&mut self, m: usize, issue: &str, events: Vec<(&str, Value)>) -> Vec<String> {
        let (mut ids, mut bytes) = (Vec::new(), Vec::new());
        for (op, data) in events {
            let id = self.id();
            bytes.extend(self.event(m, &id, op, issue, data));
            ids.push(id);
        }
        let name = format!("{}.json", ids.first().map_or("", String::as_str));
        self.files[m].attempts.push((name, bytes));
        ids
    }
}

fn plain(w: &mut Writer, count: usize, texts: Shape) {
    let mut issues: Vec<String> = Vec::new();
    let mut claims: Vec<(String, String)> = Vec::new();
    for n in 1..count {
        let m = w.next_machine();
        if issues.is_empty() || w.draws.below(10) == 0 {
            let mut data = create(n);
            if texts == Shape::Text {
                let description = prose(w, 1200);
                described(&mut data, "description", description);
            }
            issues.push(w.append(m, "create", None, data));
            continue;
        }
        let issue = issues[w.draws.below(issues.len())].clone();
        let (op, data) = match w.draws.below(10) {
            0..=2 if texts == Shape::Text => {
                let field = if w.draws.below(2) == 0 {
                    "description"
                } else {
                    "notes"
                };
                let mut data = edit(n);
                described(&mut data, field, prose(w, 600));
                ("set", data)
            }
            0..=2 => ("set", edit(n)),
            3 | 4 if texts == Shape::Text => ("comment", obj(&[("text", prose(w, 300).into())])),
            3 | 4 => ("comment", obj(&[("text", format!("note {n}").into())])),
            5 => (
                "label_add",
                obj(&[("labels", Value::Array(vec!["p1".into()]))]),
            ),
            6 => {
                let to = issues[w.draws.below(issues.len())].clone();
                (
                    "dep_add",
                    obj(&[("to", to.into()), ("type", "blocks".into())]),
                )
            }
            7 => {
                claims.push((w.id(), issue.clone()));
                ("claim", Value::from(Object::new()))
            }
            8 => match claims.iter().rev().find(|(_, on)| *on == issue) {
                Some((claim, _)) => ("release", obj(&[("claim", claim.clone().into())])),
                None => ("reopen", Value::from(Object::new())),
            },
            _ => ("close", obj(&[("reason", "done".into())])),
        };
        w.append(m, op, Some(&issue), data);
    }
}

fn churn(w: &mut Writer, count: usize) {
    let mut issues: Vec<String> = Vec::new();
    for n in 1..count {
        let m = w.next_machine();
        if issues.len() < CHURN_ISSUES {
            issues.push(w.append(m, "create", None, create(n)));
            continue;
        }
        let issue = issues[w.draws.below(issues.len())].clone();
        let label = || obj(&[("labels", Value::Array(vec!["p1".into()]))]);
        let (op, data) = match w.draws.below(3) {
            0 => ("set", edit(n)),
            1 => ("label_add", label()),
            _ => ("label_remove", label()),
        };
        w.append(m, op, Some(&issue), data);
    }
}

struct Held {
    claim: String,
    owner: usize,
}

fn ownership(w: &mut Writer, count: usize) {
    let mut issues: Vec<(String, i64, Option<Held>)> = Vec::new();
    while w.written < count {
        let n = w.written;
        let m = w.next_machine();
        if issues.is_empty() || w.draws.below(100) < 8 {
            let uid = w.append(m, "create", None, create(n));
            issues.push((uid, 0, None));
            continue;
        }
        let at = w.draws.below(issues.len());
        let (roll, offline, with_edit) = (
            w.draws.below(100),
            w.draws.below(10) == 0,
            w.draws.below(4) == 0,
        );
        let Some((uid, generation, held)) = issues.get_mut(at) else {
            continue;
        };
        let uid = uid.clone();
        let owner = held.as_ref().map(|held| held.owner);
        match roll {
            0..=14 => {
                w.append(m, "set", Some(&uid), edit(n));
            }
            15..=24 => {
                let data = obj(&[("text", format!("note {n}").into())]);
                w.append(m, "comment", Some(&uid), data);
            }
            25..=29 => {
                let data = obj(&[("labels", Value::Array(vec!["p1".into()]))]);
                w.append(m, "label_add", Some(&uid), data);
            }
            30..=39 => {
                let mut data = vec![("reason", Value::from("done"))];
                if let Some(held) = held.take().filter(|held| held.owner == m) {
                    data.push(("claim", held.claim.into()));
                }
                w.append(m, "close", Some(&uid), obj(&data));
            }
            40..=44 => {
                w.append(m, "reopen", Some(&uid), Value::from(Object::new()));
            }
            _ if offline => {
                let data = obj(&[
                    ("mode", "offline".into()),
                    ("generation", Value::from(*generation + 1)),
                ]);
                w.attempt(m, &uid, vec![("claim", data)]);
            }
            _ if owner == Some(m) => {
                let claim = held.take().map(|held| held.claim).unwrap_or_default();
                w.fetch(m);
                w.attempt(m, &uid, vec![("release", obj(&[("claim", claim.into())]))]);
            }
            _ => {
                *generation += 1;
                let mut data = vec![
                    ("mode", Value::from("online")),
                    ("generation", Value::from(*generation)),
                ];
                if let Some(held) = held.as_ref() {
                    data.push(("takeover", held.claim.clone().into()));
                    data.push(("reason", "same task, new session".into()));
                }
                let mut events = vec![("claim", obj(&data))];
                if with_edit && w.written + 2 <= count {
                    events.push(("set", edit(n)));
                }
                w.fetch(m);
                let ids = w.attempt(m, &uid, events);
                let claim = ids.into_iter().next().unwrap_or_default();
                *held = Some(Held { claim, owner: m });
            }
        }
    }
}

fn init() -> Value {
    obj(&[("prefix", "ex".into()), ("name", "ex".into())])
}

fn create(n: usize) -> Value {
    let fields = obj(&[
        ("title", format!("issue {n}").into()),
        ("priority", Value::from(2)),
    ]);
    obj(&[("key", format!("ex-{n}").into()), ("fields", fields)])
}

fn edit(n: usize) -> Value {
    obj(&[("fields", obj(&[("title", format!("edit {n}").into())]))])
}

fn prose(w: &mut Writer, at_least: usize) -> String {
    const WORDS: [&str; 32] = [
        "the", "replay", "of", "a", "journal", "keeps", "every", "event", "and", "its", "causes",
        "so", "that", "each", "machine", "agrees", "on", "what", "an", "issue", "says", "when",
        "work", "merges", "after", "days", "offline", "with", "tests", "that", "pin", "it",
    ];
    prose_from(&mut w.draws, at_least, &WORDS)
}

pub(super) fn prose_from(draws: &mut Draws, at_least: usize, words: &[&str]) -> String {
    let target = at_least + draws.below(at_least + 1);
    let mut text = String::with_capacity(target + 16);
    while text.len() < target {
        if !text.is_empty() {
            text.push(if draws.below(12) == 0 { '\n' } else { ' ' });
        }
        text.push_str(words[draws.below(words.len())]);
    }
    text
}

fn described(data: &mut Value, field: &str, text: String) {
    if let Value::Object(members) = data
        && let Some(Value::Object(fields)) = members.get_mut("fields")
    {
        fields.insert(field.to_owned(), Value::from(text));
    }
}

fn obj(members: &[(&str, Value)]) -> Value {
    let members: Object = members
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect();
    Value::from(members)
}

#[cfg(test)]
mod tests;
