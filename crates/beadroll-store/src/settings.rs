use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use beadroll_core::text::{parse_float, parse_integer, repr_str};
use beadroll_git::{Checkout, Env, Fact, Output, REPO_LOCATION_ENV};

use crate::error::Error;
use crate::failpoint::{CrashHooks, Failpoints, Fired};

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
            CrashHooks {
                before_push: get("BEAD_TEST_CRASH_BEFORE_PUSH").is_some(),
                after_push: get("BEAD_TEST_CRASH_AFTER_PUSH").is_some(),
            },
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
        })
    }

    pub fn detached(&self) -> Result<Settings, Error> {
        let vars: BTreeMap<OsString, OsString> = self
            .git
            .vars()
            .iter()
            .filter(|(name, _)| {
                !REPO_LOCATION_ENV
                    .iter()
                    .any(|gone| OsStr::new(gone) == *name)
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let root = PathBuf::from("/");
        let git = self.git.with_vars(vars)?.with_dir(root.clone());
        Ok(Settings {
            bead_home: self.bead_home.clone(),
            user_home: self.user_home.clone(),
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
        })
    }

    pub fn var(&self, name: &str) -> Option<&OsStr> {
        self.git.var(name).filter(|value| !value.is_empty())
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
mod tests {
    use super::*;

    fn settings(vars: &[(&str, &str)]) -> Result<Settings, Error> {
        Settings::from_process(
            vars.iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                .collect(),
            Some(PathBuf::from("/w")),
            OsString::from("/srv/u/"),
            PathBuf::from("/tmp"),
            &|name| (name == "alice").then(|| OsString::from("/srv/alice//")),
        )
    }

    #[test]
    fn the_store_root_follows_bead_home_rules() {
        let home = |vars: &[(&str, &str)]| settings(vars).unwrap().home();
        assert_eq!(
            home(&[]).unwrap(),
            Path::new("/srv/u/.local/state/beadroll")
        );
        assert_eq!(
            home(&[("BEAD_HOME", "")]).unwrap(),
            Path::new("/srv/u/.local/state/beadroll")
        );
        assert_eq!(
            home(&[("BEAD_HOME", "~/s//x/./")]).unwrap(),
            Path::new("/srv/u/s/x")
        );
        let refused = home(&[("BEAD_HOME", "rel")]).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "BEAD_HOME must be an absolute path, not 'rel': the store never lives in a checkout"
        );
        assert_eq!(
            home(&[("BEAD_HOME", "~x/y")]).unwrap_err().code().as_str(),
            "CONFIG"
        );
    }

    #[test]
    fn a_clock_shifted_past_its_range_saturates() {
        assert_eq!(Clock::shifted(i128::MAX).now_ns(), i128::MAX);
    }

    #[test]
    fn numeric_settings_default_as_documented() {
        let s = settings(&[]).unwrap();
        assert_eq!(
            (
                s.rotate_bytes,
                s.net_timeout,
                s.repack_loose,
                s.repack_packs
            ),
            (262_144, Some(Duration::from_secs(45)), 1000, 40)
        );
    }

    #[test]
    fn numeric_settings_accept_supported_syntax_and_refuse_the_rest() {
        let s = settings(&[
            ("BEAD_ROTATE_BYTES", " 10 "),
            ("BEAD_NET_TIMEOUT", "0.25"),
            ("BEAD_REPACK_LOOSE", ""),
        ])
        .unwrap();
        assert_eq!(
            (s.rotate_bytes, s.net_timeout, s.repack_loose),
            (10, Some(Duration::from_millis(250)), 1000)
        );
        let unlimited = settings(&[("BEAD_NET_TIMEOUT", "inf")]).unwrap();
        assert_eq!(unlimited.net_timeout, None);
        let none = settings(&[("BEAD_NET_TIMEOUT", "-1")]).unwrap();
        assert_eq!(none.net_timeout, Some(Duration::ZERO));
        let bad = settings(&[("BEAD_NET_TIMEOUT", "soon")]).unwrap_err();
        assert_eq!(bad.code().as_str(), "CONFIG");
        assert!(settings(&[("BEAD_REPACK_PACKS", "1.5")]).is_err());
        let wide = "9".repeat(60);
        let refused = settings(&[("BEAD_ROTATE_BYTES", wide.as_str())]).unwrap_err();
        assert_eq!(refused.code().as_str(), "CONFIG");
        let most = i128::MAX.to_string();
        let read = settings(&[("BEAD_ROTATE_BYTES", most.as_str())]).unwrap();
        assert_eq!(read.rotate_bytes, i128::MAX);
        assert!(settings(&[("BEAD_ROTATE_BYTES", " 1_0 ")]).is_err());
        assert_eq!(
            settings(&[("BEAD_ROTATE_BYTES", " +10 ")])
                .unwrap()
                .rotate_bytes,
            10
        );
    }

    #[test]
    fn paths_normalize_separators_and_current_directory_components() {
        assert_eq!(normalize_path(OsStr::new("//a/./b//")), Path::new("//a/b"));
        assert_eq!(normalize_path(OsStr::new("///a")), Path::new("/a"));
        assert_eq!(
            join_path(Path::new("/r"), OsStr::new("./x/")),
            Path::new("/r/x")
        );
        assert_eq!(
            join_path(Path::new("/r"), OsStr::new("/abs")),
            Path::new("/abs")
        );
        assert_eq!(expand_user(OsStr::new("~"), OsStr::new(""), &|_| None), "/");
    }

    #[test]
    fn detached_settings_strip_repo_env_keep_git_config_and_isolate_sha256_checkouts() {
        let dir = tempfile::tempdir().unwrap();
        let sha256_repo = dir.path().join("sha256");
        std::fs::create_dir_all(&sha256_repo).unwrap();
        let base_vars = BTreeMap::from([
            (
                OsString::from("PATH"),
                std::env::var_os("PATH").unwrap_or_default(),
            ),
            (
                OsString::from("BEAD_HOME"),
                dir.path().join("home").into_os_string(),
            ),
            (OsString::from("GIT_DIR"), OsString::from("/bad/git")),
            (OsString::from("GIT_WORK_TREE"), OsString::from("/bad/wt")),
            (
                OsString::from("GIT_CONFIG_GLOBAL"),
                OsString::from("/kept/global.gitconfig"),
            ),
            (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
            (
                OsString::from("GIT_CONFIG_PARAMETERS"),
                OsString::from("'user.name=alice'"),
            ),
            (OsString::from("GIT_CONFIG_COUNT"), OsString::from("1")),
            (OsString::from("GIT_CONFIG_KEY_0"), OsString::from("x.y")),
            (OsString::from("GIT_CONFIG_VALUE_0"), OsString::from("z")),
        ]);
        let mut orig = Settings::from_process(
            base_vars,
            Some(sha256_repo.clone()),
            dir.path().as_os_str().to_owned(),
            dir.path().to_path_buf(),
            &|_| None,
        )
        .unwrap();
        orig.os_login = Some("georg".to_owned());

        // Initialize a real SHA-256 checkout at sha256_repo.
        let init_env = Env::new(
            [
                (
                    OsString::from("PATH"),
                    std::env::var_os("PATH").unwrap_or_default(),
                ),
                (OsString::from("HOME"), dir.path().as_os_str().to_owned()),
            ],
            Some(sha256_repo),
            dir.path().to_path_buf(),
        )
        .unwrap();
        init_env
            .git(["init", "-q", "-b", "main", "--object-format=sha256"])
            .check()
            .unwrap();

        let detached = orig.detached().unwrap();
        assert_eq!(detached.cwd, Path::new("/"));
        assert_eq!(detached.git.dir(), Some(Path::new("/")));
        assert_eq!(detached.os_login.as_deref(), Some("georg"));
        for stripped in REPO_LOCATION_ENV {
            assert_eq!(detached.git.var(stripped), None, "{stripped}");
        }
        assert_eq!(
            detached.git.var("GIT_CONFIG_GLOBAL"),
            Some(OsStr::new("/kept/global.gitconfig"))
        );
        assert_eq!(
            detached.git.var("GIT_CONFIG_NOSYSTEM"),
            Some(OsStr::new("1"))
        );
        assert_eq!(
            detached.git.var("GIT_CONFIG_PARAMETERS"),
            Some(OsStr::new("'user.name=alice'"))
        );
        assert_eq!(detached.git.var("GIT_CONFIG_COUNT"), Some(OsStr::new("1")));
        assert_eq!(detached.toplevel().unwrap(), None);
        assert_eq!(crate::place::object_format(&detached).unwrap(), None);
    }
}
