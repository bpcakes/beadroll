use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::event::{Field, FieldType, STATUSES, status, status_shaped};
use beadroll_core::id::EventId;
use beadroll_core::json::{self, Fields, Format, Object, Value};
use beadroll_core::op::{IntegerField, OpName};
use beadroll_core::query::Alternative;
use beadroll_core::state::{Issue, State};
use beadroll_core::text::{parse_integer, repr_str, str_of};
use beadroll_store::{Label, view_outline};
use beadroll_sync::{NetworkMode, Tx, writing_spent};

use super::publish::{Published, publish_first};
use super::show::ShownItem;
use super::{
    Context, Failure, IssueRef, Line, Lookup, Outcome, Tone, holds_nothing, need_tracker,
    parse_priority, refuse_foreign_claim, text, texts_in,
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
    let current_disputed: Vec<&Issue> = st
        .issues_by_key()
        .into_iter()
        .filter(|issue| !st.disputed_fields(issue).is_empty())
        .collect();
    let mut rows = Vec::with_capacity(current_disputed.len());
    let mut lines = Vec::new();
    for issue in current_disputed {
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
    if lines.is_empty() {
        lines.push("No conflicts".into());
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

struct ResolveRequest {
    target: IssueRef,
    chosen_field: Option<Field>,
    take_prefix: Option<String>,
    explicit_value: Option<String>,
    explicit_reason: Option<String>,
    force: ForceMode,
}

struct AppliedResolution {
    uid: EventId,
    emitted: EventId,
    field: Field,
    named: Option<(OpName, EventId)>,
}

pub(crate) fn resolve(ctx: &Context<'_>, args: &ResolveArgs) -> Result<Outcome, Failure> {
    if args.take.is_some() && args.value.is_some() {
        return Err(Failure::usage(
            "give either --take EVENT_ID or --value VALUE, not both",
            "",
        ));
    }
    let req = ResolveRequest {
        target: args.lookup.parse(&args.id)?,
        chosen_field: args.field.as_deref().map(parse_field_name).transpose()?,
        take_prefix: args.take.as_deref().map(text).transpose()?,
        explicit_value: args.value.as_deref().map(text).transpose()?,
        explicit_reason: args.reason.as_deref().map(text).transpose()?,
        force: if args.force {
            ForceMode::AllowForeign
        } else {
            ForceMode::RefuseForeign
        },
    };
    let (applied, spent) = writing_spent(ctx.ws, ctx.actor, |tx| apply_resolution(tx, ctx, &req))?;
    let (spent, warning) = match publish_first(ctx.ws, args.network, args.remote.as_deref(), spent)
    {
        Published::Unsent { held, warning } => (Some(held), warning),
        Published::Exchanged { warning } => (None, warning),
    };
    let st = texts_in(ctx.ws, view_outline(ctx.ws)?, [applied.uid])?;
    let resolved_issue = st
        .issue(applied.uid)
        .ok_or_else(|| Failure::new(Code::IssueNotFound, format!("{} not found", applied.uid)))?;
    let hydrated = resolved_issue.hydrated()?;
    let superseded = applied.named.and_then(|(op, claim_id)| {
        let ended_by_us = hydrated
            .claim_history()
            .iter()
            .any(|ended| ended.ending == applied.emitted);
        if ended_by_us {
            return None;
        }
        let claim_text = claim_id.to_string();
        hydrated
            .stale()
            .iter()
            .any(|stale| stale.op == op.as_str() && stale.claim.as_deref() == Some(&claim_text))
            .then(|| {
                format!(
                    "another owner took over before this {} reached the remote; it is ignored",
                    op.as_str()
                )
            })
    });
    let shown_key = resolved_issue.key().to_owned();
    let still_conflicted = superseded.is_none() && st.disputed(resolved_issue, applied.field);
    let shown = ShownItem::from_hydrated(st.detail(hydrated), hydrated);
    let mut lines = Vec::new();
    if let Some(reason) = &superseded {
        lines.push(Line::toned(
            Tone::Warning,
            format!("! {shown_key}: {reason} (see `bead show`, under stale)"),
        ));
    } else if still_conflicted {
        lines.push(Line::toned(
            Tone::Warning,
            format!(
                "! {shown_key} ({}) still has a concurrent conflict after sync; run `bead conflicts`",
                applied.field.name()
            ),
        ));
    } else {
        let observed = hydrated.get(applied.field).unwrap_or(&Value::Null);
        let shown_val = json::write(observed, Format::COMPACT).unwrap_or_else(|_| str_of(observed));
        lines.push(Line::from(format!(
            "✓ Resolved {shown_key} ({} = {shown_val})",
            applied.field.name()
        )));
    }
    if let Some(warning) = &warning {
        lines.push(Line::toned(Tone::Warning, warning.clone()));
    }
    let value = shown
        .into_fields()
        .with_some("superseded", superseded)
        .with_some(
            "still_conflicted",
            still_conflicted.then_some(Value::Bool(true)),
        )
        .with_some("publish_warning", warning.as_deref())
        .into_value();
    let outcome = Outcome::new(value, lines);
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

fn pick_disputed_field(
    key: &str,
    disputed: &[Field],
    wanted: Option<Field>,
) -> Result<Field, Failure> {
    if disputed.is_empty() {
        return Err(Failure::new(
            Code::Validation,
            format!("{key} has no conflicts to settle"),
        ));
    }
    if let Some(field) = wanted {
        return disputed.contains(&field).then_some(field).ok_or_else(|| {
            Failure::new(
                Code::Validation,
                format!("{key} has no conflict on field {}", field.name()),
            )
        });
    }
    match disputed {
        [only] => Ok(*only),
        many => {
            let names: Vec<&str> = many.iter().map(|f| f.name()).collect();
            Err(Failure::new(
                Code::Validation,
                format!("{key} has conflicts on {}; pass --field", names.join(", ")),
            ))
        }
    }
}

fn load_alternatives(st: &State, issue: &Issue, field: Field) -> Result<Vec<Alternative>, Failure> {
    if field == Field::Status {
        return Ok(st.status_conflicts(issue));
    }
    Ok(st
        .conflicts(issue.hydrated()?)
        .into_iter()
        .find(|(f, _)| *f == field)
        .map_or_else(Vec::new, |(_, alts)| alts))
}

fn choose_resolution(
    st: &State,
    issue: &Issue,
    field: Field,
    req: &ResolveRequest,
) -> Result<(Value, Option<String>), Failure> {
    if let Some(raw) = req.explicit_value.as_deref() {
        return Ok((parse_value(field, raw)?, req.explicit_reason.clone()));
    }
    let alts = load_alternatives(st, issue, field)?;
    let picked = pick_alternative(&alts, req.take_prefix.as_deref())?;
    let reason = match req.explicit_reason.clone() {
        Some(reason) => Some(reason),
        None if field == Field::Status => st.status_event_reason(issue.hydrated()?, picked.event),
        None => picked.close_reason.as_ref().map(str_of),
    };
    if field == Field::Status {
        validate_adopted_status(picked.value.as_str().unwrap_or_default())?;
    }
    let value = match field.kind() {
        FieldType::Int => IntegerField::read(&picked.value)
            .map_or_else(|| picked.value.clone(), |int| Value::Int(int.number())),
        FieldType::Str => picked.value.clone(),
    };
    Ok((value, reason))
}

fn pick_alternative<'a>(
    alts: &'a [Alternative],
    take: Option<&str>,
) -> Result<&'a Alternative, Failure> {
    if let Some(prefix) = take {
        let lower = prefix.to_ascii_lowercase();
        let mut matched: Vec<&Alternative> = alts
            .iter()
            .filter(|alt| alt.event.to_string().starts_with(&lower))
            .collect();
        if matched.is_empty() {
            matched = alts
                .iter()
                .filter(|alt| alt.event.to_string().ends_with(&lower))
                .collect();
        }
        return match matched.as_slice() {
            [only] => Ok(*only),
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
    alts.last()
        .ok_or_else(|| Failure::new(Code::Validation, "no conflicting values"))
}

fn validate_authored_status(raw: &str) -> Result<(), Failure> {
    if !STATUSES.contains(&raw) || raw == status::IN_PROGRESS {
        return Err(Failure::new(
            Code::Validation,
            format!(
                "cannot settle status to {}: choose open, blocked, deferred, closed or tombstone",
                repr_str(raw)
            ),
        ));
    }
    Ok(())
}

fn validate_adopted_status(raw: &str) -> Result<(), Failure> {
    if raw == status::IN_PROGRESS || !status_shaped(raw) {
        return Err(Failure::new(
            Code::Validation,
            format!(
                "cannot settle status to {}: choose open, blocked, deferred, closed or tombstone",
                repr_str(raw)
            ),
        ));
    }
    Ok(())
}

fn parse_value(field: Field, raw: &str) -> Result<Value, Failure> {
    if field == Field::Title && holds_nothing(raw) {
        return Err(Failure::new(Code::Validation, "a title cannot be empty"));
    }
    if field == Field::IssueType && holds_nothing(raw) {
        return Err(Failure::new(
            Code::Validation,
            "an issue type cannot be empty",
        ));
    }
    if field == Field::Priority {
        return Ok(Value::from(parse_priority(raw)?));
    }
    if field == Field::Status {
        validate_authored_status(raw)?;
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
    req: &ResolveRequest,
) -> Result<AppliedResolution, Failure> {
    let me: Label = ctx.actor.label(tx.replica());
    let uid = {
        let st = tx.state()?;
        need_tracker(st)?;
        req.target.resolve(st)?.uid()
    };
    if req.explicit_value.is_none() {
        tx.hydrate([uid])?;
    }
    let (st, mut tx) = tx.lend()?;
    let issue = st
        .issue(uid)
        .ok_or_else(|| Failure::new(Code::IssueNotFound, format!("{uid} not found")))?;
    let key = issue.key().to_owned();
    let disputed = st.disputed_fields(issue);
    let field = pick_disputed_field(&key, &disputed, req.chosen_field)?;
    let (value, reason) = choose_resolution(st, issue, field, req)?;
    let uid_str = uid.to_string();
    if field == Field::Status {
        if req.force == ForceMode::RefuseForeign {
            refuse_foreign_claim(issue, &me)?;
        }
        let target = value.as_str().unwrap_or_default();
        let mut named = None;
        let emitted = match target {
            status::CLOSED | status::TOMBSTONE => {
                let op = if target == status::TOMBSTONE {
                    OpName::Delete
                } else {
                    OpName::Close
                };
                let claim_id = issue.claim().filter(|c| me.is(&c.owner)).map(|c| c.id);
                if let Some(id) = claim_id {
                    named = Some((op, id));
                }
                let data = Fields::new()
                    .with_some("claim", claim_id.map(|id| id.to_string()))
                    .with_some("reason", reason.as_deref().filter(|r| !r.is_empty()))
                    .into_object();
                tx.emit(op, Some(&uid_str), data, None)?
            }
            status::OPEN => {
                let data = Fields::new()
                    .with_some("reason", reason.as_deref().filter(|r| !r.is_empty()))
                    .into_object();
                tx.emit(OpName::Reopen, Some(&uid_str), data, None)?
            }
            other => {
                let changed = Fields::new().with("status", other).into_object();
                let data = Fields::new().with("fields", changed).into_object();
                tx.emit(OpName::Set, Some(&uid_str), data, None)?
            }
        };
        return Ok(AppliedResolution {
            uid,
            emitted,
            field,
            named,
        });
    }
    let changed = Fields::new().with(field.name(), value).into_object();
    let data = Fields::new().with("fields", changed).into_object();
    let emitted = tx.emit(OpName::Set, Some(&uid_str), data, None)?;
    Ok(AppliedResolution {
        uid,
        emitted,
        field,
        named: None,
    })
}

#[cfg(test)]
mod tests {
    use beadroll_core::id::EventId;
    use beadroll_core::json::Value;
    use beadroll_core::query::Alternative;

    use super::pick_alternative;

    fn alt(id: &str, value: &str) -> Alternative {
        Alternative {
            value: Value::from(value),
            close_reason: None,
            by: "alice".to_owned(),
            at: "2026-01-01T00:00:00Z".to_owned(),
            event: EventId::parse(id).expect("valid test event id"),
        }
    }

    #[test]
    fn unique_prefix_wins_over_suffix_match_on_another_alternative() {
        let first = alt("0190abcd-0000-7000-8000-000000000001", "first");
        let second = alt("01909999-0000-7000-8000-00000190abcd", "second");
        let alts = [first.clone(), second.clone()];

        let by_prefix = pick_alternative(&alts, Some("0190abcd")).map(|a| a.event);
        assert_eq!(by_prefix.ok(), Some(first.event));

        let by_suffix = pick_alternative(&alts, Some("00000190abcd")).map(|a| a.event);
        assert_eq!(by_suffix.ok(), Some(second.event));
    }
}
