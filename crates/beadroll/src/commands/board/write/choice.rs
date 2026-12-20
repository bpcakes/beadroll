use beadroll_core::board::{BoardProjection, QuestionOption, choice::Question};
use beadroll_core::code::Code;
use beadroll_core::json::Fields;
use beadroll_store::BoardBinding;
use beadroll_sync::{BoardWriteMode, ReplyAwaitMode};

use super::guard::{self, Request};
use super::{
    BoardCommandOutput, BoardContext, ReplyPlanInput, execute_board_write, finish_reply,
    plan_reply_in_tx, resolve_message_in_tx, select_board,
};
use crate::cli::{visible, visible_multiline};
use crate::commands::Failure;
use crate::commands::board::{ChoiceArgs, PullFallbackNotice, PullMode, read::read_for_caller};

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
) -> Result<(String, String), Failure> {
    let board = select_board(ctx, args.board.as_deref())?;
    let (snap, identity) = read_for_caller(
        ctx,
        &board,
        PullMode::Online,
        args.as_handle.as_deref(),
        PullFallbackNotice::Detailed,
    )?;
    if snap.freshness.is_stale() {
        return Err(Failure::new(
            Code::SyncConflict,
            "could not refresh the board to review this choice",
        ));
    }
    let projection = &snap.projection;
    let request = guard::request(
        &board,
        projection,
        &snap.binding,
        &identity,
        &args.thread_id,
        None,
    )?
    .ok_or_else(|| Failure::new(Code::Validation, "no open request for this handle"))?;
    let (question, option) = selection(args, projection, &snap.binding, &request)?;
    let thread = request.thread;
    let mut prompt = format!(
        "Board {}  #{}  thread {}\n",
        board.alias, thread.channel, thread.uid
    );
    for &uid in &thread.message_order {
        if let Some(msg) = projection.message(uid)
            && let Some(text) = msg.visible_body()
        {
            prompt.push_str(&format!("  {}  {}\n", msg.actor.name, uid));
            for line in visible_multiline(text).split('\n') {
                prompt.push_str("    ");
                prompt.push_str(line);
                prompt.push('\n');
            }
        }
    }
    prompt.push_str(&format!(
        "Answer {} as {} on {} with [{}] {}? Type yes to send. ",
        question.uid,
        identity.actor.name,
        board.alias,
        option.key,
        visible(&option.label)
    ));
    Ok((request.token, prompt))
}

pub(crate) fn choose(
    ctx: &BoardContext,
    args: &ChoiceArgs,
    expected: &str,
) -> Result<BoardCommandOutput, Failure> {
    let mut choice = None;
    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        BoardWriteMode::RequirePull,
        |projection, binding, identity, selected| {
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
            choice = Some(
                Fields::new()
                    .with("question_uid", question.uid)
                    .with("key", option.key)
                    .with("label", option.label),
            );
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
    finish_reply(executed, |fields| fields.with_some("choice", choice))
}
