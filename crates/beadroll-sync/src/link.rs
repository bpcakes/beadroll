mod asked;
mod board;
mod board_cache;
mod board_manifest;
mod board_publish;
#[cfg(test)]
mod cancellation;
mod fetch;
mod helpers;
mod known;
mod merge;
mod origin;
mod publish;
mod read;
mod write;

pub(crate) use board::{
    BoardFetchDirtyState, BoardManifestPolicy, StagedBoardLinkSpec, board_sync_command,
};
pub(crate) use board_cache::{map_endpoint_error, verify_or_rebuild_board_sync_git};
pub(crate) use board_publish::{BoardBuiltTree, BoardPushResult, init_bare_repo};
pub(crate) use merge::MergeFacts;
pub use merge::MergeProgress;
pub(crate) use merge::Merged;
#[cfg(test)]
pub(crate) use merge::drop_probe as merge_drop_probe;
pub(crate) use publish::PublishFailure;
pub use publish::PublishMode;
#[cfg(test)]
pub(crate) use publish::check_publish_tree_budget_with_extras;
pub(crate) use write::BlobUse;

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use beadroll_core::json::Object;
use beadroll_git::{
    Env, IoError, ObjectFormat, Oid, sync_env, transport_config, transport_settings, with_settings,
};
use beadroll_store::{
    Endpoint, Memo, SyncMeta, Workspace, dir_entries, has_suffix, hex_token, layout, private_dir,
};

use crate::counts;
use crate::error::Error;
use crate::tx::Spent;

use self::board::{BoardLinkState, BoardTransportWitness};
use self::helpers::Helpers;
use self::known::KnownObjects;
use self::origin::one_repository;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalFormat {
    Tracker,
    Board,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncDirection {
    PullOnly,
    Exchange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushUrl {
    Rewrite,
    Explicit,
}

#[derive(Debug)]
pub(super) enum LinkKind<'a> {
    Tracker { sync_meta: SyncMeta },
    Board(Box<BoardLinkState<'a>>),
}

#[derive(Debug)]
pub struct Link<'a> {
    ws: &'a Workspace,
    endpoint: Endpoint,
    kind: LinkKind<'a>,
    direction: SyncDirection,
    remote_name: String,
    pub ref_name: String,
    pub git_dir: PathBuf,
    env: Env,
    object_format: Option<ObjectFormat>,
    pub(crate) last_error: String,
    pub(crate) remote_counts: HashMap<String, usize>,
    pub forks: Vec<String>,
    pub(crate) rebuilt: Option<String>,
    pub last_commit: Option<Oid>,
    helpers: Helpers,
    memo: Option<Memo>,
    known: KnownObjects,
    pub hashed: Vec<String>,
    pub reused_trees: Vec<String>,
    retained: Spent,
}

fn link_env(ws: &Workspace) -> Result<Env, Error> {
    let settings = &ws.settings;
    let carried = transport_config(&transport_settings(&settings.git)?);
    let env = sync_env(&settings.git, &ws.dir.join(layout::SYNC_GIT), &carried)?;
    Ok(if let Some(top) = settings.toplevel()? {
        env.with_dir(top)
    } else {
        env
    })
}

pub(crate) fn defining_remote(
    env: &Env,
    name: &str,
    url: &OsStr,
    own_push_url: PushUrl,
) -> Result<Env, Error> {
    let keys: &[&str] = match own_push_url {
        PushUrl::Explicit => &["url", "pushurl"],
        PushUrl::Rewrite => &["url"],
    };
    let settings: Vec<(String, OsString)> = keys
        .iter()
        .map(|key| (format!("remote.{name}.{key}"), url.to_owned()))
        .collect();
    Ok(with_settings(env, &settings)?)
}

impl<'a> Link<'a> {
    pub fn new(ws: &'a Workspace, remote: &Endpoint) -> Result<Link<'a>, Error> {
        let ref_name = ws.ref_name()?;
        private_dir(&ws.dir, &ws.settings.failpoints)?;
        let git_dir = ws.dir.join(layout::SYNC_GIT);
        let env = link_env(ws)?;
        one_repository(ws, &env, remote)?;
        let sync_meta = ws.resolve_sync_meta(remote)?;
        Ok(Link {
            ws,
            endpoint: remote.clone(),
            kind: LinkKind::Tracker { sync_meta },
            direction: SyncDirection::Exchange,
            remote_name: format!("bead-{}", hex_token(12)),
            ref_name,
            git_dir,
            helpers: Helpers::new(&env),
            env,
            object_format: None,
            last_error: String::new(),
            remote_counts: HashMap::new(),
            forks: Vec::new(),
            rebuilt: None,
            last_commit: None,
            memo: None,
            known: KnownObjects::default(),
            hashed: Vec::new(),
            reused_trees: Vec::new(),
            retained: Spent::default(),
        })
    }

    pub fn format(&self) -> JournalFormat {
        match self.kind {
            LinkKind::Tracker { .. } => JournalFormat::Tracker,
            LinkKind::Board(_) => JournalFormat::Board,
        }
    }

    pub fn direction(&self) -> SyncDirection {
        self.direction
    }

    pub fn env(&self) -> &Env {
        &self.env
    }

    pub(crate) fn sync_meta(&self) -> &SyncMeta {
        static EMPTY: SyncMeta = SyncMeta::empty();
        match &self.kind {
            LinkKind::Tracker { sync_meta } => sync_meta,
            LinkKind::Board(_) => &EMPTY,
        }
    }

    pub(crate) fn url_text(&self) -> String {
        beadroll_git::display_remote_text(&self.endpoint.url)
    }

    pub(crate) fn redact_output(&self, text: &str) -> String {
        let raw = self.endpoint.url.to_string_lossy();
        let safe = self.url_text();
        let replaced = if raw.as_ref() != safe.as_str() {
            text.replace(raw.as_ref(), &safe)
        } else {
            text.to_owned()
        };
        beadroll_git::redact_urls_in_text(&replaced)
    }

    fn remote_env(&self) -> Result<Env, Error> {
        match &self.kind {
            LinkKind::Board(_) => Ok(self.env.clone()),
            LinkKind::Tracker { .. } => defining_remote(
                &self.env,
                &self.remote_name,
                &self.endpoint.url,
                if self.endpoint.own_push_url {
                    PushUrl::Explicit
                } else {
                    PushUrl::Rewrite
                },
            ),
        }
    }

    pub(crate) fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub(crate) fn workspace(&self) -> &'a Workspace {
        self.ws
    }

    fn git_oid(&self, args: &[&OsStr], input: Option<Vec<u8>>) -> Result<Oid, Error> {
        Self::parse_oid(&self.git(args, input)?)
    }

    fn parse_oid(text: &str) -> Result<Oid, Error> {
        Oid::parse(text).ok_or_else(|| Error::GitError("git returned an invalid object ID".into()))
    }

    fn git(&self, args: &[&OsStr], input: Option<Vec<u8>>) -> Result<String, Error> {
        let mut git = self.env.git(args);
        if let Some(data) = input {
            git = git.input(data);
        }
        match git.string() {
            Ok(text) => Ok(text),
            Err(error @ beadroll_git::Error::Failed { .. }) => {
                let said = error.to_string();
                if self.is_local_damage(&said) {
                    return Err(self.damage(&said));
                }
                Err(error.into())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn run(&self, args: &[&OsStr]) -> Result<beadroll_git::Output, Error> {
        Ok(self.env.git(args).run()?)
    }

    fn run_input(&self, args: &[&OsStr], input: Vec<u8>) -> Result<beadroll_git::Output, Error> {
        Ok(self.env.git(args).input(input).run()?)
    }

    fn damage(&self, said: &str) -> Error {
        Error::SyncRepoDamaged(format!(
            "this machine's sync repository {} is damaged; it holds nothing that is not also in \
             events/ or on the remote, so bead makes it again (the damaged one is kept beside it as \
             sync.git.damaged-<time>); if this persists, delete it and run the command again. git \
             said: {said}",
            self.git_dir.display()
        ))
    }

    fn before_replacement(&mut self) {
        self.helpers.stop();
        self.memo = None;
        self.known.before_replacement();
        if let LinkKind::Board(board) = &mut self.kind {
            // Release the private remote guard BEFORE renaming sync.git aside.
            let _ = board.verified.take();
            board.validated_manifest = None;
            board.last_push_format_mismatch = false;
            board.last_fetch_format_mismatch = false;
            board.last_fetch_dirty = BoardFetchDirtyState::Untouched;
        }
    }

    pub(crate) fn memo(&mut self) -> &mut Memo {
        let ws = self.ws;
        self.memo.get_or_insert_with(|| Memo::load(ws))
    }

    pub(crate) fn reload_memo(&mut self) {
        self.memo = Some(Memo::load(self.ws));
    }

    fn forget_blobs(&mut self) {
        self.memo().forget_blobs();
        self.known.forget_made();
    }

    pub(crate) fn save_memo(&mut self) {
        if let Some(memo) = &mut self.memo {
            match &self.kind {
                LinkKind::Tracker { .. } => memo.save(self.ws),
                LinkKind::Board(board) => match board.witness {
                    BoardTransportWitness::Installed(transport) => memo.save_board(transport),
                    BoardTransportWitness::Staged(staged) => {
                        memo.save_staged(staged, &self.ws.settings.failpoints);
                    }
                },
            }
        }
    }

    pub fn rebuild(&mut self) -> Result<(), Error> {
        self.before_replacement();
        let aside = self.git_dir.with_file_name(format!(
            "sync.git.damaged-{}",
            self.ws.settings.clock.real_ns()
        ));
        match std::fs::rename(&self.git_dir, &aside) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(IoError::at(&error, &aside).into()),
        }
        self.rebuilt = Some(aside.display().to_string());
        // Preserve pinned_object_format across rebuilds (immutable for boards).
        self.object_format = self.pinned_object_format();
        self.remote_counts.clear();
        Ok(())
    }

    pub fn maintain(&mut self) -> Result<bool, Error> {
        self.repack_and_prune(JournalFormat::Tracker)
    }

    pub(crate) fn maintain_board(&mut self) -> Result<bool, Error> {
        board_cache::check_sync_git_real_dir(&self.git_dir)?;
        self.repack_and_prune(JournalFormat::Board)
    }

    fn repack_and_prune(&mut self, format: JournalFormat) -> Result<bool, Error> {
        let objects = self.git_dir.join("objects");
        let mut loose = 0usize;
        for n in 0..256 {
            loose += dir_entries(&objects.join(format!("{n:02x}")))?.len();
        }
        let packs = dir_entries(&objects.join("pack"))?
            .iter()
            .filter(|p| has_suffix(p, ".pack"))
            .count();
        let settings = &self.ws.settings;
        if (loose as i128) < settings.repack_loose && (packs as i128) < settings.repack_packs {
            return Ok(false);
        }
        self.helpers.stop();
        let repack_args = [
            OsStr::new("repack"),
            OsStr::new("-a"),
            OsStr::new("-d"),
            OsStr::new("-q"),
        ];
        let repacked = self.run(&repack_args)?;
        self.known.forget_made();
        if !repacked.success() {
            return match format {
                JournalFormat::Tracker => Ok(false),
                JournalFormat::Board => Err(repacked.failed(&repack_args).into()),
            };
        }
        let prune_args = [OsStr::new("prune"), OsStr::new("--expire=1.hour.ago")];
        let pruned = self.run(&prune_args)?;
        if format == JournalFormat::Board && !pruned.success() {
            return Err(pruned.failed(&prune_args).into());
        }
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) fn unpublished(&mut self) -> Result<i64, Error> {
        let ws = self.ws;
        let memo = self.memo.get_or_insert_with(|| Memo::load(ws));
        counts::unpublished_with_remote(ws, memo, &self.remote_counts)
    }

    pub(crate) fn unpublished_after(&mut self, merged: &Merged<'_>) -> Result<i64, Error> {
        let ws = self.ws;
        counts::unpublished_with_remote(ws, self.memo(), &merged.facts.remote_counts)
    }

    pub(crate) fn published_counts(&mut self) -> Result<Object, Error> {
        let ws = self.ws;
        counts::published_counts(ws, self.memo())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use beadroll_core::code::Code;
    use beadroll_git::Deadline;
    use beadroll_test_support::{Sandbox, built_bead};

    use super::{Link, SyncDirection};
    use crate::board_sync::tests_support::{
        default_init_req, detached_settings, init_sha1_checkout,
    };
    use crate::testing::{origin_link, settings_in, workspace};

    #[test]
    fn maintenance_reports_git_refusals_on_boards_and_keeps_tracker_repack_status() {
        let sandbox = Sandbox::new(built_bead());
        let checkout = init_sha1_checkout(sandbox.root());
        let mut settings = detached_settings(&sandbox.root().join("board-home"), &checkout, None);
        Arc::make_mut(&mut settings).repack_loose = 0;
        let init =
            crate::init_board(settings, default_init_req(sandbox.origin(), &checkout)).unwrap();
        let transport = init.store.lock_transport(Deadline::Never, None).unwrap();
        let tracker_settings = settings_in(&sandbox, &[("BEAD_REPACK_LOOSE", "0")]);
        let ws = workspace(&tracker_settings, "tracker", None);
        let mut tracker = origin_link(&sandbox, &ws);
        let mut board = Link::new_board(&transport, SyncDirection::Exchange).unwrap();

        let log = sandbox.root().join("commands");
        let path = sandbox.git_shim(
            "bin",
            r#"#!/bin/sh
echo "$*" >> "$LOG"
if [ "$1" = "$REFUSE" ]; then echo "refused $1" >&2; exit 1; fi
exit 0
"#,
        );
        for (refused, repacked, commands) in [
            ("repack", false, "repack -a -d -q\n"),
            (
                "prune",
                true,
                "repack -a -d -q\nprune --expire=1.hour.ago\n",
            ),
        ] {
            std::fs::write(&log, b"").unwrap();
            for link in [&mut tracker, &mut board] {
                let mut vars = link.env.vars().clone();
                vars.insert("PATH".into(), path.clone());
                vars.insert("LOG".into(), log.clone().into());
                vars.insert("REFUSE".into(), refused.into());
                link.env = link.env.with_vars(vars).unwrap();
            }
            assert_eq!(tracker.maintain(), Ok(repacked));
            let err = board.maintain_board().unwrap_err();
            assert_eq!(err.code(), Code::GitError);
            assert!(err.to_string().contains(&format!("refused {refused}")));
            assert_eq!(std::fs::read_to_string(&log).unwrap(), commands.repeat(2));
        }
    }
}
