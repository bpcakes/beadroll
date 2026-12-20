use std::ffi::OsStr;
use std::io::{self, IsTerminal as _};

use beadroll_core::board::BoardLink;
use beadroll_core::board::details::MAX_LINKS;
use beadroll_core::code::Code;

use super::args::utf8;
use crate::cli::{output, parse::Namespace, visible};
use crate::commands::board::{BoardContext, select_issues};
use crate::commands::{Failure, OutputMode};

pub(super) fn issue_ref(value: &OsStr) -> Result<BoardLink, Failure> {
    BoardLink::issue_ref(&utf8(value, "--issue-ref")?).ok_or_else(|| {
        Failure::new(
            Code::Validation,
            "--issue-ref requires WORKSPACE/UID with the full issue UUID",
        )
    })
}

pub(super) fn pull_request(value: &OsStr) -> Result<BoardLink, Failure> {
    BoardLink::pull_request(&utf8(value, "--pr")?).ok_or_else(|| {
        Failure::new(Code::Validation, "--pr requires https://HOST/OWNER/REPO/pull/NUMBER without credentials, query or fragment")
    })
}

pub(super) fn message_links(
    ns: &Namespace,
    ctx: &BoardContext,
    output: OutputMode,
) -> Result<Vec<BoardLink>, Failure> {
    let keys = ns.texts("issue");
    let exact = ns.texts("issue_ref");
    let prs = ns.texts("pr");
    if keys.len() + exact.len() + prs.len() > MAX_LINKS {
        return Err(Failure::new(
            Code::Validation,
            format!("use at most {MAX_LINKS} issue and pull request links"),
        ));
    }
    let mut links = exact
        .iter()
        .map(|value| issue_ref(value))
        .chain(prs.iter().map(|value| pull_request(value)))
        .collect::<Result<Vec<_>, _>>()?;
    if keys.is_empty() {
        return Ok(links);
    }
    if output == OutputMode::Json
        || ns.text("file") == Some(OsStr::new("-"))
        || !io::stdin().is_terminal()
        || !io::stderr().is_terminal()
    {
        return Err(Failure::new(Code::Usage,
            "--issue requires interactive confirmation with terminal input and human output")
            .with_hint("For scripts, copied keys or --file -, use --issue-ref WORKSPACE/UID from the intended issue."));
    }
    let keys = keys
        .iter()
        .map(|value| utf8(value, "--issue"))
        .collect::<Result<Vec<_>, _>>()?;
    let selected = select_issues(ctx, &keys)?;
    let mut text = String::from("Check each current issue. Keys can change owners after sync.\n");
    for issue in selected {
        text.push_str(&format!("  {}  {}\n", issue.link, visible(&issue.title)));
        links.push(issue.link);
    }
    text.push_str("Share these issue identifiers on the board? Type yes to continue. ");
    if output::prompt(&ctx.detached.git, text)?.as_deref() != Some("yes") {
        return Err(Failure::new(
            Code::Validation,
            "issue links were not confirmed, no message written",
        ));
    }
    Ok(links)
}
