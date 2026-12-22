use std::collections::{BTreeMap, HashMap, HashSet};

use crate::event::status;
use crate::json::{self, Value};
use crate::state::State;
use crate::text::{repr_str, strip};

use super::{
    ImportError, check, create_data, create_problem, created_keys, dependencies, fail, id_of,
    resolves, target,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preview {
    pub records: usize,
    pub known: usize,
    pub statuses: BTreeMap<String, usize>,
    pub unowned: Vec<String>,
    pub waiting: Vec<String>,
}

pub fn preview(state: &State, records: &[Value]) -> Preview {
    let known = state.keys();
    let ids: HashSet<&str> = records.iter().map(id_of).collect();
    let mut preview = Preview {
        records: records.len(),
        ..Preview::default()
    };
    let mut waiting: HashSet<&str> = HashSet::new();
    for record in records {
        if known.contains_key(id_of(record)) {
            preview.known += 1;
            continue;
        }
        let status = record
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or(status::OPEN);
        *preview.statuses.entry(status.to_owned()).or_default() += 1;
        if status == status::IN_PROGRESS {
            preview.unowned.push(id_of(record).to_owned());
        }
        for dep in dependencies(record) {
            let goal = target(dep);
            if !known.contains_key(goal) && !ids.contains(goal) && waiting.insert(goal) {
                preview.waiting.push(goal.to_owned());
            }
        }
    }
    preview
}

pub fn problems(state: &State, text: &str, path: &str) -> Vec<ImportError> {
    let mut problems = Vec::new();
    let mut accepted: Vec<(usize, Value)> = Vec::new();
    let rows = text.split('\n').filter(|row| !strip(row).is_empty());
    for (number, row) in (1..).zip(rows) {
        match json::parse(row.as_bytes()) {
            Err(error) => {
                problems.push(fail(format!("{path}:{number} is not valid JSONL: {error}")))
            }
            Ok(parsed) => match check(path, number, &parsed.value) {
                Err(problem) => problems.push(problem),
                Ok(()) => accepted.push((number, parsed.value)),
            },
        }
    }
    let mut first: HashMap<&str, usize> = HashMap::new();
    for (number, record) in &accepted {
        let id = id_of(record);
        let earlier = *first.entry(id).or_insert(*number);
        if earlier != *number {
            problems.push(fail(format!(
                "{path}:{number}: record id {} repeats record {earlier}",
                repr_str(id)
            )));
        }
    }
    let known = state.keys();
    let fresh: Vec<&Value> = accepted
        .iter()
        .map(|(_, record)| record)
        .filter(|record| !known.contains_key(id_of(record)))
        .collect();
    let new_keys = created_keys(&fresh);
    let taken = |key: &str| resolves(known, &new_keys, key);
    for record in &fresh {
        problems.extend(create_problem(record, &create_data(record, &taken)));
    }
    problems
}
