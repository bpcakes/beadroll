use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_git::{
    Cancel, Deadline, EndpointCheck, Oid, display_remote_text, verify_detached_endpoint,
};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, ForceMode, PublishedPin, PublishedState, Settings,
    StagedBoardDir, Workspace,
};

use super::probe::{init_bare_repo, probe_ls_remote, published_state_from_listing, utc_now};
use crate::error::Error;
use crate::link::{
    BoardManifestPolicy, Link, StagedBoardLinkSpec, SyncDirection, map_endpoint_error,
};

const MAX_REBIND_RETRIES: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SshCommandUpdate {
    Keep,
    Set(String),
    Clear,
}

#[derive(Debug)]
pub struct BoardRebindRequest {
    pub alias: String,
    pub new_remote: String,
    pub caller_cwd: PathBuf,
    pub ssh_command: SshCommandUpdate,
    pub force: ForceMode,
    pub lock_deadline: Deadline,
    pub cancel: Option<Arc<Cancel>>,
}

#[derive(Debug)]
pub struct BoardRebindOutcome {
    pub binding: BoardBinding,
    pub tip: Oid,
}

struct RebindProbe {
    verified_remote: String,
    verified_endpoint: String,
    target_ssh: Option<String>,
    tip: Oid,
    published_state: PublishedState,
}

fn probe_rebind_target(
    settings: &Arc<Settings>,
    observed: &BoardBinding,
    new_remote: &str,
    caller_cwd: &Path,
    target_ssh: Option<String>,
    lock_deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<RebindProbe, Error> {
    let staged = StagedBoardDir::begin(settings, lock_deadline, cancel)?;
    init_bare_repo(
        &settings.git,
        &staged.sync_git_dir(),
        observed.object_format,
    )?;
    let verified = verify_detached_endpoint(
        &settings.git,
        &staged.sync_git_dir(),
        OsStr::new(new_remote),
        EndpointCheck::Initial { caller_cwd },
        target_ssh.as_deref().map(OsStr::new),
    )
    .map_err(map_endpoint_error)?;
    let ls = probe_ls_remote(
        &verified.env,
        verified.remote_name(),
        Some(&observed.ref_name),
        settings.net_timeout,
        &verified.remote,
    )?;
    let Some(ref_oid) = ls.exact_ref(&observed.ref_name) else {
        let shown = display_remote_text(OsStr::new(&verified.remote));
        return Err(Error::ManifestMissing(format!(
            "{} does not exist on {shown}",
            observed.ref_name
        )));
    };
    if ref_oid.format() != observed.object_format {
        return Err(Error::Store(beadroll_store::Error::Config(format!(
            "new board remote uses {} object format, but this board is bound to {}",
            ref_oid.format(),
            observed.object_format
        ))));
    }
    let verified_remote = verified.remote.clone();
    let verified_endpoint = verified.endpoint.clone();
    let _ = verified.finish();

    let ws = Workspace::open_board(
        Arc::clone(settings),
        &observed.workspace,
        staged.path().to_path_buf(),
    )?;
    let mut link = Link::new_board_staged(StagedBoardLinkSpec {
        ws: &ws,
        staged: &staged,
        ref_name: &observed.ref_name,
        remote_raw: &verified_remote,
        expected_endpoint: &verified_endpoint,
        ssh_command: target_ssh.as_deref(),
        object_format: observed.object_format,
        direction: SyncDirection::PullOnly,
        policy: BoardManifestPolicy::Pinned {
            kind: observed.kind.clone(),
            workspace: observed.workspace.clone(),
            prefix: observed.prefix.clone(),
        },
    })?;
    let Some(tip) = link.fetch()? else {
        return Err(Error::ManifestMissing(format!(
            "{} disappeared from {}",
            observed.ref_name,
            link.url_text()
        )));
    };
    let listing = link.listing(&tip)?;
    let pin = PublishedPin {
        endpoint: verified_endpoint.clone(),
        ssh_command: target_ssh.clone(),
        ref_name: observed.ref_name.clone(),
        workspace: observed.workspace.clone(),
    };
    let published_state = published_state_from_listing(&mut link, &tip, &listing, pin)?;
    drop(link);
    drop(staged);
    Ok(RebindProbe {
        verified_remote,
        verified_endpoint,
        target_ssh,
        tip,
        published_state,
    })
}

pub fn rebind_board(
    settings: Arc<Settings>,
    req: BoardRebindRequest,
) -> Result<BoardRebindOutcome, Error> {
    let store = BoardStore::open_alias(Arc::clone(&settings), &req.alias)?;
    let mut observed = store.initial_binding().clone();

    for _ in 0..MAX_REBIND_RETRIES {
        let target_ssh = match &req.ssh_command {
            SshCommandUpdate::Keep => observed.ssh_command.clone(),
            SshCommandUpdate::Set(cmd) => Some(cmd.clone()),
            SshCommandUpdate::Clear => None,
        };
        let probe = probe_rebind_target(
            &settings,
            &observed,
            &req.new_remote,
            &req.caller_cwd,
            target_ssh,
            req.lock_deadline,
            req.cancel.as_deref(),
        )?;

        let mut transport_lock = store.lock_transport(req.lock_deadline, req.cancel.as_deref())?;
        let mut ws_lock = store.lock_ws(req.lock_deadline, req.cancel.as_deref())?;
        let current = ws_lock.binding().clone();
        if current.generation != observed.generation
            || current.binding_epoch != observed.binding_epoch
            || current.endpoint != observed.endpoint
            || current.ssh_command != observed.ssh_command
        {
            observed = current;
            drop(ws_lock);
            drop(transport_lock);
            continue;
        }

        // Verify the new endpoint inside the store's actual sync.git so final-dir includeIf
        // rules are checked before replacing binding.json.
        let sync_git = store.sync_git_dir();
        if !["HEAD", "config", "objects", "refs"]
            .iter()
            .all(|part| sync_git.join(part).exists())
        {
            init_bare_repo(&settings.git, &sync_git, current.object_format)?;
        }
        let verified_actual = verify_detached_endpoint(
            &settings.git,
            &sync_git,
            OsStr::new(&probe.verified_remote),
            EndpointCheck::Pinned {
                expected_endpoint: &probe.verified_endpoint,
            },
            probe.target_ssh.as_deref().map(OsStr::new),
        )
        .map_err(map_endpoint_error)?;
        let _ = verified_actual.finish();

        let next_epoch = current.binding_epoch.checked_add(1).ok_or_else(|| {
            Error::Store(beadroll_store::Error::Config(
                "board binding_epoch overflowed u64::MAX".to_owned(),
            ))
        })?;
        let mut next_binding = current;
        next_binding.binding_epoch = next_epoch;
        next_binding.remote = probe.verified_remote;
        next_binding.endpoint = probe.verified_endpoint;
        next_binding.ssh_command = probe.target_ssh;
        let next_meta = BoardMeta {
            last_sync: Some(utc_now(&settings.clock)),
            published_state: Some(probe.published_state),
        };
        ws_lock.commit_rebind(
            &mut transport_lock,
            next_binding.clone(),
            &next_meta,
            req.force,
        )?;
        return Ok(BoardRebindOutcome {
            binding: next_binding,
            tip: probe.tip,
        });
    }

    Err(Error::SyncConflict(
        "board binding changed concurrently during rebind; retry the command".to_owned(),
    ))
}
