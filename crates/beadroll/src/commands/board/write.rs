mod awaiting;

use std::collections::BTreeSet;
use std::ffi::OsStr;

use beadroll_core::board::{
    BOARD_MAX_REQUESTED_HANDLES, BoardOp, BoardProjection, IdLookupError, is_valid_board_channel,
    is_valid_board_handle,
};
use beadroll_core::code::Code;
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json::{Fields, Value};
use beadroll_git::{Deadline, redact_urls_in_text};
use beadroll_store::{BoardBinding, BoardIdentity, BoardIdentityMode};
use beadroll_sync::{
    BoardPublication, BoardTxPlan, BoardWriteMode, BoardWriteOutcome, mutate_board,
    plan_reply_await_delta,
};

pub(crate) use awaiting::{ask, escalate};

use super::read::ambiguous_id_failure;
use super::{
    BoardCommandOutput, BoardContext, PostArgs, ReplyArgs, SelectedBoard, derive_identity,
    publication_name, select_board,
};
use crate::commands::{Failure, Line, Reply, Tone};

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteChange {
    Emitted,
    NoOp,
}

pub(super) struct ExecutedBoardWrite<T> {
    pub(super) selected: SelectedBoard,
    pub(super) identity: BoardIdentity,
    pub(super) outcome: BoardWriteOutcome<T>,
}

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

/// Resolve board selection and write identity, then execute a board transaction. If a concurrent
/// `rekey` changed the store replica between identity derivation and `ws.lock`, abort before
/// appending, re-derive the write identity outside the lock, and retry once.
pub(super) fn execute_board_write<T>(
    ctx: &BoardContext,
    board_flag: Option<&str>,
    as_handle: Option<&OsStr>,
    mode: BoardWriteMode,
    mut build: impl FnMut(
        &BoardProjection,
        &BoardBinding,
        &BoardIdentity,
    ) -> Result<BoardTxPlan<T>, Failure>,
) -> Result<ExecutedBoardWrite<T>, Failure> {
    let selected = select_board(ctx, board_flag)?;
    let mut derived_replica = selected.store.read_verified_binding()?.replica;
    let mut identity = derive_identity(
        ctx,
        &selected,
        derived_replica,
        as_handle,
        BoardIdentityMode::Write,
    )?;

    for attempt in 0..2 {
        let mut cli_error: Option<Failure> = None;
        let mut stale_replica: Option<ReplicaId> = None;
        let res = mutate_board(
            &selected.store,
            &identity.actor,
            mode,
            Deadline::Never,
            |proj, binding| {
                if binding.replica != derived_replica {
                    stale_replica = Some(binding.replica);
                    return Err(beadroll_sync::Error::Validation(String::new()));
                }
                match build(proj, binding, &identity) {
                    Ok(plan) => Ok(plan),
                    Err(fail) => {
                        cli_error = Some(fail);
                        Err(beadroll_sync::Error::Validation(String::new()))
                    }
                }
            },
        );
        match res {
            Ok(outcome) => {
                return Ok(ExecutedBoardWrite {
                    selected,
                    identity,
                    outcome,
                });
            }
            Err(err) => {
                if let Some(new_replica) = stale_replica {
                    if attempt == 0 {
                        derived_replica = new_replica;
                        identity = derive_identity(
                            ctx,
                            &selected,
                            derived_replica,
                            as_handle,
                            BoardIdentityMode::Write,
                        )?;
                        continue;
                    }
                    break;
                }
                return Err(cli_error.unwrap_or_else(|| Failure::from(err)));
            }
        }
    }

    Err(Failure::new(
        Code::SyncConflict,
        "board replica changed concurrently while preparing write; retry the command",
    ))
}

pub(super) fn write_warnings<T>(alias: &str, outcome: &BoardWriteOutcome<T>) -> Vec<Failure> {
    let sync_cmd = format!("bead board sync --board {alias}");
    let change = if outcome.event_id.is_some() {
        WriteChange::Emitted
    } else {
        WriteChange::NoOp
    };

    let mut messages: Vec<String> = Vec::new();
    for raw in &outcome.warnings {
        let redacted = redact_urls_in_text(&raw.message);
        let qualified = redacted.replace("run `bead board sync`", &format!("run `{sync_cmd}`"));
        if !messages.contains(&qualified) {
            messages.push(qualified);
        }
    }
    if outcome.publication != BoardPublication::Confirmed
        && !messages.iter().any(|msg| msg.contains(&sync_cmd))
    {
        let pub_name = publication_name(outcome.publication);
        let notice = match change {
            WriteChange::Emitted => {
                format!("saved locally (publication: {pub_name}); run `{sync_cmd}`")
            }
            WriteChange::NoOp => format!(
                "no change written; board has unpublished local state (publication: {pub_name}); run `{sync_cmd}`"
            ),
        };
        messages.push(notice);
    }
    if messages.is_empty() {
        return Vec::new();
    }

    let code = outcome
        .publish_error
        .as_ref()
        .map(beadroll_sync::Error::code)
        .or_else(|| outcome.warnings.first().map(|w| w.code))
        .unwrap_or(Code::Unresolved);
    vec![Failure::new(code, messages.join("; "))]
}

fn require_emitted_id<T>(outcome: &BoardWriteOutcome<T>) -> Result<EventId, Failure> {
    outcome
        .event_id
        .ok_or_else(|| Failure::new(Code::Validation, "board write produced no event id"))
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
    let channel = args.channel;
    let kind = args.kind;
    let body = args.body;

    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        args.write_mode,
        |_, _, _| {
            Ok(BoardTxPlan::Emit {
                op: BoardOp::ThreadOpen {
                    channel: channel.clone(),
                    body: body.clone(),
                    kind: kind.clone(),
                    awaiting: awaiting.clone(),
                },
                output: (),
            })
        },
    )?;

    let event_id = require_emitted_id(&executed.outcome)?;
    let short_id = executed
        .outcome
        .short_id
        .clone()
        .unwrap_or_else(|| event_id.to_string());
    let warnings = write_warnings(&executed.selected.alias, &executed.outcome);

    let mut fields = Fields::new()
        .with("id", short_id.as_str())
        .with("uid", event_id.to_string())
        .with("board", executed.selected.alias.as_str())
        .with("channel", channel.as_str())
        .with("kind", kind.as_str())
        .with("awaiting", awaiting)
        .with("author", executed.identity.actor.name.as_str())
        .with(
            "publication",
            publication_name(executed.outcome.publication),
        );
    if !executed.outcome.checkpoints.is_empty() {
        let cps: Vec<String> = executed
            .outcome
            .checkpoints
            .iter()
            .map(ToString::to_string)
            .collect();
        fields = fields.with("checkpoints", cps);
    }
    let lines = vec![Line::toned(Tone::Plain, short_id)];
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
    body: &'a str,
    actor_name: &'a str,
    await_mode: beadroll_sync::ReplyAwaitMode,
    extra_ask: &'a [String],
}

fn plan_reply_in_tx(
    proj: &BoardProjection,
    prefix: &str,
    input: ReplyPlanInput<'_>,
) -> Result<BoardTxPlan<PlannedReply>, Failure> {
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
    Ok(BoardTxPlan::Emit {
        op: BoardOp::MessageAdd {
            thread_uid,
            body: input.body.to_owned(),
            reply_to: reply_to.map(|(uid, _)| uid),
            await_delta: delta,
        },
        output: planned,
    })
}

pub(crate) fn reply(ctx: &BoardContext, args: ReplyArgs) -> Result<BoardCommandOutput, Failure> {
    let extra_ask = validate_ask_handles(&args.ask, "--ask")?;
    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        args.write_mode,
        |proj, binding, identity| {
            plan_reply_in_tx(
                proj,
                binding.prefix.as_str(),
                ReplyPlanInput {
                    thread_raw: &args.thread_id,
                    reply_to_raw: args.reply_to.as_deref(),
                    body: &args.body,
                    actor_name: &identity.actor.name,
                    await_mode: args.await_mode,
                    extra_ask: &extra_ask,
                },
            )
        },
    )?;

    let event_id = require_emitted_id(&executed.outcome)?;
    let short_id = executed
        .outcome
        .short_id
        .clone()
        .unwrap_or_else(|| event_id.to_string());
    let warnings = write_warnings(&executed.selected.alias, &executed.outcome);
    let planned = executed.outcome.value;

    let answered_vals: Vec<Value> = planned
        .answered
        .unwrap_or(&[])
        .iter()
        .copied()
        .map(Value::from)
        .collect();
    let mut fields = Fields::new()
        .with("id", short_id.as_str())
        .with("uid", event_id.to_string())
        .with("thread_id", planned.thread_short_id.as_str())
        .with("thread_uid", planned.thread_uid.to_string())
        .with("board", executed.selected.alias.as_str())
        .with("author", executed.identity.actor.name.as_str())
        .with("await_answered", answered_vals)
        .with("await_added", planned.added)
        .with("await_cleared", planned.cleared)
        .with(
            "publication",
            publication_name(executed.outcome.publication),
        );
    if let Some((rt_uid, rt_id)) = planned.reply_to {
        fields = fields
            .with("reply_to", rt_id)
            .with("reply_to_uid", rt_uid.to_string());
    }
    let lines = vec![Line::toned(Tone::Plain, short_id)];
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields.into_value(), lines).first_line_alone(),
        warnings,
    ))
}
