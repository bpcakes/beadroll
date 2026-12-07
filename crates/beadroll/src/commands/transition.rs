use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::event::{Field, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::query::{EpicProgress, SortOrder};
use beadroll_core::state::{Issue, State};
use beadroll_core::text::str_of;
use beadroll_core::view::Brief;
use beadroll_store::{Label, view_outline};
use beadroll_sync::{NetworkMode, Tx, writing_spent};

use super::publish::{Published, after_releasing, publish_first};
use super::{
    Context, Failure, IssueRef, Line, Lookup, Outcome, Payload, Tone, encodable, ended_by,
    issue_line, issue_not_found, need_tracker, refuse_foreign_claim, texts_in,
};

const UNBLOCKED_NAMED: usize = 5;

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

struct WrittenTransition {
    items: Vec<TransitionItem>,
    ended: bool,
    named: Vec<NamedClaim>,
    unchanged: Vec<bool>,
    plan: Plan,
    before_ready: Option<HashSet<EventId>>,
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
    let (spent, warning) = if written.ended {
        match publish_first(ctx.ws, args.network, args.remote.as_deref(), spent) {
            Published::Unsent { held, warning } => (Some(held), warning),
            Published::Exchanged { warning } => (None, warning),
        }
    } else {
        (Some(spent), None)
    };
    let mut notes = Vec::new();
    let spent = if let Some(warning) = &warning {
        notes.push(warning.clone());
        for item in &mut written.items {
            item.unpublished = Some(warning.clone());
        }
        spent
    } else if !written.named.is_empty() {
        after_releasing(spent, || superseded(ctx, op, &mut written, &mut notes))?;
        None
    } else {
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
    let before_ready = (op == Transition::Close).then(|| st.ready_uids());
    let mut plan = plan(st, targets, args)?;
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
                tx.emit(kind, Some(&uid.to_string()), data, None)?;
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
        tx.emit(kind, Some(&uid.to_string()), data, None)?;
    }
    if let Some(failure) = failure.or_else(|| plan.unknown.take()) {
        return Err(failure);
    }
    let after_st = tx.state()?;
    let (unblocked, epic_progress) = match &before_ready {
        Some(before) => close_effects(after_st, before, &plan.issues),
        None => (Vec::new(), Vec::new()),
    };
    let mut items = items_of(after_st, &plan.issues)?;
    if let Some(last) = items.last_mut() {
        last.unblocked = unblocked.clone();
        last.epic_progress = epic_progress.clone();
    }
    Ok(WrittenTransition {
        items,
        ended: decided.ended,
        named: decided.named,
        unchanged: decided.unchanged,
        plan,
        before_ready,
        unblocked,
        epic_progress,
    })
}

#[derive(Default)]
struct Decided {
    named: Vec<NamedClaim>,
    ended: bool,
    unchanged: Vec<bool>,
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
        match decided.named.iter_mut().find(|entry| entry.issue == uid) {
            Some(entry) => entry.claim = held.id,
            None => decided.named.push(NamedClaim {
                issue: uid,
                claim: held.id,
            }),
        }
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

fn superseded(
    ctx: &Context<'_>,
    op: Transition,
    written: &mut WrittenTransition,
    notes: &mut Vec<String>,
) -> Result<(), Failure> {
    let uids = written.named.iter().map(|entry| entry.issue);
    let st = texts_in(ctx.ws, view_outline(ctx.ws)?, uids)?;
    let mut lost = Vec::new();
    for entry in &written.named {
        if let Some(issue) = st.issue(entry.issue)
            && issue.hydrated()?.stale().iter().any(|stale| {
                stale.op == op.op().as_str()
                    && stale.claim.as_deref() == Some(&entry.claim.to_string())
            })
        {
            lost.push(entry.issue);
        }
    }
    if lost.is_empty() {
        return Ok(());
    }
    written.items = items_of(&st, &written.plan.issues)?;
    for (item, uid) in written.items.iter_mut().zip(&written.plan.issues) {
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
        }
    }
    if op == Transition::Close {
        let kept: Vec<EventId> = written
            .plan
            .issues
            .iter()
            .copied()
            .filter(|uid| !lost.contains(uid))
            .collect();
        let (unblocked, epic_progress) = match (&written.before_ready, kept.is_empty()) {
            (Some(before), false) => close_effects(&st, before, &kept),
            _ => (Vec::new(), Vec::new()),
        };
        if let Some(last) = written.items.last_mut() {
            last.unblocked = unblocked.clone();
            last.epic_progress = epic_progress.clone();
        }
        written.unblocked = unblocked;
        written.epic_progress = epic_progress;
    }
    Ok(())
}

fn close_effects(
    st: &State,
    before_ready: &HashSet<EventId>,
    closed: &[EventId],
) -> (Vec<Brief>, Vec<EpicProgress>) {
    let closed_set: HashSet<EventId> = closed.iter().copied().collect();
    let leverage = st.leverage();
    let readiness = leverage.readiness();
    let mut newly_ready: Vec<&Issue> = st
        .issues()
        .filter(|issue| {
            !closed_set.contains(&issue.uid())
                && !before_ready.contains(&issue.uid())
                && st.is_ready(readiness, issue)
        })
        .collect();
    leverage.sort(&mut newly_ready, SortOrder::Leverage);
    let unblocked: Vec<Brief> = newly_ready.into_iter().map(|i| st.brief(i)).collect();
    let mut epic_uids: BTreeSet<EventId> = BTreeSet::new();
    for &uid in closed {
        for epic in st.ancestor_epics(uid) {
            if !closed_set.contains(&epic.uid()) && !st.is_done(epic) {
                epic_uids.insert(epic.uid());
            }
        }
    }
    let mut epics: Vec<EpicProgress> = epic_uids
        .into_iter()
        .filter_map(|uid| st.epic_progress_of(uid, readiness))
        .collect();
    epics.sort_by(|a, b| a.id.cmp(&b.id));
    (unblocked, epics)
}

fn append_close_feedback(
    lines: &mut Vec<Line>,
    unblocked: &[Brief],
    epic_progress: &[EpicProgress],
) {
    if !unblocked.is_empty() {
        let mut names: Vec<String> = unblocked
            .iter()
            .take(UNBLOCKED_NAMED)
            .map(|b| format!("{} [P{}] {}", b.id, str_of(&b.priority), b.title_text()))
            .collect();
        let extra = unblocked.len().saturating_sub(UNBLOCKED_NAMED);
        if extra > 0 {
            names.push(format!("and {extra} more"));
        }
        lines.push(Line::from(format!(
            "Unblocked (now ready): {}",
            names.join(", ")
        )));
    }
    for epic in epic_progress.iter().filter(|e| e.ready_to_close()) {
        lines.push(Line::from(format!(
            "Epic {}: all {} children done — ready to close ({})",
            epic.id, epic.total, epic.title
        )));
    }
}
