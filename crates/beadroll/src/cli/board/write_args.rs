use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

use beadroll_core::board::{BOARD_MAX_BODY_BYTES, BOARD_MAX_REASON_BYTES, DEFAULT_THREAD_KIND};
use beadroll_core::code::Code;
use beadroll_git::IoError;
use beadroll_store::ForceMode;
use beadroll_sync::{BoardWriteMode, ReplyAwaitMode};

use super::args::{opt_text, required_text, utf8};
use crate::cli::parse::Namespace;
use crate::commands::Failure;
use crate::commands::board::{
    AskAction, AskArgs, EscalateArgs, PostArgs, ReplyArgs, RetractAction, RetractArgs,
    StatusTransitionArgs,
};

fn write_mode(ns: &Namespace) -> BoardWriteMode {
    if ns.flag("offline") {
        BoardWriteMode::Offline
    } else {
        BoardWriteMode::Online
    }
}

fn read_bounded(
    mut reader: impl io::Read,
    label: &str,
    path: Option<&Path>,
) -> Result<String, Failure> {
    let mut bytes = Vec::new();
    let max_read = (BOARD_MAX_BODY_BYTES + 1) as u64;
    reader
        .by_ref()
        .take(max_read)
        .read_to_end(&mut bytes)
        .map_err(|err| match path {
            Some(p) => Failure::from(beadroll_git::Error::Io(IoError::at(&err, p))),
            None => Failure::new(
                Code::Io,
                format!("cannot read {label}: {}", beadroll_git::strerror(&err)),
            ),
        })?;
    if bytes.len() > BOARD_MAX_BODY_BYTES {
        return Err(Failure::new(
            Code::Validation,
            format!("message body exceeds maximum of {BOARD_MAX_BODY_BYTES} bytes"),
        ));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| Failure::new(Code::Validation, format!("{label} must be valid UTF-8")))?;
    if text.is_empty() {
        return Err(Failure::new(
            Code::Validation,
            "message body must not be empty",
        ));
    }
    Ok(text)
}

fn read_body(ns: &Namespace, caller_cwd: &Path) -> Result<String, Failure> {
    match (ns.text("text"), ns.text("file")) {
        (Some(raw_text), None) => {
            let text = utf8(raw_text, "TEXT")?;
            if text.is_empty() {
                return Err(Failure::new(
                    Code::Validation,
                    "message body must not be empty",
                ));
            }
            if text.len() > BOARD_MAX_BODY_BYTES {
                return Err(Failure::new(
                    Code::Validation,
                    format!(
                        "message body is {} bytes, maximum is {BOARD_MAX_BODY_BYTES}",
                        text.len()
                    ),
                ));
            }
            Ok(text)
        }
        (None, Some(raw_file)) => {
            if raw_file == OsStr::new("-") {
                return read_bounded(io::stdin().lock(), "standard input", None);
            }
            let file_path = Path::new(raw_file);
            let resolved = if file_path.is_absolute() {
                file_path.to_path_buf()
            } else {
                caller_cwd.join(file_path)
            };
            let file = File::open(&resolved).map_err(|err| {
                Failure::from(beadroll_git::Error::Io(IoError::at(&err, &resolved)))
            })?;
            read_bounded(file, "--file", Some(&resolved))
        }
        (Some(_), Some(_)) => Err(Failure::new(
            Code::Usage,
            "TEXT and --file cannot be used together",
        )),
        (None, None) => Err(Failure::new(
            Code::Usage,
            "provide message TEXT or --file FILE",
        )),
    }
}

fn parse_ask_flags(ns: &Namespace) -> Result<Vec<String>, Failure> {
    let mut handles = Vec::new();
    for raw in ns.texts("ask") {
        let text = utf8(raw, "--ask")?;
        if text.is_empty() {
            return Err(Failure::new(
                Code::Validation,
                "--ask handle must not be empty",
            ));
        }
        handles.push(text);
    }
    Ok(handles)
}

fn parse_optional_reason(ns: &Namespace) -> Result<Option<String>, Failure> {
    let Some(text) = opt_text(ns, "reason", "REASON")? else {
        return Ok(None);
    };
    if text.is_empty() {
        return Ok(None);
    }
    if text.len() > BOARD_MAX_REASON_BYTES {
        return Err(Failure::new(
            Code::Validation,
            format!(
                "reason is {} bytes, maximum is {BOARD_MAX_REASON_BYTES}",
                text.len()
            ),
        ));
    }
    Ok(Some(text))
}

fn parse_kind_opt(ns: &Namespace, default_kind: &str) -> Result<String, Failure> {
    let kind = match opt_text(ns, "kind", "--kind")? {
        Some(raw) => raw.trim().to_ascii_lowercase(),
        None => default_kind.to_owned(),
    };
    if kind.is_empty() {
        return Err(Failure::new(Code::Validation, "--kind must not be empty"));
    }
    Ok(kind)
}

pub(super) fn post(ns: &Namespace, caller_cwd: &Path) -> Result<PostArgs, Failure> {
    let channel = required_text(ns, "channel", "CHANNEL")?;
    let body = read_body(ns, caller_cwd)?;
    let kind = parse_kind_opt(ns, DEFAULT_THREAD_KIND)?;
    let ask = parse_ask_flags(ns)?;
    Ok(PostArgs {
        channel,
        body,
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        kind,
        ask,
        write_mode: write_mode(ns),
    })
}

pub(super) fn reply(ns: &Namespace, caller_cwd: &Path) -> Result<ReplyArgs, Failure> {
    let thread_id = required_text(ns, "thread_id", "THREAD_ID")?;
    let body = read_body(ns, caller_cwd)?;
    let ask = parse_ask_flags(ns)?;
    let await_mode = match (ns.flag("keep_awaiting"), ns.flag("clear_awaiting")) {
        (true, true) => {
            return Err(Failure::new(
                Code::Usage,
                "--keep-awaiting and --clear-awaiting cannot be used together",
            ));
        }
        (true, false) => ReplyAwaitMode::KeepAwaiting,
        (false, true) => ReplyAwaitMode::ClearAwaiting,
        (false, false) => ReplyAwaitMode::Default,
    };
    let reply_to = match opt_text(ns, "reply_to", "--to")? {
        Some(id) if id.is_empty() => {
            return Err(Failure::new(Code::Validation, "--to must not be empty"));
        }
        other => other,
    };
    Ok(ReplyArgs {
        thread_id,
        body,
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        reply_to,
        ask,
        await_mode,
        write_mode: write_mode(ns),
    })
}

pub(super) fn ask(ns: &Namespace) -> Result<AskArgs, Failure> {
    let thread_id = required_text(ns, "thread_id", "THREAD_ID")?;
    let clear = ns.flag("clear");
    let raw_handles = ns.texts("handles");
    let action = match (clear, raw_handles.is_empty()) {
        (true, true) => AskAction::Clear,
        (true, false) => {
            return Err(Failure::new(
                Code::Usage,
                "handles and --clear cannot be used together",
            ));
        }
        (false, true) => {
            return Err(Failure::new(
                Code::Usage,
                "provide at least one HANDLE or --clear",
            ));
        }
        (false, false) => {
            let mut handles = Vec::with_capacity(raw_handles.len());
            for raw in raw_handles {
                let text = utf8(raw, "HANDLE")?;
                if text.is_empty() {
                    return Err(Failure::new(Code::Validation, "HANDLE must not be empty"));
                }
                handles.push(text);
            }
            AskAction::Set(handles)
        }
    };
    Ok(AskArgs {
        thread_id,
        action,
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        write_mode: write_mode(ns),
    })
}

pub(super) fn escalate(ns: &Namespace) -> Result<EscalateArgs, Failure> {
    Ok(EscalateArgs {
        thread_id: required_text(ns, "thread_id", "THREAD_ID")?,
        kind: parse_kind_opt(ns, "blocker")?,
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        write_mode: write_mode(ns),
    })
}

pub(super) fn status_transition(ns: &Namespace) -> Result<StatusTransitionArgs, Failure> {
    Ok(StatusTransitionArgs {
        thread_id: required_text(ns, "thread_id", "THREAD_ID")?,
        reason: parse_optional_reason(ns)?,
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        write_mode: write_mode(ns),
    })
}

pub(super) fn retract(ns: &Namespace) -> Result<RetractArgs, Failure> {
    let action = if ns.flag("undo") {
        RetractAction::Undo
    } else {
        RetractAction::Retract
    };
    let force = if ns.flag("force") {
        ForceMode::Force
    } else {
        ForceMode::Safe
    };
    Ok(RetractArgs {
        message_id: required_text(ns, "message_id", "MSG_ID")?,
        reason: parse_optional_reason(ns)?,
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        action,
        force,
        write_mode: write_mode(ns),
    })
}
