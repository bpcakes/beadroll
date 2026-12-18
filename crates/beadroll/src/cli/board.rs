mod args;
mod write_args;

use std::sync::Arc;

use beadroll_git::{Cancel, Deadline};
use beadroll_store::{Settings, TerminalPresence};

use super::output::{self, Unwritten};
use super::paint::Colors;
use super::parse::{Globals, Namespace};
use super::report::warn;
use super::spec::{BoardCommand, CommandId};
use super::{Printed, RunLifetime, env, help, layout, rendered, with_tempdir};
use crate::commands::board::{self, BoardContext};
use crate::commands::{Failure, OutputMode};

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

pub(crate) fn run(
    ns: &Namespace,
    globals: Globals,
    settings: Settings,
    colors: Colors,
    run_lifetime: RunLifetime,
) -> Result<Option<Printed>, Failure> {
    let output_mode = globals.output;
    let (prepared, _signals) = prepare(settings, run_lifetime)?;
    let CommandId::BoardSub(cmd) = ns.spec.id else {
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
    let output = match cmd {
        BoardCommand::Init => board::init(&ctx, args::init(ns)?)?,
        BoardCommand::Join => board::join(&ctx, args::join(ns)?)?,
        BoardCommand::Rebind => board::rebind(&ctx, args::rebind(ns)?)?,
        BoardCommand::Config => board::config(&ctx, args::config(ns)?)?,
        BoardCommand::List => board::list(&ctx, args::list(ns))?,
        BoardCommand::Leave => board::leave(&ctx, args::leave(ns)?)?,
        BoardCommand::Sync => board::sync(&ctx, args::sync(ns)?)?,
        BoardCommand::Rekey => board::rekey(&ctx, args::rekey(ns)?)?,
        BoardCommand::Whoami => board::whoami(&ctx, args::whoami(ns)?)?,
        BoardCommand::Doctor => board::doctor(&ctx, args::doctor(ns)?)?,
        BoardCommand::Pending => board::pending(&ctx, args::pending(ns)?)?,
        BoardCommand::Prime => board::prime(&ctx, args::prime(ns)?)?,
        BoardCommand::Inbox => board::inbox(&ctx, args::inbox(ns)?)?,
        BoardCommand::Channels => board::channels(&ctx, args::channels(ns)?)?,
        BoardCommand::Read => board::read(&ctx, args::read(ns)?)?,
        BoardCommand::Post => board::post(
            &ctx,
            write_args::post(ns, &ctx.original.cwd, &ctx.detached.git)?,
        )?,
        BoardCommand::Reply => board::reply(
            &ctx,
            write_args::reply(ns, &ctx.original.cwd, &ctx.detached.git)?,
        )?,
        BoardCommand::Ask => board::ask(&ctx, write_args::ask(ns)?)?,
        BoardCommand::Escalate => board::escalate(&ctx, write_args::escalate(ns)?)?,
        BoardCommand::Resolve => board::resolve(&ctx, write_args::status_transition(ns)?)?,
        BoardCommand::Reopen => board::reopen(&ctx, write_args::status_transition(ns)?)?,
        BoardCommand::Archive => board::archive(&ctx, write_args::status_transition(ns)?)?,
        BoardCommand::Retract => board::retract(&ctx, write_args::retract(ns)?)?,
    };
    for warning in &output.warnings {
        warn(warning, output_mode, colors.stderr);
    }
    rendered(output.reply, output_mode, colors).map(Some)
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
}
