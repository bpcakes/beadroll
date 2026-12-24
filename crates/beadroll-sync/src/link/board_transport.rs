use beadroll_git::ObjectFormat;
use beadroll_store::{BoardStore, BoardTransportLock, Settings, StagedBoardDir};

use super::board_probe::{StagedProbe, probe_staged_remote, reset_bare_repo};
use super::{Link, SyncDirection, verify_or_rebuild_board_sync_git};
use crate::board_sync::remote::BoardRemote;
use crate::board_sync::transport::{Address, Found, Sought, StagedBoard, Transport};
use crate::error::Error;

/// Boards on refs of git repositories.
pub(crate) struct Git;

fn format_for_a_new_board(
    probe: &StagedProbe,
    ref_name: &str,
    requested: Option<ObjectFormat>,
) -> Result<ObjectFormat, Error> {
    if probe.advertised.exact_ref(ref_name).is_some() {
        return Err(Error::Validation(format!(
            "{ref_name} already exists on {}; run `bead board join` instead",
            probe.display_remote()
        )));
    }
    match (probe.advertised.detected_format, requested) {
        (Some(remote), Some(requested)) if remote != requested => {
            Err(Error::Store(beadroll_store::Error::Config(format!(
                "board remote uses {remote} object format, not {requested}"
            ))))
        }
        (Some(remote), _) => Ok(remote),
        (None, requested) => Ok(requested.unwrap_or(ObjectFormat::Sha1)),
    }
}

impl Transport for Git {
    fn find(
        &self,
        settings: &Settings,
        staged: &StagedBoardDir,
        address: &Address<'_>,
        sought: Sought,
    ) -> Result<Found, Error> {
        // Only every ref together tells the format of a repository without the one sought.
        let (assumed, target) = match sought {
            Sought::Board => (ObjectFormat::Sha1, Some(address.ref_name)),
            Sought::BoundBoard(bound) => (bound, Some(address.ref_name)),
            Sought::Vacancy(requested) => (requested.unwrap_or(ObjectFormat::Sha1), None),
        };
        let probe = probe_staged_remote(settings, staged, assumed, address, target)?;
        let object_format = match sought {
            Sought::Board | Sought::BoundBoard(_) => probe.existing_format(address.ref_name)?,
            Sought::Vacancy(requested) => {
                format_for_a_new_board(&probe, address.ref_name, requested)?
            }
        };
        let (remote, endpoint) = probe.finish();
        if object_format != assumed && !matches!(sought, Sought::BoundBoard(_)) {
            reset_bare_repo(&settings.git, &staged.sync_git_dir(), object_format)?;
        }
        Ok(Found {
            remote,
            endpoint,
            object_format,
        })
    }

    fn open_staged<'a>(
        &'a self,
        spec: StagedBoard<'a>,
    ) -> Result<Box<dyn BoardRemote + 'a>, Error> {
        Ok(Box::new(Link::new_board_staged(spec)?))
    }

    fn open<'a>(
        &'a self,
        transport_lock: &'a BoardTransportLock<'a>,
        direction: SyncDirection,
    ) -> Result<Box<dyn BoardRemote + 'a>, Error> {
        Ok(Box::new(Link::new_board(transport_lock, direction)?))
    }

    fn adopt(
        &self,
        store: &BoardStore,
        found: &Found,
        ssh_command: Option<&str>,
    ) -> Result<(), Error> {
        verify_or_rebuild_board_sync_git(
            &store.workspace().settings,
            &store.sync_git_dir(),
            found.object_format,
            &found.remote,
            &found.endpoint,
            ssh_command,
        )
    }
}
