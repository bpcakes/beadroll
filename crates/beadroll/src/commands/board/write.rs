mod awaiting;

use std::collections::BTreeSet;

use beadroll_core::board::{
    BOARD_MAX_REQUESTED_HANDLES, BoardOp, BoardProjection, IdLookupError, is_valid_board_channel,
    is_valid_board_handle, short_id_digest,
};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_git::{Deadline, redact_urls_in_text};
use beadroll_store::{BoardBinding, BoardIdentityMode, BoardStore, load_board_projection_readonly};
use beadroll_sync::{
    BoardEmitOutcome, BoardPublication, BoardTxPlan, BoardWriteMode, BoardWriteOutcome,
    BoardWriteWarning, emit_board_event, mutate_board, plan_reply_await_delta,
};

pub(crate) use awaiting::{ask, escalate};

use super::read::ambiguous_id_failure;
use super::{
    BoardCommandOutput, BoardContext, PostArgs, ReplyArgs, derive_identity, publication_name,
    select_board,
};
use crate::commands::{Failure, Line, Reply, Tone};

pub(super) fn validate_ask_handles(
    raw: &[String],
    flag_label: &str,
) -> Result<Vec<String>, Failure> {
    let mut unique = BTreeSet::new();
    for handle in raw {
        if handle == "all" {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "{flag_label} cannot use reserved handle \"all\" (use @all in the message body for broadcast mentions)"
                ),
            ));
        }
        if !is_valid_board_handle(handle) {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "invalid board handle {handle:?} for {flag_label}; use lowercase [a-z0-9._-] (max 64 bytes, not \"all\")"
                ),
            ));
        }
        unique.insert(handle.clone());
    }
    if unique.len() > BOARD_MAX_REQUESTED_HANDLES {
        return Err(Failure::new(
            Code::Validation,
            format!(
                "requested {} handles, maximum is {BOARD_MAX_REQUESTED_HANDLES}",
                unique.len()
            ),
        ));
    }
    Ok(unique.into_iter().collect())
}

pub(super) fn resolve_thread_in_tx(
    projection: &BoardProjection,
    prefix: &str,
    raw: &str,
) -> Result<EventId, Failure> {
    match projection.resolve_thread_id(prefix, raw) {
        Ok(uid) => Ok(uid),
        Err(IdLookupError::NotFound) => Err(Failure::new(
            Code::ThreadNotFound,
            format!("thread not found: {raw}"),
        )),
        Err(IdLookupError::Ambiguous(uids)) => {
            Err(ambiguous_id_failure(projection, prefix, raw, &uids))
        }
    }
}

pub(super) fn resolve_message_in_tx(
    projection: &BoardProjection,
    prefix: &str,
    raw: &str,
) -> Result<EventId, Failure> {
    match projection.resolve_message_id(prefix, raw) {
        Ok(uid) => Ok(uid),
        Err(IdLookupError::NotFound) => Err(Failure::new(
            Code::MessageNotFound,
            format!("message not found: {raw}"),
        )),
        Err(IdLookupError::Ambiguous(uids)) => {
            let candidates: Vec<Value> = uids
                .iter()
                .map(|&uid| {
                    let id = projection
                        .message_short_id(prefix, uid)
                        .unwrap_or_else(|| uid.to_string());
                    Fields::new()
                        .with("id", id)
                        .with("uid", uid.to_string())
                        .into_value()
                })
                .collect();
            Err(Failure::new(
                Code::AmbiguousId,
                format!("ambiguous message id {raw:?}; pass a longer prefix or full UUID"),
            )
            .with_details(
                Fields::new()
                    .with("input", raw)
                    .with("candidates", candidates)
                    .into_value(),
            ))
        }
    }
}

pub(super) fn ensure_unretracted_root(
    projection: &BoardProjection,
    prefix: &str,
    thread_uid: EventId,
) -> Result<(), Failure> {
    if projection.root_retracted(thread_uid) {
        let short_id = projection
            .thread_short_id(prefix, thread_uid)
            .unwrap_or_else(|| thread_uid.to_string());
        return Err(Failure::new(
            Code::Validation,
            format!(
                "thread {short_id} has a retracted root message; run `bead board retract {short_id} --undo` first"
            ),
        ));
    }
    Ok(())
}

pub(super) fn run_board_emit<T>(
    store: &BoardStore,
    actor: &beadroll_core::board::ActorMeta,
    mode: BoardWriteMode,
    build: impl FnOnce(&BoardProjection, &BoardBinding) -> Result<(BoardOp, T), Failure>,
) -> Result<BoardEmitOutcome<T>, Failure> {
    let mut cli_error: Option<Failure> = None;
    let res = emit_board_event(
        store,
        actor,
        mode,
        Deadline::Never,
        |proj, binding| match build(proj, binding) {
            Ok(pair) => Ok(pair),
            Err(fail) => {
                cli_error = Some(fail);
                Err(beadroll_sync::Error::Validation(String::new()))
            }
        },
    );
    match res {
        Ok(outcome) => Ok(outcome),
        Err(err) => Err(cli_error.unwrap_or_else(|| Failure::from(err))),
    }
}

pub(super) fn run_board_mutate<T>(
    store: &BoardStore,
    actor: &beadroll_core::board::ActorMeta,
    mode: BoardWriteMode,
    build: impl FnOnce(&BoardProjection, &BoardBinding) -> Result<BoardTxPlan<T>, Failure>,
) -> Result<BoardWriteOutcome<T>, Failure> {
    let mut cli_error: Option<Failure> = None;
    let res = mutate_board(
        store,
        actor,
        mode,
        Deadline::Never,
        |proj, binding| match build(proj, binding) {
            Ok(plan) => Ok(plan),
            Err(fail) => {
                cli_error = Some(fail);
                Err(beadroll_sync::Error::Validation(String::new()))
            }
        },
    );
    match res {
        Ok(outcome) => Ok(outcome),
        Err(err) => Err(cli_error.unwrap_or_else(|| Failure::from(err))),
    }
}

pub(super) fn write_warnings(
    alias: &str,
    publication: BoardPublication,
    raw_warnings: Vec<BoardWriteWarning>,
) -> Vec<Failure> {
    let sync_cmd = format!("bead board sync --board {alias}");
    let mut out: Vec<Failure> = raw_warnings
        .into_iter()
        .map(|w| {
            let redacted = redact_urls_in_text(&w.message);
            let qualified = redacted.replace("run `bead board sync`", &format!("run `{sync_cmd}`"));
            Failure::new(w.code, qualified)
        })
        .collect();
    if publication != BoardPublication::Confirmed
        && !out.iter().any(|w| w.message.contains(&sync_cmd))
    {
        let code = match publication {
            BoardPublication::Unknown => Code::SyncConflict,
            BoardPublication::Unconfirmed | BoardPublication::Confirmed => Code::Unresolved,
        };
        out.push(Failure::new(
            code,
            format!(
                "saved locally (publication: {}); run `{sync_cmd}`",
                publication_name(publication)
            ),
        ));
    }
    out
}

fn short_thread_id_after_write(store: &BoardStore, prefix: &str, uid: EventId) -> String {
    load_board_projection_readonly(store)
        .ok()
        .and_then(|proj| proj.thread_short_id(prefix, uid))
        .unwrap_or_else(|| format!("{prefix}-{}", &short_id_digest(uid)[..7]))
}

fn short_reply_id_after_write(store: &BoardStore, uid: EventId) -> String {
    load_board_projection_readonly(store)
        .ok()
        .and_then(|proj| proj.reply_short_id(uid))
        .unwrap_or_else(|| format!("m-{}", &short_id_digest(uid)[..8]))
}

pub(crate) fn post(ctx: &BoardContext, args: PostArgs) -> Result<BoardCommandOutput, Failure> {
    if !is_valid_board_channel(&args.channel) {
        return Err(Failure::new(
            Code::InvalidChannel,
            format!(
                "invalid board channel {:?}; use lowercase [a-z0-9._-] segments separated by / (no leading #)",
                args.channel
            ),
        ));
    }
    let awaiting = validate_ask_handles(&args.ask, "--ask")?;
    let selected = select_board(ctx, args.board.as_deref())?;
    let replica = selected.store.read_verified_binding()?.replica;
    let identity = derive_identity(
        ctx,
        &selected,
        replica,
        args.as_handle.as_deref(),
        BoardIdentityMode::Write,
    )?;

    let channel = args.channel;
    let kind = args.kind;
    let body = args.body;
    let op_awaiting = awaiting.clone();
    let outcome = run_board_emit(
        &selected.store,
        &identity.actor,
        args.write_mode,
        move |_, _| {
            Ok((
                BoardOp::ThreadOpen {
                    channel: channel.clone(),
                    body,
                    kind: kind.clone(),
                    awaiting: op_awaiting,
                },
                (channel, kind),
            ))
        },
    )?;

    let (channel, kind) = outcome.value;
    let short_id =
        short_thread_id_after_write(&selected.store, &outcome.binding.prefix, outcome.event_id);
    let warnings = write_warnings(&selected.alias, outcome.publication, outcome.warnings);

    let mut fields = Fields::new()
        .with("id", short_id.as_str())
        .with("uid", outcome.event_id.to_string())
        .with("board", selected.alias.as_str())
        .with("channel", channel.as_str())
        .with("kind", kind.as_str())
        .with("awaiting", awaiting)
        .with("author", identity.actor.name.as_str())
        .with("publication", publication_name(outcome.publication));
    if !outcome.checkpoints.is_empty() {
        let cps: Vec<String> = outcome
            .checkpoints
            .iter()
            .map(ToString::to_string)
            .collect();
        fields = fields.with("checkpoints", cps);
    }
    let lines = vec![Line::toned(Tone::Id, short_id)];
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields.into_value(), lines).first_line_alone(),
        warnings,
    ))
}

struct PlannedReply {
    thread_uid: EventId,
    thread_short_id: String,
    reply_to: Option<(EventId, String)>,
    answered: Option<&'static [&'static str]>,
    added: Vec<String>,
    cleared: bool,
}

struct ReplyPlanInput<'a> {
    thread_raw: &'a str,
    reply_to_raw: Option<&'a str>,
    body: String,
    actor_name: &'a str,
    await_mode: beadroll_sync::ReplyAwaitMode,
    extra_ask: &'a [String],
}

fn plan_reply_in_tx(
    proj: &BoardProjection,
    prefix: &str,
    input: ReplyPlanInput<'_>,
) -> Result<(BoardOp, PlannedReply), Failure> {
    let thread_uid = resolve_thread_in_tx(proj, prefix, input.thread_raw)?;
    ensure_unretracted_root(proj, prefix, thread_uid)?;
    let thread_short_id = proj
        .thread_short_id(prefix, thread_uid)
        .unwrap_or_else(|| thread_uid.to_string());
    let reply_to = match input.reply_to_raw {
        Some(raw) => {
            let msg_uid = resolve_message_in_tx(proj, prefix, raw)?;
            let Some(msg) = proj.message(msg_uid) else {
                return Err(Failure::new(
                    Code::MessageNotFound,
                    format!("message not found: {raw}"),
                ));
            };
            if msg.thread_uid != thread_uid {
                return Err(Failure::new(
                    Code::Validation,
                    format!("message {raw} does not belong to thread {thread_short_id}"),
                ));
            }
            let msg_short = proj
                .message_short_id(prefix, msg_uid)
                .unwrap_or_else(|| msg_uid.to_string());
            Some((msg_uid, msg_short))
        }
        None => None,
    };
    let delta = plan_reply_await_delta(
        proj,
        thread_uid,
        input.actor_name,
        input.await_mode,
        input.extra_ask,
    )
    .map_err(Failure::from)?;
    let planned = PlannedReply {
        thread_uid,
        thread_short_id,
        reply_to: reply_to.clone(),
        answered: delta.await_answer.map(|k| k.as_wire_slice()),
        added: delta.await_add.clone(),
        cleared: delta.await_clear.is_clear(),
    };
    Ok((
        BoardOp::MessageAdd {
            thread_uid,
            body: input.body,
            reply_to: reply_to.map(|(uid, _)| uid),
            await_delta: delta,
        },
        planned,
    ))
}

pub(crate) fn reply(ctx: &BoardContext, args: ReplyArgs) -> Result<BoardCommandOutput, Failure> {
    let extra_ask = validate_ask_handles(&args.ask, "--ask")?;
    let selected = select_board(ctx, args.board.as_deref())?;
    let replica = selected.store.read_verified_binding()?.replica;
    let identity = derive_identity(
        ctx,
        &selected,
        replica,
        args.as_handle.as_deref(),
        BoardIdentityMode::Write,
    )?;

    let thread_raw = args.thread_id;
    let reply_to_raw = args.reply_to;
    let body = args.body;
    let await_mode = args.await_mode;
    let actor_name = identity.actor.name.clone();

    let outcome = run_board_emit(
        &selected.store,
        &identity.actor,
        args.write_mode,
        move |proj, binding| {
            plan_reply_in_tx(
                proj,
                binding.prefix.as_str(),
                ReplyPlanInput {
                    thread_raw: &thread_raw,
                    reply_to_raw: reply_to_raw.as_deref(),
                    body,
                    actor_name: &actor_name,
                    await_mode,
                    extra_ask: &extra_ask,
                },
            )
        },
    )?;

    let planned = outcome.value;
    let short_id = short_reply_id_after_write(&selected.store, outcome.event_id);
    let warnings = write_warnings(&selected.alias, outcome.publication, outcome.warnings);

    let answered_vals: Vec<Value> = planned
        .answered
        .unwrap_or(&[])
        .iter()
        .copied()
        .map(Value::from)
        .collect();
    let mut fields = Fields::new()
        .with("id", short_id.as_str())
        .with("uid", outcome.event_id.to_string())
        .with("thread_id", planned.thread_short_id.as_str())
        .with("thread_uid", planned.thread_uid.to_string())
        .with("board", selected.alias.as_str())
        .with("author", identity.actor.name.as_str())
        .with("await_answered", answered_vals)
        .with("await_added", planned.added)
        .with("await_cleared", planned.cleared)
        .with("publication", publication_name(outcome.publication));
    if let Some((rt_uid, rt_id)) = planned.reply_to {
        fields = fields
            .with("reply_to", rt_id)
            .with("reply_to_uid", rt_uid.to_string());
    }
    let lines = vec![Line::toned(Tone::Id, short_id)];
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields.into_value(), lines).first_line_alone(),
        warnings,
    ))
}
