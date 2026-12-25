use std::ffi::OsStr;
use std::io::{self, IsTerminal as _};

use beadroll_core::code::Code;

use super::args::{opt_text, required_text};
use crate::cli::{
    output,
    paint::{self, Color},
    parse::Namespace,
};
use crate::commands::board::{self, BoardCommandOutput, BoardContext, ChoiceArgs, UnreadGuard};
use crate::commands::{Failure, OutputMode};

pub(super) fn validate_reply_flags(ns: &Namespace) -> Result<(), Failure> {
    let choosing = ns.text("choose").is_some();
    if !choosing && ns.text("expect_request").is_none() {
        if ns.flag("expect_read") && ns.flag("offline") {
            return Err(Failure::new(
                Code::Usage,
                "--expect-read cannot be used with --offline",
            ));
        }
        return Ok(());
    }
    if ["offline", "keep_awaiting", "clear_awaiting"]
        .iter()
        .any(|key| ns.flag(key))
        || !ns.texts("ask").is_empty()
    {
        let flag = if choosing {
            "--choose"
        } else {
            "--expect-request"
        };
        return Err(Failure::new(
            Code::Usage,
            format!(
                "{flag} cannot be used with --offline, --keep-awaiting, --clear-awaiting or --ask"
            ),
        ));
    }
    if choosing
        && (["option", "issue", "issue_ref", "pr"]
            .iter()
            .any(|key| !ns.texts(key).is_empty())
            || ns.text("recommend").is_some())
    {
        return Err(Failure::new(
            Code::Usage,
            "--choose cannot be used with options or links",
        ));
    }
    Ok(())
}

pub(super) fn choose(
    ns: &Namespace,
    ctx: &BoardContext,
    output: OutputMode,
) -> Result<BoardCommandOutput, Failure> {
    let args = ChoiceArgs {
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        thread_id: required_text(ns, "thread_id", "THREAD_ID")?,
        reply_to: opt_text(ns, "reply_to", "--to")?,
        key: required_text(ns, "choose", "--choose")?,
        unread: if ns.flag("expect_read") {
            UnreadGuard::Refuse
        } else {
            UnreadGuard::Allow
        },
    };
    let token = if let Some(expected) = opt_text(ns, "expect_request", "--expect-request")? {
        expected
    } else {
        if output == OutputMode::Json || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
            return Err(Failure::new(Code::Usage, "--choose requires --expect-request TOKEN or interactive confirmation")
                .with_hint("Review the thread with bead board read --as HANDLE --json and use its requests[].token."));
        }
        let (token, lines, prompt) = board::review_choice(ctx, &args)?;
        let review = paint::render_all(&lines, Color::Plain) + "\n";
        if output::confirm(&ctx.detached.git, review, &prompt)? != Some(true) {
            return Err(Failure::new(
                Code::Validation,
                "choice not confirmed, no message written",
            ));
        }
        token
    };
    board::choose(ctx, &args, &token)
}
