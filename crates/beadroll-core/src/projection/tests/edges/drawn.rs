use crate::json::{Object, Value};

use super::super::{World, str_of};

const KINDS: [Option<&str>; 7] = [
    Some("blocks"),
    Some("parent-child"),
    Some("related"),
    Some("discovered-from"),
    Some("tracks"),
    None,
    Some(""),
];

const AWAITED: [&str; 4] = ["pr-a1", "pr-c3", "pr-f6", "pr-g7"];

const NAMELESS: [&str; 3] = [
    "pr-b2",
    "jira:OPS-12",
    "01a00000-0000-7000-8000-000000000000",
];

pub(in super::super) struct DrawnEdge {
    pub(in super::super) op: &'static str,
    pub(in super::super) issue: String,
    pub(in super::super) data: Object,
}

impl World {
    pub(in super::super) fn awaited(&mut self, roll: usize) -> Vec<Value> {
        let mut named = Vec::new();
        for n in 0..1 + self.rng.below(3) {
            let mut dep = Object::new();
            let key = AWAITED[self.rng.below(AWAITED.len())];
            dep.insert("depends_on_id".into(), Value::from(key));
            if let Some(kind) = KINDS[self.rng.below(KINDS.len())] {
                dep.insert("type".into(), Value::from(kind));
            }
            if self.rng.chance(60) {
                self.stamped(&mut dep, roll, n);
            }
            if self.rng.chance(20) {
                dep.insert("note".into(), Value::from(format!("kept {roll}.{n}")));
            }
            named.push(Value::from(dep));
        }
        named
    }

    fn stamped(&mut self, dep: &mut Object, roll: usize, n: usize) {
        let made = match self.rng.below(4) {
            0 => Value::Null,
            _ => Value::from(format!("2025-11-{:02}T00:00:00Z", 1 + self.rng.below(28))),
        };
        dep.insert("created_at".into(), made);
        let by = ["importer", "seed"][self.rng.below(2)];
        dep.insert("created_by".into(), Value::from(by));
        match self.rng.below(3) {
            0 => {}
            1 => drop(dep.insert("metadata".into(), Value::from("{}"))),
            _ => {
                let metadata = format!("{{\"why\":\"r{roll}\",\"n\":{n}}}");
                dep.insert("metadata".into(), Value::from(metadata));
            }
        }
        if self.rng.chance(50) {
            dep.insert("thread_id".into(), Value::from(format!("th-{n}")));
        }
    }

    pub(in super::super) fn edge_drawn(
        &mut self,
        m: usize,
        issue: String,
        issues: &[String],
        roll: usize,
    ) -> DrawnEdge {
        let mut data = Object::new();
        let kind = KINDS[self.rng.below(KINDS.len())];
        data.insert("type".into(), kind.map_or(Value::Null, Value::from));
        let (mut on, mut add) = (issue, true);
        let to = match self.rng.below(5) {
            0 => match self.rng.below(NAMELESS.len() + 1) {
                0 => (self.rng.pick(issues).cloned().unwrap_or_default()).to_uppercase(),
                n => NAMELESS[n - 1].to_owned(),
            },
            1 => match self.renamed(m) {
                Some(copy) => copy,
                None => self.rng.pick(issues).cloned().unwrap_or_default(),
            },
            2 | 3 => {
                let mut first = issues.to_vec();
                first.sort_unstable();
                on = first.first().cloned().unwrap_or_default();
                data.insert("type".into(), Value::from("related"));
                add = self.rng.chance(60);
                first.get(1).unwrap_or(&on).clone()
            }
            _ => {
                let mut meta = Object::new();
                self.stamped(&mut meta, roll, 0);
                data.insert("meta".into(), Value::from(meta));
                self.rng.pick(issues).cloned().unwrap_or_default()
            }
        };
        data.insert("to".into(), Value::from(to));
        if !add {
            return DrawnEdge {
                op: "dep_remove",
                issue: on,
                data,
            };
        }
        if !data.contains_key("meta") {
            data.insert("meta".into(), Value::from(Object::new()));
        }
        DrawnEdge {
            op: "dep_add",
            issue: on,
            data,
        }
    }

    fn renamed(&self, m: usize) -> Option<String> {
        let mut minted: Vec<(String, String)> = Vec::new();
        let mut copies = Vec::new();
        for at in &self.machines[m].known {
            let value = &self.events[*at].value;
            if value.get("op").and_then(Value::as_str) != Some("create") {
                continue;
            }
            let key = str_of(value.get("data").and_then(|data| data.get("key")));
            let id = self.id_of(*at);
            if minted.iter().any(|(was, _)| *was == key) {
                copies.push(id.clone());
            }
            minted.push((key, id));
        }
        copies.last().cloned()
    }
}

#[derive(Debug, Default)]
pub(in super::super) struct Exercised {
    pub(super) nameless: usize,
    pub(super) capitals: usize,
    pub(super) kinds: std::collections::BTreeSet<String>,
    pub(super) waited: usize,
    pub(super) stamped: usize,
    pub(super) concurrent: usize,
    pub(super) again: usize,
    pub(super) renamed: usize,
}

impl Exercised {
    pub(in super::super) fn enough(&self) {
        assert!(
            self.nameless > 1_000
                && self.capitals > 500
                && self.kinds.len() == 5
                && self.waited > 500
                && self.stamped > 2_000
                && self.concurrent > 40
                && self.again > 200
                && self.renamed > 5_000,
            "{self:?}"
        );
    }

    pub(in super::super) fn count(&mut self, state: &crate::state::State) {
        let renamed: Vec<String> = (state.renames().iter())
            .map(|rename| rename.uid.to_string())
            .collect();
        for issue in state.issues() {
            for (edge, tags) in issue
                .hydrated()
                .unwrap()
                .dep_tags()
                .iter()
                .filter(|(_, t)| !t.is_empty())
            {
                let (to, kind) = (edge.to().to_string(), edge.kind().to_owned());
                let ids: Vec<_> = tags.iter().map(|(id, _)| *id).collect();
                let target = state.target(edge.to());
                self.nameless += usize::from(target.is_none());
                let lower = crate::id::EventId::parse(&to.to_lowercase());
                self.capitals += usize::from(target.is_none() && lower.is_some());
                self.kinds.insert(kind.clone());
                let later = target.is_some_and(|target| target.uid() > issue.uid());
                self.waited += usize::from(ids.contains(&issue.uid()) && later);
                for (_, meta) in tags.iter() {
                    let meta = super::shown(meta);
                    let stamped = meta.get("metadata").or(meta.get("thread_id"));
                    self.stamped += usize::from(stamped.is_some());
                }
                let apart = |a, b| !state.saw(a, b) && !state.saw(b, a);
                let concurrent = (ids.iter().enumerate())
                    .any(|(at, a)| ids[at + 1..].iter().any(|b| apart(*a, *b)));
                self.concurrent += usize::from(concurrent);
                let removals = [(edge.to().clone(), Some(kind)), (edge.to().clone(), None)];
                let again = (removals.iter())
                    .filter_map(|removed| issue.retracted().get(removed))
                    .flat_map(|removals| removals.iter())
                    .any(|removal| ids.iter().any(|id| state.saw(*id, *removal)));
                self.again += usize::from(again);
                self.renamed += usize::from(renamed.contains(&to));
            }
        }
    }
}
