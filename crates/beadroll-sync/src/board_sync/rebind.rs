use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use beadroll_git::{
    Deadline, EndpointCheck, IoError, Oid, display_remote_text, verify_detached_endpoint,
};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardRegistryLock, BoardStore, FileKey, ForceMode, PublishedPin,
    PublishedState, Settings, StagedBoardDir, Workspace, layout, validate_board_ssh_command,
};

use super::probe::{probe_ls_remote, published_state_from_listing, utc_now};
use crate::error::Error;
use crate::link::{
    BoardManifestPolicy, Link, StagedBoardLinkSpec, SyncDirection, ensure_bare_repo,
    init_bare_repo, map_endpoint_error,
};

const MAX_REBIND_RETRIES: usize = 4;
const REBIND_STORE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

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
    effective_deadline: Deadline,
) -> Result<RebindProbe, Error> {
    let cancel = settings.git.cancellation().map(Arc::as_ref);
    let staged = StagedBoardDir::begin(settings, effective_deadline, cancel)?;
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

fn binding_drifted(current: &BoardBinding, observed: &BoardBinding) -> bool {
    current.generation != observed.generation
        || current.binding_epoch != observed.binding_epoch
        || current.endpoint != observed.endpoint
        || current.ssh_command != observed.ssh_command
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MetaSnapshot {
    key: Option<FileKey>,
    bytes: Option<Vec<u8>>,
}

fn read_meta_snapshot(store_dir: &Path) -> Result<MetaSnapshot, Error> {
    let path = store_dir.join(layout::META);
    let key = FileKey::of(&path);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(IoError::at(&err, &path).into()),
    };
    Ok(MetaSnapshot { key, bytes })
}

enum RebindStep {
    Committed(BoardRebindOutcome),
    Retry {
        binding: BoardBinding,
        meta: MetaSnapshot,
    },
}

fn verify_and_commit_rebind(
    settings: &Arc<Settings>,
    req: &BoardRebindRequest,
    store: &BoardStore,
    observed: &BoardBinding,
    observed_meta: &MetaSnapshot,
    probe: RebindProbe,
    effective_deadline: Deadline,
) -> Result<RebindStep, Error> {
    let cancel = settings.git.cancellation().map(Arc::as_ref);
    // Strict lock order: registry.lock -> bounded transport.lock -> ws.lock.
    let reg_lock = BoardRegistryLock::acquire(settings, effective_deadline, cancel)?;
    let registry = reg_lock.load()?;
    let Some(entry) = registry.boards.get(&req.alias) else {
        return Err(Error::Store(beadroll_store::Error::NotJoined(format!(
            "board alias {:?} is no longer registered",
            req.alias
        ))));
    };
    if entry.dir != store.dir_name() || entry.generation != observed.generation {
        return Err(Error::Store(beadroll_store::Error::NotJoined(format!(
            "board alias {:?} now refers to a different board store",
            req.alias
        ))));
    }

    let store_deadline = effective_deadline.min(Deadline::after(REBIND_STORE_LOCK_TIMEOUT));
    let mut transport_lock = store.lock_transport(store_deadline, cancel)?;
    let current = transport_lock.binding().clone();
    if binding_drifted(&current, observed) {
        return Ok(RebindStep::Retry {
            binding: current,
            meta: read_meta_snapshot(store.dir())?,
        });
    }

    // Verify inside the store's actual sync.git under transport.lock BEFORE acquiring ws.lock.
    let sync_git = store.sync_git_dir();
    ensure_bare_repo(&settings.git, &sync_git, current.object_format)?;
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

    let mut ws_lock = store.lock_ws(store_deadline, cancel)?;
    let ws_current = ws_lock.binding().clone();
    let current_meta = read_meta_snapshot(store.dir())?;
    if binding_drifted(&ws_current, observed) || current_meta != *observed_meta {
        return Ok(RebindStep::Retry {
            binding: ws_current,
            meta: current_meta,
        });
    }

    let next_epoch = ws_current.binding_epoch.checked_add(1).ok_or_else(|| {
        Error::Store(beadroll_store::Error::Config(
            "board binding_epoch overflowed u64::MAX".to_owned(),
        ))
    })?;
    let mut next_binding = ws_current;
    next_binding.binding_epoch = next_epoch;
    next_binding.remote = probe.verified_remote;
    next_binding.endpoint = probe.verified_endpoint;
    next_binding.ssh_command = probe.target_ssh;
    next_binding.validate_serialized()?;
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
    Ok(RebindStep::Committed(BoardRebindOutcome {
        binding: next_binding,
        tip: probe.tip,
    }))
}

pub fn rebind_board(
    settings: Arc<Settings>,
    req: BoardRebindRequest,
) -> Result<BoardRebindOutcome, Error> {
    if let SshCommandUpdate::Set(cmd) = &req.ssh_command {
        validate_board_ssh_command(cmd)?;
    }
    let effective_deadline = req.lock_deadline.min(settings.git.deadline());
    let store = BoardStore::open_alias(Arc::clone(&settings), &req.alias)?;
    let mut observed = store.initial_binding().clone();
    let mut observed_meta = read_meta_snapshot(store.dir())?;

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
            effective_deadline,
        )?;
        match verify_and_commit_rebind(
            &settings,
            &req,
            &store,
            &observed,
            &observed_meta,
            probe,
            effective_deadline,
        )? {
            RebindStep::Committed(outcome) => return Ok(outcome),
            RebindStep::Retry { binding, meta } => {
                observed = binding;
                observed_meta = meta;
            }
        }
    }

    Err(Error::SyncConflict(
        "board binding changed concurrently during rebind; retry the command".to_owned(),
    ))
}
