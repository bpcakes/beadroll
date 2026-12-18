use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use beadroll_core::code::Code;

use crate::error::Error;

pub(crate) const POINTS: [&str; 43] = [
    "ownership.before-publish",
    "ownership.before-transaction",
    "ownership.after-publish-ok",
    "ownership.after-confirm",
    "push.before",
    "push.after-ok",
    "push.reply",
    "publish.result",
    "publish.before",
    "fetch.result",
    "fetch.retry",
    "fetch.fetched",
    "append.mid",
    "backoff",
    "sync.after-round",
    "claim.before-push",
    "pending.after-list",
    "journal.after-enumerate",
    "journal.before-read",
    "journal.read-attempt",
    "projection.before-save",
    "projection.before-readonly-attempt",
    "projection.texts-appended",
    "projection.read",
    "projection.read-index",
    "sync.keys-before",
    "view.before-load-pending",
    "identity.before-link",
    "recap.before-save",
    "lock.wait",
    "clock",
    "rekey.before-commit",
    "rekey.after-commit",
    "rekey.after-promote-segments",
    "rekey.before-cleanup",
    "rekey.after-retire-stage",
    "rekey.mid-cleanup",
    "rekey.read-old-destination",
    "board.after-append",
    "wait.after-initial-seed",
    "wait.before-transport-pull",
    "wait.cursor.before-persist",
    "wait.cursor.before-rename",
];

const PAUSE_LIMIT: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Selector {
    First,
    Nth(u64),
    Always,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Exit(i32),
    Sigkill,
    TornSigkill,
    Errno(i32),
    FailReply,
    Error(Code),
    PauseUntil(PathBuf),
    Sleep(u64),
    Skip,
    Offset(i128),
    At(i128),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fired {
    TornSigkill,
    Errno(i32),
    FailReply,
    Error(Code),
    Skip,
    Offset(i128),
    At(i128),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Spec {
    point: String,
    selector: Selector,
    action: Action,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CrashHooks {
    pub(crate) before_push: bool,
    pub(crate) after_push: bool,
}

#[derive(Debug, Default)]
pub struct Failpoints {
    specs: Vec<Spec>,
    hits: Mutex<BTreeMap<String, u64>>,
}

impl Failpoints {
    pub fn none() -> Failpoints {
        Failpoints::default()
    }

    pub(crate) fn from_env(spec: Option<&OsStr>, hooks: CrashHooks) -> Result<Failpoints, Error> {
        let CrashHooks {
            before_push: crash_before,
            after_push: crash_after,
        } = hooks;
        let text = match spec {
            Some(spec) => spec
                .to_str()
                .ok_or_else(|| Error::Config("BEAD_FAILPOINTS must be text (UTF-8)".to_owned()))?,
            None => "",
        };
        let mut specs =
            parse(text).map_err(|why| Error::Config(format!("BEAD_FAILPOINTS: {why}")))?;
        for (set, point, status, name) in [
            (
                crash_before,
                "ownership.before-publish",
                98,
                "BEAD_TEST_CRASH_BEFORE_PUSH",
            ),
            (
                crash_after,
                "ownership.after-publish-ok",
                99,
                "BEAD_TEST_CRASH_AFTER_PUSH",
            ),
        ] {
            if !set {
                continue;
            }
            if specs.iter().any(|s| s.point == point) {
                return Err(Error::Config(format!(
                    "{name} and BEAD_FAILPOINTS both name {point}"
                )));
            }
            specs.push(Spec {
                point: point.to_owned(),
                selector: Selector::First,
                action: Action::Exit(status),
            });
        }
        Ok(Failpoints {
            specs,
            hits: Mutex::new(BTreeMap::new()),
        })
    }

    pub(crate) fn has(&self, point: &str) -> bool {
        self.specs.iter().any(|s| s.point == point)
    }

    pub fn hits(&self, point: &str) -> u64 {
        let hits = self
            .hits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        hits.get(point).copied().unwrap_or(0)
    }

    pub fn hit(&self, point: &str) -> Option<Fired> {
        let index = self.specs.iter().position(|s| s.point == point)?;
        self.fire(index)
    }

    pub(crate) fn hit_path(&self, kind: &str, target: &Path) -> Option<Fired> {
        let shown = target.to_string_lossy();
        let index = self.specs.iter().position(|s| {
            s.point
                .strip_prefix(kind)
                .and_then(|rest| rest.strip_prefix(':'))
                .is_some_and(|part| shown.contains(part))
        })?;
        self.fire(index)
    }

    fn fire(&self, index: usize) -> Option<Fired> {
        let spec = self.specs.get(index)?;
        let count = {
            let mut hits = self
                .hits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let count = hits.entry(spec.point.clone()).or_insert(0);
            *count += 1;
            *count
        };
        let fires = match spec.selector {
            Selector::First => count == 1,
            Selector::Nth(k) => count == k,
            Selector::Always => true,
        };
        if !fires {
            return None;
        }
        match &spec.action {
            Action::Exit(status) => std::process::exit(*status),
            Action::Sigkill => kill_self(),
            Action::Sleep(ms) => {
                std::thread::sleep(Duration::from_millis(*ms));
                None
            }
            Action::PauseUntil(path) => {
                pause_until(path);
                None
            }
            Action::TornSigkill => Some(Fired::TornSigkill),
            Action::Errno(errno) => Some(Fired::Errno(*errno)),
            Action::FailReply => Some(Fired::FailReply),
            Action::Error(code) => Some(Fired::Error(*code)),
            Action::Skip => Some(Fired::Skip),
            Action::Offset(ns) => Some(Fired::Offset(*ns)),
            Action::At(ns) => Some(Fired::At(*ns)),
        }
    }
}

pub(crate) fn kill_self() -> ! {
    let _ = rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    std::process::exit(137)
}

fn pause_until(path: &Path) {
    let with = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let _ = std::fs::write(with(".ready"), b"");
    let go = with(".go");
    let started = Instant::now();
    while !go.exists() && started.elapsed() < PAUSE_LIMIT {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn parse(text: &str) -> Result<Vec<Spec>, String> {
    let mut specs: Vec<Spec> = Vec::new();
    for item in text
        .split(';')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let (head, action) = item
            .split_once('=')
            .ok_or_else(|| format!("{item:?} is not point=action"))?;
        let (point, selector) = match head.split_once('@') {
            Some((point, selector)) => (point, read_selector(selector)?),
            None => (head, Selector::First),
        };
        let point = point.trim();
        known(point)?;
        let action = read_action(action.trim())?;
        allowed(point, &action)?;
        if specs.iter().any(|s| s.point == point) {
            return Err(format!("{point} is given twice"));
        }
        specs.push(Spec {
            point: point.to_owned(),
            selector,
            action,
        });
    }
    Ok(specs)
}

fn known(point: &str) -> Result<(), String> {
    let path_point = [
        "atomic-write:",
        "atomic-written:",
        "atomic-flush:",
        "atomic-flushed:",
        "dir-flush:",
    ]
    .iter()
    .any(|kind| {
        point
            .strip_prefix(kind)
            .is_some_and(|part| !part.is_empty())
    });
    if path_point || POINTS.contains(&point) {
        return Ok(());
    }
    Err(format!("there is no point {point:?}"))
}

fn allowed(point: &str, action: &Action) -> Result<(), String> {
    let fits = match action {
        Action::Exit(_) | Action::Sigkill | Action::Sleep(_) | Action::PauseUntil(_) => {
            point != "clock"
        }
        Action::TornSigkill => point == "append.mid",
        Action::Errno(_) => {
            point.starts_with("atomic-write:")
                || point.starts_with("atomic-flush:")
                || point.starts_with("dir-flush:")
                || point == "journal.read-attempt"
                || point == "rekey.read-old-destination"
        }
        Action::FailReply => point == "push.reply",
        Action::Error(_) => matches!(
            point,
            "publish.result"
                | "fetch.result"
                | "ownership.after-confirm"
                | "rekey.before-commit"
                | "rekey.after-commit"
                | "rekey.after-promote-segments"
                | "rekey.before-cleanup"
                | "rekey.after-retire-stage"
                | "rekey.mid-cleanup"
                | "board.after-append"
        ),
        Action::Skip => matches!(point, "backoff" | "fetch.retry"),
        Action::Offset(_) | Action::At(_) => point == "clock",
    };
    if fits {
        Ok(())
    } else {
        Err(format!("{point} cannot take {action:?}"))
    }
}

fn read_selector(text: &str) -> Result<Selector, String> {
    if text == "always" {
        return Ok(Selector::Always);
    }
    let k = text
        .strip_prefix("nth(")
        .and_then(|rest| rest.strip_suffix(')'))
        .and_then(|k| k.parse::<u64>().ok())
        .filter(|k| *k >= 1)
        .ok_or_else(|| format!("{text:?} is not a selector: always, or nth(k) with k from 1"))?;
    Ok(Selector::Nth(k))
}

fn read_action(text: &str) -> Result<Action, String> {
    let (name, argument) = match text.split_once('(') {
        Some((name, rest)) => (
            name,
            Some(
                rest.strip_suffix(')')
                    .ok_or_else(|| format!("{text:?} does not close its parenthesis"))?,
            ),
        ),
        None => (text, None),
    };
    let wrong = || format!("{text:?} is not an action");
    let action = match (name, argument) {
        ("exit", Some(n)) => Action::Exit(n.parse().map_err(|_| wrong())?),
        ("sigkill", None) => Action::Sigkill,
        ("torn-sigkill", None) => Action::TornSigkill,
        ("errno", Some(name)) => Action::Errno(errno_named(name).ok_or_else(wrong)?),
        ("fail-reply", None) => Action::FailReply,
        ("error", Some(code)) => Action::Error(
            Code::ALL
                .into_iter()
                .find(|c| c.as_str() == code)
                .ok_or_else(wrong)?,
        ),
        ("pause-until", Some(path)) if !path.is_empty() => Action::PauseUntil(PathBuf::from(path)),
        ("sleep", Some(ms)) => Action::Sleep(ms.parse().map_err(|_| wrong())?),
        ("skip", None) => Action::Skip,
        ("offset", Some(duration)) => Action::Offset(nanoseconds(duration).ok_or_else(wrong)?),
        ("at", Some(time)) => Action::At(time.parse().map_err(|_| wrong())?),
        _ => return Err(wrong()),
    };
    Ok(action)
}

fn nanoseconds(text: &str) -> Option<i128> {
    let digits_end = text
        .char_indices()
        .find(|(at, c)| !(c.is_ascii_digit() || (*at == 0 && matches!(c, '+' | '-'))))
        .map_or(text.len(), |(at, _)| at);
    let (number, unit) = text.split_at(digits_end);
    let number: i128 = number.parse().ok()?;
    let scale: i128 = match unit {
        "ns" => 1,
        "us" => 1_000,
        "ms" => 1_000_000,
        "s" => 1_000_000_000,
        "m" => 60_000_000_000,
        "h" => 3_600_000_000_000,
        "d" => 86_400_000_000_000,
        _ => return None,
    };
    number.checked_mul(scale)
}

fn errno_named(name: &str) -> Option<i32> {
    use rustix::io::Errno;
    let errno = match name {
        "ENOSPC" => Errno::NOSPC,
        "EFBIG" => Errno::FBIG,
        "EIO" => Errno::IO,
        "EACCES" => Errno::ACCESS,
        "EPERM" => Errno::PERM,
        "EROFS" => Errno::ROFS,
        "EDQUOT" => Errno::DQUOT,
        "EMFILE" => Errno::MFILE,
        "ENFILE" => Errno::NFILE,
        "ENOMEM" => Errno::NOMEM,
        "ENOENT" => Errno::NOENT,
        "EINTR" => Errno::INTR,
        _ => return None,
    };
    Some(errno.raw_os_error())
}

#[cfg(test)]
mod tests;
