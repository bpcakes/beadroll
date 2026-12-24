use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use beadroll_core::board::{
    BOARD_FORMAT, BOARD_KIND_CURRENT, BoardManifest, board_store_id, is_valid_board_alias,
    is_valid_board_handle, is_valid_board_kind, is_valid_board_prefix, is_valid_board_ref,
};
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat, Oid};
use beadroll_store::{
    AliasChoice, BoardBinding, BoardMeta, BoardRegistry, BoardStore, InstallOutcome,
    InstallRequest, PublishedState, SetDefault, Settings, StagedBoardDir, Workspace, hex_token,
    validate_board_ssh_command,
};

use super::ack::CLEANUP_LOCK_TIMEOUT;
use super::remote::BoardPushResult;
use super::transport::{Address, BoardManifestPolicy, Sought, StagedBoard, Transport};
use crate::error::Error;
use crate::link::{Git, SyncDirection};

#[derive(Debug)]
pub struct BoardInitRequest {
    pub remote: String,
    pub caller_cwd: PathBuf,
    pub alias: Option<String>,
    pub alias_handle: Option<String>,
    pub prefix: String,
    pub ref_name: String,
    pub kind: String,
    pub object_format: Option<ObjectFormat>,
    pub ssh_command: Option<String>,
    pub set_default: SetDefault,
    pub lock_deadline: Deadline,
}

#[derive(Debug)]
pub struct BoardInitOutcome {
    pub store: Box<BoardStore>,
    pub alias: String,
    pub binding: BoardBinding,
    pub tip: Oid,
}

pub(super) fn preflight_board_args(
    settings: &Settings,
    ref_name: &str,
    kind: &str,
    alias: Option<&str>,
    alias_handle: Option<&str>,
    ssh_command: Option<&str>,
) -> Result<(), Error> {
    if !is_valid_board_ref(ref_name) {
        return Err(Error::Store(beadroll_store::Error::Config(format!(
            "invalid board ref {ref_name:?}"
        ))));
    }
    if !is_valid_board_kind(kind) {
        return Err(Error::Store(beadroll_store::Error::Config(format!(
            "invalid board kind {kind:?}"
        ))));
    }
    if let Some(cmd) = ssh_command {
        validate_board_ssh_command(cmd)?;
    }
    if let Some(handle) = alias_handle
        && !is_valid_board_handle(handle)
    {
        return Err(Error::Store(beadroll_store::Error::Config(format!(
            "invalid board alias handle {handle:?}"
        ))));
    }
    let registry = BoardRegistry::read_and_cleanup(settings)?;
    if let Some(alias) = alias {
        if !is_valid_board_alias(alias) {
            return Err(Error::Store(beadroll_store::Error::Config(format!(
                "invalid board alias {alias:?}"
            ))));
        }
        if registry.boards.contains_key(alias) {
            return Err(Error::Store(beadroll_store::Error::Config(format!(
                "board alias {alias:?} is already registered"
            ))));
        }
    }
    Ok(())
}

pub(super) fn alias_choice<'a>(explicit: Option<&'a str>, remote: &'a str) -> AliasChoice<'a> {
    match explicit {
        Some(alias) => AliasChoice::Explicit(alias),
        None => AliasChoice::AutoFromRemote(remote),
    }
}

fn publish_first_version(
    by: &dyn Transport,
    settings: &Arc<Settings>,
    staged: &StagedBoardDir,
    binding: &BoardBinding,
    manifest: &BoardManifest,
) -> Result<Oid, Error> {
    let ref_name = &binding.ref_name;
    let ws = Workspace::open_board(
        Arc::clone(settings),
        &manifest.workspace,
        staged.path().to_path_buf(),
    )?;
    let mut remote = by.open_staged(StagedBoard {
        ws: &ws,
        staged,
        ref_name,
        remote_raw: &binding.remote,
        expected_endpoint: &binding.endpoint,
        ssh_command: binding.ssh_command.as_deref(),
        object_format: binding.object_format,
        direction: SyncDirection::Exchange,
        policy: BoardManifestPolicy::of(binding),
    })?;
    let empty = remote.stage_empty(manifest)?;
    let version = remote.commit(None, &empty)?;
    match remote.publish(&version, None) {
        BoardPushResult::Ok => {
            if settings.git.check().is_ok() {
                let _ = remote.keep(&version);
            }
            Ok(version)
        }
        BoardPushResult::Rejected => Err(Error::SyncConflict(format!(
            "{ref_name} was created concurrently on {}; run `bead board join` instead",
            remote.shown()
        ))),
        BoardPushResult::Refused { message } => {
            if let Some(hint) = remote.refusal_hint() {
                return Err(Error::Store(beadroll_store::Error::Config(hint)));
            }
            Err(Error::RemoteRefused(format!(
                "the remote refuses creating {ref_name}: {message}"
            )))
        }
        BoardPushResult::Uncertain { message, error } => {
            if let Some(hint) = remote.refusal_hint() {
                return Err(Error::Store(beadroll_store::Error::Config(hint)));
            }
            Err(error.unwrap_or_else(|| {
                Error::RemoteUnreachable(format!(
                    "could not confirm board initialization on {}: {message}",
                    remote.shown()
                ))
            }))
        }
        BoardPushResult::FailedBeforeStart(error) => Err(error),
    }
}

pub(crate) fn mint_board_replica(avoid: &BTreeSet<ReplicaId>) -> Result<ReplicaId, Error> {
    for _ in 0..1024 {
        let candidate = hex_token(8);
        if let Some(id) = ReplicaId::parse(&candidate)
            && !avoid.contains(&id)
        {
            return Ok(id);
        }
    }
    Err(Error::Validation(
        "could not mint a distinct board replica identifier".to_owned(),
    ))
}

pub fn init_board(
    settings: Arc<Settings>,
    req: BoardInitRequest,
) -> Result<BoardInitOutcome, Error> {
    init_board_by(&Git, settings, req)
}

pub(super) fn init_board_by(
    by: &dyn Transport,
    settings: Arc<Settings>,
    req: BoardInitRequest,
) -> Result<BoardInitOutcome, Error> {
    let kind = if req.kind.is_empty() {
        BOARD_KIND_CURRENT.to_owned()
    } else {
        req.kind.clone()
    };
    preflight_board_args(
        &settings,
        &req.ref_name,
        &kind,
        req.alias.as_deref(),
        req.alias_handle.as_deref(),
        req.ssh_command.as_deref(),
    )?;
    if !is_valid_board_prefix(&req.prefix) {
        return Err(Error::Store(beadroll_store::Error::Config(format!(
            "invalid board prefix {:?}",
            req.prefix
        ))));
    }
    let effective_deadline = req.lock_deadline.min(settings.git.deadline());
    let cancel = settings.git.cancellation().map(Arc::as_ref);
    let staged = StagedBoardDir::begin(&settings, effective_deadline, cancel)?;
    let address = Address {
        remote: &req.remote,
        ref_name: &req.ref_name,
        caller_cwd: &req.caller_cwd,
        ssh_command: req.ssh_command.as_deref(),
    };
    let found = by.find(
        &settings,
        &staged,
        &address,
        Sought::Vacancy(req.object_format),
    )?;
    let workspace_id = format!("board-{}", hex_token(12));
    let replica = mint_board_replica(&BTreeSet::new())?;
    let manifest = BoardManifest::with_kind(workspace_id.clone(), req.prefix.clone(), kind.clone())
        .map_err(|err| Error::Validation(err.to_string()))?;
    let binding = BoardBinding {
        format: BOARD_FORMAT,
        kind,
        store_id: board_store_id(&req.ref_name, &workspace_id),
        generation: staged.generation().to_owned(),
        binding_epoch: 1,
        replica,
        workspace: workspace_id,
        prefix: req.prefix.clone(),
        object_format: found.object_format,
        ref_name: req.ref_name.clone(),
        remote: found.remote,
        endpoint: found.endpoint,
        ssh_command: req.ssh_command.clone(),
    };
    // Validate the full binding (including serialized size) BEFORE creating the remote ref.
    binding.validate_serialized()?;
    let commit = publish_first_version(by, &settings, &staged, &binding, &manifest)?;

    let meta = BoardMeta {
        last_sync: Some(settings.clock.real_utc_stamp()),
        published_state: Some(PublishedState::empty_for(&binding)),
    };
    // Once the remote board ref has been created, use a short uncancelled install budget so
    // late interruption finishes local registration instead of leaving an unattached board.
    let install_deadline = Deadline::after(CLEANUP_LOCK_TIMEOUT);
    let outcome = staged
        .install(
            Arc::clone(&settings),
            InstallRequest {
                binding: &binding,
                meta: &meta,
                alias: alias_choice(req.alias.as_deref(), &binding.remote),
                alias_handle: req.alias_handle,
                set_default: req.set_default,
                deadline: install_deadline,
                cancel: None,
            },
        )
        .map_err(|err| attach_created_board_hint(err, &binding.ref_name))?;
    match outcome {
        InstallOutcome::Installed { store, alias } => Ok(BoardInitOutcome {
            store,
            alias,
            binding,
            tip: commit,
        }),
        InstallOutcome::RetainedStoreExists { dir, .. } => Err(Error::SyncConflict(format!(
            "unexpected retained board store {dir:?} matched freshly minted workspace"
        ))),
    }
}

pub(super) fn attach_created_board_hint(err: beadroll_store::Error, ref_name: &str) -> Error {
    Error::WithHint {
        source: Box::new(err.into()),
        hint: format!(
            "{ref_name} was already created on the remote; run `bead board join` to attach it"
        ),
    }
}
