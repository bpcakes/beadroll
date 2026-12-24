use beadroll_core::board::{BoardProjection, QuestionOption, choice::Question};
use beadroll_core::code::Code;
use beadroll_store::BoardBinding;
use beadroll_sync::{BoardWriteMode, ReplyAwaitMode};

use super::guard::{self, Request};
use super::{
    BoardCommandOutput, BoardContext, ReplyPlanInput, execute_board_write, finish_reply,
    plan_reply_in_tx, refuse_unread, resolve_message_in_tx, select_board,
};
use crate::cli::visible;
use crate::commands::board::{
    ChoiceArgs, UnreadGuard, details::choice_fields, display_message_id,
    read::render_single_thread, requests::read_for_review,
};
use crate::commands::{Failure, Line, Tone};

fn selection(
    args: &ChoiceArgs,
    projection: &BoardProjection,
    binding: &BoardBinding,
    request: &Request<'_>,
) -> Result<(Question, QuestionOption), Failure> {
    let question = projection.question_for(request.thread, &request.tag).ok_or_else(|| {
        Failure::new(Code::Validation, "--choose requires one visible question with options and a direct request for you")
            .with_hint("Use one thread per question. Review pending requests with bead board read --as HANDLE.")
    })?;
    if let Some(target) = &args.reply_to
        && resolve_message_in_tx(projection, &binding.prefix, target)? != question.uid
    {
        return Err(Failure::new(
            Code::Validation,
            "--to must name the question behind your pending request",
        ));
    }
    let option = question
        .details
        .options
        .iter()
        .find(|opt| opt.key == args.key)
        .ok_or_else(|| {
            Failure::new(
                Code::Validation,
                format!("unknown option key {:?}", args.key),
            )
            .with_hint("Use the option key shown by bead board read, not the display number.")
        })?
        .clone();
    Ok((question, option))
}

pub(crate) fn review_choice(
    ctx: &BoardContext,
    args: &ChoiceArgs,
) -> Result<(String, Vec<Line>, String), Failure> {
    let board = select_board(ctx, args.board.as_deref())?;
    let (snap, viewer) = read_for_review(ctx, &board, args.as_handle.as_deref())?;
    let projection = &snap.projection;
    if args.unread == UnreadGuard::Refuse {
        refuse_unread(
            ctx,
            &board,
            projection,
            &snap.binding,
            &viewer.identity,
            args.as_handle.as_deref(),
            &args.thread_id,
        )?;
    }
    let request = guard::request(
        &board,
        projection,
        &snap.binding,
        &viewer.identity,
        &args.thread_id,
        None,
    )?
    .ok_or_else(|| Failure::new(Code::Validation, "no open request for this handle"))?;
    let (question, option) = selection(args, projection, &snap.binding, &request)?;
    let uid = request.thread.uid;
    let mut lines = vec![Line::from(format!("Board {}  thread {uid}", board.alias))];
    for warning in &snap.warnings {
        lines.push(Line::toned(Tone::Warning, &warning.message));
    }
    lines.extend(render_single_thread(&board.alias, &snap, uid, None, Some(&viewer), None)?.lines);
    let requester = request.tag.by.as_str();
    let source = display_message_id(projection, &snap.binding.prefix, question.uid);
    lines.push(Line::from(format!(
        "Request event {}  Question {source}",
        request.tag.event_id
    )));
    let effect = if requester == viewer.handle() {
        "This answers your own request.".to_owned()
    } else {
        format!(
            "This answers {requester}. The thread returns to them when they have no other requests pending here."
        )
    };
    lines.push(Line::from(effect));
    let prompt = format!(
        "Reply to {} as {} on {} with [{}] {}? Type yes to send. ",
        question.uid,
        viewer.handle(),
        board.alias,
        option.key,
        visible(&option.label)
    );
    Ok((request.token, lines, prompt))
}

pub(crate) fn choose(
    ctx: &BoardContext,
    args: &ChoiceArgs,
    expected: &str,
) -> Result<BoardCommandOutput, Failure> {
    use beadroll_core::board::choice::ChoiceReport;
    let mut executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        BoardWriteMode::RequirePull,
        |projection, binding, identity, selected| {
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
            let request = guard::request(
                selected,
                projection,
                binding,
                identity,
                &args.thread_id,
                Some(expected),
            )?
            .ok_or_else(guard::changed)?;
            let (question, option) = selection(args, projection, binding, &request)?;
            let body = question.answer(&option);
            plan_reply_in_tx(
                projection,
                &binding.prefix,
                ReplyPlanInput {
                    thread_raw: &args.thread_id,
                    reply_to_raw: Some(&question.uid.to_string()),
                    actor_name: &identity.actor.name,
                    body: &body,
                    await_mode: ReplyAwaitMode::Default,
                    extra_ask: &[],
                },
            )
        },
    )?;
    let outcome = &mut executed.outcome;
    let (choice, status) = match &outcome.synced_choice {
        Some(ChoiceReport::Matched { question, option }) => (
            Some(choice_fields(*question, option)),
            (outcome.publication == beadroll_sync::BoardPublication::Confirmed)
                .then_some("matches_question"),
        ),
        Some(ChoiceReport::Conflict { question, option }) => {
            (Some(choice_fields(*question, option)), Some("conflict"))
        }
        other => {
            let (status, reason) = match other {
                Some(ChoiceReport::Mismatch) => {
                    (Some("mismatch"), "the synced question no longer matches")
                }
                Some(ChoiceReport::Unavailable) => {
                    (Some("unavailable"), "the synced question is unavailable")
                }
                _ => (None, "the choice could not be verified"),
            };
            outcome.value.answered = None;
            outcome.warnings.push(beadroll_sync::BoardWriteWarning {
                kind: beadroll_sync::BoardWriteWarningKind::Detail,
                code: Code::ExpectationMismatch,
                message: format!(
                    "the reply was saved but {reason}. Review the thread before acting"
                ),
            });
            (None, status)
        }
    };
    finish_reply(executed, |fields| {
        fields
            .with_some("choice", choice)
            .with_some("choice_status", status)
    })
}
