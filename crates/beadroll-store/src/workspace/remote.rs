use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use beadroll_core::json::Value;
use beadroll_core::metadata::Metadata;
use beadroll_git::{
    as_file_url, file_url_path, is_local_path, local_remote_digest, normalize_remote, realpath,
    remote_digest, safe_display_remote, without_password,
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
pub struct CheckedRemote {
    pub id: String,
    pub resolved: Option<OsString>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub url: OsString,
    pub own_push_url: bool,
    pub name: Option<OsString>,
}

impl Endpoint {
    pub fn at(url: impl Into<OsString>) -> Endpoint {
        Endpoint {
            url: url.into(),
            own_push_url: false,
            name: None,
        }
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
                url: without_password(&url).0,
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
        let mut value = without_password(value).0;
        if is_local_path(&value) {
            if rewritten(git, &value)? {
                return Ok(Endpoint::at(value));
            }
            if !value.as_bytes().starts_with(b"/") {
                let base = if typed == RemoteSource::Typed {
                    Some(self.settings.cwd.as_os_str().as_bytes().to_vec())
                } else {
                    (self.settings.toplevel()?).map(|top| top.into_os_string().into_vec())
                };
                if let Some(base) = base {
                    value = joined(base, &value);
                }
            }
            let real = realpath(&value, &self.settings.cwd).into_os_string();
            if real != value && rewritten(git, &value)? {
                return Ok(Endpoint::at(value));
            }
            value = real;
        }
        Ok(Endpoint::at(value))
    }

    pub fn remote(&self, override_: Option<&OsStr>) -> Result<Option<OsString>, Error> {
        Ok(self.endpoint(override_)?.map(|endpoint| endpoint.url))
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
        let tracked = self
            .config_str("remote")
            .filter(|tracked| !tracked.is_empty())
            .map(OsString::from);
        let used = match remembered {
            Ok(used) => used.filter(|used| !used.is_empty()),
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

    pub fn origin_endpoint(&self) -> Option<Endpoint> {
        let origin = self.origin.clone()?;
        Some(Endpoint {
            url: without_password(&origin).0,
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

    pub fn checked_remote(&self, remote: &Endpoint) -> Result<CheckedRemote, Error> {
        if is_local_path(&remote.url) {
            let resolved = self.place(&remote.url)?;
            return Ok(CheckedRemote {
                id: local_remote_digest(&remote.url, &resolved),
                resolved: Some(resolved),
            });
        }
        if let Some(path) = file_url_path(&remote.url) {
            let real = realpath(&path, &self.settings.cwd).into_os_string();
            let resolved = as_file_url(&real);
            return Ok(CheckedRemote {
                id: local_remote_digest(&remote.url, &resolved),
                resolved: Some(resolved),
            });
        }
        Ok(CheckedRemote {
            id: remote_digest(&remote.url),
            resolved: None,
        })
    }

    pub fn remote_id(&self, remote: &Endpoint) -> Result<String, Error> {
        Ok(self.checked_remote(remote)?.id)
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

struct Configured {
    url: OsString,
    push: bool,
}

fn configured_remote(git: &beadroll_git::Env, name: &OsStr) -> Result<Option<Configured>, Error> {
    let escaped = name.to_string_lossy().replace('.', "\\.");
    let pattern = format!("^remote\\.{escaped}\\.(push)?url$");
    let listed = git
        .git(["config", "--get-regexp", pattern.as_str()])
        .run()?;
    if !listed.success() {
        return Ok(None);
    }
    let url = configured_url(&listed.stdout, name.as_bytes());
    let push = listed_url(&listed.stdout, name.as_bytes(), b"pushurl").is_some();
    Ok((!url.is_empty()).then(|| Configured {
        url: OsString::from_vec(url),
        push,
    }))
}

pub(crate) fn configured_url(listed: &[u8], name: &[u8]) -> Vec<u8> {
    listed_url(listed, name, b"pushurl")
        .or_else(|| listed_url(listed, name, b"url"))
        .map(<[u8]>::to_vec)
        .unwrap_or_default()
}

pub(crate) fn listed_url<'a>(listed: &'a [u8], name: &[u8], key: &[u8]) -> Option<&'a [u8]> {
    let wanted = [&b"remote."[..], name, b".", key].concat();
    split_lines(listed).into_iter().find_map(|line| {
        let (listed_key, url) = match line.iter().position(|b| *b == b' ') {
            Some(at) => (&line[..at], &line[at + 1..]),
            None => (line, &b""[..]),
        };
        let url = beadroll_git::strip_text_bytes(url);
        (listed_key == wanted.as_slice() && !url.is_empty()).then_some(url)
    })
}

fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while at < data.len() {
        let width = match &data[at..] {
            [b'\r', b'\n', ..] => 2,
            [b'\n' | b'\r' | 0x0b | 0x0c | 0x1c | 0x1d | 0x1e, ..] => 1,
            [0xc2, 0x85, ..] => 2,
            [0xe2, 0x80, 0xa8 | 0xa9, ..] => 3,
            _ => 0,
        };
        if width == 0 {
            at += 1;
            continue;
        }
        lines.push(&data[start..at]);
        at += width;
        start = at;
    }
    if start < data.len() {
        lines.push(&data[start..]);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_at_unicode_boundaries() {
        assert_eq!(
            split_lines(b"a b\r\nc\xc2\x85d\xffe\n"),
            [&b"a b"[..], b"c", b"d\xffe"]
        );
    }

    #[test]
    fn a_remotes_configured_url_is_its_first_push_url_else_its_first_url() {
        let listed = b"remote.up.stream.url /fetch\nremote.up.stream.pushurl\n\
                       remote.up.stream.pushurl /push\nremote.up.stream.pushurl /second\n\
                       remote.Up.stream.pushurl /other\n";
        assert_eq!(configured_url(listed, b"up.stream"), b"/push");
        assert_eq!(configured_url(listed, b"Up.stream"), b"/other");
        assert_eq!(configured_url(listed, b"up"), b"");
        let fetched = b"remote.origin.url /fetch\nremote.origin.url /second\n";
        assert_eq!(configured_url(fetched, b"origin"), b"/fetch");
    }

    #[test]
    fn a_remote_is_remembered_and_compared_as_it_was_chosen() {
        let named = Endpoint {
            url: OsString::from("git@host:o/r.git"),
            own_push_url: true,
            name: Some(OsString::from("tracker")),
        };
        assert_eq!(named.chosen(), "tracker");
        assert_eq!(Endpoint::at("/srv/r.git").chosen(), "/srv/r.git");
    }
}
