use std::collections::{BTreeMap, HashSet};

use sha2::{Digest, Sha256};

use crate::event::{EXPORT_FIELDS, Field, status};
use crate::id::EventId;
use crate::json::{Fields, Int, Object, Value};
use crate::op::IntegerField;
use crate::state::{Comment, Issue, State};

pub(crate) const COMMENT_ID_BASE: u64 = 1 << 47;

pub(crate) fn reserved(name: &str) -> bool {
    EXPORT_FIELDS.iter().any(|field| field.name() == name)
        || matches!(
            name,
            "id" | "labels" | "dependencies" | "comments" | "source_repo_path"
        )
}

fn beads_readable(field: Field, value: &Value) -> Option<Value> {
    let integer = || IntegerField::read(value).map(|integer| Value::Int(integer.number()));
    match field {
        Field::Priority => Some(integer().unwrap_or_else(|| value.clone())),
        Field::EstimatedMinutes if *value != Value::Null => {
            let minutes = integer()?;
            let fits = matches!(&minutes, Value::Int(m) if Int::from(0) <= *m && *m <= Int::from(2_147_483_647));
            fits.then_some(minutes)
        }
        _ => Some(value.clone()),
    }
}

const DELETION: [&str; 3] = ["deleted_at", "deleted_by", "delete_reason"];

pub(crate) fn comment_id(uid: EventId) -> u64 {
    let digest = Sha256::digest(uid.to_string().as_bytes());
    let number = digest
        .iter()
        .take(6)
        .fold(0u64, |number, byte| number << 8 | u64::from(*byte));
    COMMENT_ID_BASE + number % COMMENT_ID_BASE
}

fn exported_legacy_id(comment: &Object, taken: &mut HashSet<u64>) -> Value {
    let number = comment.get("legacy_id").cloned().unwrap_or(Value::Null);
    let Value::Int(mut id) = number else {
        return number;
    };
    let collides = |id: &Int| {
        id.as_i64()
            .and_then(|id| u64::try_from(id).ok())
            .is_some_and(|id| taken.contains(&id))
    };
    while collides(&id) {
        let Some(next) = id.plus_one() else {
            break;
        };
        id = next;
    }
    if let Some(number) = id.as_i64().and_then(|id| u64::try_from(id).ok()) {
        taken.insert(number);
    }
    Value::Int(id)
}

impl State {
    pub(crate) fn export_records(&self) -> Vec<Object> {
        let mut ours: Vec<EventId> = self
            .issues()
            .flat_map(|i| i.comments().iter().filter_map(Comment::uid))
            .collect();
        ours.sort_unstable();
        let (mut ids, mut taken) = (BTreeMap::new(), HashSet::new());
        for uid in ours {
            let mut number = comment_id(uid);
            while taken.contains(&number) {
                number += 1;
            }
            taken.insert(number);
            ids.insert(uid, number);
        }
        let mut ids = CommentIds { ids, taken };
        self.issues_by_key()
            .into_iter()
            .map(|issue| self.record(issue, &mut ids))
            .collect()
    }

    fn record(&self, issue: &Issue, ids: &mut CommentIds) -> Object {
        let deleted = issue.status() == status::TOMBSTONE;
        let mut rec = Fields::from_object(
            issue
                .extra()
                .iter()
                .filter(|(name, _)| !reserved(name))
                .filter(|(name, _)| deleted || !DELETION.contains(&name.as_str()))
                .map(|(n, v)| (n.clone(), v.clone()))
                .collect(),
        )
        .with("id", issue.key());
        for field in EXPORT_FIELDS {
            rec.set_some(
                field.name(),
                issue
                    .get(field)
                    .and_then(|value| beads_readable(field, value)),
            );
        }
        let labels: Vec<&str> = issue.labels().iter().map(String::as_str).collect();
        rec.set_non_empty("labels", labels);
        rec.set_non_empty("dependencies", self.dependencies(issue));
        let comments: Vec<Value> = issue
            .comments()
            .iter()
            .map(|comment| {
                let members = comment.to_value();
                let id = match comment.uid().and_then(|uid| ids.ids.get(&uid)) {
                    Some(number) => Value::Int(Int::from_u64(*number)),
                    None => exported_legacy_id(&members, &mut ids.taken),
                };
                let mut out = Fields::new().with("id", id).with("issue_id", issue.key());
                for name in ["author", "text", "created_at"] {
                    out.set(name, members.get(name).cloned().unwrap_or(Value::Null));
                }
                out.into_value()
            })
            .collect();
        rec.set_non_empty("comments", comments);
        rec.into_object()
    }

    fn dependencies(&self, issue: &Issue) -> Vec<Value> {
        let deps = issue.deps().iter().map(|(edge, meta)| {
            let member = |name: &str, default: Value| {
                (meta.members())
                    .and_then(|members| members.get(name).cloned())
                    .unwrap_or(default)
            };
            Fields::new()
                .with("issue_id", issue.key())
                .with("depends_on_id", &*self.target_key(edge.to()))
                .with("type", edge.kind())
                .with("created_at", member("created_at", Value::Null))
                .with("created_by", member("created_by", Value::Null))
                .with("metadata", member("metadata", Value::from("{}")))
                .with("thread_id", member("thread_id", Value::from("")))
                .into_object()
        });
        let dangling = issue.dangling().iter().map(|dep| {
            let mut dep = dep.as_object().cloned().unwrap_or_default();
            dep.insert("issue_id".into(), Value::from(issue.key()));
            for (name, default) in [
                ("created_at", Value::Null),
                ("created_by", Value::Null),
                ("metadata", Value::from("{}")),
                ("thread_id", Value::from("")),
            ] {
                if !dep.contains_key(name) {
                    dep.insert(name.into(), default);
                }
            }
            dep
        });
        let mut dependencies: Vec<Object> = deps.chain(dangling).collect();
        dependencies.sort_by_key(|dep| {
            let text = |name: &str| {
                dep.get(name)
                    .filter(|v| v.truthy())
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            };
            (text("depends_on_id").to_owned(), text("type").to_owned())
        });
        dependencies.into_iter().map(Value::from).collect()
    }
}

struct CommentIds {
    ids: BTreeMap<EventId, u64>,
    taken: HashSet<u64>,
}

#[cfg(test)]
mod tests;
