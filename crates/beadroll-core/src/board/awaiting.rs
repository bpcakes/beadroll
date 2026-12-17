use std::collections::{BTreeMap, BTreeSet};

use super::ancestry::BoardAncestry;
use super::event::{AwaitAnswerKind, ClearAwaiting};
use crate::id::EventId;
use crate::state::IdMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwaitTag {
    pub by: String,
    pub at_ms: u64,
    pub origin_msg: Option<EventId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HandoffKind {
    Explicit,
    Auto,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionableTag {
    pub event_id: EventId,
    pub handoff: HandoffKind,
    pub by: String,
    pub at_ms: u64,
    pub origin_msg: Option<EventId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionableSummary {
    pub answer_kind: Option<AwaitAnswerKind>,
    pub earliest_at_ms: Option<u64>,
    pub tags: Vec<ActionableTag>,
}

impl ActionableSummary {
    pub fn is_actionable(&self) -> bool {
        self.answer_kind.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AwaitOpKind {
    ThreadOpen {
        awaiting: Vec<String>,
    },
    MessageAdd {
        await_answer: Option<AwaitAnswerKind>,
        await_add: Vec<String>,
        await_clear: ClearAwaiting,
    },
    ThreadAwait {
        await_replace: Option<Vec<String>>,
        await_add: Vec<String>,
        await_clear: ClearAwaiting,
    },
    ThreadClose,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwaitOpRecord {
    pub event_id: EventId,
    pub actor: String,
    pub at_ms: u64,
    pub kind: AwaitOpKind,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadAwaiting {
    pub explicit: BTreeMap<String, IdMap<AwaitTag>>,
    pub auto: BTreeMap<String, IdMap<AwaitTag>>,
}

impl ThreadAwaiting {
    pub fn is_empty(&self) -> bool {
        self.explicit.is_empty() && self.auto.is_empty()
    }

    pub fn has_explicit_by(&self, requester: &str) -> bool {
        self.explicit
            .values()
            .any(|tags| tags.values().any(|tag| tag.by == requester))
    }

    pub fn actionable_for(&self, handle: &str) -> ActionableSummary {
        let mut tags = Vec::new();
        let mut has_explicit = false;
        let mut has_auto = false;
        let mut earliest: Option<u64> = None;

        if let Some(explicit_tags) = self.explicit.get(handle) {
            for (&event_id, tag) in explicit_tags {
                has_explicit = true;
                earliest = Some(earliest.map_or(tag.at_ms, |prev| prev.min(tag.at_ms)));
                tags.push(ActionableTag {
                    event_id,
                    handoff: HandoffKind::Explicit,
                    by: tag.by.clone(),
                    at_ms: tag.at_ms,
                    origin_msg: tag.origin_msg,
                });
            }
        }

        if let Some(auto_tags) = self.auto.get(handle)
            && !self.has_explicit_by(handle)
        {
            for (&event_id, tag) in auto_tags {
                has_auto = true;
                earliest = Some(earliest.map_or(tag.at_ms, |prev| prev.min(tag.at_ms)));
                tags.push(ActionableTag {
                    event_id,
                    handoff: HandoffKind::Auto,
                    by: tag.by.clone(),
                    at_ms: tag.at_ms,
                    origin_msg: tag.origin_msg,
                });
            }
        }

        tags.sort_unstable_by(|a, b| {
            a.at_ms
                .cmp(&b.at_ms)
                .then_with(|| a.event_id.cmp(&b.event_id))
                .then_with(|| a.handoff.cmp(&b.handoff))
        });

        let answer_kind = match (has_explicit, has_auto) {
            (false, false) => None,
            (true, false) => Some(AwaitAnswerKind::Explicit),
            (false, true) => Some(AwaitAnswerKind::Auto),
            (true, true) => Some(AwaitAnswerKind::Both),
        };

        ActionableSummary {
            answer_kind,
            earliest_at_ms: earliest,
            tags,
        }
    }

    pub fn actionable_handles(&self) -> Vec<String> {
        let mut handles = BTreeSet::new();
        for handle in self.explicit.keys() {
            handles.insert(handle.clone());
        }
        for handle in self.auto.keys() {
            if !self.has_explicit_by(handle) {
                handles.insert(handle.clone());
            }
        }
        handles.into_iter().collect()
    }
}

struct ExplicitAddition<'a> {
    handle: &'a str,
    event_id: EventId,
    by: &'a str,
    at_ms: u64,
    origin_msg: Option<EventId>,
}

struct AwaitIndex<'a> {
    global_removers: Vec<EventId>,
    replace_removers: Vec<(EventId, &'a [String])>,
    explicit_answers: BTreeMap<&'a str, Vec<&'a AwaitOpRecord>>,
    auto_answers: BTreeMap<&'a str, Vec<EventId>>,
    explicit_adds: Vec<ExplicitAddition<'a>>,
}

/// Pure closed-form recomputation of a thread's `explicit` and `auto` awaiting maps
/// strictly from `(await_ops, retracted_messages, ancestry)`. Provably invariant across
/// all topological orderings of the DAG.
pub fn recompute_awaiting(
    ops: &[AwaitOpRecord],
    retracted_messages: &BTreeSet<EventId>,
    ancestry: &BoardAncestry,
) -> ThreadAwaiting {
    let index = index_live_ops(ops, retracted_messages);
    let (explicit, generated_auto) = evaluate_explicit(&index, ancestry);
    let auto = filter_surviving_auto(generated_auto, &index, ancestry);
    ThreadAwaiting { explicit, auto }
}

fn index_live_ops<'a>(
    ops: &'a [AwaitOpRecord],
    retracted_messages: &BTreeSet<EventId>,
) -> AwaitIndex<'a> {
    let mut index = AwaitIndex {
        global_removers: Vec::new(),
        replace_removers: Vec::new(),
        explicit_answers: BTreeMap::new(),
        auto_answers: BTreeMap::new(),
        explicit_adds: Vec::new(),
    };
    for op in ops {
        if retracted_messages.contains(&op.event_id) {
            continue;
        }
        match &op.kind {
            AwaitOpKind::ThreadOpen { awaiting } => {
                push_explicit_adds(&mut index.explicit_adds, awaiting, op, Some(op.event_id));
            }
            AwaitOpKind::MessageAdd {
                await_answer,
                await_add,
                await_clear,
            } => {
                if await_clear.is_clear() {
                    index.global_removers.push(op.event_id);
                } else if let Some(answer) = await_answer {
                    if answer.includes_explicit() {
                        index
                            .explicit_answers
                            .entry(&op.actor)
                            .or_default()
                            .push(op);
                    }
                    if answer.includes_auto() {
                        index
                            .auto_answers
                            .entry(&op.actor)
                            .or_default()
                            .push(op.event_id);
                    }
                }
                push_explicit_adds(&mut index.explicit_adds, await_add, op, Some(op.event_id));
            }
            AwaitOpKind::ThreadAwait {
                await_replace,
                await_add,
                await_clear,
            } => {
                if await_clear.is_clear() {
                    index.global_removers.push(op.event_id);
                } else if let Some(keep) = await_replace {
                    index.replace_removers.push((op.event_id, keep.as_slice()));
                }
                push_explicit_adds(&mut index.explicit_adds, await_add, op, None);
            }
            AwaitOpKind::ThreadClose => {
                index.global_removers.push(op.event_id);
            }
        }
    }
    index
}

fn push_explicit_adds<'a>(
    out: &mut Vec<ExplicitAddition<'a>>,
    handles: &'a [String],
    op: &'a AwaitOpRecord,
    origin_msg: Option<EventId>,
) {
    for handle in handles {
        out.push(ExplicitAddition {
            handle,
            event_id: op.event_id,
            by: &op.actor,
            at_ms: op.at_ms,
            origin_msg,
        });
    }
}

type GeneratedAuto<'a> = BTreeMap<&'a str, BTreeMap<EventId, AwaitTag>>;

fn evaluate_explicit<'a>(
    index: &AwaitIndex<'a>,
    ancestry: &BoardAncestry,
) -> (BTreeMap<String, IdMap<AwaitTag>>, GeneratedAuto<'a>) {
    let mut explicit: BTreeMap<String, IdMap<AwaitTag>> = BTreeMap::new();
    let mut generated_auto: GeneratedAuto<'a> = BTreeMap::new();
    let mut removers: Vec<(EventId, Option<&AwaitOpRecord>)> = Vec::new();

    for add in &index.explicit_adds {
        collect_explicit_removers(add, index, ancestry, &mut removers);
        if removers.is_empty() {
            explicit.entry(add.handle.to_owned()).or_default().insert(
                add.event_id,
                AwaitTag {
                    by: add.by.to_owned(),
                    at_ms: add.at_ms,
                    origin_msg: add.origin_msg,
                },
            );
            continue;
        }
        record_discharged_autos(add, &removers, ancestry, &mut generated_auto);
    }
    (explicit, generated_auto)
}

fn collect_explicit_removers<'a>(
    add: &ExplicitAddition<'a>,
    index: &AwaitIndex<'a>,
    ancestry: &BoardAncestry,
    removers: &mut Vec<(EventId, Option<&'a AwaitOpRecord>)>,
) {
    removers.clear();
    for &rem_id in &index.global_removers {
        if ancestry.reaches(rem_id, add.event_id) {
            removers.push((rem_id, None));
        }
    }
    for &(rem_id, keep) in &index.replace_removers {
        if !keep.iter().any(|k| k == add.handle) && ancestry.reaches(rem_id, add.event_id) {
            removers.push((rem_id, None));
        }
    }
    if let Some(answers) = index.explicit_answers.get(add.handle) {
        for &ans_op in answers {
            if ancestry.reaches(ans_op.event_id, add.event_id) {
                removers.push((ans_op.event_id, Some(ans_op)));
            }
        }
    }
}

fn record_discharged_autos<'a>(
    add: &ExplicitAddition<'a>,
    removers: &[(EventId, Option<&'a AwaitOpRecord>)],
    ancestry: &BoardAncestry,
    generated_auto: &mut GeneratedAuto<'a>,
) {
    for &(ans_id, maybe_ans) in removers {
        let Some(ans_op) = maybe_ans else {
            continue;
        };
        if add.by == ans_op.actor {
            continue;
        }
        let already_removed_in_past = removers
            .iter()
            .any(|&(other_id, _)| ancestry.reaches(ans_id, other_id));
        if !already_removed_in_past {
            generated_auto
                .entry(add.by)
                .or_default()
                .entry(ans_id)
                .or_insert_with(|| AwaitTag {
                    by: ans_op.actor.clone(),
                    at_ms: ans_op.at_ms,
                    origin_msg: Some(ans_id),
                });
        }
    }
}

fn filter_surviving_auto(
    generated_auto: GeneratedAuto<'_>,
    index: &AwaitIndex<'_>,
    ancestry: &BoardAncestry,
) -> BTreeMap<String, IdMap<AwaitTag>> {
    let mut auto: BTreeMap<String, IdMap<AwaitTag>> = BTreeMap::new();
    for (requester, candidates) in generated_auto {
        let requester_answers = index.auto_answers.get(requester).map(Vec::as_slice);
        for (ans_id, tag) in candidates {
            let removed = index
                .global_removers
                .iter()
                .any(|&rem_id| ancestry.reaches(rem_id, ans_id))
                || index
                    .replace_removers
                    .iter()
                    .any(|&(rem_id, _)| ancestry.reaches(rem_id, ans_id))
                || requester_answers.is_some_and(|list| {
                    list.iter().any(|&rem_id| ancestry.reaches(rem_id, ans_id))
                });
            if !removed {
                auto.entry(requester.to_owned())
                    .or_default()
                    .insert(ans_id, tag);
            }
        }
    }
    auto
}
