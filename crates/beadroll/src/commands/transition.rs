mod feedback;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::event::{Field, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::query::EpicProgress;
use beadroll_core::state::{Issue, State};
use beadroll_core::view::Brief;
use beadroll_store::{Label, view_outline};
use beadroll_sync::{NetworkMode, Tx, writing_spent};

use self::feedback::{
    CloseCauses, append_close_feedback, apply_close_feedback, finalize_close_feedback,
    finish_close_candidates, has_close_candidates, prepare_close_candidates,
};
use super::publish::{Published, after_releasing, publish_first};
use super::{
    Context, Failure, IssueRef, Line, Lookup, Outcome, Payload, Tone, encodable, ended_by,
    issue_line, issue_not_found, need_tracker, refuse_foreign_claim, texts_in,
};

pub(crate) struct TransitionArgs {
    pub(crate) ids: Vec<OsString>,
    pub(crate) reason: Option<OsString>,
    pub(crate) recursive: bool,
    pub(crate) force: bool,
    pub(crate) network: NetworkMode,
    pub(crate) remote: Option<OsString>,
    pub(crate) lookup: Lookup,
}

struct Plan {
    issues: Vec<EventId>,
    left: Vec<EventId>,
    unknown: Option<Failure>,
}

#[derive(Clone, Copy)]
struct TransitionWords {
    verb: &'static str,
    status: &'static str,
    past: &'static str,
}

#[derive(Clone, Copy)]
struct NamedClaim {
    issue: EventId,
    claim: EventId,
    emitted: Option<EventId>,
}

struct TransitionItem {
    brief: Brief,
    unpublished: Option<String>,
    superseded: Option<String>,
    unchanged: Option<String>,
    unblocked: Vec<Brief>,
    epic_progress: Vec<EpicProgress>,
}

impl From<TransitionItem> for Value {
    fn from(item: TransitionItem) -> Value {
        item.brief
            .into_fields()
            .with_some("unpublished", item.unpublished)
            .with_some("superseded", item.superseded)
            .with_some("unchanged", item.unchanged)
            .with_non_empty("unblocked", item.unblocked)
            .with_non_empty("epic_progress", item.epic_progress)
            .into_value()
    }
}

struct CloseCandidates {
    closed: Vec<EventId>,
    unblocked: Vec<EventId>,
    causes: CloseCauses,
    epics: BTreeSet<EventId>,
}

impl CloseCandidates {
    fn has_any(&self) -> bool {
        !self.unblocked.is_empty() || !self.epics.is_empty()
    }
}

struct WrittenTransition {
    items: Vec<TransitionItem>,
    ended: bool,
    named: Vec<NamedClaim>,
    unchanged: Vec<bool>,
    plan: Plan,
    close_candidates: Option<CloseCandidates>,
    unblocked: Vec<Brief>,
    epic_progress: Vec<EpicProgress>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Transition {
    Close,
    Reopen,
    Delete,
}

impl Transition {
    fn op(self) -> OpName {
        match self {
            Transition::Close => OpName::Close,
            Transition::Reopen => OpName::Reopen,
            Transition::Delete => OpName::Delete,
        }
    }

    fn words(self) -> TransitionWords {
        match self {
            Transition::Close => TransitionWords {
                verb: "Closed",
                status: status::CLOSED,
                past: "closed",
            },
            Transition::Reopen => TransitionWords {
                verb: "Reopened",
                status: status::OPEN,
                past: "open",
            },
            Transition::Delete => TransitionWords {
                verb: "Deleted",
                status: status::TOMBSTONE,
                past: "deleted",
            },
        }
    }

    fn names_claim(self) -> bool {
        match self {
            Transition::Close | Transition::Delete => true,
            Transition::Reopen => false,
        }
    }
}

pub(crate) fn transition(
    ctx: &Context<'_>,
    op: Transition,
    args: &TransitionArgs,
) -> Result<Outcome, Failure> {
    let targets = args.lookup.parse_all(&args.ids)?;
    let words = op.words();
    let (mut written, spent) = writing_spent(ctx.ws, ctx.actor, |tx| {
        write_transition(tx, ctx, op, words, args, &targets)
    })?;
    let should_publish =
        written.ended || (op == Transition::Close && has_close_candidates(&written));
    let (spent, warning, exchanged) = if should_publish {
        match publish_first(ctx.ws, args.network, args.remote.as_deref(), spent) {
            Published::Unsent { held, warning } => (Some(held), warning, false),
            Published::Exchanged { warning } => (None, warning, true),
        }
    } else {
        (Some(spent), None, false)
    };
    let mut notes = Vec::new();
    let spent = if let Some(warning) = &warning {
        notes.push(warning.clone());
        for item in &mut written.items {
            item.unpublished = Some(warning.clone());
        }
        finalize_close_feedback(
            ctx,
            &mut written,
            spent.as_ref().and_then(|s| s.state()),
            &[],
        )?;
        spent
    } else if !written.named.is_empty() || (exchanged && has_close_candidates(&written)) {
        after_releasing(spent, || post_exchange(ctx, op, &mut written, &mut notes))?;
        None
    } else {
        finalize_close_feedback(
            ctx,
            &mut written,
            spent.as_ref().and_then(|s| s.state()),
            &[],
        )?;
        spent
    };
    let mut lines = answer(
        &mut written.items,
        &written.unchanged,
        words,
        args.reason.as_deref(),
        notes,
    );
    if !written.plan.left.is_empty() {
        lines.insert(
            written.items.len(),
            Line::from(left_as_they_are(written.plan.left.len())),
        );
    }
    if op == Transition::Close {
        append_close_feedback(&mut lines, &written.unblocked, &written.epic_progress);
    }
    let outcome = Outcome::new(written.items, lines);
    let outcome = match spent {
        Some(spent) => outcome.wrote_in(spent),
        None => outcome,
    };
    outcome.after_its_publish(ctx.ws, warning.as_deref())
}

fn write_transition(
    tx: &mut Tx<'_>,
    ctx: &Context<'_>,
    op: Transition,
    words: TransitionWords,
    args: &TransitionArgs,
    targets: &[IssueRef],
) -> Result<WrittenTransition, Failure> {
    let kind = op.op();
    let me = ctx.actor.label(tx.replica());
    let st = tx.state()?;
    need_tracker(st)?;
    let mut plan = plan(st, targets, args)?;
    let prepared_close = if op == Transition::Close {
        let closing: Vec<EventId> = plan
            .issues
            .iter()
            .copied()
            .filter(|&uid| st.issue(uid).is_some_and(|i| !already(st, i, words.status)))
            .collect();
        prepare_close_candidates(st, &closing)
    } else {
        None
    };
    if args.recursive && !args.force {
        let subtree: Vec<EventId> = plan.issues.iter().chain(&plan.left).copied().collect();
        refuse_claimed(st, &subtree, &me)?;
    }
    let names_claim = op.names_claim();
    let mut decided = Decided {
        ended: names_claim
            && (plan.left.iter())
                .filter_map(|uid| st.issue(*uid))
                .any(|issue| ended_by(issue, &me)),
        ..Decided::default()
    };
    let mut events: Vec<(EventId, Object)> = Vec::new();
    let mut unwritten: HashSet<EventId> = HashSet::new();
    let mut failure = None;
    for &uid in &plan.issues {
        if unwritten.contains(&uid) {
            for (uid, data) in events.drain(..) {
                let emitted = tx.emit(kind, Some(&uid.to_string()), data, None)?;
                decided.record_emitted(uid, emitted);
            }
            unwritten.clear();
        }
        match decide(tx.state()?, uid, op, words.status, args, &me, &mut decided) {
            Ok(Some(data)) => {
                unwritten.insert(uid);
                events.push((uid, data));
            }
            Ok(None) => {}
            Err(stop) => {
                failure = Some(stop);
                break;
            }
        }
    }
    for (uid, data) in events {
        let emitted = tx.emit(kind, Some(&uid.to_string()), data, None)?;
        decided.record_emitted(uid, emitted);
    }
    if let Some(failure) = failure.or_else(|| plan.unknown.take()) {
        return Err(failure);
    }
    let after_st = tx.state()?;
    let close_candidates = prepared_close.and_then(|prepared| {
        let actually_closed: Vec<EventId> = plan
            .issues
            .iter()
            .copied()
            .zip(&decided.unchanged)
            .filter_map(|(uid, &was_unchanged)| (!was_unchanged).then_some(uid))
            .collect();
        (!actually_closed.is_empty())
            .then(|| finish_close_candidates(after_st, prepared, actually_closed))
    });
    let items = items_of(after_st, &plan.issues)?;
    Ok(WrittenTransition {
        items,
        ended: decided.ended,
        named: decided.named,
        unchanged: decided.unchanged,
        plan,
        close_candidates,
        unblocked: Vec::new(),
        epic_progress: Vec::new(),
    })
}

#[derive(Default)]
struct Decided {
    named: Vec<NamedClaim>,
    named_at: HashMap<EventId, usize>,
    ended: bool,
    unchanged: Vec<bool>,
}

impl Decided {
    fn record_named(&mut self, issue: EventId, claim: EventId) {
        if let Some(&idx) = self.named_at.get(&issue) {
            self.named[idx].claim = claim;
            self.named[idx].emitted = None;
        } else {
            self.named_at.insert(issue, self.named.len());
            self.named.push(NamedClaim {
                issue,
                claim,
                emitted: None,
            });
        }
    }

    fn record_emitted(&mut self, issue: EventId, emitted: EventId) {
        if let Some(&idx) = self.named_at.get(&issue) {
            self.named[idx].emitted = Some(emitted);
        }
    }
}

fn decide(
    st: &State,
    uid: EventId,
    op: Transition,
    status: &str,
    args: &TransitionArgs,
    me: &Label,
    decided: &mut Decided,
) -> Result<Option<Object>, Failure> {
    let names_claim = op.names_claim();
    let issue = known(st, uid)?;
    let held = issue.claim();
    if !args.force {
        refuse_foreign_claim(issue, me)?;
    }
    let mut data = Payload::new();
    if let Some(reason) = args.reason.as_deref().filter(|r| !r.is_empty()) {
        data.set_text("reason", reason);
    }
    if names_claim && let Some(held) = held.filter(|held| me.is(&held.owner)) {
        data.set("claim", held.id.to_string());
        decided.record_named(uid, held.id);
    }
    decided.ended = decided.ended || held.is_some() || (names_claim && ended_by(issue, me));
    let settled = already(st, issue, status);
    decided.unchanged.push(settled);
    if settled {
        return Ok(None);
    }
    encodable(data.valid)?;
    Ok(Some(data.values))
}

fn plan(st: &State, targets: &[IssueRef], args: &TransitionArgs) -> Result<Plan, Failure> {
    let mut plan = Plan {
        issues: Vec::new(),
        left: Vec::new(),
        unknown: None,
    };
    if !args.recursive {
        for target in targets {
            match target.resolve(st) {
                Ok(issue) => plan.issues.push(issue.uid()),
                Err(unknown) => {
                    plan.unknown = Some(unknown);
                    break;
                }
            }
        }
        return Ok(plan);
    }
    let named = targets
        .iter()
        .map(|target| target.resolve(st).map(Issue::uid))
        .collect::<Result<Vec<EventId>, Failure>>()?;
    for uid in st.subtrees_leaf_up(&named) {
        let beneath = !named.contains(&uid);
        let done = st.issue(uid).is_none_or(|issue| {
            issue.status() == status::TOMBSTONE || already(st, issue, status::CLOSED)
        });
        if beneath && done {
            plan.left.push(uid);
        } else {
            plan.issues.push(uid);
        }
    }
    Ok(plan)
}

fn refuse_claimed(st: &State, issues: &[EventId], me: &Label) -> Result<(), Failure> {
    let claimed: Vec<String> = issues
        .iter()
        .filter_map(|uid| st.issue(*uid))
        .filter_map(|issue| {
            let held = issue.claim().filter(|held| !me.is(&held.owner))?;
            Some(format!("{} is claimed by {}", issue.key(), held.owner))
        })
        .collect();
    if claimed.is_empty() {
        return Ok(());
    }
    Err(Failure::new(
        Code::ClaimedByOther,
        format!(
            "{}: use `bead takeover` first, or --force",
            claimed.join("; ")
        ),
    ))
}

fn known(st: &State, uid: EventId) -> Result<&Issue, Failure> {
    st.issue(uid)
        .ok_or_else(|| issue_not_found(uid.to_string().as_bytes()))
}

fn items_of(st: &State, issues: &[EventId]) -> Result<Vec<TransitionItem>, Failure> {
    issues
        .iter()
        .map(|uid| {
            Ok(TransitionItem {
                brief: st.brief(known(st, *uid)?),
                unpublished: None,
                superseded: None,
                unchanged: None,
                unblocked: Vec::new(),
                epic_progress: Vec::new(),
            })
        })
        .collect()
}

fn left_as_they_are(count: usize) -> String {
    match count {
        1 => "1 issue beneath was already closed or deleted: left as it is".to_owned(),
        n => format!("{n} issues beneath were already closed or deleted: left as they are"),
    }
}

fn already(st: &State, issue: &Issue, status: &str) -> bool {
    issue.status() == status
        && issue.claim().is_none()
        && issue.provisional_claims().is_empty()
        && !st.disputed_fields(issue).contains(&Field::Status)
}

fn answer(
    items: &mut [TransitionItem],
    unchanged: &[bool],
    words: TransitionWords,
    reason: Option<&OsStr>,
    mut notes: Vec<String>,
) -> Vec<Line> {
    for (item, _) in items.iter_mut().zip(unchanged).filter(|(_, u)| **u) {
        item.unchanged = Some(format!("already {}", words.past));
        if reason.is_some_and(|r| !r.is_empty()) {
            notes.push(format!(
                "{} was already {}: the reason given is not recorded",
                item.brief.id, words.past
            ));
        }
    }
    let mut lines: Vec<Line> = items
        .iter()
        .map(|item| {
            let done = match item.unchanged {
                Some(_) => format!("Already {}", words.past),
                None => words.verb.to_owned(),
            };
            Line::from(format!(
                "✓ {}",
                issue_line(&done, &item.brief.id, &item.brief.title_text())
            ))
        })
        .collect();
    lines.extend(
        notes
            .into_iter()
            .map(|note| Line::toned(Tone::Warning, note)),
    );
    lines
}

fn post_exchange(
    ctx: &Context<'_>,
    op: Transition,
    written: &mut WrittenTransition,
    notes: &mut Vec<String>,
) -> Result<(), Failure> {
    let st = if written.named.is_empty() {
        view_outline(ctx.ws)?
    } else {
        let uids = written.named.iter().map(|entry| entry.issue);
        texts_in(ctx.ws, view_outline(ctx.ws)?, uids)?
    };
    let mut lost = Vec::new();
    for entry in &written.named {
        let Some(issue) = st.issue(entry.issue) else {
            continue;
        };
        let hydrated = issue.hydrated()?;
        let ended_by_us = entry.emitted.is_some_and(|id| {
            hydrated
                .claim_history()
                .iter()
                .any(|ended| ended.ending == id)
        });
        if !ended_by_us
            && hydrated.stale().iter().any(|stale| {
                stale.op == op.op().as_str()
                    && stale.claim.as_deref() == Some(&entry.claim.to_string())
            })
        {
            lost.push(entry.issue);
        }
    }
    written.items = items_of(&st, &written.plan.issues)?;
    for ((item, uid), &was_unchanged) in written
        .items
        .iter_mut()
        .zip(&written.plan.issues)
        .zip(&written.unchanged)
    {
        if lost.contains(uid) {
            let text = format!(
                "another owner took over before this {} reached the remote; it is ignored",
                op.op().as_str()
            );
            notes.push(format!(
                "! {}: {text} (see `bead show`, under stale)",
                item.brief.id
            ));
            item.superseded = Some(text);
        } else if !was_unchanged
            && st
                .issue(*uid)
                .is_some_and(|issue| st.disputed(issue, Field::Status))
        {
            notes.push(format!(
                "! {}: status has a concurrent conflict after sync; run `bead conflicts`",
                item.brief.id
            ));
        }
    }
    if op == Transition::Close {
        apply_close_feedback(&st, written, &lost);
    }
    Ok(())
}
