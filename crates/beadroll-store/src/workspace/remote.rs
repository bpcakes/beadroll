use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use beadroll_core::json::Value;
use beadroll_core::metadata::Metadata;
use beadroll_git::{
    Output, is_local_path, local_remote_digest, normalize_remote, realpath, remote_digest,
    safe_display_remote, strip_text_bytes, without_password,
};

use super::Workspace;
use crate::MetadataRead;
use crate::error::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteSource {
    Remembered,
    Typed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NonEmptyUrl(OsString);

impl NonEmptyUrl {
    pub fn new(url: impl Into<OsString>) -> Result<Self, Error> {
        let url = url.into();
        if url.is_empty() {
            return Err(Error::Validation(
                "a remote URL must not be empty".to_owned(),
            ));
        }
        Ok(Self(url))
    }

    pub fn into_os_string(self) -> OsString {
        self.0
    }
}

impl std::ops::Deref for NonEmptyUrl {
    type Target = OsStr;

    fn deref(&self) -> &OsStr {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub url: NonEmptyUrl,
    pub own_push_url: bool,
    pub name: Option<OsString>,
}

impl Endpoint {
    pub fn at(url: impl Into<OsString>) -> Result<Endpoint, Error> {
        Ok(Endpoint {
            url: NonEmptyUrl::new(url)?,
            own_push_url: false,
            name: None,
        })
    }

    pub fn chosen(&self) -> &OsStr {
        self.name.as_deref().unwrap_or(&self.url)
    }
}

impl Workspace {
    pub fn remembered_remote(&self) -> Result<Option<OsString>, Error> {
        let meta = self.metadata(MetadataRead::Strict)?;
        self.remembered_remote_in(&meta)
    }

    fn remembered_remote_in(&self, meta: &Metadata) -> Result<Option<OsString>, Error> {
        Ok(match meta.value("remote") {
            Some(Value::Str(remote)) if !self.is_origin_chosen(OsStr::new(remote))? => {
                Some(OsString::from(remote))
            }
            _ => None,
        })
    }

    pub(crate) fn is_origin_chosen(&self, chosen: &OsStr) -> Result<bool, Error> {
        let Some(origin) = self.origin.clone() else {
            return Ok(false);
        };
        if chosen == "origin" {
            return Ok(true);
        }
        if chosen.is_empty() || self.names_remote(chosen)? {
            return Ok(false);
        }
        if self.is_origin_url(chosen, RemoteSource::Remembered) {
            return Ok(true);
        }
        let url = without_password(chosen).0;
        let cwd = &self.settings.cwd;
        Ok(!is_local_path(&url)
            && !is_local_path(&origin)
            && normalize_remote(&url, cwd) == normalize_remote(&origin, cwd)
            && !self.rewrites(&url)?
            && !self.rewrites(&origin)?)
    }

    pub fn is_origin_url(&self, value: &OsStr, typed: RemoteSource) -> bool {
        let Some(origin) = self.origin.as_deref() else {
            return false;
        };
        let relative = is_local_path(value) && !value.as_bytes().starts_with(b"/");
        !(typed == RemoteSource::Typed && relative)
            && without_password(value).0 == without_password(origin).0
    }

    pub fn resolve_endpoint(
        &self,
        value: &OsStr,
        remote_source: RemoteSource,
    ) -> Result<Endpoint, Error> {
        if name_shaped(value)
            && let Some(Configured { url, push }) = configured_remote(&self.settings.git, value)?
        {
            return Ok(Endpoint {
                url: NonEmptyUrl::new(without_password(&url).0)?,
                own_push_url: push,
                name: Some(value.to_owned()),
            });
        }
        if self.is_origin_url(value, remote_source)
            && let Some(origin) = self.origin_endpoint()
        {
            return Ok(origin);
        }
        self.endpoint_at(value, remote_source)
    }

    pub fn names_remote(&self, value: &OsStr) -> Result<bool, Error> {
        Ok(name_shaped(value) && configured_remote(&self.settings.git, value)?.is_some())
    }

    pub fn rewrites(&self, url: &OsStr) -> Result<bool, Error> {
        rewritten(&self.settings.git, url)
    }

    fn endpoint_at(&self, value: &OsStr, typed: RemoteSource) -> Result<Endpoint, Error> {
        let git = &self.settings.git;
        let mut endpoint = Endpoint::at(without_password(value).0)?;
        if is_local_path(&endpoint.url) {
            if rewritten(git, &endpoint.url)? {
                return Ok(endpoint);
            }
            if !endpoint.url.as_bytes().starts_with(b"/") {
                let base = if typed == RemoteSource::Typed {
                    Some(self.settings.cwd.as_os_str().as_bytes().to_vec())
                } else {
                    (self.settings.toplevel()?).map(|top| top.into_os_string().into_vec())
                };
                if let Some(base) = base {
                    endpoint.url = NonEmptyUrl::new(joined(base, &endpoint.url))?;
                }
            }
            let real = realpath(&endpoint.url, &self.settings.cwd).into_os_string();
            if real != *endpoint.url && rewritten(git, &endpoint.url)? {
                return Ok(endpoint);
            }
            endpoint.url = NonEmptyUrl::new(real)?;
        }
        Ok(endpoint)
    }

    pub fn endpoint(&self, override_: Option<&OsStr>) -> Result<Option<Endpoint>, Error> {
        let typed = override_
            .filter(|value| !value.is_empty())
            .or_else(|| self.settings.var("BEAD_REMOTE"));
        if let Some(typed) = typed {
            return self.resolve_endpoint(typed, RemoteSource::Typed).map(Some);
        }
        self.endpoint_with_remembered(self.remembered_remote())
    }

    pub fn endpoint_from_meta(&self, meta: &Metadata) -> Result<Option<Endpoint>, Error> {
        if let Some(typed) = self.settings.var("BEAD_REMOTE") {
            return self.resolve_endpoint(typed, RemoteSource::Typed).map(Some);
        }
        self.endpoint_with_remembered(self.remembered_remote_in(meta))
    }

    fn endpoint_with_remembered(
        &self,
        remembered: Result<Option<OsString>, Error>,
    ) -> Result<Option<Endpoint>, Error> {
        let tracked = self.config.remote().map(OsString::from);
        let used = match remembered {
            Ok(used) => used.filter(|used| !used.is_empty()),
            Err(error @ (Error::Cancelled | Error::Timeout)) => return Err(error),
            Err(error) if tracked.is_none() => return Err(error),
            Err(_) => None,
        };
        if let (Some(tracked), Some(used)) = (&tracked, &used)
            && !self.same_choice(tracked, used)?
        {
            let tracked_shown = safe_display_remote(tracked)
                .map(|safe| String::from_utf8_lossy(&safe.bytes).into_owned());
            let used_shown = safe_display_remote(used)
                .map(|safe| String::from_utf8_lossy(&safe.bytes).into_owned());
            let detail = match (tracked_shown, used_shown) {
                (Some(tracked), Some(used)) => format!(
                    ".beadroll.json names coordination remote {tracked}, but this tracker already \
                     coordinates through {used}"
                ),
                _ => ".beadroll.json names a different coordination remote than this tracker \
                      already coordinates through"
                    .to_owned(),
            };
            return Err(Error::Config(format!(
                "{detail}; change it deliberately with `bead sync --remote` or `bead init \
                 --tracked --remote`"
            )));
        }
        match tracked.or(used) {
            Some(chosen) => self
                .resolve_endpoint(&chosen, RemoteSource::Remembered)
                .map(Some),
            None => Ok(self.origin_endpoint()),
        }
    }

    pub(crate) fn origin_endpoint(&self) -> Option<Endpoint> {
        let origin = self.origin.as_ref()?;
        Some(Endpoint {
            url: NonEmptyUrl::new(without_password(origin).0).ok()?,
            own_push_url: self.origin_push,
            name: Some(OsString::from("origin")),
        })
    }

    fn same_choice(&self, tracked: &OsStr, used: &OsStr) -> Result<bool, Error> {
        let tracked = self.resolve_endpoint(tracked, RemoteSource::Remembered)?;
        let used = self.resolve_endpoint(used, RemoteSource::Remembered)?;
        match (&tracked.name, &used.name) {
            (Some(tracked), Some(used)) => Ok(tracked == used),
            (None, None) => Ok(tracked.url == used.url),
            (Some(name), None) => self.saved_for(name, &used.url),
            (None, Some(_)) => Ok(false),
        }
    }

    fn saved_for(&self, name: &OsStr, saved: &OsStr) -> Result<bool, Error> {
        if saved.as_bytes().starts_with(b"-") {
            return Ok(false);
        }
        let git = &self.settings.git;
        let ask = |args: &[&OsStr]| -> Result<Option<OsString>, Error> {
            let asked = git.git(args).run()?;
            let url = OsString::from_vec(beadroll_core::text::strip_bytes(&asked.stdout).to_vec());
            Ok(asked.success().then_some(url))
        };
        let (remote, get_url, push) = (OsStr::new("remote"), OsStr::new("get-url"), "--push");
        let answers = [
            ask(&[remote, get_url, name])?,
            ask(&[remote, get_url, OsStr::new(push), name])?,
            ask(&[OsStr::new("ls-remote"), OsStr::new("--get-url"), saved])?,
        ];
        let mut places = Vec::new();
        for answer in answers {
            let Some(url) = answer else {
                return Ok(false);
            };
            places.push(self.place(&without_password(&url).0)?);
        }
        Ok(places.windows(2).all(|pair| pair[0] == pair[1]))
    }

    pub fn remote_id(&self, remote: &Endpoint) -> Result<String, Error> {
        if !is_local_path(&remote.url) {
            return Ok(remote_digest(&remote.url));
        }
        let resolved = self.place(&remote.url)?;
        Ok(local_remote_digest(&remote.url, &resolved))
    }

    fn place(&self, url: &OsStr) -> Result<OsString, Error> {
        if !is_local_path(url) {
            return Ok(url.to_owned());
        }
        let mut path = url.to_owned();
        if !url.as_bytes().starts_with(b"/")
            && let Some(top) = self.settings.toplevel()?
        {
            path = joined(top.into_os_string().into_vec(), url);
        }
        Ok(realpath(&path, &self.settings.cwd).into_os_string())
    }
}

fn joined(mut base: Vec<u8>, value: &OsStr) -> OsString {
    if !base.is_empty() && !base.ends_with(b"/") {
        base.push(b'/');
    }
    base.extend_from_slice(value.as_bytes());
    OsString::from_vec(base)
}

fn name_shaped(value: &OsStr) -> bool {
    !value.is_empty()
        && value
            .as_bytes()
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn rewritten(git: &beadroll_git::Env, url: &OsStr) -> Result<bool, Error> {
    let rules = git
        .git([
            "config",
            "--null",
            "--get-regexp",
            r"^url\..+\.(insteadof|pushinsteadof)$",
        ])
        .run()?;
    let url = url.as_bytes();
    Ok(rules.success()
        && rules.stdout.split(|b| *b == 0).any(|rule| {
            let prefix = rule
                .iter()
                .position(|b| *b == b'\n')
                .map(|at| &rule[at + 1..]);
            prefix.is_some_and(|prefix| url.starts_with(prefix))
        }))
}

pub(crate) struct Configured {
    pub(crate) url: OsString,
    pub(crate) push: bool,
}

fn configured_remote(git: &beadroll_git::Env, name: &OsStr) -> Result<Option<Configured>, Error> {
    let escaped = name.to_string_lossy().replace('.', "\\.");
    let pattern = format!("^remote\\.{escaped}\\.(push)?url$");
    let listed = git
        .git(["config", "--get-regexp", pattern.as_str()])
        .run()?;
    Ok(configured_url(&listed, name.as_bytes()))
}

pub(crate) fn configured_url(listed: &Output, name: &[u8]) -> Option<Configured> {
    if !listed.success() {
        return None;
    }
    let prefix = [&b"remote."[..], name, b"."].concat();
    let mut fetch = None;
    for line in listed.stdout_lines() {
        let Some(at) = line.iter().position(|b| *b == b' ') else {
            continue;
        };
        let Some(key) = line[..at].strip_prefix(prefix.as_slice()) else {
            continue;
        };
        let url = strip_text_bytes(&line[at + 1..]);
        if url.is_empty() {
            continue;
        }
        match key {
            b"pushurl" => {
                return Some(Configured {
                    url: OsStr::from_bytes(url).to_owned(),
                    push: true,
                });
            }
            b"url" if fetch.is_none() => fetch = Some(OsStr::from_bytes(url)),
            _ => {}
        }
    }
    fetch.map(|url| Configured {
        url: url.to_owned(),
        push: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use beadroll_git::Ended;

    fn listing(stdout: &[u8]) -> Output {
        Output {
            ended: Ended::Exit(0),
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn lines_split_at_unicode_boundaries() {
        let output = listing(b"a b\r\nc\xc2\x85d\xffe\n");
        assert!(output.stdout_lines().eq([&b"a b"[..], b"c", b"d\xffe"]));
    }

    #[test]
    fn a_remotes_configured_url_is_its_first_push_url_else_its_first_url() {
        let listed = listing(
            b"remote.up.stream.url /fetch\nremote.up.stream.pushurl\n\
                       remote.up.stream.pushurl /push\nremote.up.stream.pushurl /second\n\
                       remote.Up.stream.pushurl /other\n",
        );
        let pushed = configured_url(&listed, b"up.stream").unwrap();
        assert_eq!(pushed.url, "/push");
        assert!(pushed.push);
        assert_eq!(configured_url(&listed, b"Up.stream").unwrap().url, "/other");
        assert!(configured_url(&listed, b"up").is_none());
        let fetched = listing(b"remote.origin.url /fetch\nremote.origin.url /second\n");
        let origin = configured_url(&fetched, b"origin").unwrap();
        assert_eq!(origin.url, "/fetch");
        assert!(!origin.push);
    }

    #[test]
    fn empty_push_urls_and_unsuccessful_listings_do_not_override_remote_selection() {
        let mut listed = listing(b"remote.x.url \xc2\xa0repo/\xff \r\nremote.x.pushurl \t \xe2\x80\xa8remote.y.pushurl /other");
        let chosen = configured_url(&listed, b"x").unwrap();
        assert_eq!(chosen.url.as_bytes(), b"repo/\xff");
        assert!(!chosen.push);
        listed.ended = Ended::Exit(1);
        assert!(configured_url(&listed, b"x").is_none());
    }

    #[test]
    fn endpoints_reject_empty_urls_and_keep_non_utf8_paths() {
        assert!(matches!(Endpoint::at(""), Err(Error::Validation(_))));
        let path = OsStr::from_bytes(b"repo/\xff");
        assert_eq!(Endpoint::at(path).unwrap().chosen(), path);
    }

    #[test]
    fn a_remote_is_remembered_and_compared_as_it_was_chosen() {
        let named = Endpoint {
            url: NonEmptyUrl::new("git@host:o/r.git").unwrap(),
            own_push_url: true,
            name: Some(OsString::from("tracker")),
        };
        assert_eq!(named.chosen(), "tracker");
        assert_eq!(Endpoint::at("/srv/r.git").unwrap().chosen(), "/srv/r.git");
    }

    #[test]
    fn endpoint_with_remembered_propagates_cancellation_and_timeout_even_when_tracked() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use beadroll_core::configuration::Configuration;
        use beadroll_core::json::Fields;

        let dir = tempfile::tempdir().unwrap();
        let vars = BTreeMap::from([(
            OsString::from("BEAD_HOME"),
            dir.path().join("home").into_os_string(),
        )]);
        let settings = Arc::new(
            crate::Settings::from_process(
                vars,
                Some(dir.path().to_path_buf()),
                dir.path().as_os_str().to_owned(),
                dir.path().to_path_buf(),
                &|_| None,
            )
            .unwrap(),
        );
        let config =
            Configuration::from_value(Fields::new().with("remote", "tracked").into_value())
                .unwrap();
        let ws = Workspace::new(settings, "ws-tracked", None, None, config).unwrap();
        assert!(matches!(
            ws.endpoint_with_remembered(Err(Error::Cancelled)),
            Err(Error::Cancelled)
        ));
        assert!(matches!(
            ws.endpoint_with_remembered(Err(Error::Timeout)),
            Err(Error::Timeout)
        ));
    }
}
