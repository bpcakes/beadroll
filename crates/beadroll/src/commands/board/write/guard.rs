use beadroll_core::board::{
    ActionableTag, BoardProjection, BoardThread, HandoffKind, ThreadStatus,
};
use beadroll_core::code::Code;
use beadroll_store::{BoardBinding, BoardIdentity, BoardRequestScope};

use super::super::{BoardCommandOutput, BoardContext, ReplyArgs, UnreadGuard};
use super::{SelectedBoard, refuse_unread, resolve_thread_in_tx};
use crate::commands::Failure;

pub(crate) struct Request<'a> {
    pub(crate) thread: &'a BoardThread,
    pub(crate) tag: ActionableTag,
    pub(crate) token: String,
}

impl Request<'_> {
    pub(crate) fn requires_choice(&self, projection: &BoardProjection) -> bool {
        self.tag.handoff == HandoffKind::Explicit && projection.has_question_history(self.thread)
    }
}

pub(crate) fn changed() -> Failure {
    Failure::new(Code::ExpectationMismatch, "the reviewed board request no longer matches")
        .with_hint("Review the current thread and obtain a fresh request token from bead board pending --json.")
}

pub(crate) fn ensure_selected(
    selected: &SelectedBoard,
    expected: Option<&str>,
) -> Result<(), Failure> {
    if !BoardRequestScope::still_selected(&selected.store, selected.registry_key)? {
        if expected.is_some() {
            return Err(changed());
        }
        return Err(Failure::new(
            Code::ExpectationMismatch,
            "the board selection changed while checking the request",
        )
        .with_hint("Check the selected board and retry the command."));
    }
    Ok(())
}

pub(crate) fn request<'a>(
    selected: &SelectedBoard,
    projection: &'a BoardProjection,
    binding: &BoardBinding,
    identity: &BoardIdentity,
    thread_id: &str,
    expected: Option<&str>,
) -> Result<Option<Request<'a>>, Failure> {
    ensure_selected(selected, expected)?;
    let uid = resolve_thread_in_tx(projection, &binding.prefix, thread_id)?;
    let thread = projection.thread(uid).ok_or_else(changed)?;
    let handle = identity.caller.handle();
    let mut tags = projection.actionable_for(uid, handle).tags;
    if thread.status() != ThreadStatus::Open || tags.is_empty() {
        return Ok(None);
    }
    if tags.len() != 1 {
        return Err(ambiguous());
    }
    let scope = BoardRequestScope::new(
        &selected.store,
        selected.registry_key,
        &selected.alias,
        binding,
        identity,
    )?;
    let tokens = scope.for_thread(projection, thread, &tags);
    let tag = tags.pop().ok_or_else(changed)?;
    let token = tokens.token(&tag);
    if expected.is_some_and(|candidate| candidate != token) {
        return Err(changed());
    }
    let other = match tag.handoff {
        HandoffKind::Explicit => {
            projection.has_other_explicit_request(thread, handle, tag.event_id)
        }
        HandoffKind::Auto => projection.has_other_auto_request(thread, handle, tag.event_id),
    };
    if other {
        return Err(ambiguous());
    }
    Ok(Some(Request { thread, tag, token }))
}

pub(super) fn ambiguous() -> Failure {
    Failure::new(Code::AmbiguousTarget, "a reply could answer more than one board request")
        .with_hint("Use separate threads for independent requests, or reply with --keep-awaiting to leave all requests pending.")
}

pub(crate) fn reviewed_reply(
    ctx: &BoardContext,
    args: &ReplyArgs,
    expected: &str,
) -> Result<BoardCommandOutput, Failure> {
    use beadroll_sync::{BoardWriteMode, ReplyAwaitMode};
    if args.write_mode == BoardWriteMode::Offline
        || args.await_mode != ReplyAwaitMode::Default
        || !args.ask.is_empty()
    {
        return Err(Failure::new(
            Code::Usage,
            "a reviewed reply cannot use --offline or change other requests",
        ));
    }
    let executed = super::execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        BoardWriteMode::RequirePull,
        |projection, binding, identity, selected| {
            let item = request(
                selected,
                projection,
                binding,
                identity,
                &args.thread_id,
                Some(expected),
            )?
            .ok_or_else(changed)?;
            if args.unread == UnreadGuard::Refuse {
                refuse_unread(
                    ctx,
                    selected,
                    projection,
                    binding,
                    identity,
                    args.as_handle.as_deref(),
                    &args.thread_id,
                )?;
            }
            if item.requires_choice(projection) {
                if projection.question_for(item.thread, &item.tag).is_some() {
                    return Err(Failure::new(
                        Code::Validation,
                        "use --choose KEY to answer a structured question",
                    ));
                }
                return Err(Failure::new(
                    Code::Validation,
                    "this request does not identify a single visible question with options",
                )
                .with_hint(
                    "Review the full thread. Use a separate thread for each question or add context with --keep-awaiting without --expect-request.",
                ));
            }
            if let Some(target) = &args.reply_to
                && Some(super::resolve_message_in_tx(
                    projection,
                    &binding.prefix,
                    target,
                )?) != item.tag.origin_msg
            {
                return Err(Failure::new(
                    Code::Validation,
                    "--to must match the request's source",
                ));
            }
            super::plan_reply_in_tx(
                projection,
                &binding.prefix,
                super::ReplyPlanInput {
                    thread_raw: &args.thread_id,
                    reply_to_raw: item.tag.origin_msg.map(|id| id.to_string()).as_deref(),
                    actor_name: &identity.actor.name,
                    body: &args.body,
                    await_mode: args.await_mode,
                    extra_ask: &[],
                },
            )
        },
    )?;
    super::finish_reply(executed, |fields| {
        super::MessageView::full(&args.body).with_fields(fields)
    })
}
