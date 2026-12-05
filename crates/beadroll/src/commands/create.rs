use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::event::{BLOCKS, PARENT_CHILD, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::query::blocking;
use beadroll_core::state::{Issue, State};

use beadroll_store::view_outline;
use beadroll_sync::{NetworkMode, Tx, writing_spent};

use super::publish::{Published, publish_first};
use super::{
    ContentArgs, Context, Failure, Line, Outcome, Payload, StatusOf, Tone, arg_text, arg_texts,
    edge_data, encodable, field_args, holds_nothing, need_tracker, resolve_arg, rpartition,
    split_args, texts_in,
};

#[derive(Default)]
pub(crate) struct CreateArgs {
    pub(crate) title_pos: Option<OsString>,
    pub(crate) title: Option<OsString>,
    pub(crate) fields: ContentArgs,
    pub(crate) labels: Vec<OsString>,
    pub(crate) deps: Vec<OsString>,
    pub(crate) silent: bool,
    pub(crate) network: NetworkMode,
    pub(crate) remote: Option<OsString>,
}

pub(crate) fn create(ctx: &Context<'_>, args: &CreateArgs) -> Result<Outcome, Failure> {
    let title = [&args.title, &args.title_pos]
        .into_iter()
        .flatten()
        .find(|t| !holds_nothing(t));
    let Some(title) = title else {
        return Err(Failure::new(Code::Validation, "a title is required"));
    };
    let mut fields = field_args(args.title.as_deref(), &args.fields, StatusOf::Create)?;
    fields.set_text("title", title);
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
    let (((key, title, result), uid), spent) =
        writing_spent(ctx.ws, ctx.actor, |tx| write_issue(tx, args, &fields))?;
    let child = args.fields.parent.as_deref().is_some_and(|p| !p.is_empty());
    if !child {
        return Ok(answer(args, key, &title, result).wrote_in(spent));
    }
    let published = publish_first(ctx.ws, args.network, args.remote.as_deref(), spent);
    let warning = published.warning().map(str::to_owned);
    let told = |mut result: Object| {
        if let Some(warning) = &warning {
            result.insert("unpublished".into(), Value::from(warning.as_str()));
        }
        result
    };
    let mut outcome = match published {
        Published::Unsent { held, .. } => answer(args, key, &title, told(result)).wrote_in(held),
        Published::Exchanged { .. } => {
            let st = view_outline(ctx.ws)?;
            let eid = st.issue_named(&uid).map(Issue::uid);
            let st = texts_in(ctx.ws, st, eid)?;
            let (key, title, result) = shown(&st, &uid)?;
            answer(args, key, &title, told(result)).answered_from(st)
        }
    };
    if let (Some(warning), Some(lines)) = (&warning, &mut outcome.lines) {
        lines.push(Line::toned(Tone::Warning, warning.clone()));
    }
    outcome.after_its_publish(ctx.ws, warning.as_deref())
}

fn answer(args: &CreateArgs, key: String, title: &str, result: Object) -> Outcome {
    if args.silent {
        let mut out = Object::new();
        out.insert("id".into(), Value::from(key.as_str()));
        return Outcome::new(out, vec![key]).first_line_alone();
    }
    Outcome::new(result, vec![format!("✓ Created {key}: {title}")])
}

fn shown(st: &State, uid: &str) -> Result<(String, String, Object), Failure> {
    let issue = st
        .issue_named(uid)
        .ok_or_else(|| Failure::new(Code::Validation, "the created issue is not there"))?;
    Ok((
        issue.key().to_owned(),
        issue.title().to_owned(),
        st.detail(issue.hydrated()?),
    ))
}

fn write_issue(
    tx: &mut Tx<'_>,
    args: &CreateArgs,
    fields: &Payload,
) -> Result<((String, String, Object), String), Failure> {
    let minted = tx.mint();
    let uid = minted.as_str().to_owned();
    let (deps, parent_uid, key) = {
        let st = tx.state()?;
        need_tracker(st)?;
        let parent = match args.fields.parent.as_deref().filter(|p| !p.is_empty()) {
            Some(key) => Some(resolve_arg(st, key)?),
            None => None,
        };
        let mut deps = Vec::new();
        for spec in split_args(&args.deps) {
            let (kind, target) = rpartition(&spec, b':');
            let (kind, valid) = arg_text(kind);
            let kind = if kind.is_empty() {
                BLOCKS.to_owned()
            } else {
                kind
            };
            deps.push((resolve_arg(st, target)?.uid(), kind, valid));
        }
        let parents: Vec<EventId> = (parent.map(|parent| parent.uid()).into_iter())
            .chain(
                (deps.iter())
                    .filter(|(_, kind, _)| kind == PARENT_CHILD)
                    .map(|(t, _, _)| *t),
            )
            .collect();
        for &parent in &parents {
            for (target, kind, _) in &deps {
                if blocking(kind) && st.waits_on(*target, parent) {
                    return Err(Failure::new(
                        Code::Cycle,
                        format!(
                            "depending on {} would make {} wait for itself",
                            st.key_of(&target.to_string()),
                            st.key_of(&parent.to_string())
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
                            st.key_of(&waiting.to_string()),
                            st.key_of(&passing.to_string()),
                            st.key_of(&waiting.to_string())
                        ),
                    ));
                }
            }
        }
        let key = st.mint_key(&uid, parent)?;
        (deps, parent.map(|p| p.uid().to_string()), key)
    };
    let (labels, labels_valid) = arg_texts(&split_args(&args.labels));
    let mut data = Object::new();
    data.insert("key".into(), Value::from(key));
    data.insert("fields".into(), Value::from(fields.values.clone()));
    data.insert("labels".into(), Value::from(labels));
    if let Some(parent) = &parent_uid {
        data.insert("parent".into(), Value::from(parent.as_str()));
    }
    tx.emit(OpName::Create, None, data, Some(minted))?;
    encodable(fields.valid.and(labels_valid))?;
    if let Some(parent) = &parent_uid {
        tx.emit(
            OpName::DepAdd,
            Some(&uid),
            edge_data(parent, PARENT_CHILD),
            None,
        )?;
    }
    for (target, kind, valid) in deps {
        let edge = edge_data(&target.to_string(), &kind);
        tx.emit(OpName::DepAdd, Some(&uid), edge, None)?;
        encodable(valid)?;
    }
    let st = tx.state()?;
    Ok((shown(st, &uid)?, uid))
}
