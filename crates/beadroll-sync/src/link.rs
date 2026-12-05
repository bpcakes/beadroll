//! A coordination ref reached through a private bare repository. Its history holds only manifest
//! and journal objects, with no code commits or objects reachable.
//!
//! A link owns persistent cat-file, hash-object, mktree and update-ref processes. Uncertain
//! answers fall back to standalone git; processes end with the link or repository rebuild.
//! After a fetch the head it brought is kept and the process's own fetch ref deleted in one ref
//! transaction, in two calls only when the transaction cannot answer ([`Link::keep_fetched`]).
//!
//! The journal memo avoids hashing unchanged files (roll-lqjj.1). Publication reuses a remembered
//! blob only while file identity matches and the blob is known present: this link created it or
//! the last merged tree references it. The resulting tree is identical to hashing every file.
//!
//! The exchange goes one way, and its types say so: [`Link::fetch`] gives a [`FetchedHead`],
//! [`Link::merge`] takes one under the store lock and gives a [`MergedTip`], and [`Link::publish`]
//! takes that, so no commit is pushed onto a head whose journals the store has not taken in.

mod asked;
mod fetch;
mod helpers;
mod known;
mod merge;
mod publish;
mod read;
mod tip;
mod write;

#[cfg(test)]
pub(crate) use merge::drop_probe as merge_drop_probe;
pub(crate) use merge::{MergeFacts, Merged};
pub(crate) use publish::{PublishError, unmerged};
pub use publish::{PublishMode, PublishOutcome};
pub use tip::{FetchedHead, FetchedTip, MergedTip};

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use beadroll_core::json::{Object, Value};
use beadroll_git::{
    Env, IoError, local_damage, normalize_remote, sync_env, transport_config, transport_settings,
    with_settings,
};
use beadroll_store::{
    Endpoint, Memo, Workspace, WorkspaceLock, claim_files, dir_entries, has_suffix, hex_token,
    layout, private_dir, relative, relative_name, segment_files,
};

use crate::error::Error;
use crate::tx::Spent;

use self::helpers::Helpers;
use self::known::KnownObjects;

/// What the next link, or `sync.git` a link makes again, is known by to the heads it hands out
/// ([`FetchedHead`], [`MergedTip`]): taken by [`next_link_id`], never reused within a process. A
/// lock, not a 64-bit atomic, which not every target bead builds for has.
static NEXT_LINK_ID: Mutex<u64> = Mutex::new(1);

/// A link identity no other link or `sync.git` of this process has had.
fn next_link_id() -> u64 {
    let mut next = NEXT_LINK_ID.lock().unwrap_or_else(PoisonError::into_inner);
    let id = *next;
    *next = id.wrapping_add(1);
    id
}

/// Whether a remote has its own configured push URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushUrl {
    /// Only a URL: a push goes through git's `pushInsteadOf` rewrites, as `git push NAME` would.
    Rewrite,
    /// The remote's own push URL, set as `pushurl` too, which git does not rewrite.
    Explicit,
}

/// The coordination ref on one remote, and what the last exchange with it found.
#[derive(Debug)]
pub struct Link<'a> {
    ws: &'a Workspace,
    /// What the heads this link fetched and merged are bound to: its own until `sync.git` is set
    /// aside ([`Link::rebuild`]), which takes a new one.
    link_id: u64,
    /// The remote, as git is given it. This and the fields that say where git reads and writes
    /// (`ref_name`, `git_dir`, `env`) are fixed when the link is made: a head it fetched and merged
    /// is bound to them ([`MergedTip`]), so they are read through [`Link::url`] and its siblings.
    url: OsString,
    /// Whether that is the remote's own push URL, which a push goes to as `git push NAME` goes
    /// there, without `pushInsteadOf` ([`Endpoint`]).
    own_push_url: bool,
    /// The name git knows the remote by in this link's commands ([`defining_remote`]).
    remote_name: String,
    /// The name of the remote it was chosen by, when it was ([`Endpoint`]).
    name: Option<OsString>,
    /// The coordination ref.
    ref_name: String,
    /// The private bare repository, `<ws>/sync.git`.
    git_dir: PathBuf,
    /// The environment its git runs in.
    env: Env,
    object_format: Option<String>,
    /// What the remote holds, by path: lines per segment, one per attempt file.
    pub remote_counts: HashMap<String, usize>,
    /// Paths whose local copy differed from the published one: kept beside it, replaced.
    pub forks: Vec<String>,
    /// This machine's pending attempts the last merge found accepted.
    pub confirmed: Vec<String>,
    /// Their events.
    pub confirmed_events: Vec<Value>,
    /// Where `sync.git` was set aside after damage, once per command.
    pub rebuilt: Option<String>,
    /// Independent reader, fetch-writer, publication-batch and ref-writer lifetimes.
    helpers: Helpers,
    /// What is remembered of the store's journal files: read again by each merge, under the store
    /// lock, added to as files are hashed, counted and written, and written back when it changed.
    memo: Option<Memo>,
    /// Object-presence evidence from this repository and the last merged tip.
    known: KnownObjects,
    /// The store's journal files this link has handed to `hash-object`, by path, in order: a file
    /// whose remembered blob it could use is not among them.
    pub hashed: Vec<String>,
    /// Unchanged claims directories named directly in publication trees, without mktree input.
    pub reused_trees: Vec<String>,
    /// How many times this link has walked a commit's trees for their journal files. A publish
    /// onto the head its last merge listed checks it against that listing, not walking it again.
    pub walks: usize,
    /// The public merge API cannot return its view. Retain only disposable state until the next
    /// merge or this link's destruction; internal rounds never read or reuse it.
    retained: Spent,
}

/// The environment a link to `ws`'s remote runs git in ([`sync_env`], with `GIT_DIR` its
/// `sync.git`), starting at the top of the checkout when there is one: bead reads a relative remote
/// path from there wherever it runs, and git reads one it makes of a rewritten URL (`insteadOf`,
/// `pushInsteadOf`) from where it starts.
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

/// `env` with `name` a remote at `url` ([`with_settings`]), with `url` as its push URL too when it
/// is a remote's own push URL: git, given `name`, reads `url` as a remote's URL, never as the name
/// of another remote, which a URL spelled like one would be as an argument (one of the checkout's
/// remotes, or one the configuration it inherits defines), and rewrites it as it does that
/// remote's (`insteadOf`, and for a push `pushInsteadOf` unless it is the remote's own push URL),
/// as for `git fetch NAME` and `git push NAME`. `name` is made for the link, so that no
/// configuration defines that remote already: its URLs would be added to.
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

/// `Ok` unless git would fetch `remote` from one repository and push it to another: a
/// `url.<base>.pushInsteadOf` rule that rewrites its URL for a push alone, when the remote has no
/// push URL of its own. bead reads back what it publishes, so that each fetch would miss what the
/// push wrote, and every sync would end `SYNC_CONFLICT` after its rounds; this is `CONFIG`, at
/// once. The rules are the checkout's, which every link carries in `env`, applied as git applies
/// them ([`rewrite`]), for this check alone: bead hands git the URL as written.
fn one_repository(ws: &Workspace, env: &Env, remote: &Endpoint) -> Result<(), Error> {
    if remote.own_push_url {
        return Ok(());
    }
    let vars = env.vars();
    let mut fetch_rules = Vec::new();
    let mut push_rules = Vec::new();
    for (key, rule) in vars {
        let Some(at) = key
            .to_str()
            .and_then(|key| key.strip_prefix("GIT_CONFIG_KEY_"))
        else {
            continue;
        };
        let Some(prefix) = vars.get(OsStr::new(&format!("GIT_CONFIG_VALUE_{at}"))) else {
            continue;
        };
        let rule = rule.as_bytes();
        let Some(rest) = rule.strip_prefix(b"url.") else {
            continue;
        };
        if let Some(base) = rest.strip_suffix(b".pushinsteadof") {
            push_rules.push((base, prefix.as_bytes()));
        } else if let Some(base) = rest.strip_suffix(b".insteadof") {
            fetch_rules.push((base, prefix.as_bytes()));
        }
    }
    let url = remote.url.as_bytes();
    let Some(pushed) = rewrite(&push_rules, url) else {
        return Ok(());
    };
    let fetched = rewrite(&fetch_rules, url).unwrap_or_else(|| url.to_vec());
    let (fetched, pushed) = (OsString::from_vec(fetched), OsString::from_vec(pushed));
    let cwd = &ws.settings.cwd;
    // one repository whatever port each reaches it on (https on 443, ssh on 2222, as a forge serves
    // them): only a host or a path that differs is another place
    let place = |url: &OsStr| place(url, cwd);
    if place(&fetched) == place(&pushed) {
        return Ok(());
    }
    let shown = |url: &OsStr| url.to_string_lossy().into_owned();
    let named = remote
        .name
        .as_deref()
        .map_or_else(|| shown(&remote.url), shown);
    Err(Error::Store(beadroll_store::Error::Config(format!(
        "{named} fetches from {} and pushes to {} (a url.*.pushInsteadOf rule): bead reads back \
         what it publishes, so it needs one repository: set remote.{named}.pushurl, or drop the rule",
        shown(&fetched),
        shown(&pushed)
    ))))
}

/// Where `url` reaches, as [`one_repository`] compares places: normalised as the URL-derived id
/// reads a remote, without a URL's port (`ssh://host:2222/…`), scp syntax as the `ssh://` URL it
/// is, and a home directory's path as the root's.
fn place(url: &OsStr, cwd: &std::path::Path) -> Vec<u8> {
    let normalized = normalize_remote(url, cwd);
    if url.as_bytes().windows(3).any(|w| w == b"://") {
        let portless = without_port(url.as_bytes());
        return home_as_root(normalize_remote(OsStr::from_bytes(&portless), cwd).as_bytes());
    }
    if beadroll_git::is_local_path(url) {
        return normalized.into_vec();
    }
    match scp_as_ssh(beadroll_git::strip_text_bytes(url.as_bytes())) {
        Some(ssh) => place(OsStr::from_bytes(&ssh), cwd),
        None => normalized.into_vec(),
    }
}

/// `place` with a home-directory path (`host/~/r`) read as the root's (`host/r`), as a forge
/// serves both, and a relative scp path and an absolute one alike.
fn home_as_root(place: &[u8]) -> Vec<u8> {
    if place.starts_with(b"/") {
        return place.to_vec(); // a local path
    }
    let host_end = place.iter().position(|b| *b == b'/').unwrap_or(place.len());
    match place[host_end..].strip_prefix(b"/~/") {
        Some(path) => [&place[..host_end], b"/", path].concat(),
        None => place.to_vec(),
    }
}

/// The `ssh://` URL scp syntax's `[user@]host:PATH` is (a host in brackets may hold colons, and
/// a port is never there: `host:2222/r` is the path `2222/r`). A relative `PATH` is taken from the
/// root, as a forge serves `git@forge:o/r` and `https://forge/o/r` alike. `None` for what is not
/// scp syntax.
fn scp_as_ssh(url: &[u8]) -> Option<Vec<u8>> {
    let user_end = (url.iter())
        .position(|b| matches!(b, b'@' | b':' | b'/' | b'['))
        .filter(|at| url[*at] == b'@')
        .map_or(0, |at| at + 1);
    let (user, rest) = url.split_at(user_end);
    let host_end = if rest.starts_with(b"[") {
        rest.iter().position(|b| *b == b']')? + 1
    } else {
        rest.iter().position(|b| matches!(b, b':' | b'/'))?
    };
    let (host, path) = rest.split_at(host_end);
    let path = path.strip_prefix(b":")?;
    if host.is_empty() {
        return None;
    }
    let slash: &[u8] = if path.starts_with(b"/") { b"" } else { b"/" };
    Some([b"ssh://", user, host, slash, path].concat())
}

/// `url`, a URL with a scheme, without a port after its host (`ssh://host:2222/o/r` is
/// `ssh://host/o/r`, and `ssh://[fd00::1]:22/r` is `ssh://[fd00::1]/r`), read before
/// `normalize_remote`, which takes a bracketed host's colons for scp's.
fn without_port(url: &[u8]) -> Vec<u8> {
    let Some(start) = url.windows(3).position(|w| w == b"://").map(|at| at + 3) else {
        return url.to_vec();
    };
    let end = (url[start..].iter())
        .position(|b| *b == b'/')
        .map_or(url.len(), |at| start + at);
    let authority = &url[start..end];
    let host_start = authority
        .iter()
        .rposition(|b| *b == b'@')
        .map_or(0, |at| at + 1);
    let host = &authority[host_start..];
    let after_host = if host.starts_with(b"[") {
        host.iter()
            .position(|b| *b == b']')
            .map_or(host.len(), |at| at + 1)
    } else {
        host.iter().position(|b| *b == b':').unwrap_or(host.len())
    };
    let port = &host[after_host..];
    match port.strip_prefix(b":") {
        Some(digits) if digits.iter().all(u8::is_ascii_digit) => {
            let cut = start + host_start + after_host;
            [&url[..cut], &url[end..]].concat()
        }
        _ => url.to_vec(),
    }
}

/// `url` rewritten by the one of `rules` (`(base, prefix)`, as `url.<base>.insteadOf = prefix`)
/// whose prefix is the longest that begins it, as git chooses; `None` when none does.
fn rewrite(rules: &[(&[u8], &[u8])], url: &[u8]) -> Option<Vec<u8>> {
    let (base, prefix) = (rules.iter())
        .filter(|(_, prefix)| !prefix.is_empty() && url.starts_with(prefix))
        .max_by_key(|(_, prefix)| prefix.len())?;
    Some([base, &url[prefix.len()..]].concat())
}

impl<'a> Link<'a> {
    /// Builds a link to the remote after checking its ref, using checkout transport settings
    /// queried afresh at link creation, and that git fetches and pushes it at one repository.
    pub fn new(ws: &'a Workspace, remote: &Endpoint) -> Result<Link<'a>, Error> {
        let ref_name = ws.ref_name()?;
        private_dir(&ws.dir, &ws.settings.failpoints)?;
        let git_dir = ws.dir.join(layout::SYNC_GIT);
        let env = link_env(ws)?;
        one_repository(ws, &env, remote)?;
        Ok(Link {
            ws,
            link_id: next_link_id(),
            url: remote.url.clone(),
            own_push_url: remote.own_push_url,
            remote_name: format!("bead-{}", hex_token(12)),
            name: remote.name.clone(),
            ref_name,
            git_dir,
            helpers: Helpers::new(&env),
            env,
            object_format: None,
            remote_counts: HashMap::new(),
            forks: Vec::new(),
            confirmed: Vec::new(),
            confirmed_events: Vec::new(),
            rebuilt: None,
            memo: None,
            known: KnownObjects::default(),
            hashed: Vec::new(),
            reused_trees: Vec::new(),
            walks: 0,
            retained: Spent::default(),
        })
    }

    /// The remote, for messages.
    pub fn url_text(&self) -> String {
        self.url.to_string_lossy().into_owned()
    }

    /// This link's environment with its remote defined ([`defining_remote`]), for the gits that
    /// reach it.
    fn remote_env(&self) -> Result<Env, Error> {
        defining_remote(
            &self.env,
            &self.remote_name,
            &self.url,
            if self.own_push_url {
                PushUrl::Explicit
            } else {
                PushUrl::Rewrite
            },
        )
    }

    /// The endpoint this link reaches, as it was chosen.
    pub fn endpoint(&self) -> Endpoint {
        Endpoint {
            url: self.url.clone(),
            own_push_url: self.own_push_url,
            name: self.name.clone(),
        }
    }

    /// The remote, as git is given it. It is fixed when the link is made, as are the coordination
    /// ref and where git runs, since the heads the link hands out are bound to them:
    ///
    /// ```compile_fail
    /// fn retarget(link: &mut beadroll_sync::Link<'_>) {
    ///     link.url = std::ffi::OsString::from("elsewhere");
    /// }
    /// ```
    pub fn url(&self) -> &OsStr {
        &self.url
    }

    /// The coordination ref this link fetches and publishes, fixed when the link is made:
    ///
    /// ```compile_fail,E0616
    /// fn retarget(link: &mut beadroll_sync::Link<'_>) {
    ///     link.ref_name = String::from("refs/beads/elsewhere");
    /// }
    /// ```
    pub fn ref_name(&self) -> &str {
        &self.ref_name
    }

    /// The private bare repository, `<ws>/sync.git`, fixed when the link is made:
    ///
    /// ```compile_fail,E0616
    /// fn retarget(link: &mut beadroll_sync::Link<'_>) {
    ///     link.git_dir = std::path::PathBuf::from("elsewhere.git");
    /// }
    /// ```
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// The environment this link's git runs in: `sync.git`, with the checkout's transport
    /// settings, fixed when the link is made:
    ///
    /// ```compile_fail,E0616
    /// fn retarget(link: &mut beadroll_sync::Link<'_>) {
    ///     let _ = &mut link.env;
    /// }
    /// ```
    pub fn env(&self) -> &Env {
        &self.env
    }

    /// `Ok` when `lock` is the store lock of this link's workspace handle, which every call that
    /// reads or writes the store's journals or replaces `sync.git` is given; `IO` for another
    /// handle's, which says nothing of this one's cached listings.
    pub(crate) fn require_workspace_lock(&self, lock: &WorkspaceLock<'_>) -> Result<(), Error> {
        if std::ptr::eq(lock.workspace(), self.ws) {
            return Ok(());
        }
        Err(beadroll_store::Error::io_message(format!(
            "the store lock given is {}'s, taken on another workspace handle than this link's ({})",
            lock.workspace().dir.display(),
            self.ws.dir.display()
        ))
        .into())
    }

    /// `Ok` when this link made the `token` (a [`FetchedHead`] or a [`MergedTip`]) known by
    /// `link_id` since its last [`Link::rebuild`]; `IO` for another link's, or one from before
    /// that rebuild. Another link's rebuild is not seen here, and needs not be (the `tip`
    /// module says why).
    fn require_link(&self, token: &str, link_id: u64) -> Result<(), Error> {
        if link_id == self.link_id {
            return Ok(());
        }
        Err(beadroll_store::Error::io_message(format!(
            "this {token} is not of this link as it is now ({}): another link made it, or this \
             one before its sync repository was made again; fetch and merge again",
            self.git_dir.display()
        ))
        .into())
    }

    /// `git ARGS` in `sync.git`, its output stripped; a failure that is damage to `sync.git`'s own
    /// objects is [`Error::SyncRepoDamaged`].
    fn git(&self, args: &[&OsStr], input: Option<Vec<u8>>) -> Result<String, Error> {
        let mut git = self.env.git(args);
        if let Some(data) = input {
            git = git.input(data);
        }
        match git.string() {
            Ok(text) => Ok(text),
            Err(error @ beadroll_git::Error::Failed { .. }) => {
                let said = error.to_string();
                if local_damage(&said) {
                    return Err(self.damage(&said));
                }
                Err(error.into())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// `git ARGS` in `sync.git`, whatever its exit status.
    fn run(&self, args: &[&OsStr]) -> Result<beadroll_git::Output, Error> {
        Ok(self.env.git(args).run()?)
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

    /// Ends the gits this link keeps in `sync.git`, and forgets which blobs it holds and the memo
    /// kept there: it is being set aside.
    fn before_replacement(&mut self) {
        self.helpers.stop();
        self.memo = None;
        self.known.before_replacement();
    }

    /// What is remembered of the store's journal files, read when first needed.
    fn memo(&mut self) -> &mut Memo {
        let ws = self.ws;
        self.memo.get_or_insert_with(|| Memo::load(ws))
    }

    /// Forgets every blob remembered and made: each file is hashed again when next needed.
    fn forget_blobs(&mut self) {
        self.memo().forget_blobs();
        self.known.forget_made();
    }

    /// Writes the memo back if it changed. Lock held.
    fn save_memo(&mut self) {
        if let Some(memo) = &mut self.memo {
            memo.save(self.ws);
        }
    }

    /// `sync.git` is a cache of what the remote holds and of `events/`: a damaged one is set aside,
    /// kept for a look, and made again by the next fetch. Every head this link fetched or merged
    /// before is refused from here on. Under the store lock.
    pub fn rebuild(&mut self, lock: &WorkspaceLock<'_>) -> Result<(), Error> {
        self.require_workspace_lock(lock)?;
        self.before_replacement();
        self.link_id = next_link_id();
        let aside = self.git_dir.with_file_name(format!(
            "sync.git.damaged-{}",
            self.ws.settings.clock.real_ns()
        ));
        match std::fs::rename(&self.git_dir, &aside) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {} // set aside already
            Err(error) => return Err(IoError::at(&error, &aside).into()),
        }
        self.rebuilt = Some(aside.display().to_string());
        self.object_format = None;
        self.remote_counts.clear();
        Ok(())
    }

    /// Repacks `sync.git` when loose objects or packs have piled up: one pack, loose copies of
    /// packed objects gone, unreachable loose objects older than an hour gone (an in-flight fetch's
    /// are younger). Under the store lock, so no bead process of this store is writing; git's own
    /// maintenance is off. A blob this link wrote may be gone afterwards, unless a tree it
    /// published holds it. Whether it repacked: a repack git refused is no repack, and nothing is
    /// pruned after it.
    pub fn maintain(&mut self, lock: &WorkspaceLock<'_>) -> Result<bool, Error> {
        self.require_workspace_lock(lock)?;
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
        // End persistent helpers before repacking so none keeps open handles to removed packs or a
        // stale pack list afterward.
        self.helpers.stop();
        let repacked = self.run(&[
            OsStr::new("repack"),
            "-a".as_ref(),
            "-d".as_ref(),
            "-q".as_ref(),
        ])?;
        // the objects the repack moved are gone from where this link last made them, whether it
        // finished or not
        self.known.forget_made();
        if !repacked.success() {
            return Ok(false);
        }
        self.run(&[OsStr::new("prune"), "--expire=1.hour.ago".as_ref()])?;
        Ok(true)
    }

    /// Events of this store the remote does not have, as of the last merge: each segment's lines
    /// less the remote's, and each attempt file the remote lacks. A segment's lines are counted
    /// only when the memo does not know them.
    pub fn unpublished(&mut self) -> Result<i64, Error> {
        let ws = self.ws;
        let memo = self.memo.get_or_insert_with(|| Memo::load(ws));
        count_unpublished(ws, memo, &self.remote_counts)
    }

    pub(crate) fn unpublished_after(&mut self, merged: &Merged) -> Result<i64, Error> {
        let ws = self.ws;
        count_unpublished(ws, self.memo(), &merged.facts.remote_counts)
    }

    /// Published counts by path: lines per segment and one per attempt. Use memoized line counts
    /// where available and save counts in meta.json so unpublished state can be reported offline.
    /// Call after successful publication while still holding the store lock: these count the
    /// local files, which must not have changed since publication.
    pub fn published_counts(&mut self) -> Result<Object, Error> {
        let ws = self.ws;
        let mut counts = Object::new();
        for path in segment_files(ws)? {
            let name = relative(ws, &path);
            let lines = self.memo().lines(&name, &path)? as i64;
            counts.insert(name, Value::from(lines));
        }
        for path in claim_files(ws)?.iter() {
            counts.insert(relative(ws, path), Value::from(1));
        }
        Ok(counts)
    }
}

/// Counts local records against the remote observed by a particular merge.
fn count_unpublished(
    ws: &Workspace,
    memo: &mut Memo,
    remote_counts: &HashMap<String, usize>,
) -> Result<i64, Error> {
    let mut count: i64 = 0;
    for path in segment_files(ws)? {
        let name = relative(ws, &path);
        let lines = memo.lines(&name, &path)?;
        let known = remote_counts.get(&name).copied().unwrap_or(0);
        // a segment the remote holds more of has nothing unpublished, as
        // `synchronise::unpublished_count` counts it: it does not cancel another's
        count += (lines as i64 - known as i64).max(0);
    }
    for path in claim_files(ws)?.iter() {
        // its path in the store, as `relative` gives it, without a copy of each
        if !remote_counts.contains_key(&*relative_name(ws, path)) {
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One repository whatever port each URL reaches it on, a forge's https and its ssh on 2222;
    /// another host or path is another place.
    #[test]
    fn a_port_does_not_make_another_place() {
        let cwd = std::path::Path::new("/");
        let place = |url: &str| place(OsStr::new(url), cwd);
        let https = place("https://forge.example/o/r.git");
        assert_eq!(place("ssh://git@forge.example:2222/o/r.git"), https);
        assert_eq!(place("git@forge.example:o/r.git"), https);
        assert_ne!(place("ssh://git@other.example:2222/o/r.git"), https);
        assert_ne!(place("https://forge.example/o/other.git"), https);
        assert_eq!(place("/srv/git/r.git"), place("/srv/git/r.git/"));
        // scp syntax has no port: `2222/o/r` is its path, another repository, the same one as
        // `https://forge.example/2222/o/r`; an absolute scp path is the ssh URL's, and a home
        // directory's path the root's, as a forge reads them
        assert_ne!(place("git@forge.example:2222/o/r.git"), https);
        assert_eq!(place("forge.example:r"), place("ssh://forge.example/~/r"));
        assert_eq!(place("forge.example:~/r"), place("ssh://forge.example/r"));
        assert_ne!(place("forge.example:~u/r"), place("ssh://forge.example/r"));
        // a bracketed host holds colons
        let v6 = place("ssh://git@[fd00::1]/srv/r.git");
        assert_eq!(place("git@[fd00::1]:/srv/r.git"), v6);
        assert_eq!(place("ssh://git@[fd00::1]:22/srv/r.git"), v6);
        assert_ne!(place("git@[fd00::2]:/srv/r.git"), v6);
        assert_eq!(
            place("git@forge.example:2222/o/r.git"),
            place("https://forge.example/2222/o/r")
        );
        assert_eq!(
            place("git@forge.example:/srv/r.git"),
            place("ssh://git@forge.example/srv/r.git")
        );
    }
}
