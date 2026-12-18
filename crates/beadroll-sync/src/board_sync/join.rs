use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{BOARD_FORMAT, BOARD_KIND_CURRENT, BoardManifest, board_store_id};
use beadroll_git::{
    Deadline, EndpointCheck, ObjectFormat, Oid, display_remote_text, verify_detached_endpoint,
};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, ForceMode, InstallOutcome, InstallRequest, PublishedPin,
    PublishedState, ReattachOutcome, ReattachRebind, ReattachRequest, SetDefault, Settings,
    StagedBoardDir, Workspace,
};

use super::init::{alias_choice, preflight_board_args};
use super::merge::{BoardMergeAcc, BoardMergeScope, merge_board_segments};
use super::probe::{mint_board_replica, probe_ls_remote, reset_bare_repo, utc_now};
use super::pull::pull_board;
use crate::board_tx::BoardStateValidator;
use crate::error::Error;
use crate::link::{
    BoardManifestPolicy, Link, StagedBoardLinkSpec, SyncDirection, init_bare_repo,
    map_endpoint_error, verify_or_rebuild_board_sync_git,
};

const MAX_REATTACH_RETRIES: usize = 4;
const REATTACH_VERIFY_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct BoardJoinRequest {
    pub remote: String,
    pub caller_cwd: PathBuf,
    pub alias: Option<String>,
    pub alias_handle: Option<String>,
    pub ref_name: String,
    pub expected_kind: String,
    pub ssh_command: Option<String>,
    pub set_default: SetDefault,
    pub force: ForceMode,
    pub lock_deadline: Deadline,
}

#[derive(Debug)]
pub struct BoardJoinOutcome {
    pub store: Box<BoardStore>,
    pub alias: String,
    pub binding: BoardBinding,
    pub reattached: bool,
    pub pulled: i64,
    pub tip: Oid,
    pub warnings: Vec<String>,
}

struct StagedJoinFetch {
    tip: Oid,
    manifest: BoardManifest,
    binding: BoardBinding,
    meta: BoardMeta,
    pulled: i64,
    detected_format: ObjectFormat,
    verified_remote: String,
    verified_endpoint: String,
}

fn fetch_and_merge_staged(
    settings: &Arc<Settings>,
    staged: &StagedBoardDir,
    req: &BoardJoinRequest,
    expected_kind: String,
) -> Result<StagedJoinFetch, Error> {
    init_bare_repo(&settings.git, &staged.sync_git_dir(), ObjectFormat::Sha1)?;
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
        Some(&req.ref_name),
        settings.net_timeout,
        &verified.remote,
    )?;
    let Some(ref_oid) = probe.exact_ref(&req.ref_name) else {
        let shown = display_remote_text(OsStr::new(&verified.remote));
        return Err(Error::ManifestMissing(format!(
            "{} does not exist on {shown}",
            req.ref_name
        )));
    };
    let detected_format = ref_oid.format();
    let verified_remote = verified.remote.clone();
    let verified_endpoint = verified.endpoint.clone();
    let _ = verified.finish();
    if detected_format != ObjectFormat::Sha1 {
        reset_bare_repo(&settings.git, &staged.sync_git_dir(), detected_format)?;
    }

    let ws = Workspace::open_board(
        Arc::clone(settings),
        "board-probe",
        staged.path().to_path_buf(),
    )?;
    let mut link = Link::new_board_staged(StagedBoardLinkSpec {
        ws: &ws,
        staged,
        ref_name: &req.ref_name,
        remote_raw: &verified_remote,
        expected_endpoint: &verified_endpoint,
        ssh_command: req.ssh_command.as_deref(),
        object_format: detected_format,
        direction: SyncDirection::PullOnly,
        policy: BoardManifestPolicy::Discover { expected_kind },
    })?;
    let Some(tip) = link.fetch()? else {
        return Err(Error::ManifestMissing(format!(
            "{} disappeared from {}",
            req.ref_name,
            link.url_text()
        )));
    };
    let manifest = link.board_manifest().cloned().ok_or_else(|| {
        Error::ManifestMissing(format!(
            "{} on {} has no readable board manifest",
            req.ref_name,
            link.url_text()
        ))
    })?;
    let listing = link.listing(&tip)?;
    let replica = mint_board_replica(&link.listed_board_replicas())?;
    let binding = build_joined_binding(
        req,
        &manifest,
        staged.generation(),
        replica,
        detected_format,
        &verified_remote,
        &verified_endpoint,
    );
    let mut merge_acc = BoardMergeAcc::default();
    let merge = merge_board_segments(
        &mut link,
        &tip,
        &binding,
        &listing,
        BoardMergeScope::AllReplicas,
        &mut merge_acc,
    )?;
    let meta = BoardMeta {
        last_sync: Some(utc_now(&settings.clock)),
        published_state: Some(merge.published_state),
    };
    Ok(StagedJoinFetch {
        tip,
        manifest,
        binding,
        meta,
        pulled: merge_acc.pulled,
        detected_format,
        verified_remote,
        verified_endpoint,
    })
}

fn build_joined_binding(
    req: &BoardJoinRequest,
    manifest: &BoardManifest,
    generation: &str,
    replica: beadroll_core::id::ReplicaId,
    object_format: ObjectFormat,
    verified_remote: &str,
    verified_endpoint: &str,
) -> BoardBinding {
    BoardBinding {
        format: BOARD_FORMAT,
        kind: manifest.kind.clone(),
        store_id: board_store_id(&req.ref_name, &manifest.workspace),
        generation: generation.to_owned(),
        binding_epoch: 1,
        replica,
        workspace: manifest.workspace.clone(),
        prefix: manifest.prefix.clone(),
        object_format,
        ref_name: req.ref_name.clone(),
        remote: verified_remote.to_owned(),
        endpoint: verified_endpoint.to_owned(),
        ssh_command: req.ssh_command.clone(),
    }
}

fn verify_endpoint_in_retained_store(
    settings: &Arc<Settings>,
    dir: &str,
    expected: &BoardBinding,
    fetched: &StagedJoinFetch,
    ssh_command: Option<&str>,
    effective_deadline: Deadline,
) -> Result<Option<Box<BoardBinding>>, Error> {
    let cancel = settings.git.cancellation().map(Arc::as_ref);
    let store = BoardStore::open(Arc::clone(settings), dir, &expected.generation)?;
    let lock_deadline = effective_deadline.min(Deadline::after(REATTACH_VERIFY_LOCK_TIMEOUT));
    let transport_lock = store.lock_transport(lock_deadline, cancel)?;
    if transport_lock.binding() != expected {
        return Ok(Some(Box::new(transport_lock.binding().clone())));
    }
    let sync_git = store.sync_git_dir();
    verify_or_rebuild_board_sync_git(
        settings,
        &sync_git,
        expected.object_format,
        &fetched.verified_remote,
        &fetched.verified_endpoint,
        ssh_command,
    )?;
    Ok(None)
}

fn reattach_on_join(
    settings: &Arc<Settings>,
    dir: &str,
    mut retained: Box<BoardBinding>,
    fetched: &StagedJoinFetch,
    req: &BoardJoinRequest,
    effective_deadline: Deadline,
) -> Result<BoardJoinOutcome, Error> {
    let cancel = settings.git.cancellation().map(Arc::as_ref);
    for _ in 0..MAX_REATTACH_RETRIES {
        verify_retained_identity(
            &retained,
            &fetched.manifest,
            &req.ref_name,
            fetched.detected_format,
        )?;
        if let Some(updated) = verify_endpoint_in_retained_store(
            settings,
            dir,
            &retained,
            fetched,
            req.ssh_command.as_deref(),
            effective_deadline,
        )? {
            retained = updated;
            continue;
        }
        // Install an empty PublishedState for the target pin so unlocked staged fetch output can
        // never override a newer rollback observation; the serialized pull_board immediately below
        // populates confirmed digests under transport.lock -> ws.lock.
        let empty_published = PublishedState {
            pin: PublishedPin {
                endpoint: fetched.verified_endpoint.clone(),
                ssh_command: req.ssh_command.clone(),
                ref_name: retained.ref_name.clone(),
                workspace: retained.workspace.clone(),
            },
            segments: BTreeMap::new(),
        };
        let rebind = Some(ReattachRebind {
            remote: &fetched.verified_remote,
            endpoint: &fetched.verified_endpoint,
            ssh_command: req.ssh_command.as_deref(),
            published_state: Some(empty_published),
            force_uncertain: req.force,
        });
        match beadroll_store::reattach_retained_store(
            Arc::clone(settings),
            ReattachRequest {
                dir_name: dir,
                expected_binding: &retained,
                rebind,
                alias: alias_choice(req.alias.as_deref(), &fetched.verified_remote),
                alias_handle: req.alias_handle.clone(),
                set_default: req.set_default,
                deadline: effective_deadline,
                cancel,
            },
        )? {
            ReattachOutcome::Attached { store, alias } => {
                return match pull_board(&store, &mut BoardStateValidator::new(), req.lock_deadline)
                {
                    Ok(pulled) => Ok(BoardJoinOutcome {
                        store,
                        alias,
                        binding: pulled.binding,
                        reattached: true,
                        pulled: pulled.pulled,
                        tip: pulled.tip,
                        warnings: Vec::new(),
                    }),
                    Err(err) if err.interrupted() => Err(err),
                    Err(err) => {
                        let binding = store.initial_binding().clone();
                        Ok(BoardJoinOutcome {
                            store,
                            alias: alias.clone(),
                            binding,
                            reattached: true,
                            pulled: 0,
                            tip: fetched.tip.clone(),
                            warnings: vec![format!(
                                "reattached board store under alias {alias:?}, but refreshing \
                                 from remote failed: {err}"
                            )],
                        })
                    }
                };
            }
            ReattachOutcome::StaleBinding { observed } => {
                retained = observed;
            }
        }
    }
    Err(Error::SyncConflict(
        "retained board binding changed concurrently during join; retry the command".to_owned(),
    ))
}

pub fn join_board(
    settings: Arc<Settings>,
    req: BoardJoinRequest,
) -> Result<BoardJoinOutcome, Error> {
    let expected_kind = if req.expected_kind.is_empty() {
        BOARD_KIND_CURRENT.to_owned()
    } else {
        req.expected_kind.clone()
    };
    preflight_board_args(
        &settings,
        &req.ref_name,
        &expected_kind,
        req.alias.as_deref(),
        req.alias_handle.as_deref(),
        req.ssh_command.as_deref(),
    )?;
    let effective_deadline = req.lock_deadline.min(settings.git.deadline());
    let cancel = settings.git.cancellation().map(Arc::as_ref);
    let staged = StagedBoardDir::begin(&settings, effective_deadline, cancel)?;
    let fetched = fetch_and_merge_staged(&settings, &staged, &req, expected_kind)?;
    let install = staged.install(
        Arc::clone(&settings),
        InstallRequest {
            binding: &fetched.binding,
            meta: &fetched.meta,
            alias: alias_choice(req.alias.as_deref(), &fetched.verified_remote),
            alias_handle: req.alias_handle.clone(),
            set_default: req.set_default,
            deadline: effective_deadline,
            cancel,
        },
    )?;
    match install {
        InstallOutcome::Installed { store, alias } => Ok(BoardJoinOutcome {
            store,
            alias,
            binding: fetched.binding,
            reattached: false,
            pulled: fetched.pulled,
            tip: fetched.tip,
            warnings: Vec::new(),
        }),
        InstallOutcome::RetainedStoreExists { dir, binding } => {
            reattach_on_join(&settings, &dir, binding, &fetched, &req, effective_deadline)
        }
    }
}

fn verify_retained_identity(
    retained: &BoardBinding,
    manifest: &BoardManifest,
    ref_name: &str,
    object_format: ObjectFormat,
) -> Result<(), Error> {
    if retained.kind != manifest.kind
        || retained.prefix != manifest.prefix
        || retained.workspace != manifest.workspace
        || retained.ref_name != ref_name
    {
        return Err(Error::WorkspaceMismatch {
            message: format!(
                "retained board store {:?} does not match remote manifest identity",
                retained.dir_name()
            ),
            found: beadroll_core::json::Value::from(manifest.workspace.clone()),
            adopt_eligible: false,
        });
    }
    if retained.object_format != object_format {
        return Err(Error::Store(beadroll_store::Error::Config(format!(
            "retained board store uses {} object format, but remote uses {object_format}",
            retained.object_format
        ))));
    }
    Ok(())
}
