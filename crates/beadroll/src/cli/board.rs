mod args;
mod wait_args;
mod write_args;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::sync::Arc;
use std::time::Instant;

use beadroll_git::{Cancel, Deadline};
use beadroll_store::{Settings, TerminalPresence};

use super::output::{self, BoundedStderr, Unwritten};
use super::paint::Colors;
use super::parse::{Globals, Namespace};
use super::report::warn;
use super::spec::{BoardCommand, CommandId};
use super::{Printed, RunLifetime, env, help, layout, rendered, with_tempdir};
use crate::commands::board::{self, BoardContext};
use crate::commands::{Failure, Outcome, OutputMode};

#[derive(Debug)]
pub(crate) struct BoardCliContext {
    pub(crate) original: Arc<Settings>,
    pub(crate) detached: Arc<Settings>,
    pub(crate) terminal: TerminalPresence,
}

/// Attach a cancellation token and signal guard, resolve `TMPDIR` against caller cwd, and build
/// checkout-detached settings while retaining the original settings for project/path lookups.
pub(crate) fn prepare(
    mut settings: Settings,
    run_lifetime: RunLifetime,
) -> Result<(BoardCliContext, Option<crate::sys::SignalGuard>), Failure> {
    if settings.git.cancellation().is_none() {
        let cancel = Arc::new(Cancel::new()?);
        settings.git = settings.git.with_deadline(Deadline::Never, cancel);
    }
    let signals = run_lifetime.signals(&settings.git)?;
    let original = with_tempdir(settings)?;
    let detached = Arc::new(original.detached()?);
    let ctx = BoardCliContext {
        original,
        detached,
        terminal: env::terminal_presence(),
    };
    Ok((ctx, signals))
}

fn skip_global_option(args: &[OsString], index: usize) -> Option<usize> {
    let token = args.get(index)?;
    let bytes = token.as_bytes();
    if bytes == b"--json" || bytes.starts_with(b"--actor=") || bytes.starts_with(b"--color=") {
        return Some(index + 1);
    }
    if bytes == b"--actor" || bytes == b"--color" {
        let next_is_flag = args
            .get(index + 1)
            .is_some_and(|next| next.as_bytes().starts_with(b"-"));
        let step = if next_is_flag {
            1
        } else {
            usize::from(index + 1 < args.len()) + 1
        };
        return Some(index + step);
    }
    None
}

/// Detect whether raw CLI arguments invoke `bead board hook` after skipping leading global flags.
pub(crate) fn is_hook_invocation(args: &[OsString]) -> bool {
    let mut index = 0;
    while let Some(next) = skip_global_option(args, index) {
        index = next;
    }
    if args.get(index).map(OsString::as_os_str) != Some(OsStr::new("board")) {
        return false;
    }
    index += 1;
    while let Some(next) = skip_global_option(args, index) {
        index = next;
    }
    args.get(index).map(OsString::as_os_str) == Some(OsStr::new("hook"))
}

/// Execute `bead board hook` under one absolute deadline, guaranteeing silent exit `0` on every
/// failure mode (parse, config, lock contention, timeout, pull, or stdout blocking).
pub(crate) fn run_hook(ns: &Namespace, globals: Globals, run_lifetime: RunLifetime) {
    let started = Instant::now();
    let Ok(hook_args) = args::hook(ns) else {
        return;
    };
    let Some(end) = started.checked_add(hook_args.timeout) else {
        return;
    };
    let deadline = Deadline::At(end);
    if deadline.expired() {
        return;
    }
    let Ok(mut settings) = env::settings() else {
        return;
    };
    let Ok(cancel) = Cancel::new().map(Arc::new) else {
        return;
    };
    settings.git = settings.git.with_deadline(deadline, Arc::clone(&cancel));
    let Ok(_signals) = run_lifetime.signals(&settings.git) else {
        return;
    };
    let Ok(original) = with_tempdir(settings) else {
        return;
    };
    let Ok(detached) = original.detached().map(Arc::new) else {
        return;
    };
    let ctx = BoardContext {
        original,
        detached,
        terminal: env::terminal_presence(),
        actor_flag: globals.actor,
        parent_pid: std::os::unix::process::parent_id(),
    };
    board::hook(&ctx, hook_args, deadline, &cancel, run_lifetime);
}

enum PreparedBoardCommand {
    Init,
    Join,
    Rebind,
    Config,
    List,
    Leave,
    Sync,
    Rekey,
    Whoami,
    Doctor,
    Pending,
    Prime,
    Inbox,
    Channels,
    Read,
    Wait,
    Post,
    Reply,
    Ask,
    Escalate,
    Resolve,
    Reopen,
    Archive,
    Retract,
}

pub(super) fn cancellable_output(ns: &Namespace) -> bool {
    match ns.spec.id {
        CommandId::BoardSub(BoardCommand::Config) => {
            ["handle", "default", "ssh_command"]
                .iter()
                .all(|key| ns.text(key).is_none())
                && !ns.flag("clear_handle")
                && !ns.flag("clear_default")
                && !ns.flag("clear_ssh_command")
        }
        CommandId::BoardSub(
            BoardCommand::List
            | BoardCommand::Sync
            | BoardCommand::Whoami
            | BoardCommand::Doctor
            | BoardCommand::Pending
            | BoardCommand::Prime
            | BoardCommand::Inbox
            | BoardCommand::Channels
            | BoardCommand::Read
            | BoardCommand::Wait,
        ) => true,
        _ => false,
    }
}

pub(crate) fn run(
    ns: &Namespace,
    globals: Globals,
    settings: Settings,
    colors: Colors,
    run_lifetime: RunLifetime,
) -> Result<Option<Printed>, Failure> {
    let output_mode = globals.output;
    let prepared_cmd = match ns.spec.id {
        CommandId::BoardSub(BoardCommand::Onboard) => {
            ns.validate_bounds()?;
            let output = board::onboard(args::onboard(ns)?);
            return emit_board_output(output, output_mode, colors, None);
        }
        CommandId::BoardSub(BoardCommand::Hook) => {
            run_hook(ns, globals, run_lifetime);
            return Ok(None);
        }
        CommandId::BoardSub(cmd) => Some(match cmd {
            BoardCommand::Init => PreparedBoardCommand::Init,
            BoardCommand::Join => PreparedBoardCommand::Join,
            BoardCommand::Rebind => PreparedBoardCommand::Rebind,
            BoardCommand::Config => PreparedBoardCommand::Config,
            BoardCommand::List => PreparedBoardCommand::List,
            BoardCommand::Leave => PreparedBoardCommand::Leave,
            BoardCommand::Sync => PreparedBoardCommand::Sync,
            BoardCommand::Rekey => PreparedBoardCommand::Rekey,
            BoardCommand::Whoami => PreparedBoardCommand::Whoami,
            BoardCommand::Doctor => PreparedBoardCommand::Doctor,
            BoardCommand::Pending => PreparedBoardCommand::Pending,
            BoardCommand::Prime => PreparedBoardCommand::Prime,
            BoardCommand::Inbox => PreparedBoardCommand::Inbox,
            BoardCommand::Channels => PreparedBoardCommand::Channels,
            BoardCommand::Read => PreparedBoardCommand::Read,
            BoardCommand::Wait => PreparedBoardCommand::Wait,
            BoardCommand::Post => PreparedBoardCommand::Post,
            BoardCommand::Reply => PreparedBoardCommand::Reply,
            BoardCommand::Ask => PreparedBoardCommand::Ask,
            BoardCommand::Escalate => PreparedBoardCommand::Escalate,
            BoardCommand::Resolve => PreparedBoardCommand::Resolve,
            BoardCommand::Reopen => PreparedBoardCommand::Reopen,
            BoardCommand::Archive => PreparedBoardCommand::Archive,
            BoardCommand::Retract => PreparedBoardCommand::Retract,
            BoardCommand::Onboard | BoardCommand::Hook => return Ok(None),
        }),
        _ => None,
    };

    let (prepared, _signals) = prepare(settings, run_lifetime)?;
    let Some(cmd) = prepared_cmd else {
        if output_mode == OutputMode::Json {
            return Ok(Some(Printed::from(help::page_path_json(&ns.path)?)));
        }
        let page = help::page_path(
            &ns.path,
            layout::width(prepared.detached.var("COLUMNS")),
            colors.stdout,
        );
        return match output::emit_raw(page.as_bytes()) {
            Ok(()) | Err(Unwritten::Gone) => Ok(None),
            Err(Unwritten::Failed(error)) => Err(beadroll_git::IoError::bare(&error).into()),
        };
    };

    ns.validate_bounds()?;
    let ctx = BoardContext {
        original: prepared.original,
        detached: prepared.detached,
        terminal: prepared.terminal,
        actor_flag: globals.actor,
        parent_pid: std::os::unix::process::parent_id(),
    };
    let output = dispatch_prepared(cmd, ns, &ctx, output_mode, colors)?;
    let limits = cancellable_output(ns).then(|| {
        ctx.detached
            .git
            .tighten_limits(output.output_deadline, None)
    });
    emit_board_output(output, output_mode, colors, limits.as_ref())
}

fn dispatch_prepared(
    cmd: PreparedBoardCommand,
    ns: &Namespace,
    ctx: &BoardContext,
    output_mode: OutputMode,
    colors: Colors,
) -> Result<board::BoardCommandOutput, Failure> {
    match cmd {
        PreparedBoardCommand::Init => board::init(ctx, args::init(ns)?),
        PreparedBoardCommand::Join => board::join(ctx, args::join(ns)?),
        PreparedBoardCommand::Rebind => board::rebind(ctx, args::rebind(ns)?),
        PreparedBoardCommand::Config => board::config(ctx, args::config(ns)?),
        PreparedBoardCommand::List => board::list(ctx, args::list(ns)),
        PreparedBoardCommand::Leave => board::leave(ctx, args::leave(ns)?),
        PreparedBoardCommand::Sync => board::sync(ctx, args::sync(ns)?),
        PreparedBoardCommand::Rekey => board::rekey(ctx, args::rekey(ns)?),
        PreparedBoardCommand::Whoami => board::whoami(ctx, args::whoami(ns)?),
        PreparedBoardCommand::Doctor => board::doctor(ctx, args::doctor(ns)?),
        PreparedBoardCommand::Pending => board::pending(ctx, args::pending(ns)?),
        PreparedBoardCommand::Prime => board::prime(ctx, args::prime(ns)?),
        PreparedBoardCommand::Inbox => board::inbox(ctx, args::inbox(ns)?),
        PreparedBoardCommand::Channels => board::channels(ctx, args::channels(ns)?),
        PreparedBoardCommand::Read => board::read(ctx, args::read(ns)?),
        PreparedBoardCommand::Wait => {
            let mut warn_emitter =
                BoundedStderr::new(ctx.detached.git.clone(), output_mode, colors.stderr);
            board::wait(ctx, wait_args::wait(ns)?, &mut |warning| {
                warn_emitter.warn(warning);
            })
        }
        PreparedBoardCommand::Post => board::post(
            ctx,
            write_args::post(ns, &ctx.original.cwd, &ctx.detached.git)?,
        ),
        PreparedBoardCommand::Reply => board::reply(
            ctx,
            write_args::reply(ns, &ctx.original.cwd, &ctx.detached.git)?,
        ),
        PreparedBoardCommand::Ask => board::ask(ctx, write_args::ask(ns)?),
        PreparedBoardCommand::Escalate => board::escalate(ctx, write_args::escalate(ns)?),
        PreparedBoardCommand::Resolve => board::resolve(ctx, write_args::status_transition(ns)?),
        PreparedBoardCommand::Reopen => board::reopen(ctx, write_args::status_transition(ns)?),
        PreparedBoardCommand::Archive => board::archive(ctx, write_args::status_transition(ns)?),
        PreparedBoardCommand::Retract => board::retract(ctx, write_args::retract(ns)?),
    }
}

fn emit_board_output(
    output: board::BoardCommandOutput,
    output_mode: OutputMode,
    colors: Colors,
    limits: Option<&beadroll_git::Env>,
) -> Result<Option<Printed>, Failure> {
    let mut bounded = limits.map(|env| BoundedStderr::new(env.clone(), output_mode, colors.stderr));
    for warning in &output.warnings {
        match &mut bounded {
            Some(writer) => writer.warn(warning),
            None => warn(warning, output_mode, colors.stderr),
        }
    }
    match output.outcome {
        Outcome::Structured(reply) => {
            let printed = rendered(reply, output_mode, colors)?;
            if let Some(limits) = limits {
                output::deliver(printed, Some(limits))?;
                return Ok(None);
            }
            Ok(Some(printed))
        }
        Outcome::Stream(streamed) => {
            output::run_stream(streamed, output_mode, colors.stderr)?;
            Ok(None)
        }
        Outcome::Raw { text, .. } => match output::emit_raw(text.as_bytes()) {
            Ok(()) | Err(Unwritten::Gone) => Ok(None),
            Err(Unwritten::Failed(error)) => Err(beadroll_git::IoError::bare(&error).into()),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::Path;

    use beadroll_test_support::{Sandbox, built_bead};

    use super::*;

    #[test]
    fn board_prepare_resolves_relative_tmpdir_before_detaching_and_strips_repo_env() {
        let sandbox = Sandbox::new(built_bead());
        let caller_cwd = sandbox.root().join("checkout");
        let rel_tmp = caller_cwd.join("local-tmp");
        std::fs::create_dir_all(&rel_tmp).unwrap();

        let mut vars = BTreeMap::new();
        vars.insert(OsString::from("TMPDIR"), OsString::from("local-tmp"));
        vars.insert(OsString::from("GIT_DIR"), OsString::from("/bogus/repo.git"));
        vars.insert(OsString::from("GIT_WORK_TREE"), OsString::from("/bogus/wt"));
        vars.insert(OsString::from("USER"), OsString::from("georg"));

        let settings = Settings::from_process(
            vars,
            Some(caller_cwd.clone()),
            sandbox.root().as_os_str().to_os_string(),
            sandbox.root().to_path_buf(),
            &|_| None,
        )
        .unwrap()
        .with_os_login_lookup(env::uid_login);

        let (ctx, signals) = prepare(settings, RunLifetime::Embedded).unwrap();
        assert!(signals.is_none());
        assert_eq!(ctx.original.cwd, caller_cwd);
        assert_eq!(ctx.detached.cwd, Path::new("/"));
        assert_eq!(ctx.detached.git.tmp(), rel_tmp.as_path());
        assert!(ctx.detached.git.var("GIT_DIR").is_none());
        assert!(ctx.detached.git.var("GIT_WORK_TREE").is_none());
        assert!(ctx.detached.git.cancellation().is_some());
        assert_eq!(ctx.detached.resolve_os_login().as_deref(), Some("georg"));
    }

    #[test]
    fn hook_invocation_detection_skips_leading_and_interleaved_globals() {
        let os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        for yes in [
            &["board", "hook", "claude"][..],
            &["board", "hook", "--help"],
            &["--json", "board", "hook", "claude"],
            &["--color=never", "board", "hook", "--help"],
            &["--color", "never", "board", "hook", "codex"],
            &["--actor", "alice", "board", "hook", "cursor"],
            &["--actor=alice", "board", "hook", "antigravity"],
            &["--actor", "", "board", "hook", "claude"],
            &["board", "--color=never", "hook", "--help"],
            &["--json", "board", "--actor", "alice", "hook"],
        ] {
            assert!(is_hook_invocation(&os(yes)), "expected hook: {yes:?}");
        }
        for no in [
            &[][..],
            &["board"],
            &["board", "--help"],
            &["help", "board", "hook"],
            &["schema", "board", "hook"],
            &["--color=never", "list"],
            &["board", "onboard"],
        ] {
            assert!(!is_hook_invocation(&os(no)), "unexpected hook: {no:?}");
        }
    }
}
