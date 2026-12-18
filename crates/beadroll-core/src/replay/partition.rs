use std::sync::OnceLock;

use indexmap::IndexMap;

use super::{Knowledge, Names, Op, Rest, State, Takeovers, activity::Activity, apply};
use crate::id::EventId;
use crate::key::child_number;
use crate::op::DepRemoval;
use crate::state::Target;
use crate::time::event_time;

const MAX_GROUPS: usize = 8;
const MIN_EVENTS: usize = 8_192;
const EVENTS_PER_GROUP: usize = 5_120;

#[derive(Clone, Copy)]
pub(crate) struct Schedule {
    pub(crate) spare: usize,
    pub(crate) prepare: fn(&[Group<'_>]),
}

impl Schedule {
    fn width(self, events: usize) -> usize {
        if events < MIN_EVENTS {
            return 0;
        }
        let groups = (events / EVENTS_PER_GROUP).clamp(3, MAX_GROUPS);
        self.spare.saturating_add(1).min(groups)
    }
}

struct Step<'a> {
    at: usize,
    owner: usize,
    comments: u64,
    what: &'a Rest,
}

pub struct Group<'a> {
    steps: Vec<Step<'a>>,
    owners: &'a IndexMap<String, EventId>,
    keys: Vec<(&'a str, EventId)>,
    knowledge: &'a Knowledge,
    takeovers: &'a Takeovers,
    ready: OnceLock<Option<State>>,
}

impl Group<'_> {
    fn compute(&self) -> Option<State> {
        let mut st = State::new(Knowledge::default());
        let names = Names::default();
        let mut keys = self.keys.iter();
        st.issues.reserve(keys.len());
        for step in &self.steps {
            let at = step.at;
            let (&id, trace) = self.knowledge.events.get_index(at)?;
            let event = apply::Doing {
                at,
                id,
                trace,
                what: step.what,
                reclaims: Some(&self.takeovers.reclaims),
            };
            let (who, _) = self.owners.get_index(step.owner)?;
            let when = event_time(id.millis());
            if let Op::Create(row) = &step.what.op {
                let &(key, uid) = keys.next()?;
                if id != uid {
                    return None;
                }
                let issue = apply::create::new_issue(&event, row, key.to_owned(), who, &when);
                st.issues.insert(id, Box::new(issue));
                continue;
            }
            st.comment_count = step.comments;
            apply::apply_event(
                &mut st,
                self.knowledge,
                &event,
                &names,
                who,
                when,
                &self.takeovers.superseded,
            )
            .ok()?;
            if st.orphans != 0 || !st.integrity.is_empty() || !st.renames.is_empty() {
                return None;
            }
        }
        Some(st)
    }

    pub fn has_work(&self) -> bool {
        !self.steps.is_empty()
    }

    pub fn apply(&self) {
        let _ = self.ready.get_or_init(|| self.compute());
    }

    fn finish(self) -> Option<State> {
        self.apply();
        self.ready.into_inner()?
    }
}

fn lane(uid: EventId, count: usize) -> usize {
    let v = uid.as_u128();
    let x = (v ^ (v >> 64)) as u64;
    let mix = x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (((mix >> 32) * count as u64) >> 32) as usize
}

// Sampling only decides whether to try. Check every event before using the result.
fn distributed(ordered: &[usize], applying: &[Option<Box<Rest>>], count: usize) -> bool {
    let mut groups = [0usize; MAX_GROUPS];
    let mut total = 0;
    for &at in ordered.iter().step_by(ordered.len().div_ceil(128).max(1)) {
        let Some(uid) = applying
            .get(at)
            .and_then(Option::as_deref)
            .and_then(|what| what.issue.as_ref())
            .and_then(Target::id)
        else {
            continue;
        };
        let Some(n) = groups.get_mut(lane(uid, count)) else {
            return false;
        };
        *n += 1;
        total += 1;
    }
    total > 0 && groups.into_iter().all(|n| n * 4 <= total * 3)
}

pub(super) fn attempt(
    schedule: Schedule,
    k: &Knowledge,
    ordered: &[usize],
    applying: &[Option<Box<Rest>>],
    takeovers: &Takeovers,
) -> Option<State> {
    let count = schedule.width(ordered.len());
    if count < 2 || !distributed(ordered, applying, count) {
        return None;
    }
    partition(count, schedule.prepare, k, ordered, applying, takeovers)
}

fn partition(
    count: usize,
    prepare: fn(&[Group<'_>]),
    k: &Knowledge,
    ordered: &[usize],
    applying: &[Option<Box<Rest>>],
    takeovers: &Takeovers,
) -> Option<State> {
    let mut routes: Vec<Vec<_>> = (0..count)
        .map(|_| Vec::with_capacity(ordered.len().div_ceil(count)))
        .collect();
    let mut st = State::new(Knowledge::default());
    let mut activity = Activity::default();
    for &at in ordered {
        let what = applying.get(at)?.as_deref()?;
        let (&id, trace) = k.events.get_index(at)?;
        let owner = activity.record_index(&mut st, trace, id, k.ancestry.place(at));
        let uid = match &what.op {
            Op::Init { prefix, name } => {
                if st.prefix.is_none() {
                    st.prefix = prefix.as_deref().cloned();
                    st.name = name.as_deref().cloned();
                }
                continue;
            }
            Op::Create(row) => {
                if !row.dangling.is_empty() {
                    return None;
                }
                // The caller has reserved keys but has not built the parent issues.
                if let Some(parent) = row.parent
                    && !row.imported
                    && trace.deps().contains(&parent)
                    && let Some((stem, _)) = child_number(&row.key)
                    && st.by_key.get(stem) != Some(&parent)
                {
                    return None;
                }
                apply::create::reserve(&mut st, id, trace, row).ok()?;
                id
            }
            Op::DepRemove {
                target: DepRemoval::Key(_),
                ..
            }
            | Op::Invalid
            | Op::Quarantined
            | Op::Unknown(_) => return None,
            Op::Set(_)
            | Op::Claim(_)
            | Op::Release(_)
            | Op::Close(_)
            | Op::Reopen { .. }
            | Op::Delete(_)
            | Op::Comment { .. }
            | Op::DepAdd { .. }
            | Op::DepRemove { .. }
            | Op::LabelAdd(_)
            | Op::LabelRemove(_)
            | Op::LabelSet(_) => what.issue.as_ref().and_then(Target::id)?,
        };
        routes.get_mut(lane(uid, count))?.push(Step {
            at,
            owner,
            comments: st.comment_count,
            what,
        });
        if matches!(what.op, Op::Comment { .. }) {
            st.comment_count += 1;
        }
    }
    if routes.iter().filter(|steps| !steps.is_empty()).count() < 2 {
        return None;
    }
    let mut jobs: Vec<_> = routes
        .into_iter()
        .map(|steps| Group {
            steps,
            owners: &st.last_by_owner,
            keys: Vec::with_capacity(st.by_key.len().div_ceil(count)),
            knowledge: k,
            takeovers,
            ready: OnceLock::new(),
        })
        .collect();
    for (key, &id) in &st.by_key {
        jobs.get_mut(lane(id, count))?.keys.push((key, id));
    }
    prepare(&jobs);
    let mut decoded = jobs
        .into_iter()
        .map(|job| {
            let state = job.finish()?;
            Some(state.issues.into_values())
        })
        .collect::<Option<Vec<_>>>()?;
    st.issues.reserve(st.by_key.len());
    for &uid in st.by_key.values() {
        let issue = decoded.get_mut(lane(uid, count))?.next()?;
        if issue.uid != uid {
            return None;
        }
        st.issues.insert(uid, issue);
    }
    Some(st)
}

#[cfg(test)]
mod tests;
