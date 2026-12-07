use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::state::Issue;
use beadroll_store::view_outline;
use beadroll_sync::{AttemptEvent, CoordinatedOrigin, NetworkMode, Tx, coordinated_until_answered};

use super::bundle::{GitContextMode, build_context, context_uids};
use super::list::{FilterArgs, ReadyScope, ready_in};
use super::ownership::{ClaimStep, claim_note, command_signature, still_holds};
use super::show::{ShownItem, lines_of_shown};
use super::{
    Context, Delivered, Failure, IssueRef, Line, Outcome, OwnershipArgs, issue_line, listed,
    need_tracker, parse_fields, project_value, texts_in,
};

pub(crate) const NEXT_ATTEMPTS: usize = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ContextBundle {
    #[default]
    IssueOnly,
    WithContext,
}

pub(crate) struct ClaimNextArgs {
    pub(crate) ownership: OwnershipArgs,
    pub(crate) parent: Option<OsString>,
    pub(crate) filters: FilterArgs,
    pub(crate) bundle: ContextBundle,
}

enum Choice {
    Unasked,
    Nothing(String),
    Issue(EventId, String),
}

pub(crate) fn claim_next(ctx: &Context<'_>, args: &ClaimNextArgs) -> Result<Outcome, Failure> {
    let projected = parse_fields(&args.filters.fields)?;
    let own = &args.ownership;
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
    let scope = ReadyScope::beneath(
        own.lookup.parse_optional(root)?,
        own.lookup.parse_optional(args.parent.as_deref())?,
    );
    let signature = command_signature(ctx.actor, &own.asked, None);
    let mut choice = Choice::Unasked;
    let mut lost = Vec::new();
    let done = coordinated_until_answered(
        ctx.ws,
        ctx.actor,
        own.remote.as_deref(),
        &signature,
        |tx, mode| match choose(ctx, tx, &scope, &args.filters, &mut choice, &mut lost)? {
            Some(uid) => {
                let target = [IssueRef::Uid(uid)];
                let step = ClaimStep {
                    actor: ctx.actor,
                    targets: &target,
                    takeover: None,
                };
                step.run(tx, mode)
            }
            None => Ok(mode),
        },
    )?;
    if done.origin == CoordinatedOrigin::Built
        && let Choice::Nothing(nothing) = choice
    {
        let st = view_outline(ctx.ws)?;
        let listed = listed(&st, &[], &nothing);
        return Ok(Outcome::new(listed.issues, listed.lines).answered_from(st));
    }
    let chosen = match choice {
        Choice::Issue(uid, _) => Some(uid),
        Choice::Nothing(_) | Choice::Unasked => None,
    };
    let uid = match done.origin {
        CoordinatedOrigin::Recognized => claimed_in(done.accepted_events()),
        CoordinatedOrigin::Built => claimed_in(done.accepted_events()).or(chosen),
    }
    .ok_or_else(|| {
        Failure::new(
            Code::Unresolved,
            "claim --next went through, but which issue it claimed cannot be read here; \
             bead claims lists what you hold",
        )
    })?;
    let outline = view_outline(ctx.ws)?;
    let needed = if args.bundle == ContextBundle::WithContext {
        context_uids(&outline, uid)
    } else {
        vec![uid]
    };
    let st = texts_in(ctx.ws, outline, needed)?;
    let issue = st.issue(uid).ok_or_else(|| {
        Failure::new(
            Code::IssueNotFound,
            format!("{uid}: the issue claim --next claimed is not in this store"),
        )
    })?;
    if let Err(gone) = still_holds(ctx, issue) {
        if let Some(accepted) = done.accepted {
            accepted.retire()?;
        }
        return Err(gone);
    }
    let note = claim_note(done.mode);
    let (value, lines) = render_claimed(ctx, &st, issue, note, args.bundle, projected.as_deref())?;
    let retire = (done.accepted).map(|accepted| Delivered::new(move || Ok(accepted.retire()?)));
    let outcome = Outcome::new(value, lines).answered_from(st);
    Ok(outcome.once_delivered(retire))
}

fn render_claimed(
    ctx: &Context<'_>,
    st: &beadroll_core::state::State,
    issue: &Issue,
    note: &str,
    bundle: ContextBundle,
    projected: Option<&[String]>,
) -> Result<(Value, Vec<Line>), Failure> {
    let mut lines: Vec<Line> = vec![
        format!(
            "{} ({note})",
            issue_line("Claimed", issue.key(), issue.title())
        )
        .into(),
    ];
    let raw = if bundle == ContextBundle::WithContext {
        let built = build_context(ctx, st, issue, GitContextMode::Include)?;
        lines.extend(built.lines);
        built.value
    } else {
        let hydrated = issue.hydrated()?;
        let shown = ShownItem::from_hydrated(st.detail(hydrated), hydrated);
        lines.extend(lines_of_shown(&shown));
        Value::Array(vec![shown.into_value()])
    };
    let value = match projected {
        Some(fields) => project_value(raw, fields),
        None => raw,
    };
    Ok((value, lines))
}

fn choose(
    ctx: &Context<'_>,
    tx: &mut Tx<'_>,
    scope: &ReadyScope,
    filters: &FilterArgs,
    choice: &mut Choice,
    lost: &mut Vec<String>,
) -> Result<Option<EventId>, Failure> {
    let me = ctx.actor.label(tx.replica());
    let st = tx.state()?;
    need_tracker(st)?;
    if let Choice::Issue(uid, key) = &*choice
        && (st.issue(*uid).and_then(Issue::claim)).is_some_and(|held| !me.is(&held.owner))
    {
        lost.push(key.clone());
    }
    if lost.len() >= NEXT_ATTEMPTS {
        return Err(Failure::new(
            Code::AlreadyClaimed,
            format!(
                "claim --next stopped after {NEXT_ATTEMPTS} attempts: each issue it went for was \
                 claimed by someone else first ({}); run it again",
                lost.join(", ")
            ),
        ));
    }
    let ready = ready_in(st, scope, filters, Some(&me))?;
    *choice = match ready.items.first() {
        Some(issue) => Choice::Issue(issue.uid(), issue.key().to_owned()),
        None => Choice::Nothing(ready.otherwise.line(ctx.output)?),
    };
    Ok(match choice {
        Choice::Issue(uid, _) => Some(*uid),
        Choice::Nothing(_) | Choice::Unasked => None,
    })
}

fn claimed_in(events: &[AttemptEvent]) -> Option<EventId> {
    events.first().map(|event| event.issue)
}
