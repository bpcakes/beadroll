use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_store::Workspace;
use beadroll_sync::synchronise_into;

use super::{Context, Failure, Outcome};

pub(crate) enum ActiveWorkspace<'a> {
    Original(&'a Workspace),
    Adopted(Box<Workspace>),
}

impl ActiveWorkspace<'_> {
    pub(crate) fn as_ref(&self) -> &Workspace {
        match self {
            ActiveWorkspace::Original(ws) => ws,
            ActiveWorkspace::Adopted(ws) => ws,
        }
    }

    pub(crate) fn into_adopted(self) -> Option<Workspace> {
        match self {
            ActiveWorkspace::Original(_) => None,
            ActiveWorkspace::Adopted(ws) => Some(*ws),
        }
    }
}

pub(crate) struct ReadSync<'a> {
    pub(crate) ws: ActiveWorkspace<'a>,
    pub(crate) note: String,
}

pub(crate) fn sync_for_read<'a>(
    ws: &'a Workspace,
    remote: Option<&OsStr>,
) -> Result<ReadSync<'a>, Failure> {
    let endpoint = ws.endpoint(remote)?;
    let Some(endpoint) = endpoint.filter(|ep| !ep.url.is_empty()) else {
        return Ok(ReadSync {
            ws: ActiveWorkspace::Original(ws),
            note:
                "Sync skipped (NO_REMOTE): no coordination remote configured; showing local state"
                    .to_owned(),
        });
    };
    let attempt = synchronise_into(ws, &endpoint);
    let active = match attempt.adopted {
        Some(adopted) => ActiveWorkspace::Adopted(Box::new(adopted)),
        None => ActiveWorkspace::Original(ws),
    };
    match attempt.outcome {
        Ok(synced) => Ok(ReadSync {
            ws: active,
            note: format!(
                "Synced: pulled {}, pushed {} event(s)",
                synced.pulled, synced.pushed
            ),
        }),
        Err(error) if is_fallback_sync_error(error.code()) => Ok(ReadSync {
            ws: active,
            note: format!(
                "Sync skipped ({}): {error}; showing local state",
                error.code().as_str()
            ),
        }),
        Err(error) => Err(error.into()),
    }
}

fn is_fallback_sync_error(code: Code) -> bool {
    matches!(
        code,
        Code::NoRemote | Code::RemoteUnreachable | Code::SyncConflict
    )
}

pub(crate) fn sync(ctx: &Context<'_>, remote: Option<&OsString>) -> Result<Outcome, Failure> {
    let remote = ctx.ws.endpoint(remote.map(OsString::as_os_str))?;
    let Some(remote) = remote.filter(|remote| !remote.url.is_empty()) else {
        return Err(Failure::new(
            Code::NoRemote,
            "no coordination remote known for this tracker: pass --remote",
        ));
    };
    let attempt = synchronise_into(ctx.ws, &remote);
    let synced = attempt.outcome?;
    let mut lines = vec![format!(
        "Synced with {}: pulled {}, pushed {} event(s)",
        remote.url.to_string_lossy(),
        synced.pulled,
        synced.pushed
    )];
    for renamed in &synced.renamed {
        lines.push(format!(
            "  renamed {} -> {} (created on machine {})",
            renamed.from, renamed.to, renamed.replica
        ));
    }
    for path in &synced.forked_journals {
        lines.push(format!(
            "  ! {path} differed from the published copy; ours was kept beside it and the \
             published copy used"
        ));
    }
    if synced.integrity > 0 {
        lines.push(format!(
            "  ! {} integrity problem(s); see `bead info`",
            synced.integrity
        ));
    }
    Ok(Outcome::new(synced, lines).in_workspace(attempt.adopted))
}

#[cfg(test)]
mod tests {
    use beadroll_core::json::Object;
    use beadroll_store::Workspace;
    use beadroll_test_support::{Machine, git};

    use super::sync;
    use crate::commands::{Context, OutputMode};
    use crate::testing::{actor, tracker, workspace};

    #[test]
    fn sync_returns_adopted_workspace_in_outcome_for_finalization() {
        let (sandbox, a) = tracker();
        a.bead(["create", "published"]);
        let b = Machine::new(&sandbox, "b");
        b.bead(["sync"]);
        let real_ws = workspace(&b, sandbox.origin(), &[]);
        let real_id = real_ws.id.clone();

        let moved = sandbox.root().join("moved-unit.git");
        git(
            [
                "clone",
                "--mirror",
                sandbox.origin().to_str().unwrap(),
                moved.to_str().unwrap(),
            ],
            None,
        );
        git(
            ["remote", "set-url", "origin", moved.to_str().unwrap()],
            Some(b.checkout()),
        );
        let mut derived_ws = Workspace::new(
            std::sync::Arc::clone(&real_ws.settings),
            "url-derived-unit",
            None,
            Some(moved.into_os_string()),
            Object::new(),
        )
        .expect("derived workspace");
        derived_ws.derived = Some(derived_ws.id.clone());

        let who = actor(&b);
        let ctx = Context::new(&derived_ws, &who, OutputMode::Json);
        let outcome = sync(&ctx, None).expect("sync adopts");
        assert_eq!(
            outcome.active_workspace.as_ref().map(|ws| ws.id.as_str()),
            Some(real_id.as_str()),
            "sync must hand adopted workspace to Outcome for note_unpublished"
        );
    }
}
