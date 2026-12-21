use std::ffi::OsStr;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::configuration::Configuration;
use beadroll_git::{Cancel, Deadline, Fact, Output};

use crate::discover::origin_name;
use crate::error::Error;
use crate::fs::open_regular;
use crate::settings::{Settings, normalize_path};
use crate::workspace::configured_url;

pub const MAX_HANDLE_BYTES: usize = 64;
pub(crate) const MAX_CONFIG_BYTES: usize = 65_536;

pub(crate) fn read_bounded_regular_file(path: &Path) -> Option<Vec<u8>> {
    let (file, meta) = open_regular(path, "project config").ok()?;
    if meta.len() > MAX_CONFIG_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_CONFIG_BYTES));
    file.take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_CONFIG_BYTES).then_some(bytes)
}

pub fn slugify_project(raw: &str, max_bytes: usize) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }
    let mut slug = String::with_capacity(raw.len().min(max_bytes));
    let mut previous_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || matches!(lower, '.' | '_') {
            slug.push(lower);
            previous_dash = false;
        } else if !previous_dash {
            slug.push('-');
            previous_dash = true;
        }
    }
    let trimmed = slug.trim_matches(['.', '-']);
    let mut bounded = trimmed
        .get(..trimmed.len().min(max_bytes))
        .unwrap_or(trimmed);
    bounded = bounded.trim_matches(['.', '-']);
    (!bounded.is_empty()).then(|| bounded.to_owned())
}

pub fn current_project(original_settings: &Settings, deadline: Deadline) -> Option<String> {
    current_project_for_agent(original_settings, deadline, None)
}

pub fn current_project_for_agent(
    original_settings: &Settings,
    deadline: Deadline,
    agent: Option<&str>,
) -> Option<String> {
    current_project_with(original_settings, deadline, agent, || {})
}

/// Resolve the current checkout's project slug, propagating cancellation and deadline expiry
/// (`Err(Error::Cancelled | Error::Timeout)`) separately from being outside a checkout (`Ok(None)`).
pub(crate) fn try_current_project_for_agent(
    original_settings: &Settings,
    deadline: Deadline,
    agent: Option<&str>,
) -> Result<ResolvedProject, Error> {
    try_current_project_with(original_settings, deadline, agent, || {})
}

fn current_project_with(
    original_settings: &Settings,
    deadline: Deadline,
    agent: Option<&str>,
    after_resolve: impl FnOnce(),
) -> Option<String> {
    try_current_project_with(original_settings, deadline, agent, after_resolve)
        .ok()
        .and_then(|(slug, _)| slug)
}

fn try_current_project_with(
    original_settings: &Settings,
    deadline: Deadline,
    agent: Option<&str>,
    after_resolve: impl FnOnce(),
) -> Result<ResolvedProject, Error> {
    let bounded_env = original_settings.git.tighten_limits(deadline, None);
    bounded_env.check()?;
    let max_slug = match agent {
        Some(agent) => MAX_HANDLE_BYTES.saturating_sub(agent.len().saturating_add(1)),
        None => MAX_HANDLE_BYTES,
    };
    if max_slug == 0 {
        return Ok((None, ProjectSource::Fixed));
    }
    let found = resolve_project(original_settings, &bounded_env, max_slug)?;
    after_resolve();
    bounded_env.check()?;
    Ok(found)
}

fn project_override(settings: &Settings, max_slug: usize) -> Option<String> {
    slugify_project(settings.var("BEAD_PROJECT")?.to_str()?, max_slug)
}

fn checkout_root(top: &Output) -> Option<PathBuf> {
    if !top.success() {
        return None;
    }
    let line = top.stdout.strip_suffix(b"\n").unwrap_or(&top.stdout);
    if line.is_empty() {
        return None;
    }
    let root = normalize_path(OsStr::from_bytes(line));
    root.is_absolute().then_some(root)
}

fn configured_project(root: &Path, max_slug: usize) -> Option<String> {
    let bytes = read_bounded_regular_file(&root.join(".beadroll.json"))?;
    let config = Configuration::read(&bytes).ok()?;
    slugify_project(config.project()?, max_slug)
}

pub(crate) type ResolvedProject = (Option<String>, ProjectSource);

#[derive(Clone, Debug)]
pub(crate) enum ProjectSource {
    Fixed,
    Unavailable,
    Checkout {
        root: PathBuf,
        max_slug: usize,
        configured: Option<String>,
    },
}

impl ProjectSource {
    pub(crate) fn unchanged(&self) -> bool {
        match self {
            Self::Fixed => true,
            Self::Unavailable => false,
            Self::Checkout {
                root,
                max_slug,
                configured,
            } => configured_project(root, *max_slug) == *configured,
        }
    }
}

fn resolve_project(
    original_settings: &Settings,
    bounded_env: &beadroll_git::Env,
    max_slug: usize,
) -> Result<ResolvedProject, Error> {
    if let Some(slug) = project_override(original_settings, max_slug) {
        return Ok((Some(slug), ProjectSource::Fixed));
    }
    let fallback = match bounded_env.cancellation() {
        Some(_) => None,
        None => Some(Arc::new(Cancel::new()?)),
    };
    let bounded = bounded_env.tighten_limits(Deadline::Never, fallback.as_ref());
    let checkout = &original_settings.checkout;
    let (origin_urls, _) = checkout.origin_urls(&bounded, None);
    let top = match checkout.fact(&bounded, Fact::Toplevel) {
        Ok(out) => out,
        Err(err)
            if matches!(
                err,
                beadroll_git::Error::Cancelled | beadroll_git::Error::DeadlineExceeded
            ) =>
        {
            return Err(err.into());
        }
        Err(_) => {
            bounded.check()?;
            return Ok((None, ProjectSource::Unavailable));
        }
    };
    bounded.check()?;
    let Some(root) = checkout_root(&top) else {
        return Ok((None, ProjectSource::Fixed));
    };
    let configured = configured_project(&root, max_slug);
    let slug = if let Some(slug) = &configured {
        Some(slug.clone())
    } else {
        bounded.check()?;
        fallback_project(original_settings, &root, origin_urls, max_slug)?
    };
    Ok((
        slug,
        ProjectSource::Checkout {
            root,
            max_slug,
            configured,
        },
    ))
}

fn fallback_project(
    original_settings: &Settings,
    root: &Path,
    origin_urls: Result<Output, beadroll_git::Error>,
    max_slug: usize,
) -> Result<Option<String>, Error> {
    if let Ok(ref output) = origin_urls
        && let Some(remote) = configured_url(output, b"origin")
        && let Some(name) = origin_name(&remote.url, Some(root), &original_settings.cwd)
        && let Some(slug) = slugify_project(&name.to_string_lossy(), max_slug)
    {
        return Ok(Some(slug));
    }
    if let Err(err) = origin_urls
        && matches!(
            err,
            beadroll_git::Error::Cancelled | beadroll_git::Error::DeadlineExceeded
        )
    {
        return Err(err.into());
    }
    Ok(root
        .file_name()
        .and_then(|name| slugify_project(&name.to_string_lossy(), max_slug)))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use beadroll_git::Env;

    use super::*;

    fn git(dir: &Path, home: &Path, args: &[&str]) {
        let env = Env::new(
            [
                (
                    OsString::from("PATH"),
                    std::env::var_os("PATH").unwrap_or_default(),
                ),
                (OsString::from("HOME"), home.as_os_str().to_owned()),
            ],
            Some(dir.to_path_buf()),
            home.to_path_buf(),
        )
        .unwrap();
        env.git(args).check().unwrap();
    }

    fn settings_for(cwd: &Path, home: &Path, extra: &[(&str, &str)]) -> Settings {
        let mut vars = BTreeMap::from([
            (
                OsString::from("PATH"),
                std::env::var_os("PATH").unwrap_or_default(),
            ),
            (OsString::from("HOME"), home.as_os_str().to_owned()),
            (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
        ]);
        for (k, v) in extra {
            vars.insert(OsString::from(k), OsString::from(v));
        }
        Settings::from_process(
            vars,
            Some(cwd.to_path_buf()),
            home.as_os_str().to_owned(),
            home.to_path_buf(),
            &|_| None,
        )
        .unwrap()
    }

    #[test]
    fn slugify_project_normalizes_trims_and_bounds_for_agent_handles() {
        assert_eq!(slugify_project("My App!", 64).as_deref(), Some("my-app"));
        assert_eq!(
            slugify_project("..Alpha_Service--", 64).as_deref(),
            Some("alpha_service")
        );
        assert_eq!(slugify_project("...", 64), None);
        assert_eq!(slugify_project("a-b-c", 4).as_deref(), Some("a-b"));
        let long = "a".repeat(80);
        let slug = slugify_project(&long, MAX_HANDLE_BYTES - "claude-".len()).unwrap();
        assert_eq!("claude-".len() + slug.len(), MAX_HANDLE_BYTES);
    }

    #[test]
    fn current_project_precedence_falls_through_corrupt_config_and_respects_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("My Repo!");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, dir.path(), &["init", "-q", "-b", "main"]);

        // 1. Checkout directory basename when no origin or .beadroll.json.
        let s = settings_for(&repo, dir.path(), &[]);
        assert_eq!(
            current_project(&s, Deadline::after(Duration::from_secs(10))).as_deref(),
            Some("my-repo")
        );

        // 2. Origin name beats checkout directory basename.
        git(
            &repo,
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://example.com/org/BeadRoll.git",
            ],
        );
        assert_eq!(
            current_project(&s, Deadline::after(Duration::from_secs(10))).as_deref(),
            Some("beadroll")
        );

        // 3. Corrupt .beadroll.json falls through cleanly to origin_name.
        std::fs::write(repo.join(".beadroll.json"), b"{not valid json").unwrap();
        assert_eq!(
            current_project(&s, Deadline::after(Duration::from_secs(10))).as_deref(),
            Some("beadroll")
        );

        // 4. Valid .beadroll.json with "project" beats origin_name.
        std::fs::write(
            repo.join(".beadroll.json"),
            br#"{"workspace":"w","project":"Core API"}"#,
        )
        .unwrap();
        assert_eq!(
            current_project(&s, Deadline::after(Duration::from_secs(10))).as_deref(),
            Some("core-api")
        );

        // 5. BEAD_PROJECT beats .beadroll.json, and agent budget truncates to MAX_HANDLE_BYTES.
        let with_env = settings_for(&repo, dir.path(), &[("BEAD_PROJECT", "Override_1")]);
        assert_eq!(
            current_project(&with_env, Deadline::after(Duration::from_secs(10))).as_deref(),
            Some("override_1")
        );
        let long_env = settings_for(&repo, dir.path(), &[("BEAD_PROJECT", &"x".repeat(80))]);
        let agent_slug = current_project_for_agent(
            &long_env,
            Deadline::after(Duration::from_secs(10)),
            Some("claude"),
        )
        .unwrap();
        assert_eq!("claude-".len() + agent_slug.len(), MAX_HANDLE_BYTES);
        assert_eq!(
            current_project_for_agent(
                &long_env,
                Deadline::after(Duration::from_secs(10)),
                Some(&"a".repeat(MAX_HANDLE_BYTES)),
            ),
            None
        );

        // 6. Expired deadline, cancelled env, and tighter inherited deadline all short-circuit.
        let expired = Deadline::At(Instant::now() - Duration::from_secs(1));
        assert_eq!(current_project(&s, expired), None);
        assert_eq!(current_project(&with_env, expired), None);
        let cancel = Arc::new(Cancel::new().unwrap());
        cancel.cancel();
        let mut cancelled_env = with_env;
        cancelled_env.git = cancelled_env
            .git
            .with_deadline(Deadline::Never, Arc::clone(&cancel));
        assert_eq!(
            current_project(&cancelled_env, Deadline::after(Duration::from_secs(10))),
            None
        );
        let mut tighter_expired = s.clone();
        tighter_expired.git = tighter_expired
            .git
            .with_deadline(expired, Arc::new(Cancel::new().unwrap()));
        assert_eq!(
            current_project(&tighter_expired, Deadline::after(Duration::from_secs(10))),
            None
        );

        // Cancellation after git returns still discards origin/basename results at the final gate.
        let late_cancel = Arc::new(Cancel::new().unwrap());
        let mut cancellable = s;
        cancellable.git = cancellable
            .git
            .with_deadline(Deadline::Never, Arc::clone(&late_cancel));
        assert_eq!(
            current_project_with(
                &cancellable,
                Deadline::after(Duration::from_secs(10)),
                None,
                || late_cancel.cancel(),
            ),
            None
        );
    }

    #[test]
    fn current_project_ignores_unsafe_config_files_and_never_invokes_cat_file() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, dir.path(), &["init", "-q", "-b", "main"]);
        git(
            &repo,
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://example.com/org/BeadRoll.git",
            ],
        );
        let s = settings_for(&repo, dir.path(), &[]);
        let cfg_path = repo.join(".beadroll.json");

        // Symlink, oversized, and FIFO .beadroll.json all fall through safely without blocking.
        let outside = dir.path().join("outside.json");
        std::fs::write(&outside, br#"{"workspace":"w","project":"Outside"}"#).unwrap();
        std::os::unix::fs::symlink(&outside, &cfg_path).unwrap();
        assert_eq!(
            current_project(&s, Deadline::after(Duration::from_secs(10))).as_deref(),
            Some("beadroll")
        );
        std::fs::remove_file(&cfg_path).unwrap();

        let big = format!(
            "{{\"workspace\":\"w\",\"project\":\"Big\",\"pad\":\"{}\"}}",
            "p".repeat(MAX_CONFIG_BYTES + 64)
        );
        std::fs::write(&cfg_path, big).unwrap();
        assert_eq!(
            current_project(&s, Deadline::after(Duration::from_secs(10))).as_deref(),
            Some("beadroll")
        );
        std::fs::remove_file(&cfg_path).unwrap();

        assert!(
            std::process::Command::new("mkfifo")
                .arg(&cfg_path)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            current_project(&s, Deadline::after(Duration::from_secs(10))).as_deref(),
            Some("beadroll")
        );
        std::fs::remove_file(&cfg_path).unwrap();

        // Never invokes cat-file even when .beadroll.json is missing on disk.
        let log = dir.path().join("git.log");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "#!/bin/sh\necho \"$1\" >> {}\nexec {} \"$@\"\n",
            beadroll_test_support::shell_quoted(&log),
            beadroll_test_support::shell_quoted(beadroll_test_support::git_on_path()),
        );
        beadroll_test_support::executable(bin.join("git"), script);
        let path = std::env::join_paths([bin.as_path()]).unwrap();
        let shimmed = settings_for(&repo, dir.path(), &[("PATH", path.to_str().unwrap())]);
        assert_eq!(
            current_project(&shimmed, Deadline::after(Duration::from_secs(10))).as_deref(),
            Some("beadroll")
        );
        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(!calls.lines().any(|cmd| cmd == "cat-file"), "{calls}");
    }
}
