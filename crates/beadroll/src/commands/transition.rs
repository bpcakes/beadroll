use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::event::{Field, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::query::{EpicProgress, SortOrder, blocking};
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

struct CloseCandidates {
    closed: Vec<EventId>,
    unblocked: Vec<EventId>,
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
    let will_close = op == Transition::Close
        && plan
            .issues
            .iter()
            .any(|&uid| st.issue(uid).is_some_and(|i| !already(st, i, words.status)));
    let before_ready = will_close.then(|| st.ready_uids());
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
    let close_candidates = before_ready.and_then(|before| {
        let actually_closed: Vec<EventId> = plan
            .issues
            .iter()
            .copied()
            .zip(&decided.unchanged)
            .filter_map(|(uid, &was_unchanged)| (!was_unchanged).then_some(uid))
            .collect();
        (!actually_closed.is_empty())
            .then(|| collect_close_candidates(after_st, &before, actually_closed))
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

fn has_close_candidates(written: &WrittenTransition) -> bool {
    written
        .close_candidates
        .as_ref()
        .is_some_and(CloseCandidates::has_any)
}

fn collect_close_candidates(
    st: &State,
    before_ready: &HashSet<EventId>,
    closed: Vec<EventId>,
) -> CloseCandidates {
    let closed_set: HashSet<EventId> = closed.iter().copied().collect();
    let readiness = st.readiness();
    let unblocked: Vec<EventId> = st
        .issues()
        .filter(|issue| {
            !closed_set.contains(&issue.uid())
                && !before_ready.contains(&issue.uid())
                && st.is_ready(&readiness, issue)
        })
        .map(Issue::uid)
        .collect();
    let epics: BTreeSet<EventId> = st
        .ancestor_epics_of(&closed)
        .into_iter()
        .filter(|epic| !closed_set.contains(&epic.uid()) && !st.is_done(epic))
        .map(Issue::uid)
        .collect();
    CloseCandidates {
        closed,
        unblocked,
        epics,
    }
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
        if let Some(issue) = st.issue(entry.issue)
            && issue.hydrated()?.stale().iter().any(|stale| {
                stale.op == op.op().as_str()
                    && stale.claim.as_deref() == Some(&entry.claim.to_string())
            })
        {
            lost.push(entry.issue);
        }
    }
    if !lost.is_empty() {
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
    }
    if op == Transition::Close {
        apply_close_feedback(&st, written, &lost);
    }
    Ok(())
}

fn finalize_close_feedback(
    ctx: &Context<'_>,
    written: &mut WrittenTransition,
    cached_state: Option<&State>,
    lost: &[EventId],
) -> Result<(), Failure> {
    if !has_close_candidates(written) {
        return Ok(());
    }
    match cached_state {
        Some(st) => apply_close_feedback(st, written, lost),
        None => {
            let st = view_outline(ctx.ws)?;
            apply_close_feedback(&st, written, lost);
        }
    }
    Ok(())
}

fn apply_close_feedback(st: &State, written: &mut WrittenTransition, lost: &[EventId]) {
    let Some(candidates) = &written.close_candidates else {
        return;
    };
    let kept_closed: Vec<EventId> = candidates
        .closed
        .iter()
        .copied()
        .filter(|uid| !lost.contains(uid))
        .collect();
    if kept_closed.is_empty() {
        return;
    }
    let kept_set: HashSet<EventId> = kept_closed.iter().copied().collect();
    let readiness = st.readiness();
    let mut newly_ready: Vec<&Issue> = candidates
        .unblocked
        .iter()
        .filter_map(|uid| st.issue(*uid))
        .filter(|issue| !kept_set.contains(&issue.uid()) && st.is_ready(&readiness, issue))
        .collect();
    if newly_ready.len() > 1 {
        st.leverage().sort(&mut newly_ready, SortOrder::Leverage);
    }
    let unblocked: Vec<Brief> = newly_ready.iter().map(|i| st.brief(i)).collect();
    let epic_uids: BTreeSet<EventId> = st
        .ancestor_epics_of(&kept_closed)
        .into_iter()
        .filter(|epic| !kept_set.contains(&epic.uid()) && !st.is_done(epic))
        .map(Issue::uid)
        .collect();
    let mut epics: Vec<EpicProgress> = if epic_uids.len() <= 1 {
        epic_uids
            .into_iter()
            .filter_map(|uid| st.epic_progress_of(uid, &readiness))
            .collect()
    } else {
        st.epic_progress(&readiness, Some(&epic_uids))
    };
    epics.sort_by(|a, b| a.id.cmp(&b.id));
    attach_close_feedback(st, written, &kept_set, &newly_ready, &unblocked, &epics);
    written.unblocked = unblocked;
    written.epic_progress = epics;
}

fn attach_close_feedback(
    st: &State,
    written: &mut WrittenTransition,
    kept_set: &HashSet<EventId>,
    newly_ready: &[&Issue],
    unblocked: &[Brief],
    epics: &[EpicProgress],
) {
    let closed_positions: Vec<(usize, EventId)> = written
        .plan
        .issues
        .iter()
        .copied()
        .zip(&written.unchanged)
        .enumerate()
        .filter_map(|(pos, (uid, &was_unchanged))| {
            (!was_unchanged && kept_set.contains(&uid)).then_some((pos, uid))
        })
        .collect();
    let Some(&(fallback_pos, _)) = closed_positions.last() else {
        return;
    };
    if closed_positions.len() == 1 {
        if let Some(slot) = written.items.get_mut(fallback_pos) {
            slot.unblocked = unblocked.to_vec();
            slot.epic_progress = epics.to_vec();
        }
        return;
    }
    for (issue, brief) in newly_ready.iter().zip(unblocked) {
        let causes = closed_causes_of(st, issue, kept_set);
        let target = closed_positions
            .iter()
            .rev()
            .find(|(_, uid)| causes.contains(uid))
            .map_or(fallback_pos, |(pos, _)| *pos);
        if let Some(slot) = written.items.get_mut(target) {
            slot.unblocked.push(brief.clone());
        }
    }
    let epic_owner = latest_closed_under_epics(st, &closed_positions);
    for epic in epics {
        let target = epic_owner.get(&epic.uid).copied().unwrap_or(fallback_pos);
        if let Some(slot) = written.items.get_mut(target) {
            slot.epic_progress.push(epic.clone());
        }
    }
}

fn latest_closed_under_epics(
    st: &State,
    closed_positions: &[(usize, EventId)],
) -> HashMap<EventId, usize> {
    let mut owners = HashMap::new();
    let mut visited = HashSet::new();
    for &(pos, uid) in closed_positions.iter().rev() {
        let mut stack = vec![uid];
        while let Some(cur) = stack.pop() {
            let Some(issue) = st.issue(cur) else {
                continue;
            };
            for parent in st.parents_of(issue) {
                if visited.insert(parent.uid()) {
                    if parent.issue_type() == "epic" {
                        owners.insert(parent.uid(), pos);
                    }
                    stack.push(parent.uid());
                }
            }
        }
    }
    owners
}

fn closed_causes_of(st: &State, issue: &Issue, closed: &HashSet<EventId>) -> HashSet<EventId> {
    let mut found = HashSet::new();
    let mut visited = HashSet::from([issue.uid()]);
    let mut stack = vec![issue];
    while let Some(cur) = stack.pop() {
        for edge in cur.deps().keys().filter(|e| blocking(e.kind())) {
            if let Some(target) = st.target(edge.to())
                && closed.contains(&target.uid())
            {
                found.insert(target.uid());
            }
        }
        for parent in st.parents_of(cur) {
            if !st.is_done(parent) && visited.insert(parent.uid()) {
                stack.push(parent);
            }
        }
    }
    if issue.issue_type() == "epic" {
        for &child in st.children(issue.uid()) {
            if closed.contains(&child) {
                found.insert(child);
            }
        }
    }
    found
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
