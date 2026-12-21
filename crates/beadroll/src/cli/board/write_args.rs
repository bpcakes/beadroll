use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;

use beadroll_core::board::details::DetailsError;
use beadroll_core::board::{
    BOARD_MAX_BODY_BYTES, BOARD_MAX_REASON_BYTES, DEFAULT_THREAD_KIND, MessageDetails,
    QuestionOption, RetractState,
};
use beadroll_core::code::Code;
use beadroll_git::{Env, IoError};
use beadroll_sync::{BoardWriteMode, ReplyAwaitMode};
use rustix::event::PollFlags;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use super::args::{force_mode, opt_text, required_text, utf8};
use crate::cli::parse::Namespace;
use crate::commands::board::{
    AckArgs, AckMode, AwaitAction, AwaitArgs, BoardContext, PostArgs, ReplyArgs, RetractArgs,
    StatusTransitionArgs,
};
use crate::commands::{Failure, OutputMode};

fn write_mode(ns: &Namespace) -> BoardWriteMode {
    if ns.flag("offline") {
        BoardWriteMode::Offline
    } else {
        BoardWriteMode::Online
    }
}

fn map_read_io(err: io::Error, label: &str, path: Option<&Path>) -> Failure {
    match path {
        Some(p) => Failure::from(beadroll_git::Error::Io(IoError::at(&err, p))),
        None => Failure::new(
            Code::Io,
            format!("cannot read {label}: {}", beadroll_git::strerror(&err)),
        ),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadStrategy {
    PollFirst,
    TryReadFirst,
}

fn read_bounded_fd(
    fd: BorrowedFd<'_>,
    git_env: &Env,
    strategy: ReadStrategy,
    label: &str,
    path: Option<&Path>,
) -> Result<String, Failure> {
    let mut bytes = Vec::new();
    let max_read = BOARD_MAX_BODY_BYTES + 1;
    let mut chunk = [0u8; 8192];
    while bytes.len() < max_read {
        match strategy {
            ReadStrategy::PollFirst => {
                git_env
                    .wait_fd(&fd, PollFlags::IN)
                    .map_err(beadroll_store::Error::from)?;
            }
            ReadStrategy::TryReadFirst => {
                git_env.check().map_err(beadroll_store::Error::from)?;
            }
        }
        let want = (max_read - bytes.len()).min(chunk.len());
        match rustix::io::read(fd, &mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(Errno::INTR) => continue,
            Err(Errno::AGAIN) => {
                git_env
                    .wait_fd(&fd, PollFlags::IN)
                    .map_err(beadroll_store::Error::from)?;
            }
            Err(err) => return Err(map_read_io(io::Error::from(err), label, path)),
        }
    }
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

fn read_body(ns: &Namespace, caller_cwd: &Path, git_env: &Env) -> Result<String, Failure> {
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
                if crate::sys::stdin_closed() {
                    return Err(Failure::new(
                        Code::Io,
                        "standard input is closed, so - cannot be read",
                    ));
                }
                let stdin = io::stdin();
                let locked = stdin.lock();
                return read_bounded_fd(
                    locked.as_fd(),
                    git_env,
                    ReadStrategy::PollFirst,
                    "standard input",
                    None,
                );
            }
            git_env.check().map_err(beadroll_store::Error::from)?;
            let file_path = Path::new(raw_file);
            let resolved = if file_path.is_absolute() {
                file_path.to_path_buf()
            } else {
                caller_cwd.join(file_path)
            };
            let fd = rustix::fs::open(
                &resolved,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(|err| map_read_io(io::Error::from(err), "--file", Some(&resolved)))?;
            read_bounded_fd(
                fd.as_fd(),
                git_env,
                ReadStrategy::TryReadFirst,
                "--file",
                Some(&resolved),
            )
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

fn parse_handles(values: &[OsString], label: &str) -> Result<Vec<String>, Failure> {
    let mut handles = Vec::new();
    for raw in values {
        let text = utf8(raw, label)?;
        for handle in text.split(',') {
            if handle.is_empty() {
                return Err(Failure::new(
                    Code::Validation,
                    format!("{label} must not contain empty handles"),
                ));
            }
            handles.push(handle.to_owned());
        }
    }
    Ok(handles)
}

fn parse_optional_reason(ns: &Namespace) -> Result<Option<String>, Failure> {
    let Some(text) = opt_text(ns, "reason", "REASON")?.or(opt_text(ns, "reason_opt", "--reason")?)
    else {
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
    if kind.starts_with('-') {
        return Err(Failure::new(
            Code::Validation,
            format!("--kind cannot start with '-': {kind:?}"),
        ));
    }
    Ok(kind)
}

fn invalid_details(error: DetailsError) -> Failure {
    let failure = Failure::new(Code::Validation, error.to_string());
    match error {
        DetailsError::Count => failure.with_hint("Repeat --option KEY=LABEL for each choice."),
        DetailsError::Recommendation => {
            failure.with_hint("Use --recommend KEY with a key offered by --option KEY=LABEL.")
        }
        _ => failure,
    }
}

fn message_body(ns: &Namespace, ctx: &BoardContext, output: OutputMode) -> Result<String, Failure> {
    let mut details = MessageDetails::default();
    for raw in ns.texts("option") {
        let value = utf8(raw, "--option")?;
        let (key, label) = value
            .split_once('=')
            .ok_or_else(|| Failure::new(Code::Validation, "--option expects KEY=LABEL"))?;
        details.options.push(QuestionOption {
            key: key.to_owned(),
            label: label.to_owned(),
        });
    }
    details.recommend = opt_text(ns, "recommend", "--recommend")?;
    details.validate().map_err(invalid_details)?;
    let (links, review) = super::links::message_links(ns, ctx, output)?;
    if !links.is_empty() {
        details.links = links;
        details.validate().map_err(invalid_details)?;
    }
    let body = read_body(ns, &ctx.original.cwd, &ctx.detached.git)?;
    let body = details.append_to(body).map_err(invalid_details)?;
    super::links::confirm_links(ctx, review)?;
    Ok(body)
}

pub(super) fn post(
    ns: &Namespace,
    ctx: &BoardContext,
    output: OutputMode,
) -> Result<PostArgs, Failure> {
    let channel = opt_text(ns, "channel", "CHANNEL")?
        .ok_or_else(|| Failure::new(Code::Usage, "missing required CHANNEL"))?;
    let kind = parse_kind_opt(ns, DEFAULT_THREAD_KIND)?;
    let ask = parse_handles(ns.texts("ask"), "--ask")?;
    if !ns.texts("issue").is_empty() {
        crate::commands::board::validate_post_channel(&channel)?;
        crate::commands::board::validate_ask_handles(&ask, "--ask")?;
    }
    Ok(PostArgs {
        channel,
        board: opt_text(ns, "board", "--board")?,
        body: message_body(ns, ctx, output)?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        kind,
        ask,
        write_mode: write_mode(ns),
    })
}

pub(super) fn reply(
    ns: &Namespace,
    ctx: &BoardContext,
    output: OutputMode,
) -> Result<ReplyArgs, Failure> {
    let thread_id = required_text(ns, "thread_id", "THREAD_ID")?;
    let ask = parse_handles(ns.texts("ask"), "--ask")?;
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
    if !ns.texts("issue").is_empty() {
        crate::commands::board::validate_ask_handles(&ask, "--ask")?;
    }
    Ok(ReplyArgs {
        thread_id,
        board: opt_text(ns, "board", "--board")?,
        body: message_body(ns, ctx, output)?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        reply_to,
        ask,
        await_mode,
        write_mode: write_mode(ns),
    })
}

pub(super) fn ack(ns: &Namespace) -> Result<AckArgs, Failure> {
    Ok(AckArgs {
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        thread_id: required_text(ns, "thread_id", "THREAD_ID")?,
        mode: AckMode::Command(opt_text(ns, "expect_request", "--expect-request")?),
    })
}

pub(super) fn ask(ns: &Namespace) -> Result<AwaitArgs, Failure> {
    let thread_id = required_text(ns, "thread_id", "THREAD_ID")?;
    let clear = ns.flag("clear");
    let raw_handles = ns.texts("handles");
    let action = match (clear, raw_handles.is_empty()) {
        (true, true) => AwaitAction::Clear,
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
        (false, false) => AwaitAction::Set(parse_handles(raw_handles, "HANDLE")?),
    };
    Ok(AwaitArgs {
        thread_id,
        action,
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        write_mode: write_mode(ns),
    })
}

pub(super) fn escalate(ns: &Namespace) -> Result<AwaitArgs, Failure> {
    Ok(AwaitArgs {
        thread_id: required_text(ns, "thread_id", "THREAD_ID")?,
        action: AwaitAction::Escalate(parse_kind_opt(ns, "blocker")?),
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
    let target_state = if ns.flag("undo") {
        RetractState::Active
    } else {
        RetractState::Retracted
    };
    Ok(RetractArgs {
        message_id: required_text(ns, "message_id", "MSG_ID")?,
        reason: parse_optional_reason(ns)?,
        board: opt_text(ns, "board", "--board")?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        target_state,
        force: force_mode(ns),
        write_mode: write_mode(ns),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use beadroll_git::{Cancel, Deadline, Env};
    use rustix::process::{Signal, getpid, kill_process};

    use super::*;
    use crate::cli::RunLifetime;
    use crate::commands::ExitKind;

    #[test]
    fn read_bounded_fd_cancels_immediately_on_first_sigterm_while_pipe_is_open() {
        const CHILD: &str = "BEAD_TEST_BOARD_BODY_SIGNAL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.env(CHILD, "1").args([
                "--exact",
                "--test-threads=1",
                "cli::board::write_args::tests::read_bounded_fd_cancels_immediately_on_first_sigterm_while_pipe_is_open",
            ]);
            let run = beadroll_test_support::run_within(child, Duration::from_secs(15));
            assert!(run.assert_ok().stdout.contains("1 passed"), "{run:?}");
            return;
        }

        let cancel = Arc::new(Cancel::new().unwrap());
        let env = Env::new([], None, std::env::temp_dir())
            .unwrap()
            .with_deadline(
                Deadline::after(Duration::from_secs(10)),
                Arc::clone(&cancel),
            );
        let _guard = RunLifetime::Process.signals(&env).unwrap().unwrap();
        let (reader, _writer) = rustix::pipe::pipe().unwrap();
        let (sync_r, sync_w) = rustix::pipe::pipe().unwrap();

        let err = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut byte = [0u8; 1];
                let _ = rustix::io::read(&sync_r, &mut byte);
                kill_process(getpid(), Signal::TERM).unwrap();
            });
            let _ = rustix::io::write(&sync_w, b"1");
            read_bounded_fd(
                reader.as_fd(),
                &env,
                ReadStrategy::PollFirst,
                "standard input",
                None,
            )
            .unwrap_err()
        });
        assert_eq!(err.exit_kind(), ExitKind::Interrupted, "{err:?}");
    }
}
