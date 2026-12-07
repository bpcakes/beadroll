use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::event::{Field, FieldType, STATUSES, status};
use beadroll_core::json::{self, Fields, Format, Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::query::Alternative;
use beadroll_core::state::Issue;
use beadroll_core::text::{parse_integer, repr_str, str_of};
use beadroll_store::{Label, view_outline};
use beadroll_sync::{NetworkMode, Tx, writing_spent};

use super::publish::{Published, publish_first};
use super::show::ShownItem;
use super::{
    Context, Failure, Line, Lookup, Outcome, Tone, need_tracker, parse_priority,
    refuse_foreign_claim, text, texts_in, view_of,
};

pub(crate) struct ResolveArgs {
    pub(crate) id: OsString,
    pub(crate) field: Option<OsString>,
    pub(crate) take: Option<OsString>,
    pub(crate) value: Option<OsString>,
    pub(crate) reason: Option<OsString>,
    pub(crate) force: bool,
    pub(crate) network: NetworkMode,
    pub(crate) remote: Option<OsString>,
    pub(crate) lookup: Lookup,
}

struct ConflictedIssue {
    id: String,
    uid: String,
    title: String,
    fields: Vec<(Field, Vec<Alternative>)>,
}

impl From<ConflictedIssue> for Value {
    fn from(item: ConflictedIssue) -> Value {
        let fields: Object = item
            .fields
            .into_iter()
            .map(|(field, alts)| (field.name().to_owned(), Value::from(alts)))
            .collect();
        Fields::new()
            .with("id", item.id)
            .with("uid", item.uid)
            .with("title", item.title)
            .with("fields", fields)
            .into_value()
    }
}

pub(crate) fn conflicts(ctx: &Context<'_>) -> Result<Outcome, Failure> {
    let outline = view_outline(ctx.ws)?;
    need_tracker(&outline)?;
    let disputed_uids: Vec<_> = outline
        .issues_by_key()
        .into_iter()
        .filter(|issue| !outline.disputed_fields(issue).is_empty())
        .map(Issue::uid)
        .collect();
    if disputed_uids.is_empty() {
        let result = Fields::new()
            .with("conflicts", Value::Array(Vec::new()))
            .with("count", 0_i64)
            .into_value();
        return Ok(Outcome::new(result, vec!["No conflicts"]).answered_from(outline));
    }
    let st = texts_in(ctx.ws, outline, disputed_uids.iter().copied())?;
    let mut rows = Vec::with_capacity(disputed_uids.len());
    let mut lines = Vec::new();
    for uid in disputed_uids {
        let Some(issue) = st.issue(uid) else {
            continue;
        };
        let hydrated = issue.hydrated()?;
        let found = st.conflicts(hydrated);
        if found.is_empty() {
            continue;
        }
        lines.push(
            Line::toned(Tone::Id, issue.key()).with(Tone::Plain, format!(" · {}", issue.title())),
        );
        for (field, alts) in &found {
            let shown: Vec<String> = alts.iter().map(format_alt).collect();
            lines.push(Line::toned(
                Tone::Warning,
                format!("  ⚠ {}: {}", field.name(), shown.join(" | ")),
            ));
        }
        rows.push(ConflictedIssue {
            id: issue.key().to_owned(),
            uid: issue.uid().to_string(),
            title: issue.title().to_owned(),
            fields: found,
        });
    }
    let count = rows.len() as i64;
    let result = Fields::new()
        .with("conflicts", rows)
        .with("count", count)
        .into_value();
    Ok(Outcome::new(result, lines).answered_from(st))
}

fn format_alt(alt: &Alternative) -> String {
    let shown = json::write(&alt.value, Format::COMPACT).unwrap_or_else(|_| str_of(&alt.value));
    let reason = match &alt.close_reason {
        Some(reason) => format!(" ({})", str_of(reason)),
        None => String::new(),
    };
    format!("{shown}{reason} by {} [{}]", alt.by, alt.event)
}

pub(crate) fn resolve(ctx: &Context<'_>, args: &ResolveArgs) -> Result<Outcome, Failure> {
    if args.take.is_some() && args.value.is_some() {
        return Err(Failure::usage(
            "give either --take EVENT_ID or --value VALUE, not both",
            "",
        ));
    }
    let target = args.lookup.parse(&args.id)?;
    let chosen_field = args.field.as_deref().map(parse_field_name).transpose()?;
    let take_prefix = args.take.as_deref().map(text).transpose()?;
    let explicit_value = args.value.as_deref().map(text).transpose()?;
    let explicit_reason = args.reason.as_deref().map(text).transpose()?;
    let pre = view_of(ctx.ws, std::slice::from_ref(&target))?;
    need_tracker(&pre)?;
    let issue = target.resolve(&pre)?;
    let conflicts = pre.conflicts(issue.hydrated()?);
    if conflicts.is_empty() {
        return Err(Failure::new(
            Code::Validation,
            format!("{} has no conflicts to settle", issue.key()),
        ));
    }
    let (field, alts) = pick_conflict(issue.key(), &conflicts, chosen_field)?;
    let (chosen_value, chosen_reason) = choose_resolution(
        field,
        alts,
        take_prefix.as_deref(),
        explicit_value.as_deref(),
        explicit_reason.as_deref(),
    )?;
    let uid = issue.uid();
    let force = if args.force {
        ForceMode::AllowForeign
    } else {
        ForceMode::RefuseForeign
    };
    let ((settled_key, ended_claim), spent) = writing_spent(ctx.ws, ctx.actor, |tx| {
        apply_resolution(
            tx,
            ctx,
            uid,
            field,
            &chosen_value,
            chosen_reason.as_deref(),
            force,
        )
    })?;
    let (spent, warning) = if ended_claim {
        match publish_first(ctx.ws, args.network, args.remote.as_deref(), spent) {
            Published::Unsent { held, warning } => (Some(held), warning),
            Published::Exchanged { warning } => (None, warning),
        }
    } else {
        (Some(spent), None)
    };
    let st = texts_in(ctx.ws, view_outline(ctx.ws)?, [uid])?;
    let resolved_issue = st
        .issue(uid)
        .ok_or_else(|| Failure::new(Code::IssueNotFound, format!("{uid} not found")))?;
    let hydrated = resolved_issue.hydrated()?;
    let shown = ShownItem::from_hydrated(st.detail(hydrated), hydrated);
    let shown_val =
        json::write(&chosen_value, Format::COMPACT).unwrap_or_else(|_| str_of(&chosen_value));
    let mut lines = vec![Line::from(format!(
        "✓ Resolved {settled_key} ({} = {shown_val})",
        field.name()
    ))];
    if let Some(warning) = &warning {
        lines.push(Line::toned(Tone::Warning, warning.clone()));
    }
    let outcome = Outcome::new(shown.into_value(), lines);
    let outcome = match spent {
        Some(spent) => outcome.wrote_in(spent),
        None => outcome.answered_from(st),
    };
    outcome.after_its_publish(ctx.ws, warning.as_deref())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ForceMode {
    RefuseForeign,
    AllowForeign,
}

fn parse_field_name(raw: &OsStr) -> Result<Field, Failure> {
    let name = text(raw)?;
    Field::from_name(&name)
        .filter(|field| !field.bookkeeping())
        .ok_or_else(|| {
            Failure::new(
                Code::Validation,
                format!("unknown or read-only field {}", repr_str(&name)),
            )
        })
}

fn pick_conflict<'a>(
    key: &str,
    conflicts: &'a [(Field, Vec<Alternative>)],
    wanted: Option<Field>,
) -> Result<(Field, &'a [Alternative]), Failure> {
    if let Some(field) = wanted {
        return conflicts
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(f, alts)| (*f, alts.as_slice()))
            .ok_or_else(|| {
                Failure::new(
                    Code::Validation,
                    format!("{key} has no conflict on field {}", field.name()),
                )
            });
    }
    match conflicts {
        [(field, alts)] => Ok((*field, alts.as_slice())),
        many => {
            let names: Vec<&str> = many.iter().map(|(f, _)| f.name()).collect();
            Err(Failure::new(
                Code::Validation,
                format!("{key} has conflicts on {}; pass --field", names.join(", ")),
            ))
        }
    }
}

fn choose_resolution(
    field: Field,
    alts: &[Alternative],
    take: Option<&str>,
    value: Option<&str>,
    reason: Option<&str>,
) -> Result<(Value, Option<String>), Failure> {
    if let Some(prefix) = take {
        let lower = prefix.to_ascii_lowercase();
        let matched: Vec<&Alternative> = alts
            .iter()
            .filter(|alt| {
                let id = alt.event.to_string();
                id.starts_with(&lower) || id.ends_with(&lower)
            })
            .collect();
        return match matched.as_slice() {
            [only] => {
                let close_reason = reason
                    .map(str::to_owned)
                    .or_else(|| only.close_reason.as_ref().map(str_of));
                Ok((only.value.clone(), close_reason))
            }
            [] => Err(Failure::new(
                Code::Validation,
                format!("no conflicting event matching {}", repr_str(prefix)),
            )),
            _ => Err(Failure::new(
                Code::Validation,
                format!(
                    "{} matches multiple conflicting events; give a longer prefix",
                    repr_str(prefix)
                ),
            )),
        };
    }
    if let Some(raw) = value {
        let parsed = parse_value(field, raw)?;
        return Ok((parsed, reason.map(str::to_owned)));
    }
    let Some(latest) = alts.last() else {
        return Err(Failure::new(Code::Validation, "no conflicting values"));
    };
    let close_reason = reason
        .map(str::to_owned)
        .or_else(|| latest.close_reason.as_ref().map(str_of));
    Ok((latest.value.clone(), close_reason))
}

fn parse_value(field: Field, raw: &str) -> Result<Value, Failure> {
    if field == Field::Priority {
        return Ok(Value::from(parse_priority(raw)?));
    }
    if field == Field::Status {
        if !STATUSES.contains(&raw) || raw == status::IN_PROGRESS {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "cannot settle status to {}: choose open, blocked, deferred, closed or tombstone",
                    repr_str(raw)
                ),
            ));
        }
        return Ok(Value::from(raw));
    }
    match field.kind() {
        FieldType::Int => {
            let int = parse_integer(raw).ok_or_else(|| {
                Failure::new(
                    Code::Validation,
                    format!(
                        "{} must be a whole number, got {}",
                        field.name(),
                        repr_str(raw)
                    ),
                )
            })?;
            Ok(Value::Int(int))
        }
        FieldType::Str => Ok(Value::from(raw)),
    }
}

fn apply_resolution(
    tx: &mut Tx<'_>,
    ctx: &Context<'_>,
    uid: beadroll_core::id::EventId,
    field: Field,
    value: &Value,
    reason: Option<&str>,
    force: ForceMode,
) -> Result<(String, bool), Failure> {
    let me: Label = ctx.actor.label(tx.replica());
    let (st, mut tx) = tx.lend()?;
    need_tracker(st)?;
    let issue = st
        .issue(uid)
        .ok_or_else(|| Failure::new(Code::IssueNotFound, format!("{uid} not found")))?;
    let key = issue.key().to_owned();
    let uid_str = uid.to_string();
    if field == Field::Status {
        if force == ForceMode::RefuseForeign {
            refuse_foreign_claim(issue, &me)?;
        }
        let target = value.as_str().unwrap_or_default();
        let ended = issue.claim().is_some();
        match target {
            status::CLOSED | status::TOMBSTONE => {
                let op = if target == status::TOMBSTONE {
                    OpName::Delete
                } else {
                    OpName::Close
                };
                let claim = issue
                    .claim()
                    .filter(|c| me.is(&c.owner))
                    .map(|c| c.id.to_string());
                let data = Fields::new()
                    .with_some("claim", claim)
                    .with_some("reason", reason.filter(|r| !r.is_empty()))
                    .into_object();
                tx.emit(op, Some(&uid_str), data, None)?;
            }
            status::OPEN => {
                let data = Fields::new()
                    .with_some("reason", reason.filter(|r| !r.is_empty()))
                    .into_object();
                tx.emit(OpName::Reopen, Some(&uid_str), data, None)?;
            }
            other => {
                let changed = Fields::new().with("status", other).into_object();
                let data = Fields::new().with("fields", changed).into_object();
                tx.emit(OpName::Set, Some(&uid_str), data, None)?;
            }
        }
        return Ok((key, ended));
    }
    let changed = Fields::new()
        .with(field.name(), value.clone())
        .into_object();
    let data = Fields::new().with("fields", changed).into_object();
    tx.emit(OpName::Set, Some(&uid_str), data, None)?;
    Ok((key, false))
}
