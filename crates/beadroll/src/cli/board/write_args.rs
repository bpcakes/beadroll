use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;

use beadroll_core::board::details::DetailsError;
use beadroll_core::board::{
    BOARD_MAX_BODY_BYTES, BOARD_MAX_REASON_BYTES, MessageDetails, QuestionOption, RetractState,
};
use beadroll_core::code::Code;
use beadroll_git::{Env, IoError};
use beadroll_sync::{BoardWriteMode, ReplyAwaitMode};
use rustix::event::PollFlags;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use super::args::{force_mode, given_text, opt_text, required_text, utf8};
use crate::cli::parse::Namespace;
use crate::commands::board::{
    AckArgs, AckMode, AwaitAction, AwaitArgs, BoardContext, PostArgs, ReplyArgs, RetractArgs,
    StatusTransitionArgs, UnreadGuard,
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
    match ns.text("file") {
        Some(raw_file) => read_body_file(raw_file, caller_cwd, git_env),
        None => body_text(ns),
    }
}

fn body_text(ns: &Namespace) -> Result<String, Failure> {
    let text = given_text(ns, "text", "TEXT")?;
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

fn read_body_file(raw_file: &OsStr, caller_cwd: &Path, git_env: &Env) -> Result<String, Failure> {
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

fn thread_kind(ns: &Namespace) -> Result<String, Failure> {
    let kind = given_text(ns, "kind", "--kind")?
        .trim()
        .to_ascii_lowercase();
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
    let channel = given_text(ns, "channel", "CHANNEL")?;
    let kind = thread_kind(ns)?;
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
    let await_mode = if ns.flag("keep_awaiting") {
        ReplyAwaitMode::KeepAwaiting
    } else if ns.flag("clear_awaiting") {
        ReplyAwaitMode::ClearAwaiting
    } else {
        ReplyAwaitMode::Default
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
    let unread = if ns.flag("expect_read") {
        UnreadGuard::Refuse
    } else {
        UnreadGuard::Allow
    };
    Ok(ReplyArgs {
        thread_id,
        board: opt_text(ns, "board", "--board")?,
        body: message_body(ns, ctx, output)?,
        as_handle: ns.text("as_handle").map(OsStr::to_os_string),
        reply_to,
        ask,
        unread,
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
    let action = if ns.flag("clear") {
        AwaitAction::Clear
    } else {
        AwaitAction::Set(parse_handles(ns.texts("handles"), "HANDLE")?)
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
        action: AwaitAction::Escalate(thread_kind(ns)?),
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
