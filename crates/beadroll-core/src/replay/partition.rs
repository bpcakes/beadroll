use std::collections::HashSet;
use std::sync::OnceLock;

use indexmap::IndexMap;

use super::{Knowledge, Names, Op, Rest, State, Takeovers, activity::Activity, apply};
use crate::id::EventId;
use crate::op::DepRemoval;
use crate::state::{Issues, Target};
use crate::time::event_time;

const MAX_GROUPS: usize = 8;
const EVENTS_PER_GROUP: usize = 5_120;

#[cfg(test)]
static UNWIND_ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
const UNWIND_THREAD_NAME: &str = "partition-unwind-once";

#[cfg(test)]
thread_local! {
    static LAST_INSTALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn record_install() {
    LAST_INSTALLS.set(LAST_INSTALLS.get() + 1);
}

#[cfg(test)]
fn reset_installs() {
    LAST_INSTALLS.set(0);
}

#[cfg(test)]
fn last_installs() -> usize {
    LAST_INSTALLS.get()
}

#[derive(Clone, Copy)]
pub(crate) struct Schedule {
    pub(crate) spare: usize,
    pub(crate) prepare: fn(&[Group<'_>]),
}

impl Schedule {
    fn width(self, events: usize) -> usize {
        self.spare
            .saturating_add(1)
            .min(events / EVENTS_PER_GROUP)
            .min(MAX_GROUPS)
    }
}

struct Step<'a> {
    at: usize,
    uid: EventId,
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
    ready: OnceLock<Option<GroupResult>>,
}

#[derive(Default)]
struct GroupResult {
    issues: Issues,
    ignored: Vec<EventId>,
}

impl Group<'_> {
    fn compute(&self) -> Option<GroupResult> {
        let mut result = GroupResult::default();
        let issues = &mut result.issues;
        let names = Names::default();
        let mut keys = self.keys.iter();
        issues.reserve(keys.len());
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
                issues.insert(id, Box::new(issue));
                continue;
            }
            let issue = issues.get_mut(&step.uid)?;
            let comment_seq = if matches!(&step.what.op, Op::Comment { .. }) {
                step.comments.checked_add(1)?
            } else {
                0
            };
            let outcome = apply::apply_local(
                step.uid,
                issue,
                apply::LocalStep {
                    k: self.knowledge,
                    event: &event,
                    names: &names,
                    who,
                    when,
                    comment_seq,
                    superseded: &self.takeovers.superseded,
                },
            );
            match outcome {
                apply::LocalOutcome::Applied => {}
                apply::LocalOutcome::Ignored => result.ignored.push(id),
                apply::LocalOutcome::Integrity(_) | apply::LocalOutcome::Shared(_) => return None,
            }
            #[cfg(test)]
            if issues.len() >= 2
                && std::thread::current().name() == Some(UNWIND_THREAD_NAME)
                && UNWIND_ONCE.swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                std::panic::resume_unwind(Box::new(()));
            }
        }
        if keys.next().is_some() {
            return None;
        }
        Some(result)
    }

    pub fn has_work(&self) -> bool {
        !self.steps.is_empty()
    }

    pub fn apply(&self) {
        let _ = self.ready.get_or_init(|| self.compute());
    }

    fn finish(self) -> Option<GroupResult> {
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

fn balanced(counts: impl IntoIterator<Item = usize>, total: usize) -> bool {
    total > 0
        && counts
            .into_iter()
            .all(|n| (n as u128) * 4 <= (total as u128) * 3)
}

fn sample_at(
    at: usize,
    applying: &[Option<Box<Rest>>],
    count: usize,
    groups: &mut [usize; MAX_GROUPS],
    total: &mut usize,
) -> bool {
    let Some(uid) = applying
        .get(at)
        .and_then(Option::as_deref)
        .and_then(|what| what.issue.as_ref())
        .and_then(Target::id)
    else {
        return true;
    };
    let Some(n) = groups.get_mut(lane(uid, count)) else {
        return false;
    };
    *n += 1;
    *total += 1;
    true
}

// Sample short consecutive clusters so small periodic schedules cannot alias.
fn distributed(ordered: &[usize], applying: &[Option<Box<Rest>>], count: usize) -> bool {
    const CLUSTERS: usize = 32;
    const WIDTH: usize = 4;
    let len = ordered.len();
    if len == 0 {
        return false;
    }
    let mut groups = [0usize; MAX_GROUPS];
    let mut total = 0;
    if len <= CLUSTERS * WIDTH {
        for &at in ordered {
            if !sample_at(at, applying, count, &mut groups, &mut total) {
                return false;
            }
        }
        return balanced(groups, total);
    }
    let span = len - WIDTH;
    let max_jitter = span.min(7);
    let base_span = span - max_jitter;
    for cluster in 0..CLUSTERS {
        let base = ((cluster as u128 * base_span as u128) / (CLUSTERS - 1) as u128) as usize;
        let jitter = (cluster * 3) % (max_jitter + 1);
        let start = base + jitter;
        for &at in &ordered[start..start + WIDTH] {
            if !sample_at(at, applying, count, &mut groups, &mut total) {
                return false;
            }
        }
    }
    balanced(groups, total)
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

fn scan<'a>(
    count: usize,
    k: &'a Knowledge,
    ordered: &[usize],
    applying: &'a [Option<Box<Rest>>],
) -> Option<(State, Vec<Vec<Step<'a>>>)> {
    let mut routes: Vec<Vec<_>> = (0..count)
        .map(|_| Vec::with_capacity(ordered.len().div_ceil(count)))
        .collect();
    let mut st = State::new(Knowledge::default());
    let mut activity = Activity::default();
    let mut created = HashSet::new();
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
                apply::create::reserve_independent(&mut st, id, trace, row)?.ok()?;
                created.insert(id);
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
            | Op::LabelSet(_) => {
                let uid = what.issue.as_ref().and_then(Target::id)?;
                if !created.contains(&uid) {
                    return None;
                }
                uid
            }
        };
        routes.get_mut(lane(uid, count))?.push(Step {
            at,
            uid,
            owner,
            comments: st.comment_count,
            what,
        });
        if matches!(what.op, Op::Comment { .. }) {
            st.comment_count += 1;
        }
    }
    let routed: usize = routes.iter().map(Vec::len).sum();
    if !balanced(routes.iter().map(Vec::len), routed) {
        return None;
    }
    Some((st, routes))
}

fn partition(
    count: usize,
    prepare: fn(&[Group<'_>]),
    k: &Knowledge,
    ordered: &[usize],
    applying: &[Option<Box<Rest>>],
    takeovers: &Takeovers,
) -> Option<State> {
    let (mut st, routes) = scan(count, k, ordered, applying)?;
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
            let result = job.finish()?;
            st.unapplied.extend(result.ignored);
            Some(result.issues.into_values())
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
    if decoded.iter_mut().any(|lane| lane.next().is_some()) {
        return None;
    }
    Some(st)
}

#[cfg(test)]
mod tests;
