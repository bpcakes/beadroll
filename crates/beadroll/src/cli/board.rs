mod args;
mod choice;
mod duration;
mod links;
mod triage;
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
use super::parse::{Globals, Namespace, Page, Parsed};
use super::report::{warn, warn_unpublished};
use super::spec::{
    BoardCommand, COMMANDS, CommandId, CommandSpec, FreeCommand, TokenLookup,
    resolve_command_tokens_in,
};
use super::{Printed, RunLifetime, env, help, rendered, with_tempdir};
use crate::commands::board::{self, BoardContext};
use crate::commands::{Failure, Outcome, OutputMode, parse_fields};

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
    let ctx = BoardContext::new(
        original,
        detached,
        env::terminal_presence(),
        globals.actor,
        std::os::unix::process::parent_id(),
    );
    board::hook(&ctx, hook_args, deadline, &cancel, run_lifetime);
}

pub(super) fn help_path(parsed: &Parsed) -> Option<Vec<&'static CommandSpec>> {
    let path = match parsed {
        Parsed::Help(Page::Command(path), _) => path.clone(),
        Parsed::Command(ns, _) if ns.spec.id == CommandId::Free(FreeCommand::Help) => {
            let TokenLookup::Found(path) =
                resolve_command_tokens_in(&COMMANDS, ns.texts("command_name"))
            else {
                return None;
            };
            path
        }
        _ => return None,
    };
    path.first()
        .is_some_and(|s| s.id == CommandId::Board)
        .then_some(path)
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
            | BoardCommand::Search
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
    let CommandId::BoardSub(cmd) = ns.spec.id else {
        return help::show_command(&ns.path, output_mode, settings.var("COLUMNS"), colors);
    };

    let call = BoardInvocation {
        ns,
        globals,
        settings,
        colors,
        run_lifetime,
    };
    match cmd {
        BoardCommand::Onboard => {
            ns.validate_bounds()?;
            let width = super::layout::width(call.settings.var("COLUMNS"));
            let output = board::onboard(args::onboard(ns)?, width);
            emit_board_output(output, output_mode, colors, None)
        }
        BoardCommand::Hook => {
            run_hook(ns, call.globals, run_lifetime);
            Ok(None)
        }
        BoardCommand::Init => call.execute(|ctx| board::init(ctx, args::init(ns)?)),
        BoardCommand::Join => call.execute(|ctx| board::join(ctx, args::join(ns)?)),
        BoardCommand::Rebind => call.execute(|ctx| board::rebind(ctx, args::rebind(ns)?)),
        BoardCommand::Config => call.execute(|ctx| board::config(ctx, args::config(ns)?)),
        BoardCommand::List => call.execute(|ctx| board::list(ctx, args::list(ns))),
        BoardCommand::Leave => call.execute(|ctx| board::leave(ctx, args::leave(ns)?)),
        BoardCommand::Sync => call.execute(|ctx| board::sync(ctx, args::parse_board_select(ns)?)),
        BoardCommand::Rekey => call.execute(|ctx| board::rekey(ctx, args::rekey(ns)?)),
        BoardCommand::Whoami => call.execute(|ctx| board::whoami(ctx, args::whoami(ns)?)),
        BoardCommand::Doctor => {
            call.execute(|ctx| board::doctor(ctx, args::parse_board_select(ns)?))
        }
        BoardCommand::Pending => call.execute_projected(|ctx, columns| {
            board::pending(ctx, args::pending(ns)?, output_mode, columns)
        }),
        BoardCommand::Triage => {
            call.execute(|ctx| triage::run(ctx, args::pending(ns)?, output_mode, colors))
        }
        BoardCommand::Snooze => call.execute(|ctx| board::snooze(ctx, args::snooze(ns)?)),
        BoardCommand::Prime => call.execute(|ctx| board::prime(ctx, args::prime(ns)?)),
        BoardCommand::Inbox => call.execute(|ctx| board::inbox(ctx, args::inbox(ns)?)),
        BoardCommand::Channels => call.execute(|ctx| board::channels(ctx, args::channels(ns)?)),
        BoardCommand::Read => {
            call.execute(|ctx| board::read(ctx, args::read(ns)?, ns.texts("fields"), output_mode))
        }
        BoardCommand::Search => call.execute_projected(|ctx, columns| {
            board::search(ctx, args::search(ns, ctx)?, output_mode, columns)
        }),
        BoardCommand::Wait => call.execute(|ctx| {
            let mut warn_emitter =
                BoundedStderr::new(ctx.detached.git.clone(), output_mode, colors.stderr);
            board::wait(ctx, wait_args::wait(ns)?, &mut |warning| {
                warn_emitter.warn(warning);
            })
        }),
        BoardCommand::Post => {
            call.execute(|ctx| board::post(ctx, write_args::post(ns, ctx, output_mode)?))
        }
        BoardCommand::Reply => {
            choice::validate_reply_flags(ns)?;
            call.execute(|ctx| {
                if ns.text("choose").is_some() {
                    return choice::choose(ns, ctx, output_mode);
                }
                let expected = args::opt_text(ns, "expect_request", "--expect-request")?;
                let args = write_args::reply(ns, ctx, output_mode)?;
                match expected {
                    Some(token) => board::reviewed_reply(ctx, &args, &token),
                    None => board::reply(ctx, args),
                }
            })
        }
        BoardCommand::Ack => call.execute(|ctx| board::ack(ctx, &write_args::ack(ns)?)),
        BoardCommand::Ask => call.execute(|ctx| board::update_awaiting(ctx, write_args::ask(ns)?)),
        BoardCommand::Escalate => {
            call.execute(|ctx| board::update_awaiting(ctx, write_args::escalate(ns)?))
        }
        BoardCommand::Resolve => {
            call.execute(|ctx| board::resolve(ctx, write_args::status_transition(ns)?))
        }
        BoardCommand::Reopen => {
            call.execute(|ctx| board::reopen(ctx, write_args::status_transition(ns)?))
        }
        BoardCommand::Archive => {
            call.execute(|ctx| board::archive(ctx, write_args::status_transition(ns)?))
        }
        BoardCommand::Retract => call.execute(|ctx| board::retract(ctx, write_args::retract(ns)?)),
    }
}

struct BoardInvocation<'a> {
    ns: &'a Namespace,
    globals: Globals,
    settings: Settings,
    colors: Colors,
    run_lifetime: RunLifetime,
}

impl BoardInvocation<'_> {
    fn execute(
        self,
        action: impl FnOnce(&BoardContext) -> Result<board::BoardCommandOutput, Failure>,
    ) -> Result<Option<Printed>, Failure> {
        self.execute_projected(|ctx, _| action(ctx))
    }

    fn execute_projected(
        self,
        action: impl FnOnce(
            &BoardContext,
            Option<&[String]>,
        ) -> Result<board::BoardCommandOutput, Failure>,
    ) -> Result<Option<Printed>, Failure> {
        let (prepared, _signals) = prepare(self.settings, self.run_lifetime)?;
        self.ns.validate_bounds()?;
        // Read resolves its own projection after distinguishing a channel from a thread.
        let projection = match self.ns.spec.project_target {
            Some(spec) if spec.variants.is_empty() => {
                parse_fields(self.ns.texts("fields"), spec.fields)?
                    .map(|fields| (fields, spec.target))
            }
            _ => None,
        };
        let ctx = BoardContext::new(
            prepared.original,
            prepared.detached,
            prepared.terminal,
            self.globals.actor,
            std::os::unix::process::parent_id(),
        );
        let mut output = action(
            &ctx,
            projection.as_ref().map(|(fields, _)| fields.as_slice()),
        )?;
        if let Some((fields, target)) = projection
            && let Outcome::Structured(reply) = output.outcome
        {
            output.outcome = reply.projected(Some(fields), target).into();
        }
        let limits = cancellable_output(self.ns).then(|| {
            ctx.detached
                .git
                .tighten_limits(output.output_deadline, None)
        });
        emit_board_output(output, self.globals.output, self.colors, limits.as_ref())
    }
}

fn emit_board_output(
    output: board::BoardCommandOutput,
    output_mode: OutputMode,
    colors: Colors,
    limits: Option<&beadroll_git::Env>,
) -> Result<Option<Printed>, Failure> {
    match output.warnings {
        board::BoardWarnings::Unpublished(message) => {
            warn_unpublished(&message, output_mode, colors.stderr);
        }
        board::BoardWarnings::Failures(warnings) => {
            let mut bounded =
                limits.map(|env| BoundedStderr::new(env.clone(), output_mode, colors.stderr));
            for warning in &warnings {
                match &mut bounded {
                    Some(writer) => writer.warn(warning),
                    None => warn(warning, output_mode, colors.stderr),
                }
            }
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
