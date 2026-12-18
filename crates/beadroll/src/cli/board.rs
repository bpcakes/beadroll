use std::sync::Arc;

use beadroll_git::{Cancel, Deadline};
use beadroll_store::{Settings, TerminalPresence};

use super::output::{self, Unwritten};
use super::paint::Colors;
use super::parse::Namespace;
use super::{Printed, RunLifetime, env, help, layout, with_tempdir};
use crate::commands::{Failure, OutputMode};

#[derive(Debug)]
pub(crate) struct BoardCliContext {
    pub(crate) original: Arc<Settings>,
    pub(crate) detached: Arc<Settings>,
    pub(crate) terminal: TerminalPresence,
}

/// Prepare isolated settings for any `bead board ...` command:
/// 1. Ensure a cancellation token and process signal guard are attached.
/// 2. Resolve relative `TMPDIR` against the caller's real working directory (`with_tempdir`)
///    BEFORE detaching `cwd` to `"/"`.
/// 3. Build `detached` settings with repo-location environment variables stripped while retaining
///    `original` for best-effort project detection and relative remote resolution.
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
    settings: Settings,
    output_mode: OutputMode,
    colors: Colors,
    run_lifetime: RunLifetime,
) -> Result<Option<Printed>, Failure> {
    let (ctx, _signals) = prepare(settings, run_lifetime)?;
    let _ = (ctx.original.as_ref(), ctx.terminal);
    if output_mode == OutputMode::Json {
        return Ok(Some(Printed::from(help::page_path_json(&ns.path)?)));
    }
    let page = help::page_path(
        &ns.path,
        layout::width(ctx.detached.var("COLUMNS")),
        colors.stdout,
    );
    match output::emit_raw(page.as_bytes()) {
        Ok(()) | Err(Unwritten::Gone) => Ok(None),
        Err(Unwritten::Failed(error)) => Err(beadroll_git::IoError::bare(&error).into()),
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
}
