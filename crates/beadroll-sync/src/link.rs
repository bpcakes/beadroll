mod asked;
#[cfg(test)]
mod cancellation;
mod fetch;
mod helpers;
mod known;
mod merge;
mod publish;
mod read;
mod write;

#[cfg(test)]
pub(crate) use merge::drop_probe as merge_drop_probe;
pub(crate) use merge::{MergeFacts, MergeProgress, Merged};
pub(crate) use publish::PublishFailure;
pub use publish::PublishMode;

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;

use beadroll_core::json::Object;
use beadroll_git::{
    Env, IoError, ObjectFormat, Oid, local_damage, normalize_remote, sync_env, transport_config,
    transport_settings, with_settings,
};
use beadroll_store::{
    Endpoint, Memo, SyncMeta, Workspace, dir_entries, has_suffix, hex_token, layout, private_dir,
};

use crate::counts;
use crate::error::Error;
use crate::tx::Spent;

use self::helpers::Helpers;
use self::known::KnownObjects;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushUrl {
    Rewrite,
    Explicit,
}

#[derive(Debug)]
pub struct Link<'a> {
    ws: &'a Workspace,
    endpoint: Endpoint,
    sync_meta: SyncMeta,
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
    let place = |url: &OsStr| place(url, cwd);
    if place(&fetched) == place(&pushed) {
        return Ok(());
    }
    let shown = beadroll_git::display_remote_text;
    let named = remote.name.as_deref().map_or_else(
        || shown(&remote.url),
        |name| name.to_string_lossy().into_owned(),
    );
    Err(Error::Store(beadroll_store::Error::Config(format!(
        "{named} fetches from {} and pushes to {} (a url.*.pushInsteadOf rule): bead reads back \
         what it publishes, so it needs one repository: set remote.{named}.pushurl, or drop the rule",
        shown(&fetched),
        shown(&pushed)
    ))))
}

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

fn home_as_root(place: &[u8]) -> Vec<u8> {
    if place.starts_with(b"/") {
        return place.to_vec();
    }
    let host_end = place.iter().position(|b| *b == b'/').unwrap_or(place.len());
    match place[host_end..].strip_prefix(b"/~/") {
        Some(path) => [&place[..host_end], b"/", path].concat(),
        None => place.to_vec(),
    }
}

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

fn rewrite(rules: &[(&[u8], &[u8])], url: &[u8]) -> Option<Vec<u8>> {
    let (base, prefix) = (rules.iter())
        .filter(|(_, prefix)| !prefix.is_empty() && url.starts_with(prefix))
        .max_by_key(|(_, prefix)| prefix.len())?;
    Some([base, &url[prefix.len()..]].concat())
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
            sync_meta,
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

    pub fn env(&self) -> &Env {
        &self.env
    }

    pub(crate) fn sync_meta(&self) -> &SyncMeta {
        &self.sync_meta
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
        defining_remote(
            &self.env,
            &self.remote_name,
            &self.endpoint.url,
            if self.endpoint.own_push_url {
                PushUrl::Explicit
            } else {
                PushUrl::Rewrite
            },
        )
    }

    pub(crate) fn endpoint(&self) -> &Endpoint {
        &self.endpoint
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
                if local_damage(&said) {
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
    }

    fn memo(&mut self) -> &mut Memo {
        let ws = self.ws;
        self.memo.get_or_insert_with(|| Memo::load(ws))
    }

    fn forget_blobs(&mut self) {
        self.memo().forget_blobs();
        self.known.forget_made();
    }

    fn save_memo(&mut self) {
        if let Some(memo) = &mut self.memo {
            memo.save(self.ws);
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
        self.object_format = None;
        self.remote_counts.clear();
        Ok(())
    }

    pub fn maintain(&mut self) -> Result<bool, Error> {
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
        let repacked = self.run(&[
            OsStr::new("repack"),
            "-a".as_ref(),
            "-d".as_ref(),
            "-q".as_ref(),
        ])?;
        self.known.forget_made();
        if !repacked.success() {
            return Ok(false);
        }
        self.run(&[OsStr::new("prune"), "--expire=1.hour.ago".as_ref()])?;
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
    use super::*;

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
        assert_ne!(place("git@forge.example:2222/o/r.git"), https);
        assert_eq!(place("forge.example:r"), place("ssh://forge.example/~/r"));
        assert_eq!(place("forge.example:~/r"), place("ssh://forge.example/r"));
        assert_ne!(place("forge.example:~u/r"), place("ssh://forge.example/r"));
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
