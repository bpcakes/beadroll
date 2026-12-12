use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::state::Issue;
use beadroll_store::{view_outline, view_selecting};
use beadroll_sync::{Coordinated, NetworkMode, Tx, coordinated_until_answered};

use super::bundle::{GitContext, build_context, context_uids, issue_commit};
use super::list::{FilterArgs, ReadyScope, ready_in, validate_ready_filters};
use super::ownership::{ClaimStep, claim_note, command_signature, still_holds};
use super::show::{ShownItem, lines_of_shown};
use super::{
    CONTEXT_FIELDS, Context, DETAIL_FIELDS, Delivered, Failure, IssueRef, Line, Outcome,
    OwnershipArgs, ProjectTarget, Retryability, issue_line, listed, need_tracker, parse_fields,
    recognized_claim_next,
};

const NEXT_ATTEMPTS: usize = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ContextBundle {
    #[default]
    IssueOnly,
    WithContext,
}

impl ContextBundle {
    pub(crate) const fn fields(self) -> &'static [&'static [&'static str]] {
        match self {
            ContextBundle::WithContext => CONTEXT_FIELDS,
            ContextBundle::IssueOnly => DETAIL_FIELDS,
        }
    }
}

pub(crate) struct ClaimNextArgs {
    pub(crate) ownership: OwnershipArgs,
    pub(crate) parent: Option<OsString>,
    pub(crate) filters: FilterArgs,
    pub(crate) bundle: ContextBundle,
}

impl ClaimNextArgs {
    fn ready_scope(&self) -> Result<ReadyScope, Failure> {
        let own = &self.ownership;
        let root = match own.ids.as_slice() {
            [] => None,
            [root] => Some(root.as_os_str()),
            _ => {
                return Err(Failure::new(
                    Code::Usage,
                    "claim --next takes one ID at most: the issue whose subtree it takes from",
                ));
            }
        };
        if own.network == NetworkMode::Offline {
            return Err(Failure::new(
                Code::Validation,
                "claim --next takes what the remote says is free, so it cannot be --offline; to claim \
             provisionally, name the issue: bead claim ID --offline",
            ));
        }
        validate_ready_filters(&self.filters)?;
        Ok(ReadyScope::beneath(
            own.lookup.parse_optional(root)?,
            own.lookup.parse_optional(self.parent.as_deref())?,
        ))
    }
}

enum Choice {
    Nothing(String),
    Issue {
        uid: EventId,
        prior_commit: Option<String>,
    },
}

pub(crate) fn claim_next(ctx: &Context<'_>, args: &ClaimNextArgs) -> Result<Outcome, Failure> {
    let projected = parse_fields(&args.filters.fields, args.bundle.fields())?;
    let scope = args.ready_scope()?;
    let own = &args.ownership;
    let signature = command_signature(ctx.actor, &own.asked, None);
    let mut previous = None;
    let mut lost = Vec::new();
    let done = coordinated_until_answered(
        ctx.ws,
        ctx.actor,
        own.remote.as_deref(),
        &signature,
        |tx, mode| {
            let choice = choose(ctx, tx, &scope, &args.filters, &mut previous, &mut lost)?;
            if let Choice::Issue { uid, .. } = choice {
                let step = ClaimStep {
                    actor: ctx.actor,
                    targets: &[IssueRef::Uid(uid)],
                    takeover: None,
                };
                step.run_claiming(tx, mode)?;
            }
            Ok::<_, Failure>(choice)
        },
    )?;
    let note = claim_note(done.mode());
    let (uid, prior_commit) = match &done {
        Coordinated::Built {
            answer: Choice::Nothing(nothing),
            ..
        } => {
            let st = view_outline(ctx.ws)?;
            let listed = listed(&st, &[], nothing);
            return Ok(Outcome::new(listed.issues, listed.lines).answered_from(st));
        }
        Coordinated::Built {
            answer: Choice::Issue { uid, prior_commit },
            ..
        } => (*uid, Some(prior_commit)),
        Coordinated::Confirmed { answer, accepted } => {
            let claimed = recognized_claim_next(accepted.events())?;
            let prior = match answer {
                Choice::Issue { uid, prior_commit } if *uid == claimed => Some(prior_commit),
                _ => None,
            };
            (claimed, prior)
        }
        Coordinated::Recognized(accepted) => (recognized_claim_next(accepted.events())?, None),
    };
    let git_context = match prior_commit {
        Some(commit) => GitContext::Commit(commit.as_deref()),
        None => GitContext::FromIssue,
    };
    let (st, ()) = view_selecting(ctx.ws, |outline| {
        let needed = if args.bundle == ContextBundle::WithContext {
            context_uids(outline, uid)
        } else {
            vec![uid]
        };
        Ok::<_, Failure>(((), needed))
    })?;
    let issue = st.issue(uid).ok_or_else(|| {
        Failure::new(
            Code::IssueNotFound,
            format!("{uid}: the issue claim --next claimed is not in this store"),
        )
    })?;
    if let Err(gone) = still_holds(ctx, issue) {
        if let Some(accepted) = done.into_accepted() {
            accepted.retire()?;
        }
        return Err(gone);
    }
    let (value, lines) = render_claimed(ctx, &st, issue, note, args.bundle, git_context)?;
    let retire = done
        .into_accepted()
        .map(|accepted| Delivered::new(move || Ok(accepted.retire()?)));
    let outcome = Outcome::new(value, lines)
        .projected(projected, ProjectTarget::Root)
        .answered_from(st);
    Ok(outcome.once_delivered(retire))
}

fn render_claimed(
    ctx: &Context<'_>,
    st: &beadroll_core::state::State,
    issue: &Issue,
    note: &str,
    bundle: ContextBundle,
    git_context: GitContext<'_>,
) -> Result<(Value, Vec<Line>), Failure> {
    let mut lines: Vec<Line> = vec![
        format!(
            "{} ({note})",
            issue_line("Claimed", issue.key(), issue.title())
        )
        .into(),
    ];
    let value = if bundle == ContextBundle::WithContext {
        let built = build_context(ctx, st, issue, git_context)?;
        lines.extend(built.lines);
        built.value
    } else {
        let hydrated = issue.hydrated()?;
        let shown = ShownItem::from_hydrated(st.detail(hydrated), hydrated);
        lines.extend(lines_of_shown(&shown));
        Value::Array(vec![shown.into_value()])
    };
    Ok((value, lines))
}

fn choose(
    ctx: &Context<'_>,
    tx: &mut Tx<'_>,
    scope: &ReadyScope,
    filters: &FilterArgs,
    previous: &mut Option<(EventId, String)>,
    lost: &mut Vec<String>,
) -> Result<Choice, Failure> {
    let me = ctx.actor.label(tx.replica());
    let st = tx.state()?;
    need_tracker(st)?;
    if let Some((uid, key)) = previous.take()
        && (st.issue(uid).and_then(Issue::claim)).is_some_and(|held| !me.is(&held.owner))
    {
        lost.push(key);
    }
    if lost.len() >= NEXT_ATTEMPTS {
        return Err(Failure::new(
            Code::AlreadyClaimed,
            format!(
                "claim --next stopped after {NEXT_ATTEMPTS} attempts: each issue it went for was \
                 claimed by someone else first ({}); run it again",
                lost.join(", ")
            ),
        )
        .with_retryable(Retryability::Retryable)
        .with_hint("retry the same claim --next command to pick the next ready issue"));
    }
    let ready = ready_in(st, scope, filters, Some(&me))?;
    match ready.items.first() {
        Some(issue) => {
            let uid = issue.uid();
            *previous = Some((uid, issue.key().to_owned()));
            Ok(Choice::Issue {
                uid,
                prior_commit: issue_commit(issue),
            })
        }
        None => Ok(Choice::Nothing(ready.otherwise.line(ctx.output)?)),
    }
}

#[cfg(test)]
mod tests {
    use beadroll_core::code::Code;
    use beadroll_core::id::EventId;
    use beadroll_core::op::OpName;
    use beadroll_sync::AttemptEvent;
    use beadroll_test_support::events::id;

    use super::super::{Retryability, recognized_claim_next};

    fn uid(n: u64) -> EventId {
        EventId::parse(&id(n)).expect("valid test event id")
    }

    fn event(event_id: u64, op: OpName, issue: u64) -> AttemptEvent {
        AttemptEvent {
            id: uid(event_id),
            op,
            issue: uid(issue),
        }
    }

    #[test]
    fn recognized_claim_next_accepts_only_a_single_claim_event() {
        assert_eq!(
            recognized_claim_next(&[event(10, OpName::Claim, 2)]).expect("single claim"),
            uid(2)
        );
        let rejected: [&[AttemptEvent]; 4] = [
            &[],
            &[event(10, OpName::Release, 2)],
            &[event(10, OpName::Set, 2)],
            &[event(10, OpName::Claim, 2), event(11, OpName::Claim, 3)],
        ];
        for batch in rejected {
            let err = recognized_claim_next(batch).expect_err("must reject invalid claim --next");
            assert_eq!(err.code, Code::Unresolved, "{batch:?}");
            assert_eq!(
                err.retryable(),
                Some(Retryability::NotRetryable),
                "{batch:?}"
            );
            assert!(
                err.hint().is_some_and(|h| h.contains("bead claims")),
                "{err:?}"
            );
        }
    }
}
