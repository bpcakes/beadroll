use std::ffi::{OsStr, OsString};
use std::time::Duration;

use beadroll_core::event::FORMAT;
use beadroll_core::published::{ManifestError, manifest_is_format_one, validate_manifest};
use beadroll_core::text::{str_of, strip};
use beadroll_git::{
    IoError, ObjectFormat, Oid, Output, StoredFormat, board_object_format_mismatch,
    lost_to_other_fetch, remote_lacks_objects, stored_format,
};
use beadroll_store::{Fired, hex_token, object_format};

use super::board::PreFetchDirty;
use super::{BoardFetchDirtyState, JournalFormat, Link, LinkKind, SyncDirection};
use crate::error::Error;

const FETCH_REFS: &str = "refs/beads/fetch/";

const FETCH_ATTEMPTS: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchEnded {
    Exited,
    Signalled,
}

pub(super) fn is_local_fs_error(said: &str) -> bool {
    said.split(['\n', '\r']).any(|line| {
        let line = line.trim_start();
        !line.starts_with("remote:")
            && !line.contains("upload-pack:")
            && (line.contains("No space left on device")
                || line.contains("Read-only file system")
                || line.contains("Permission denied")
                || line.contains("Disk quota exceeded"))
    })
}

impl Link<'_> {
    pub fn fetch(&mut self) -> Result<Option<Oid>, Error> {
        if let Some(Fired::Error(code)) = self.ws.settings.failpoints.hit("fetch.result") {
            return Err(Error::injected(code, "fetch.result"));
        }
        if let LinkKind::Board(board) = &mut self.kind {
            board.last_fetch_format_mismatch = false;
            board.last_fetch_dirty = BoardFetchDirtyState::Untouched;
        }
        self.helpers.before_fetch();
        self.prepare_repository()?;
        super::helpers::warm_up(self.helpers.objects.start())?;
        // Persist publication-dirty BEFORE spawning `git fetch` so no crash or cancellation
        // during or after transport fetch can leave stale publication digests authorizing forget.
        let pre_dirty = self.mark_board_pre_fetch_dirty()?;
        let mut attempt = 1;
        let (proc, mine) = loop {
            if attempt > 1 && self.format() == JournalFormat::Board {
                self.verify_board_endpoint()?;
            }
            let mine = format!("{FETCH_REFS}{}-{}", std::process::id(), hex_token(8));
            let proc = self.fetch_into(&mine)?;
            let said = String::from_utf8_lossy(&proc.stderr);
            if proc.success()
                || (self.format() == JournalFormat::Board
                    && (proc.killed() || is_local_fs_error(&said)))
                || attempt == FETCH_ATTEMPTS
                || !lost_to_other_fetch(&said, FETCH_REFS)
            {
                break (proc, mine);
            }
            if self.ws.settings.failpoints.hit("fetch.retry") != Some(Fired::Skip) {
                let seconds = (0.01 + fastrand::f64() * 0.04) * f64::from(attempt);
                self.env.sleep_for(Duration::from_secs_f64(seconds))?;
            }
            attempt += 1;
        };
        let nothing = !proc.success() && found_nothing(&proc.stderr);
        if (proc.success() || nothing) && self.direction == SyncDirection::Exchange {
            if nothing && self.format() == JournalFormat::Board {
                return Ok(None);
            }
            self.helpers.after_fetch()?;
        }
        if !proc.success() {
            let ended = if proc.killed() {
                FetchEnded::Signalled
            } else {
                FetchEnded::Exited
            };
            return self.fetch_failed(&proc.stderr, pre_dirty, ended);
        }
        self.ws.settings.failpoints.hit("fetch.fetched");
        let tip = self.fetched_tip(&mine)?;
        self.keep_fetched(&tip, &mine)?;
        match self.format() {
            JournalFormat::Tracker => self.check_manifest(&tip)?,
            JournalFormat::Board => self.check_board_manifest(&tip)?,
        }
        Ok(Some(tip))
    }

    fn fetch_into(&self, mine: &str) -> Result<Output, Error> {
        let refspec = format!("+{}:{mine}", self.ref_name);
        let mut args: Vec<&OsStr> = Vec::with_capacity(9);
        if self.format() == JournalFormat::Board {
            // CLI `-c` overrides inherited `GIT_CONFIG_PARAMETERS` so PullOnly keeps packfiles.
            args.push(OsStr::new("-c"));
            args.push(OsStr::new("fetch.unpackLimit=1"));
        }
        args.extend([
            OsStr::new("fetch"),
            OsStr::new("--quiet"),
            OsStr::new("--no-tags"),
            OsStr::new("--no-write-fetch-head"),
            OsStr::new("--"),
            OsStr::new(&self.remote_name),
            OsStr::new(&refspec),
        ]);
        Ok(self
            .remote_env()?
            .git(args)
            .timeout(self.ws.settings.net_timeout)
            .run()?)
    }

    pub(super) fn stored_format_differs(&self, wanted: ObjectFormat) -> Result<bool, Error> {
        match stored_format(&self.git_dir) {
            StoredFormat::Absent => Ok(false),
            StoredFormat::Named(have) if have == wanted => Ok(false),
            StoredFormat::Named(_) | StoredFormat::Unsure => {
                let have = self.run(&[OsStr::new("rev-parse"), "--show-object-format".as_ref()])?;
                Ok(have.success() && have.stdout_text() != wanted.as_str())
            }
        }
    }

    fn prepare_repository(&mut self) -> Result<(), Error> {
        if self.format() == JournalFormat::Board {
            return self.prepare_board_repository();
        }
        if self.object_format.is_none() {
            let wanted = object_format(&self.ws.settings)?;
            if let Some(format) = wanted
                && self.stored_format_differs(format)?
            {
                self.before_replacement();
                let stale = self
                    .git_dir
                    .with_file_name(format!(".sync.{}.stale", hex_token(32)));
                match std::fs::rename(&self.git_dir, &stale) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(IoError::at(&error, &stale).into());
                    }
                    _ => {}
                }
                let _ = std::fs::remove_dir_all(&stale);
            }
            self.object_format = wanted;
        }
        self.ensure_repository()
    }

    fn ensure_repository(&self) -> Result<(), Error> {
        let complete = ["HEAD", "objects", "refs"]
            .iter()
            .all(|part| self.git_dir.join(part).exists());
        if complete {
            return Ok(());
        }
        let mut args: Vec<OsString> = ["init", "--quiet", "--bare", "--template=", "--shared=0600"]
            .iter()
            .map(OsString::from)
            .collect();
        if let Some(format) = self.object_format {
            args.push(format!("--object-format={format}").into());
        }
        args.push(self.git_dir.clone().into_os_string());
        let created = self.env.git(&args).run()?;
        if !created.success() && !self.git_dir.join("HEAD").exists() {
            let said = String::from_utf8_lossy(&created.stderr);
            return Err(Error::GitError(strip(&said).to_owned()));
        }
        Ok(())
    }

    fn fetch_failed(
        &mut self,
        stderr: &[u8],
        pre_dirty: PreFetchDirty,
        ended: FetchEnded,
    ) -> Result<Option<Oid>, Error> {
        if found_nothing(stderr) {
            return Ok(None);
        }
        let said = String::from_utf8_lossy(stderr);
        let said = self.redact_output(strip(&said));
        let said = said.as_str();
        let (shown_ref, url) = (&self.ref_name, self.url_text());
        if remote_lacks_objects(said) {
            let message = match self.format() {
                JournalFormat::Tracker => format!(
                    "{shown_ref} on {url} names objects that remote no longer has; retrying will \
                     not help. Every machine keeps its own journal: delete the ref there (`git \
                     update-ref -d {shown_ref}` in that repository), then run `bead sync` on every \
                     machine to publish again. git said: {said}"
                ),
                JournalFormat::Board => format!(
                    "{shown_ref} on {url} names objects that remote no longer has; retrying will \
                     not help. Every joined machine keeps its own board journal: inspect or repair \
                     {shown_ref} in that repository, then run `bead board sync` once the ref is \
                     healthy. git said: {said}"
                ),
            };
            return Err(Error::RemoteDamaged(message));
        }
        if self.format() == JournalFormat::Board && board_object_format_mismatch(said) {
            if let LinkKind::Board(board) = &mut self.kind {
                board.last_fetch_format_mismatch = true;
            }
            return Err(Error::Store(beadroll_store::Error::Config(format!(
                "remote {url} uses a different Git object format than this bound board: {said}"
            ))));
        }
        if self.format() == JournalFormat::Board && ended == FetchEnded::Signalled {
            return Err(Error::RemoteUnreachable(format!(
                "cannot reach the coordination remote {url}: {said}"
            )));
        }
        if self.format() == JournalFormat::Board && lost_to_other_fetch(said, FETCH_REFS) {
            if is_local_fs_error(said) {
                return Err(Error::GitError(format!(
                    "cannot update local board fetch ref in {}: {said}",
                    self.git_dir.display()
                )));
            }
            return Err(self.damage(said));
        }
        if self.is_local_damage(said) {
            return Err(self.damage(said));
        }
        if pre_dirty == PreFetchDirty::FreshlyMarked && ended == FetchEnded::Exited {
            self.clear_board_pre_fetch_dirty();
        }
        Err(Error::RemoteUnreachable(format!(
            "cannot reach the coordination remote {url}: {said}"
        )))
    }

    fn check_manifest(&mut self, tip: &Oid) -> Result<(), Error> {
        let (shown_ref, url) = (self.ref_name.clone(), self.url_text());
        let Some(manifest) = self.manifest(tip)? else {
            return Err(Error::ManifestMissing(format!(
                "{shown_ref} on {url} has no manifest; refusing to adopt it"
            )));
        };
        validate_manifest(&manifest, &self.ws.id).map_err(|error| match error {
            ManifestError::Unreadable => Error::ManifestMissing(format!(
                "{shown_ref} on {url} has an unreadable manifest"
            )),
            ManifestError::WorkspaceMismatch(found) => {
                let shown = str_of(&found);
                Error::WorkspaceMismatch {
                    message: format!(
                        "{shown_ref} on {url} belongs to workspace {shown}, not {}; if that is this \
                         repository's tracker (renamed, or its URL spelled differently here), set \
                         BEAD_WORKSPACE={shown} or commit a .beadroll.json holding {{\"workspace\": \
                         \"{shown}\"}}",
                        self.ws.id
                    ),
                    found,
                    adopt_eligible: manifest_is_format_one(&manifest),
                }
            }
            ManifestError::Format(version) => Error::FormatUnsupported(format!(
                "{shown_ref} on {url} is in format {version}; this version of bead reads format {FORMAT} \
                 only and will not rewrite it"
            )),
        })
    }
}

fn found_nothing(stderr: &[u8]) -> bool {
    stderr.windows(15).any(|w| w == b"find remote ref")
}
