use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::{Issue, State};
use beadroll_store::{view_after_write, view_written_selecting};
use beadroll_sync::{Coordinated, NetworkMode, Tx, coordinated_until_answered_with_state};

use super::bundle::{GitContext, build_context, context_uids, issue_commit};
use super::list::{
    FilterArgs, LandedResolution, ReadyScope, detect_landed_ready, ready_in, validate_ready_filters,
};
use super::ownership::{ClaimStep, claim_note, claimed_line, command_signature, still_holds};
use super::show::ShownItem;
use super::{
    CONTEXT_FIELDS, Context, DETAIL_FIELDS, Failure, IssueRef, OutputMode, OwnershipArgs, Reply,
    Retryability, need_tracker, parse_fields, recognized_claim_next,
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

    pub(super) fn hydration_uids(self, st: &State, targets: Vec<EventId>) -> Vec<EventId> {
        if self == Self::WithContext
            && let Some((&first, rest)) = targets.split_first()
        {
            let mut needed = context_uids(st, first);
            needed.extend_from_slice(rest);
            needed
        } else {
            targets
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
    Nothing {
        note: String,
        excluded_count: usize,
    },
    Issue {
        uid: EventId,
        prior_commit: Option<String>,
    },
}

pub(crate) fn claim_next(ctx: &Context<'_>, args: &ClaimNextArgs) -> Result<Reply, Failure> {
    let projected = parse_fields(&args.filters.fields, args.bundle.fields())?;
    let scope = args.ready_scope()?;
    let own = &args.ownership;
    let signature = command_signature(ctx.actor, &own.asked, None);
    let mut previous = None;
    let mut lost = Vec::new();
    let (done, written) = coordinated_until_answered_with_state(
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
            answer:
                Choice::Nothing {
                    note: nothing,
                    excluded_count,
                },
            ..
        } => {
            let st = view_after_write(ctx.ws, written, &[])?;
            let json = if *excluded_count > 0 {
                let configured = ctx.ws.config.ready_exclude_labels();
                Fields::new()
                    .with("issues", Vec::<Value>::new())
                    .with("excluded_count", *excluded_count as i64)
                    .with("excluded_labels", configured)
                    .into_value()
            } else {
                Value::Array(Vec::new())
            };
            return Ok(Reply::new(json, vec![nothing.as_str()]).answered_from(st));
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
    let (st, ()) = view_written_selecting(ctx.ws, written, |outline| {
        Ok::<_, Failure>(((), args.bundle.hydration_uids(outline, vec![uid])))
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
    let outcome = render_claimed(ctx, &st, issue, note, args.bundle, prior_commit)?
        .projected_from(st, projected);
    Ok(outcome.retire_on_delivery(done.into_accepted()))
}

pub(super) fn render_claimed(
    ctx: &Context<'_>,
    st: &State,
    issue: &Issue,
    note: &str,
    bundle: ContextBundle,
    prior_commit: Option<&Option<String>>,
) -> Result<Reply, Failure> {
    let mut lines = vec![claimed_line(issue.key(), issue.title(), note)];
    let value = if bundle == ContextBundle::WithContext {
        // A known absence of a prior commit differs from a retry with no prior view.
        let git_context = match prior_commit {
            Some(commit) => GitContext::Commit(commit.as_deref()),
            None => GitContext::FromIssue,
        };
        let built = build_context(ctx, st, issue, git_context)?;
        lines.extend(built.lines);
        built.value
    } else {
        let hydrated = issue.hydrated()?;
        let shown = ShownItem::from_hydrated(st.detail(hydrated), hydrated);
        Value::Array(vec![shown.render(&mut lines)])
    };
    Ok(Reply::new(value, lines))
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
    let configured = ctx.ws.config.ready_exclude_labels();
    let ready = ready_in(st, scope, filters, Some(&me), &configured)?;
    let excluded_count = ready.excluded_count;
    let landed = detect_landed_ready(
        &ctx.ws.settings,
        &ready.items,
        LandedResolution::MembershipOnly,
    );
    let next = ready
        .items
        .iter()
        .copied()
        .find(|issue| !landed.contains(issue.uid()));
    match next {
        Some(issue) => {
            let uid = issue.uid();
            *previous = Some((uid, issue.key().to_owned()));
            Ok(Choice::Issue {
                uid,
                prior_commit: issue_commit(issue),
            })
        }
        None if !ready.items.is_empty() => {
            let note = match ctx.output {
                OutputMode::Json => String::new(),
                OutputMode::Human if excluded_count > 0 => format!(
                    "Nothing is ready: {} already merged into {} (bead ready), {excluded_count} \
                     excluded by config (--include-excluded)",
                    ready.items.len(),
                    landed.default_branch(),
                ),
                OutputMode::Human => format!(
                    "Nothing is ready: {} already merged into {} (bead ready)",
                    ready.items.len(),
                    landed.default_branch(),
                ),
            };
            Ok(Choice::Nothing {
                note,
                excluded_count,
            })
        }
        None => Ok(Choice::Nothing {
            note: ready.otherwise.line(ctx.output)?,
            excluded_count,
        }),
    }
}

#[cfg(test)]
mod tests {
    use beadroll_core::code::Code;
    use beadroll_core::op::OpName;
    use beadroll_sync::AttemptEvent;
    use beadroll_test_support::events::uid;

    use super::super::{Retryability, recognized_claim_next};

    use crate::testing::attempt as event;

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
