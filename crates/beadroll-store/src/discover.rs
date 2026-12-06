use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::layout;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::NameOrigin;
use beadroll_core::text::repr_str;
use beadroll_git::{
    Fact, Git, IoError, Object as GitObject, Output, batch_answers, exists, is_local_path,
    normalize_remote, realpath, safe_display_remote, strip_text_bytes,
};
use sha2::{Digest as _, Sha256};

use crate::error::Error;
use crate::fs::{json_text, read_json_text};
use crate::settings::{Settings, join_path, normalize_path};
use crate::workspace::{Workspace, configured_url, listed_url};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigType {
    Text,
    Bool,
}

impl ConfigType {
    fn name(self) -> &'static str {
        match self {
            ConfigType::Text => "str",
            ConfigType::Bool => "bool",
        }
    }

    fn fits(self, value: &Value) -> bool {
        matches!(
            (self, value),
            (ConfigType::Text, Value::Str(_)) | (ConfigType::Bool, Value::Bool(_))
        )
    }
}

const CONFIG_KEYS: [(&str, ConfigType); 4] = [
    ("workspace", ConfigType::Text),
    ("ref", ConfigType::Text),
    ("remote", ConfigType::Text),
    ("where", ConfigType::Bool),
];

pub fn checked_config(config: Value, path: &str) -> Result<Object, Error> {
    let Value::Object(config) = config else {
        return Err(Error::Config(format!("{path} must hold a JSON object")));
    };
    for (key, kind) in CONFIG_KEYS {
        let Some(value) = config.get(key) else {
            continue;
        };
        if !kind.fits(value) {
            return Err(Error::Config(format!(
                "{path}: {} must be a {}",
                repr_str(key),
                kind.name()
            )));
        }
        if matches!(value, Value::Str(s) if s.is_empty()) {
            return Err(Error::Config(format!(
                "{path}: {} must not be empty",
                repr_str(key)
            )));
        }
    }
    Ok(*config)
}

const COMMITTED_REFS: [&str; 2] = ["HEAD", "refs/remotes/origin/HEAD"];

fn committed_query(settings: &Settings) -> Git<'_> {
    let input: String = COMMITTED_REFS
        .iter()
        .map(|r| format!("{r}:.beadroll.json\n"))
        .collect();
    settings
        .git
        .git(["cat-file", "--batch"])
        .input(input.into_bytes())
}

fn committed_config(answer: Result<Output, beadroll_git::Error>) -> Result<Object, Error> {
    let proc = answer?;
    let out: &[u8] = if proc.success() { &proc.stdout } else { b"" };
    let answers = batch_answers(out, COMMITTED_REFS.len());
    for (name, answer) in COMMITTED_REFS.iter().zip(answers) {
        if let Some(object) = answer.filter(|object| object.kind == "blob") {
            let origin = format!("{name}:.beadroll.json");
            let config = beadroll_core::configuration::read(&object.data)
                .map_err(|_| Error::Config(format!("{origin} is not valid JSON")))?;
            return checked_config(config, &origin);
        }
    }
    Ok(Object::new())
}

pub fn tracked_config_warning(ws: &Workspace) -> Result<Option<String>, Error> {
    let settings = &ws.settings;
    let Some(top) = settings.toplevel()? else {
        return Ok(None);
    };
    let root = normalize_path(top.as_os_str());
    let here = std::fs::read(root.join(".beadroll.json")).ok();
    if here.is_none() && ws.config.is_empty() {
        return Ok(None);
    }
    let input =
        "HEAD:.beadroll.json\nrefs/remotes/origin/HEAD\nrefs/remotes/origin/HEAD:.beadroll.json\n";
    let found = settings
        .git
        .git(["cat-file", "--batch"])
        .input(input.as_bytes().to_vec())
        .run()?;
    let [at_head, origin_head, at_origin] = <[Option<GitObject>; 3]>::try_from(batch_answers(
        if found.success() { &found.stdout } else { b"" },
        3,
    ))
    .unwrap_or_default();
    let committed = match (at_head.as_ref(), &here) {
        (None, None) => return Ok(None),
        (None, Some(_)) => return not_committed(settings).map(Some),
        (Some(object), Some(here)) if !same_settings(&object.data, here) => {
            return Ok(Some(
                ".beadroll.json differs from its committed copy, which the other checkouts and \
                 machines use: commit the change"
                    .to_owned(),
            ));
        }
        (Some(object), _) => &object.oid,
    };
    Ok(match (&origin_head, &at_origin) {
        (None, _) if ws.origin.is_some() => Some(
            ".beadroll.json is committed, but this checkout cannot tell whether origin's default \
             branch, which clones read it from, has it (no refs/remotes/origin/HEAD): `git remote \
             set-head origin --auto` lets bead check"
                .to_owned(),
        ),
        (Some(_), None) => Some(
            ".beadroll.json is committed here but not on origin's default branch: clones and \
             worktrees on other branches do not see it until it is merged there"
                .to_owned(),
        ),
        (Some(_), Some(there)) if there.oid != *committed => Some(
            ".beadroll.json differs from the copy on origin's default branch, which clones and \
             worktrees on other branches read: merge it there"
                .to_owned(),
        ),
        _ => None,
    })
}

fn not_committed(settings: &Settings) -> Result<String, Error> {
    let unseen = "other worktrees, clones and machines of this repository do not see it, and \
                  use the workspace derived from the origin URL instead";
    let status = settings
        .git
        .git([
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignored",
            "--",
            ":/.beadroll.json",
        ])
        .run()?;
    let code: &[u8] = status.stdout.get(..2).unwrap_or_default();
    Ok(match code {
        b"!!" => format!(
            ".beadroll.json is ignored by git, so it is never committed: {unseen}; commit it"
        ),
        [b'A', _] => format!(".beadroll.json is added but not committed: {unseen}; commit it"),
        _ => format!(".beadroll.json is not committed: {unseen}; commit it"),
    })
}

fn same_settings(committed: &[u8], here: &[u8]) -> bool {
    match (json_text(committed), json_text(here)) {
        (Ok(committed), Ok(here)) => committed == here,
        _ => committed == here,
    }
}

pub fn workspaces_named(
    settings: &Settings,
    name: &OsStr,
    except: &str,
) -> Result<Vec<String>, Error> {
    let Ok(entries) = std::fs::read_dir(settings.home()?) else {
        return Ok(Vec::new());
    };
    let wanted = name.to_string_lossy();
    let mut found: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            )
        })
        .filter(|(id, _)| id != except)
        .filter(|(_, path)| {
            let meta = std::fs::read(path.join(layout::META))
                .ok()
                .and_then(|bytes| {
                    beadroll_core::metadata::Metadata::read(&bytes)
                        .ok()
                        .flatten()
                });
            matches!(meta.as_ref().and_then(|meta| meta.value("name")),
                Some(Value::Str(n)) if *n == wanted)
        })
        .map(|(id, _)| id)
        .collect();
    found.sort();
    Ok(found)
}

pub fn moved_workspaces(settings: &Settings) -> Result<Object, Error> {
    let path = settings.home()?.join(layout::MOVED);
    Ok(match read_json_text(&path) {
        Ok(Value::Object(moved)) => moved
            .into_iter()
            .filter(|(_, id)| matches!(id, Value::Str(_)))
            .collect(),
        _ => Object::new(),
    })
}

fn may_read_committed(settings: &Settings) -> bool {
    let cwd = &settings.cwd;
    if !cwd.is_absolute()
        || ["GIT_DIR", "GIT_WORK_TREE"]
            .iter()
            .any(|v| settings.git.var(v).is_some())
    {
        return true;
    }
    let present = |path: &Path| path.symlink_metadata().is_ok();
    for dir in cwd.ancestors() {
        if present(&dir.join(".git")) {
            return !present(&dir.join(".beadroll.json"));
        }
        if dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir() {
            return true;
        }
    }
    true
}

fn origin(asked: Result<Output, beadroll_git::Error>) -> Result<(OsString, bool), Error> {
    let proc = asked?;
    if !proc.success() {
        return Ok((OsString::new(), false));
    }
    let push = listed_url(&proc.stdout, b"origin", b"pushurl").is_some();
    let url = configured_url(&proc.stdout, b"origin");
    Ok((OsString::from_vec(url), push))
}

pub(crate) fn anchored(origin: &OsStr, root: Option<&Path>) -> OsString {
    match root {
        Some(root) if is_local_path(origin) && !origin.as_bytes().starts_with(b"/") => {
            join_path(root, origin).into_os_string()
        }
        _ => origin.to_owned(),
    }
}

pub fn find_workspace(settings: &Arc<Settings>) -> Result<Workspace, Error> {
    let early = may_read_committed(settings).then(|| committed_query(settings));
    let (origin_urls, committed) = settings.checkout.origin_urls(&settings.git, early);
    let root: Option<PathBuf> = settings
        .toplevel()?
        .map(|top| normalize_path(top.as_os_str()));
    let tracked_file = root.as_ref().map(|root| root.join(".beadroll.json"));
    if let Some(file) = &tracked_file
        && file.is_symlink()
        && !file.exists()
    {
        return Err(Error::Config(format!(
            "{} is a symbolic link that does not resolve to a file",
            file.display()
        )));
    }
    let config = match &tracked_file {
        Some(file) if file.exists() => {
            let shown = file.display().to_string();
            let bytes = std::fs::read(file).map_err(|error| IoError::at(&error, file))?;
            let Ok(config) = beadroll_core::configuration::read(&bytes) else {
                return Err(Error::Config(format!("{shown} is not valid JSON")));
            };
            checked_config(config, &shown)?
        }
        _ => committed_config(committed.unwrap_or_else(|| committed_query(settings).run()))?,
    };
    let (origin, origin_push) = origin(origin_urls)?;
    let cwd = &settings.cwd;
    let normalized =
        (!origin.is_empty()).then(|| normalize_remote(&anchored(&origin, root.as_deref()), cwd));
    let checkout_name = || {
        root.as_ref()
            .and_then(|root| root.file_name())
            .map(|name| (name.to_owned(), NameOrigin::Local))
    };
    let (name, name_origin) = match if origin.is_empty() {
        checkout_name()
    } else {
        origin_name(&origin, root.as_deref(), cwd).or_else(checkout_name)
    } {
        Some((name, origin)) => (Some(name), origin),
        None => (None, NameOrigin::Unspecified),
    };
    let legacy_name = normalized.as_ref().and_then(|normalized| {
        let bytes = normalized.as_bytes();
        let last = bytes
            .iter()
            .rposition(|b| *b == b'/')
            .map_or(bytes, |at| &bytes[at + 1..]);
        let legacy = OsString::from(String::from_utf8_lossy(last).into_owned());
        (Some(&legacy) != name.as_ref()).then_some(legacy)
    });
    let derived = normalized
        .as_ref()
        .map(|normalized| hex16(&Sha256::digest(normalized.as_bytes())));
    let overridden = settings.var("BEAD_WORKSPACE").map(OsStr::to_owned);
    let tracked_id = match config.get("workspace") {
        Some(Value::Str(id)) if !id.is_empty() => Some(id.clone()),
        _ => None,
    };
    if overridden.is_none()
        && let Some(tracked) = &tracked_id
        && Some(tracked) != derived.as_ref()
        && derived_shaped(tracked)
    {
        return Err(Error::Config(format!(
            ".beadroll.json names workspace {tracked}, an id another repository derives from its \
             own origin; a tracked workspace id is one `bead init --tracked` mints"
        )));
    }
    let mut id: Option<String> = match &overridden {
        Some(value) => Some(value.to_string_lossy().into_owned()),
        None => tracked_id.clone(),
    };
    if id.is_none()
        && let Some(derived) = &derived
    {
        let moved = moved_workspaces(settings)?;
        id = Some(match moved.get(derived) {
            Some(Value::Str(found)) => found.clone(),
            _ => derived.clone(),
        });
    }
    let id = match id {
        Some(id) => id,
        None => local_id(settings)?,
    };
    let mut ws = Workspace::new(Arc::clone(settings), &id, name, Some(origin), config)?;
    ws.name_origin = name_origin;
    ws.legacy_name = legacy_name;
    ws.origin_push = origin_push;
    ws.derived = if overridden.is_none() && tracked_id.is_none() {
        derived
    } else {
        None
    };
    Ok(ws)
}

fn origin_name(origin: &OsStr, root: Option<&Path>, cwd: &Path) -> Option<(OsString, NameOrigin)> {
    let raw = strip_text_bytes(origin.as_bytes());
    let anchored_origin = anchored(origin, root);
    let (normalized, name_origin) =
        if exists(OsStr::from_bytes(raw), cwd) || exists(&anchored_origin, cwd) {
            (normalize_remote(&anchored_origin, cwd), NameOrigin::Local)
        } else {
            let safe = safe_display_remote(OsStr::from_bytes(raw))?;
            (
                normalize_remote(&anchored(OsStr::from_bytes(&safe.bytes), root), cwd),
                NameOrigin::Unspecified,
            )
        };
    let bytes = normalized.as_bytes();
    let last = bytes
        .iter()
        .rposition(|b| *b == b'/')
        .map_or(bytes, |at| &bytes[at + 1..]);
    (!last.is_empty()).then(|| {
        (
            OsString::from(String::from_utf8_lossy(last).into_owned()),
            name_origin,
        )
    })
}

fn local_id(settings: &Settings) -> Result<String, Error> {
    let common = settings.fact(Fact::CommonDir)?;
    if !common.success() {
        let said = String::from_utf8_lossy(&common.stderr);
        let said: Vec<&str> = said
            .split(beadroll_core::text::is_space)
            .filter(|word| !word.is_empty())
            .collect();
        return Err(Error::NoWorkspace(if said.is_empty() {
            "not inside a git repository (or set BEAD_WORKSPACE)".to_owned()
        } else {
            format!(
                "no usable git repository here: {} (outside a repository, set BEAD_WORKSPACE)",
                said.join(" ")
            )
        }));
    }
    let dir = OsStr::from_bytes(beadroll_core::text::strip_bytes(&common.stdout));
    let real = realpath(dir, &settings.cwd);
    let digest = Sha256::digest(real.as_os_str().as_bytes());
    Ok(format!("local-{}", &hex16(&digest)[..12]))
}

pub fn local_workspace_id(id: &str) -> bool {
    id.strip_prefix("local-")
        .is_some_and(|rest| rest.len() == 12 && beadroll_core::text::is_lower_hex(rest.as_bytes()))
}

pub fn derived_shaped(id: &str) -> bool {
    (id.len() == 16 && beadroll_core::text::is_lower_hex(id.as_bytes())) || local_workspace_id(id)
}

fn hex16(digest: &[u8]) -> String {
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_configuration_is_checked_by_type_and_emptiness() {
        let parse = |text: &str| json_text(text.as_bytes()).unwrap();
        assert!(checked_config(parse(r#"{"workspace": "w", "x": [1]}"#), "p").is_ok());
        let error = |text: &str| checked_config(parse(text), "p").unwrap_err().to_string();
        assert_eq!(error("[]"), "p must hold a JSON object");
        assert_eq!(error(r#"{"ref": 1}"#), "p: 'ref' must be a str");
        assert_eq!(error(r#"{"where": "yes"}"#), "p: 'where' must be a bool");
        assert_eq!(error(r#"{"remote": ""}"#), "p: 'remote' must not be empty");
        assert_eq!(
            error(r#"{"workspace": true}"#),
            "p: 'workspace' must be a str"
        );
    }

    #[test]
    fn derived_ids_are_known_by_their_shape() {
        assert!(derived_shaped("0123456789abcdef") && derived_shaped("local-0123456789ab"));
        assert!(!derived_shaped("0123456789ABCDEF") && !derived_shaped("local-x"));
    }

    #[test]
    fn origin_name_strips_url_queries_and_keeps_local_names() {
        let cwd = Path::new("/nonexistent-cwd");
        let name = |url: &str| {
            origin_name(
                OsStr::new(url),
                Some(Path::new("/nonexistent/checkout")),
                cwd,
            )
            .map(|(name, _)| name.into_string().unwrap())
        };
        for (url, expected) in [
            (
                "https://example.invalid/org/repo.git?token=base64/partofsecret",
                Some("repo"),
            ),
            (
                "https://example.invalid/org/repo.git?token=sample",
                Some("repo"),
            ),
            (
                "https://example.invalid/org/repo.git#frag/ment",
                Some("repo"),
            ),
            (
                "https://user:pass/word@example.invalid/org/repo.git?token=a/b",
                Some("repo"),
            ),
            ("/nonexistent/repo#7", Some("repo#7")),
            ("file:///nonexistent/repo#7", Some("repo#7")),
            ("https:/demo:secret@example.invalid/org/repo.git", None),
            ("example.invalid/team/project.git?token=sample", None),
        ] {
            assert_eq!(name(url), expected.map(str::to_owned), "{url}");
        }
    }
}
