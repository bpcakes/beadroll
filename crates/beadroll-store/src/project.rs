use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use beadroll_core::configuration::Configuration;
use beadroll_git::{Cancel, Checkout, Deadline, Fact};

use crate::discover::origin_name;
use crate::settings::{Settings, normalize_path};
use crate::workspace::configured_url;

pub const MAX_HANDLE_BYTES: usize = 64;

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
    let max_slug = match agent {
        Some(agent) => MAX_HANDLE_BYTES.saturating_sub(agent.len().saturating_add(1)),
        None => MAX_HANDLE_BYTES,
    };
    if max_slug == 0 {
        return None;
    }
    if let Some(overridden) = original_settings
        .var("BEAD_PROJECT")
        .and_then(OsStr::to_str)
        && let Some(slug) = slugify_project(overridden, max_slug)
    {
        return Some(slug);
    }
    if deadline.expired() || original_settings.git.check().is_err() {
        return None;
    }
    let cancel = match original_settings.git.cancellation() {
        Some(existing) => Arc::clone(existing),
        None => Arc::new(Cancel::new().ok()?),
    };
    let bounded = original_settings.git.with_deadline(deadline, cancel);
    let checkout = Checkout::default();
    let (origin_urls, _) = checkout.origin_urls(&bounded, None);
    let top = checkout.fact(&bounded, Fact::Toplevel).ok()?;
    if !top.success() {
        return None;
    }
    let line = top.stdout.strip_suffix(b"\n").unwrap_or(&top.stdout);
    let root = normalize_path(OsStr::from_bytes(line));
    let config_path: PathBuf = root.join(".beadroll.json");
    if let Ok(bytes) = std::fs::read(&config_path)
        && let Ok(config) = Configuration::read(&bytes)
        && let Some(project) = config.project()
        && let Some(slug) = slugify_project(project, max_slug)
    {
        return Some(slug);
    }
    if let Ok(output) = origin_urls
        && let Some(remote) = configured_url(&output, b"origin")
        && let Some(name) = origin_name(&remote.url, Some(&root), &original_settings.cwd)
        && let Some(slug) = slugify_project(&name.to_string_lossy(), max_slug)
    {
        return Some(slug);
    }
    root.file_name()
        .and_then(|name| slugify_project(&name.to_string_lossy(), max_slug))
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

        // 5. BEAD_PROJECT beats .beadroll.json.
        let with_env = settings_for(&repo, dir.path(), &[("BEAD_PROJECT", "Override_1")]);
        assert_eq!(
            current_project(&with_env, Deadline::after(Duration::from_secs(10))).as_deref(),
            Some("override_1")
        );

        // 6. Expired deadline leaves project context absent without failing.
        let expired = Deadline::At(Instant::now() - Duration::from_secs(1));
        assert_eq!(current_project(&s, expired), None);

        // 7. Never invokes cat-file even when .beadroll.json is missing on disk.
        std::fs::remove_file(repo.join(".beadroll.json")).unwrap();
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
