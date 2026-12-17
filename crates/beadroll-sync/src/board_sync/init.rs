use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{
    BOARD_FORMAT, BOARD_KIND_CURRENT, BoardManifest, board_store_id, is_valid_board_alias,
    is_valid_board_handle, is_valid_board_kind, is_valid_board_prefix, is_valid_board_ref,
};
use beadroll_git::{
    Deadline, EndpointCheck, ObjectFormat, Oid, display_remote_text, verify_detached_endpoint,
};
use beadroll_store::{
    AliasChoice, BoardBinding, BoardMeta, BoardRegistry, BoardStore, InstallOutcome,
    InstallRequest, PublishedState, SetDefault, Settings, StagedBoardDir, Workspace, hex_token,
    validate_board_ssh_command,
};

use super::probe::{mint_board_replica, probe_ls_remote, reset_bare_repo, utc_now};
use crate::error::Error;
use crate::link::{
    BoardManifestPolicy, BoardPushResult, Link, StagedBoardLinkSpec, SyncDirection, init_bare_repo,
    map_endpoint_error,
};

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

struct InitProbe {
    verified_remote: String,
    verified_endpoint: String,
    chosen_format: ObjectFormat,
}

fn probe_for_init(
    settings: &Settings,
    staged: &StagedBoardDir,
    req: &BoardInitRequest,
) -> Result<InitProbe, Error> {
    let initial_format = req.object_format.unwrap_or(ObjectFormat::Sha1);
    init_bare_repo(&settings.git, &staged.sync_git_dir(), initial_format)?;
    let verified = verify_detached_endpoint(
        &settings.git,
        &staged.sync_git_dir(),
        OsStr::new(&req.remote),
        EndpointCheck::Initial {
            caller_cwd: &req.caller_cwd,
        },
        req.ssh_command.as_deref().map(OsStr::new),
    )
    .map_err(map_endpoint_error)?;
    let probe = probe_ls_remote(
        &verified.env,
        verified.remote_name(),
        None,
        settings.net_timeout,
        &verified.remote,
    )?;
    if probe.exact_ref(&req.ref_name).is_some() {
        let shown = display_remote_text(OsStr::new(&verified.remote));
        return Err(Error::Validation(format!(
            "{} already exists on {shown}; run `bead board join` instead",
            req.ref_name
        )));
    }
    let chosen_format = match probe.detected_format {
        Some(remote_fmt) => {
            if let Some(requested) = req.object_format
                && requested != remote_fmt
            {
                return Err(Error::Store(beadroll_store::Error::Config(format!(
                    "board remote uses {remote_fmt} object format, not {requested}"
                ))));
            }
            remote_fmt
        }
        None => initial_format,
    };
    let verified_remote = verified.remote.clone();
    let verified_endpoint = verified.endpoint.clone();
    let _ = verified.finish();
    if chosen_format != initial_format {
        reset_bare_repo(&settings.git, &staged.sync_git_dir(), chosen_format)?;
    }
    Ok(InitProbe {
        verified_remote,
        verified_endpoint,
        chosen_format,
    })
}

fn push_initial_commit(
    settings: &Arc<Settings>,
    staged: &StagedBoardDir,
    probe: &InitProbe,
    manifest: &BoardManifest,
    req: &BoardInitRequest,
) -> Result<Oid, Error> {
    let ws = Workspace::open_board(
        Arc::clone(settings),
        &manifest.workspace,
        staged.path().to_path_buf(),
    )?;
    let mut link = Link::new_board_staged(StagedBoardLinkSpec {
        ws: &ws,
        staged,
        ref_name: &req.ref_name,
        remote_raw: &probe.verified_remote,
        expected_endpoint: &probe.verified_endpoint,
        ssh_command: req.ssh_command.as_deref(),
        object_format: probe.chosen_format,
        direction: SyncDirection::Exchange,
        policy: BoardManifestPolicy::Pinned {
            kind: manifest.kind.clone(),
            workspace: manifest.workspace.clone(),
            prefix: manifest.prefix.clone(),
        },
    })?;
    link.prepare_board_repository()?;
    let tree = link.build_initial_board_tree(manifest)?;
    let commit = link.build_board_commit(None, &tree, "init")?;
    match link.push_board_commit(&commit, None) {
        BoardPushResult::Ok => {
            let _ = link.keep_published_board(&commit);
            Ok(commit)
        }
        BoardPushResult::Rejected => Err(Error::SyncConflict(format!(
            "{} was created concurrently on {}; run `bead board join` instead",
            req.ref_name,
            link.url_text()
        ))),
        BoardPushResult::Refused { message } => {
            if let Some(hint) = link.format_mismatch_hint() {
                return Err(Error::Store(beadroll_store::Error::Config(hint)));
            }
            Err(Error::RemoteRefused(format!(
                "the remote refuses creating {}: {message}",
                req.ref_name
            )))
        }
        BoardPushResult::Uncertain { message, error } => {
            if let Some(hint) = link.format_mismatch_hint() {
                return Err(Error::Store(beadroll_store::Error::Config(hint)));
            }
            Err(error.unwrap_or_else(|| {
                Error::RemoteUnreachable(format!(
                    "could not confirm board initialization on {}: {message}",
                    link.url_text()
                ))
            }))
        }
        BoardPushResult::FailedBeforeStart(error) => Err(error),
    }
}

pub fn init_board(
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
    let probe = probe_for_init(&settings, &staged, &req)?;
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
        object_format: probe.chosen_format,
        ref_name: req.ref_name.clone(),
        remote: probe.verified_remote.clone(),
        endpoint: probe.verified_endpoint.clone(),
        ssh_command: req.ssh_command.clone(),
    };
    // Validate the full binding (including serialized size) BEFORE creating the remote ref.
    binding.validate_serialized()?;
    let commit = push_initial_commit(&settings, &staged, &probe, &manifest, &req)?;

    let meta = BoardMeta {
        last_sync: Some(utc_now(&settings.clock)),
        published_state: Some(PublishedState::empty_for(&binding)),
    };
    // Once the remote board ref has been created, use a short uncancelled install budget so
    // late interruption finishes local registration instead of leaving an unattached board.
    let install_deadline = Deadline::after(Duration::from_secs(5));
    let outcome = staged
        .install(
            Arc::clone(&settings),
            InstallRequest {
                binding: &binding,
                meta: &meta,
                alias: alias_choice(req.alias.as_deref(), &probe.verified_remote),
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

fn attach_created_board_hint(err: beadroll_store::Error, ref_name: &str) -> Error {
    let hint = format!(
        " ({ref_name} was already created on the remote; run `bead board join` to attach it)"
    );
    match err {
        beadroll_store::Error::Config(msg) => {
            Error::Store(beadroll_store::Error::Config(format!("{msg}{hint}")))
        }
        beadroll_store::Error::Validation(msg) => {
            Error::Store(beadroll_store::Error::Validation(format!("{msg}{hint}")))
        }
        beadroll_store::Error::Io(io) => {
            Error::Store(beadroll_store::Error::io_message(format!("{io}{hint}")))
        }
        other => other.into(),
    }
}
