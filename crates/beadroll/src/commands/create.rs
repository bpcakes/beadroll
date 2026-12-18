use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::event::{BLOCKS, PARENT_CHILD, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::op::OpName;
use beadroll_core::query::blocking;
use beadroll_core::state::{Issue, State, Target};
use beadroll_core::view::Detail;
use beadroll_store::view_after_write;
use beadroll_sync::{NetworkMode, Tx, writing_spent};

use super::publish::{VerifySpec, publish_and_verify};
use super::select::external_ref;
use super::show::ShownItem;
use super::{
    ContentArgs, Context, Failure, IssueRef, Line, Lookup, OutputMode, Payload, Reply, StatusOf,
    TextValidity, Tone, arg_text, arg_texts, edge_data, encodable, field_args, holds_nothing,
    need_tracker, rpartition, split_args, split_comma_operands,
};

#[derive(Default)]
pub(crate) struct CreateArgs {
    pub(crate) title_pos: Option<OsString>,
    pub(crate) title: Option<OsString>,
    pub(crate) fields: ContentArgs,
    pub(crate) labels: Vec<OsString>,
    pub(crate) deps: Vec<OsString>,
    pub(crate) silent: bool,
    pub(crate) if_absent: bool,
    pub(crate) network: NetworkMode,
    pub(crate) lookup: Lookup,
}

struct CreatedDetail {
    key: String,
    title: String,
    detail: Detail,
}

enum Creation {
    New(Box<WrittenIssue>),
    Existing(ExistingIssue),
}

struct ExistingIssue {
    uid: EventId,
    id: String,
    title: String,
}

struct WrittenIssue {
    shown: CreatedDetail,
    uid: EventId,
}

struct ParsedDep {
    target: IssueRef,
    kind: String,
    valid: TextValidity,
}

struct CreateRefs {
    parent: Option<IssueRef>,
    deps: Vec<ParsedDep>,
}

struct PlannedDep {
    target: EventId,
    kind: String,
    valid: TextValidity,
}

struct PlannedIssue {
    deps: Vec<PlannedDep>,
    parent_uid: Option<EventId>,
    key: String,
}

struct SilentCreated {
    id: String,
}

impl From<SilentCreated> for Value {
    fn from(created: SilentCreated) -> Value {
        Fields::new().with("id", created.id).into_value()
    }
}

struct CreatedResult {
    detail: Detail,
    unpublished: Option<String>,
    publish_warning: Option<String>,
}

impl From<CreatedResult> for Value {
    fn from(result: CreatedResult) -> Value {
        result
            .detail
            .into_fields()
            .with_some("unpublished", result.unpublished)
            .with_some("publish_warning", result.publish_warning)
            .into_value()
    }
}

pub(crate) fn create(ctx: &Context<'_>, args: &CreateArgs) -> Result<Reply, Failure> {
    let reference = if args.if_absent {
        let key = args
            .fields
            .external_ref
            .as_deref()
            .filter(|key| !holds_nothing(key))
            .ok_or_else(|| {
                Failure::new(
                    Code::Usage,
                    "--if-absent requires a non-empty --external-ref",
                )
            })?;
        Some(super::text(key)?)
    } else {
        None
    };
    let title = [&args.title, &args.title_pos]
        .into_iter()
        .flatten()
        .find(|t| !holds_nothing(t));
    let Some(title) = title else {
        return Err(Failure::new(Code::Validation, "a title is required"));
    };
    let fields = field_args(Some(title), &args.fields, StatusOf::Create)?;
    if fields.values.get("status") == Some(&Value::from(status::TOMBSTONE)) {
        return Err(Failure::new(
            Code::Validation,
            "an issue is tombstoned by `bead delete`, never created so",
        ));
    }
    if fields.values.get("status") == Some(&Value::from(status::IN_PROGRESS)) {
        return Err(Failure::new(
            Code::Validation,
            "create the issue, then claim it: in_progress is reached only through a claim",
        ));
    }
    if args.if_absent && fields.values.get("status") == Some(&Value::from(status::CLOSED)) {
        return Err(Failure::new(
            Code::Validation,
            "--if-absent only matches live issues, so it cannot be combined with --status closed",
        ));
    }
    let refs = parse_refs(args)?;
    let (written, spent) = loop {
        let (creation, spent) = writing_spent(ctx.ws, ctx.actor, |tx| {
            if let Some(key) = reference.as_deref()
                && let Some(found) = existing(tx, key)?
            {
                return Ok(Creation::Existing(found));
            }
            write_issue(tx, args, &refs, &fields)
                .map(Box::new)
                .map(Creation::New)
        })?;
        match creation {
            Creation::New(written) => break (*written, spent),
            Creation::Existing(found) => {
                let key = reference.as_deref().unwrap_or_default();
                if let Some(reply) = existing_reply(ctx, args, key, found, spent)? {
                    return Ok(reply);
                }
            }
        }
    };
    if refs.parent.is_none() {
        return Ok(answer(args, written.shown, None).wrote_in(spent));
    }
    let spec = VerifySpec {
        hydrate: &[written.uid],
        ..VerifySpec::default()
    };
    let verified = publish_and_verify(ctx.ws, args.network, None, spent, &spec)?;
    let warning = verified.warning().map(str::to_owned);
    let mut outcome = match (verified.reloaded, verified.held) {
        (Some(st), _) => {
            let shown = shown(&st, written.uid)?;
            answer(args, shown, warning.clone()).answered_from(st)
        }
        (None, Some(held)) => answer(args, written.shown, warning.clone()).wrote_in(held),
        (None, None) => answer(args, written.shown, warning.clone()),
    };
    if let Some(warning) = &warning {
        outcome
            .lines
            .push(Line::toned(Tone::Warning, warning.clone()));
    }
    outcome.after_its_publish(ctx.ws, warning.as_deref())
}

fn find_live_reference<'s>(st: &'s State, key: &str) -> Result<Option<&'s Issue>, Failure> {
    let mut found: Option<&Issue> = None;
    for issue in st.issues() {
        if external_ref(issue)? == Some(key)
            && !st.is_done(issue)
            && found.is_none_or(|other| issue.key() < other.key())
        {
            found = Some(issue);
        }
    }
    Ok(found)
}

fn existing(tx: &mut Tx<'_>, key: &str) -> Result<Option<ExistingIssue>, Failure> {
    let st = tx.state()?;
    need_tracker(st)?;
    Ok(find_live_reference(st, key)?.map(|issue| ExistingIssue {
        uid: issue.uid(),
        id: issue.key().to_owned(),
        title: issue.title().to_owned(),
    }))
}

fn existing_reply(
    ctx: &Context<'_>,
    args: &CreateArgs,
    key: &str,
    found: ExistingIssue,
    spent: beadroll_sync::Spent,
) -> Result<Option<Reply>, Failure> {
    let line = if args.silent {
        found.id.clone()
    } else {
        format!("Returning existing issue {}: {}", found.id, found.title)
    };
    if ctx.output == OutputMode::Json && !args.silent {
        drop(spent);
        let st = view_after_write(ctx.ws, None, &[found.uid])?;
        let Some(issue) = find_live_reference(&st, key)?.filter(|issue| issue.uid() == found.uid)
        else {
            return Ok(None);
        };
        let hydrated = issue.hydrated()?;
        let result = ShownItem::from_hydrated(st.detail(hydrated), hydrated)
            .into_fields()
            .with("existing", true)
            .into_value();
        return Ok(Some(Reply::new(result, vec![line]).answered_from(st)));
    }
    let result = Fields::new()
        .with("id", found.id)
        .with("existing", true)
        .into_value();
    let reply = Reply::new(result, vec![line]).wrote_in(spent);
    Ok(Some(if args.silent {
        reply.first_line_alone()
    } else {
        reply
    }))
}

fn answer(args: &CreateArgs, shown: CreatedDetail, warning: Option<String>) -> Reply {
    if args.silent {
        let line = shown.key.clone();
        return Reply::new(SilentCreated { id: shown.key }, vec![line]).first_line_alone();
    }
    let line = format!("✓ Created {}: {}", shown.key, shown.title);
    let result = CreatedResult {
        detail: shown.detail,
        unpublished: warning.clone(),
        publish_warning: warning,
    };
    Reply::new(result, vec![line])
}

fn shown(st: &State, uid: EventId) -> Result<CreatedDetail, Failure> {
    let issue = st
        .issue(uid)
        .ok_or_else(|| Failure::new(Code::Validation, "the created issue is not there"))?;
    Ok(CreatedDetail {
        key: issue.key().to_owned(),
        title: issue.title().to_owned(),
        detail: st.detail(issue.hydrated()?),
    })
}

fn parse_refs(args: &CreateArgs) -> Result<CreateRefs, Failure> {
    let parent = args.lookup.parse_non_empty(args.fields.parent.as_deref())?;
    let specs = match args.lookup {
        Lookup::Key => split_args(&args.deps),
        Lookup::Uid => split_comma_operands(&args.deps),
    };
    let mut deps = Vec::with_capacity(specs.len());
    for spec in specs {
        let (kind, target) = rpartition(&spec, b':');
        let (kind, valid) = arg_text(kind);
        let kind = if kind.is_empty() {
            BLOCKS.to_owned()
        } else {
            kind
        };
        deps.push(ParsedDep {
            target: args.lookup.parse(target)?,
            kind,
            valid,
        });
    }
    Ok(CreateRefs { parent, deps })
}

fn plan_issue(st: &State, uid: EventId, refs: &CreateRefs) -> Result<PlannedIssue, Failure> {
    need_tracker(st)?;
    let parent = refs
        .parent
        .as_ref()
        .map(|parent| parent.resolve(st))
        .transpose()?;
    let mut deps = Vec::with_capacity(refs.deps.len());
    for dep in &refs.deps {
        deps.push(PlannedDep {
            target: dep.target.resolve(st)?.uid(),
            kind: dep.kind.clone(),
            valid: dep.valid,
        });
    }
    let parents: Vec<EventId> = (parent.map(Issue::uid).into_iter())
        .chain(
            (deps.iter())
                .filter(|dep| dep.kind == PARENT_CHILD)
                .map(|dep| dep.target),
        )
        .collect();
    for &parent in &parents {
        for dep in &deps {
            if blocking(&dep.kind) && st.waits_on(dep.target, parent) {
                return Err(Failure::new(
                    Code::Cycle,
                    format!(
                        "depending on {} would make {} wait for itself",
                        st.target_key(&Target::Id(dep.target)),
                        st.target_key(&Target::Id(parent))
                    ),
                ));
            }
        }
    }
    for &waiting in &parents {
        for &passing in parents.iter().filter(|other| **other != waiting) {
            if st.passes_down_to(passing, waiting) {
                return Err(Failure::new(
                    Code::Cycle,
                    format!(
                        "an issue under both {} and {} would make {} wait for itself",
                        st.target_key(&Target::Id(waiting)),
                        st.target_key(&Target::Id(passing)),
                        st.target_key(&Target::Id(waiting))
                    ),
                ));
            }
        }
    }
    let key = st.mint_key(uid, parent)?;
    Ok(PlannedIssue {
        deps,
        parent_uid: parent.map(Issue::uid),
        key,
    })
}

fn write_issue(
    tx: &mut Tx<'_>,
    args: &CreateArgs,
    refs: &CreateRefs,
    fields: &Payload,
) -> Result<WrittenIssue, Failure> {
    let minted = tx.mint();
    let planned = plan_issue(tx.state()?, minted.id(), refs)?;
    let (labels, labels_valid) = arg_texts(&split_args(&args.labels));
    let data = Fields::new()
        .with("key", planned.key)
        .with("fields", fields.values.clone())
        .with("labels", labels)
        .with_some("parent", planned.parent_uid)
        .into_object();
    let created = tx.emit(OpName::Create, None, data, Some(minted))?;
    encodable(fields.valid.and(labels_valid))?;
    if let Some(parent) = planned.parent_uid {
        tx.emit(
            OpName::DepAdd,
            Some(created),
            edge_data(parent, PARENT_CHILD),
            None,
        )?;
    }
    for dep in planned.deps {
        let edge = edge_data(dep.target, &dep.kind);
        tx.emit(OpName::DepAdd, Some(created), edge, None)?;
        encodable(dep.valid)?;
    }
    let st = tx.state()?;
    Ok(WrittenIssue {
        shown: shown(st, created)?,
        uid: created,
    })
}
