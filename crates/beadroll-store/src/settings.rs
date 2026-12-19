use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use beadroll_core::text::{parse_float, parse_integer, repr_str};
use beadroll_git::{Checkout, Env, Fact, Output, REPO_LOCATION_ENV};

use crate::error::Error;
use crate::failpoint::{Failpoints, Fired};

pub const ROTATE_BYTES: i128 = 256 * 1024;
const NET_TIMEOUT: Duration = Duration::from_secs(45);
pub(crate) const REPACK_LOOSE: i128 = 1000;
pub(crate) const REPACK_PACKS: i128 = 40;

#[derive(Clone, Debug, Default)]
pub struct Clock {
    offset_ns: i128,
    failpoints: Option<Arc<Failpoints>>,
}

impl Clock {
    pub fn system() -> Clock {
        Clock::default()
    }

    #[cfg(test)]
    pub(crate) fn shifted(offset_ns: i128) -> Clock {
        Clock {
            offset_ns,
            failpoints: None,
        }
    }

    pub(crate) fn with_failpoints(failpoints: Arc<Failpoints>) -> Clock {
        Clock {
            offset_ns: 0,
            failpoints: Some(failpoints),
        }
    }

    pub fn now_ns(&self) -> i128 {
        let now = self.real_ns().saturating_add(self.offset_ns);
        match self.failpoints.as_ref().and_then(|f| f.hit("clock")) {
            Some(Fired::Offset(ns)) => now.saturating_add(ns),
            Some(Fired::At(ns)) => ns,
            _ => now,
        }
    }

    pub fn real_ns(&self) -> i128 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(since) => since.as_nanos() as i128,
            Err(before) => -(before.duration().as_nanos() as i128),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    bead_home: Option<(OsString, OsString)>,
    user_home: OsString,
    pub rotate_bytes: i128,
    pub net_timeout: Option<Duration>,
    pub repack_loose: i128,
    pub repack_packs: i128,
    pub git: Env,
    pub checkout: Checkout,
    pub cwd: PathBuf,
    pub clock: Clock,
    pub failpoints: Arc<Failpoints>,
    pub build: Option<String>,
    pub os_login: Option<String>,
    os_login_lookup: Option<fn() -> Option<String>>,
    pub prepare_workers: usize,
}

impl Settings {
    pub fn from_process(
        vars: BTreeMap<OsString, OsString>,
        cwd: Option<PathBuf>,
        user_home: OsString,
        tmp: PathBuf,
        home_of: &dyn Fn(&OsStr) -> Option<OsString>,
    ) -> Result<Settings, Error> {
        let get = |name: &str| vars.get(OsStr::new(name)).filter(|v| !v.is_empty());
        let int = |name: &str, default: i128| -> Result<i128, Error> {
            get(name).map_or(Ok(default), |value| {
                let read = value.to_str().and_then(parse_integer);
                read.map(|n| n.as_i128()).ok_or_else(|| {
                    Error::Config(format!(
                        "{name} must be a whole number, not {}",
                        repr_str(&value.to_string_lossy())
                    ))
                })
            })
        };
        let net_timeout = get("BEAD_NET_TIMEOUT").map_or(Ok(Some(NET_TIMEOUT)), |value| {
            let seconds = value.to_str().and_then(parse_float);
            seconds
                .map(|s| Duration::try_from_secs_f64(s.max(0.0)).ok())
                .ok_or_else(|| {
                    Error::Config(format!(
                        "BEAD_NET_TIMEOUT must be a number of seconds, not {}",
                        repr_str(&value.to_string_lossy())
                    ))
                })
        })?;
        let bead_home =
            get("BEAD_HOME").map(|value| (value.clone(), expand_user(value, &user_home, home_of)));
        let failpoints = Arc::new(Failpoints::from_env(
            get("BEAD_FAILPOINTS").map(OsString::as_os_str),
        )?);
        Ok(Settings {
            bead_home,
            rotate_bytes: int("BEAD_ROTATE_BYTES", ROTATE_BYTES)?,
            net_timeout,
            repack_loose: int("BEAD_REPACK_LOOSE", REPACK_LOOSE)?,
            repack_packs: int("BEAD_REPACK_PACKS", REPACK_PACKS)?,
            git: Env::new(vars, cwd.clone(), tmp)?,
            checkout: Checkout::default(),
            cwd: cwd.unwrap_or_else(|| PathBuf::from(".")),
            user_home,
            clock: Clock::with_failpoints(Arc::clone(&failpoints)),
            failpoints,
            build: None,
            os_login: None,
            os_login_lookup: None,
            prepare_workers: 0,
        })
    }

    pub fn with_os_login_lookup(mut self, lookup: fn() -> Option<String>) -> Self {
        self.os_login_lookup = Some(lookup);
        self
    }

    pub fn resolve_os_login(&self) -> Option<String> {
        if let Some(login) = self.os_login.as_deref().filter(|value| !value.is_empty()) {
            return Some(login.to_owned());
        }
        for key in ["LOGNAME", "USER"] {
            if let Some(value) = self
                .var(key)
                .and_then(OsStr::to_str)
                .filter(|value| !value.is_empty())
            {
                return Some(value.to_owned());
            }
        }
        self.os_login_lookup
            .and_then(|lookup| lookup())
            .filter(|name| !name.is_empty())
    }

    pub fn detached(&self) -> Result<Settings, Error> {
        let mut vars: BTreeMap<OsString, OsString> = self
            .git
            .vars()
            .iter()
            .filter(|(name, _)| {
                *name != OsStr::new("GIT_CONFIG")
                    && !REPO_LOCATION_ENV
                        .iter()
                        .any(|gone| OsStr::new(gone) == *name)
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        for key in [
            "HOME",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "XDG_CONFIG_HOME",
        ] {
            if let Some(value) = vars.get_mut(OsStr::new(key))
                && !value.is_empty()
                && !value.as_bytes().starts_with(b"/")
            {
                if !self.cwd.is_absolute() {
                    return Err(Error::Config(format!(
                        "{key} must be an absolute path when the working directory is unavailable"
                    )));
                }
                *value = join_path(&self.cwd, value).into_os_string();
            }
        }
        let user_home =
            if !self.user_home.is_empty() && !self.user_home.as_bytes().starts_with(b"/") {
                if !self.cwd.is_absolute() {
                    return Err(Error::Config(
                        "HOME must be an absolute path when the working directory is unavailable"
                            .to_owned(),
                    ));
                }
                join_path(&self.cwd, &self.user_home).into_os_string()
            } else {
                self.user_home.clone()
            };
        let root = PathBuf::from("/");
        let git = self.git.with_vars(vars)?.with_dir(root.clone());
        Ok(Settings {
            bead_home: self.bead_home.clone(),
            user_home,
            rotate_bytes: self.rotate_bytes,
            net_timeout: self.net_timeout,
            repack_loose: self.repack_loose,
            repack_packs: self.repack_packs,
            git,
            checkout: Checkout::detached(),
            cwd: root,
            clock: self.clock.clone(),
            failpoints: Arc::clone(&self.failpoints),
            build: self.build.clone(),
            os_login: self.os_login.clone(),
            os_login_lookup: self.os_login_lookup,
            prepare_workers: self.prepare_workers,
        })
    }

    pub fn var(&self, name: &str) -> Option<&OsStr> {
        self.git.var(name).filter(|value| !value.is_empty())
    }

    pub fn without_lazy_fetch(mut self) -> Result<Settings, beadroll_git::Error> {
        self.git = self.git_without_lazy_fetch()?;
        Ok(self)
    }

    pub(crate) fn git_without_lazy_fetch(&self) -> Result<Env, beadroll_git::Error> {
        let mut vars = self.git.vars().clone();
        vars.insert("GIT_NO_LAZY_FETCH".into(), "1".into());
        self.git.with_vars(vars)
    }

    pub fn fact(&self, fact: Fact) -> Result<Output, beadroll_git::Error> {
        self.checkout.fact(&self.git, fact)
    }

    pub fn toplevel(&self) -> Result<Option<PathBuf>, beadroll_git::Error> {
        let top = self.fact(Fact::Toplevel)?;
        Ok(top.success().then(|| {
            let line = top.stdout.strip_suffix(b"\n").unwrap_or(&top.stdout);
            PathBuf::from(OsStr::from_bytes(line))
        }))
    }

    pub fn home(&self) -> Result<PathBuf, Error> {
        let Some((value, expanded)) = &self.bead_home else {
            return Ok(
                normalize_path(&expand_user(OsStr::new("~"), &self.user_home, &|_| None))
                    .join(".local")
                    .join("state")
                    .join("beadroll"),
            );
        };
        let path = normalize_path(expanded);
        if !path.is_absolute() {
            return Err(Error::Config(format!(
                "BEAD_HOME must be an absolute path, not {}: the store never lives in a checkout",
                repr_str(&value.to_string_lossy())
            )));
        }
        Ok(path)
    }
}

fn expand_user(
    path: &OsStr,
    user_home: &OsStr,
    home_of: &dyn Fn(&OsStr) -> Option<OsString>,
) -> OsString {
    let bytes = path.as_bytes();
    if !bytes.starts_with(b"~") {
        return path.to_owned();
    }
    let end = bytes[1..]
        .iter()
        .position(|b| *b == b'/')
        .map_or(bytes.len(), |at| at + 1);
    let named;
    let home = if end == 1 {
        user_home
    } else {
        match home_of(OsStr::from_bytes(&bytes[1..end])) {
            Some(found) => {
                named = found;
                named.as_os_str()
            }
            None => return path.to_owned(),
        }
    };
    let mut home = home.as_bytes();
    while let Some(trimmed) = home.strip_suffix(b"/") {
        home = trimmed;
    }
    let expanded = [home, &bytes[end..]].concat();
    if expanded.is_empty() {
        return OsString::from("/");
    }
    OsString::from_vec(expanded)
}

pub fn normalize_path(path: &OsStr) -> PathBuf {
    let bytes = path.as_bytes();
    let root: &[u8] = if bytes.starts_with(b"//") && !bytes.starts_with(b"///") {
        b"//"
    } else if bytes.starts_with(b"/") {
        b"/"
    } else {
        b""
    };
    let parts: Vec<&[u8]> = bytes
        .split(|b| *b == b'/')
        .filter(|part| !part.is_empty() && *part != b".")
        .collect();
    let joined = parts.join(&b'/');
    let out = [root, &joined].concat();
    if out.is_empty() {
        return PathBuf::from(".");
    }
    PathBuf::from(OsString::from_vec(out))
}

pub(crate) fn join_path(base: &Path, rest: &OsStr) -> PathBuf {
    if rest.as_bytes().starts_with(b"/") {
        return normalize_path(rest);
    }
    let joined = [base.as_os_str().as_bytes(), b"/", rest.as_bytes()].concat();
    normalize_path(OsStr::from_bytes(&joined))
}

#[cfg(test)]
impl Settings {
    pub(crate) fn at_home(home: &Path, failpoints: Option<&str>) -> Settings {
        let mut vars = BTreeMap::from([(OsString::from("BEAD_HOME"), home.as_os_str().to_owned())]);
        if let Some(failpoints) = failpoints {
            vars.insert("BEAD_FAILPOINTS".into(), failpoints.into());
        }
        Settings::from_process(vars, None, OsString::new(), std::env::temp_dir(), &|_| None)
            .expect("a home's settings")
    }
}

#[cfg(test)]
mod tests;
