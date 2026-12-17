mod feedback;
mod guarded;
mod render;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::event::{Field, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::query::{BeforeClose, EpicProgress};
use beadroll_core::state::{Claim, Issue, State};
use beadroll_core::text::str_of;
use beadroll_core::view::Brief;
use beadroll_store::Label;
use beadroll_sync::{NetworkMode, Tx, writing_spent};

use self::feedback::{
    append_close_feedback, apply_close_feedback, finalize_close_feedback, has_close_candidates,
};
use self::render::{RowState, TransitionItem, TransitionWords, answer, items_of, left_as_they_are};
use super::publish::{
    TrackedEmit, Verification, VerifySpec, publish_and_verify, stale_note, status_conflict_note,
};
use super::{
    Context, Failure, IssueRef, Line, Lookup, Payload, Reply, Retryability, encodable, ended_by,
    foreign_claim_details, need_tracker, refuse_foreign_claim, resolve_uid, text,
};

pub(crate) struct TransitionArgs {
    pub(crate) ids: Vec<OsString>,
    pub(crate) reason: Option<OsString>,
    pub(crate) expect_owner: Option<OsString>,
    pub(crate) asked: String,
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

struct WrittenTransition {
    items: Vec<TransitionItem>,
    ended: bool,
    tracked: Vec<TrackedEmit>,
    changed: Vec<EventId>,
    rows: Vec<RowState>,
    plan: Plan,
    before_close: Option<BeforeClose>,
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
    pub(super) fn for_status(target: &str) -> Option<Self> {
        match target {
            status::CLOSED => Some(Self::Close),
            status::OPEN => Some(Self::Reopen),
            status::TOMBSTONE => Some(Self::Delete),
            _ => None,
        }
    }

    pub(super) fn claim_id(self, issue: &Issue, me: &Label) -> Option<EventId> {
        if self.names_claim() {
            me.claim_id_on(issue)
        } else {
            None
        }
    }

    pub(super) fn op(self) -> OpName {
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
) -> Result<Reply, Failure> {
    let targets = args.lookup.parse_all(&args.ids)?;
    let expected = args.expect_owner.as_deref().map(text).transpose()?;
    let words = op.words();
    if let Some(owner) = expected.as_deref()
        && args.network == NetworkMode::Online
    {
        return guarded::transition(ctx, op, args, &targets, owner);
    }
    let (mut written, spent) = writing_spent(ctx.ws, ctx.actor, |tx| {
        write_transition(tx, ctx, op, words, args, &targets, expected.as_deref())
    })?;
    let should_publish = written.ended
        || !written.changed.is_empty()
        || (op == Transition::Close && has_close_candidates(&written));
    let mut notes = Vec::new();
    let (spent, warning) = if should_publish {
        let spec = VerifySpec {
            tracked: &written.tracked,
            check_disputed: Some((Field::Status, &written.changed)),
            ..VerifySpec::default()
        };
        let verified =
            publish_and_verify(ctx.ws, args.network, args.remote.as_deref(), spent, &spec)?;
        let warning = verified.warning().map(str::to_owned);
        if let Some(st) = &verified.reloaded {
            written.items = items_of(st, &written.plan.issues)?;
            refresh_rows(st, &mut written, words.status);
        }
        collect_verify_notes(op, words, &mut written, &verified.checks, &mut notes);
        if op == Transition::Close && warning.is_none() {
            let excluded = feedback::excluded_from(&verified.checks);
            if let Some(st) = &verified.reloaded {
                apply_close_feedback(st, &mut written, &excluded);
            } else {
                finalize_close_feedback(
                    ctx,
                    &mut written,
                    verified.held.as_ref().and_then(|s| s.state()),
                    &excluded,
                )?;
            }
        }
        (verified.held, warning)
    } else {
        (Some(spent), None)
    };
    if let Some(warning) = &warning {
        notes.push(warning.clone());
        for item in &mut written.items {
            item.unpublished = Some(warning.clone());
        }
    }
    let outcome = render(op, args, written, notes);
    let outcome = match spent {
        Some(spent) => outcome.wrote_in(spent),
        None => outcome,
    };
    outcome.after_its_publish(ctx.ws, warning.as_deref())
}

fn render(
    op: Transition,
    args: &TransitionArgs,
    mut written: WrittenTransition,
    notes: Vec<String>,
) -> Reply {
    let mut lines = answer(
        &mut written.items,
        &written.rows,
        op.words(),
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
    Reply::new(written.items, lines)
}

fn refresh_rows(st: &State, written: &mut WrittenTransition, target_status: &str) {
    for (row, &uid) in written.rows.iter_mut().zip(&written.plan.issues) {
        if *row == RowState::Already
            && st
                .issue(uid)
                .is_some_and(|issue| !already(st, issue, target_status))
        {
            *row = RowState::ChangedDuringSync;
        }
    }
}

fn collect_verify_notes(
    op: Transition,
    words: TransitionWords,
    written: &mut WrittenTransition,
    checks: &Verification,
    notes: &mut Vec<String>,
) {
    for ((item, uid), &row) in written
        .items
        .iter_mut()
        .zip(&written.plan.issues)
        .zip(&written.rows)
    {
        if let Some(&by) = checks.superseded.get(uid) {
            let text = by.message(op.op());
            notes.push(stale_note(&item.brief.id, &text));
            item.superseded = Some(text);
        } else if row == RowState::ChangedDuringSync {
            let current_status = str_of(&item.brief.status);
            let now = if current_status == words.status {
                String::new()
            } else {
                format!(" (now {current_status})")
            };
            notes.push(format!(
                "! {}: was already {} locally, changed during sync{now}; no {} was written",
                item.brief.id,
                words.past,
                op.op().as_str()
            ));
        } else if row == RowState::Changed && checks.disputed.contains(&(*uid, Field::Status)) {
            notes.push(status_conflict_note(&item.brief.id));
        }
    }
}

fn write_transition(
    tx: &mut Tx<'_>,
    ctx: &Context<'_>,
    op: Transition,
    words: TransitionWords,
    args: &TransitionArgs,
    targets: &[IssueRef],
    expected: Option<&str>,
) -> Result<WrittenTransition, Failure> {
    let kind = op.op();
    let me = ctx.actor.label(tx.replica());
    let st = tx.state()?;
    need_tracker(st)?;
    let mut plan = plan(st, targets, args)?;
    if let Some(owner) = expected {
        guarded::check_owners(st, &plan, owner)?;
    }
    let before_close = if op == Transition::Close {
        let closing: Vec<EventId> = plan
            .issues
            .iter()
            .copied()
            .filter(|&uid| st.issue(uid).is_some_and(|i| !st.is_done(i)))
            .collect();
        let prepared = st.before_close(&closing);
        prepared.has_closing().then_some(prepared)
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
                let emitted = tx.emit(kind, Some(uid), data, None)?;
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
        let emitted = tx.emit(kind, Some(uid), data, None)?;
        decided.record_emitted(uid, emitted);
    }
    if let Some(failure) = failure.or_else(|| plan.unknown.take()) {
        return Err(failure);
    }
    let after_st = tx.state()?;
    let changed: Vec<EventId> = plan
        .issues
        .iter()
        .copied()
        .zip(&decided.rows)
        .filter_map(|(uid, &row)| (row == RowState::Changed).then_some(uid))
        .collect();
    let tracked = decided.tracked();
    let items = items_of(after_st, &plan.issues)?;
    Ok(WrittenTransition {
        items,
        ended: decided.ended,
        tracked,
        changed,
        rows: decided.rows,
        plan,
        before_close,
        unblocked: Vec::new(),
        epic_progress: Vec::new(),
    })
}

#[derive(Default)]
struct Decided {
    named: Vec<(EventId, Option<EventId>)>,
    named_at: HashMap<EventId, usize>,
    ended: bool,
    rows: Vec<RowState>,
}

impl Decided {
    fn record_named(&mut self, issue: EventId) {
        if let Some(&idx) = self.named_at.get(&issue) {
            self.named[idx].1 = None;
        } else {
            self.named_at.insert(issue, self.named.len());
            self.named.push((issue, None));
        }
    }

    fn record_emitted(&mut self, issue: EventId, emitted: EventId) {
        if let Some(&idx) = self.named_at.get(&issue) {
            self.named[idx].1 = Some(emitted);
        }
    }

    fn tracked(&self) -> Vec<TrackedEmit> {
        self.named
            .iter()
            .filter_map(|&(issue, emitted)| {
                Some(TrackedEmit {
                    issue,
                    emitted: emitted?,
                })
            })
            .collect()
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
    let issue = resolve_uid(st, uid)?;
    if !args.force {
        refuse_foreign_claim(issue, me)?;
    }
    let claim = op.claim_id(issue, me);
    let data = Payload::ending(args.reason.as_deref(), claim);
    if claim.is_some() {
        decided.record_named(uid);
    }
    decided.ended =
        decided.ended || issue.claim().is_some() || (op.names_claim() && ended_by(issue, me));
    let settled = already(st, issue, status);
    decided.rows.push(if settled {
        RowState::Already
    } else {
        RowState::Changed
    });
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
    let named = IssueRef::resolve_uids(targets, st)?;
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
    let claimed: Vec<(&Issue, &Claim)> = issues
        .iter()
        .filter_map(|uid| st.issue(*uid))
        .filter_map(|issue| {
            let held = issue.claim().filter(|held| !me.is(&held.owner))?;
            Some((issue, held))
        })
        .collect();
    match claimed.as_slice() {
        [] => Ok(()),
        [(issue, _)] => refuse_foreign_claim(issue, me),
        many => {
            let summary: Vec<String> = many
                .iter()
                .map(|(issue, held)| format!("{} is claimed by {}", issue.key(), held.owner))
                .collect();
            let items: Vec<Value> = many
                .iter()
                .map(|(issue, held)| foreign_claim_details(issue, held).into_value())
                .collect();
            let details = Fields::new().with("claimed", items).into_value();
            Err(Failure::new(
                Code::ClaimedByOther,
                format!(
                    "{}: use `bead takeover` first, or --force",
                    summary.join("; ")
                ),
            )
            .with_details(details)
            .with_retryable(Retryability::NotRetryable)
            .with_hint("inspect with `bead claims`, then take over each issue or pass `--force`"))
        }
    }
}

fn already(st: &State, issue: &Issue, status: &str) -> bool {
    issue.status() == status
        && !issue.is_held()
        && !st.disputed_fields(issue).contains(&Field::Status)
}
