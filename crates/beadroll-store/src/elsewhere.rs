use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::text::printed_text;
use beadroll_git::REPO_LOCATION_ENV;

use crate::error::Error;
use crate::settings::Settings;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Elsewhere {
    pub refs: Vec<(String, u64)>,
    pub worktrees: Vec<String>,
}

pub fn elsewhere(settings: &Settings, path: &str) -> Result<Elsewhere, Error> {
    let git = &settings.git;
    let mut found = Elsewhere::default();
    let pathspec = format!(":(top){path}");
    if !git
        .git(["rev-parse", "--verify", "-q", "HEAD"])
        .run()?
        .success()
    {
        return Ok(found);
    }
    let listed = git
        .git([
            "for-each-ref",
            "--format=%(refname)%00%(symref)",
            "refs/heads",
            "refs/remotes",
        ])
        .run()?;
    for line in listed.stdout.split(|byte| *byte == b'\n') {
        let Some((name, b"")) = split_once(line, 0) else {
            continue;
        };
        let range = [b"HEAD..", name].concat();
        let counted = git
            .git([
                OsStr::new("rev-list"),
                OsStr::new("--count"),
                OsStr::from_bytes(&range),
                OsStr::new("--"),
                OsStr::new(&pathspec),
            ])
            .run()?;
        let count = std::str::from_utf8(beadroll_core::text::strip_bytes(&counted.stdout))
            .ok()
            .and_then(|count| count.parse::<u64>().ok());
        if let Some(count) = count.filter(|count| counted.success() && *count > 0) {
            found.refs.push((printed_text(name), count));
        }
    }
    let top = settings.toplevel()?;
    let worktrees = git.git(["worktree", "list", "--porcelain", "-z"]).run()?;
    let own = (git.vars().iter())
        .filter(|(name, _)| {
            !name
                .to_str()
                .is_some_and(|name| REPO_LOCATION_ENV.contains(&name))
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let in_its_own = git.with_vars(own)?;
    for field in worktrees.stdout.split(|byte| *byte == 0) {
        let Some(tree) = field.strip_prefix(b"worktree ") else {
            continue;
        };
        if top
            .as_ref()
            .is_some_and(|top| top.as_os_str().as_bytes() == tree)
        {
            continue;
        }
        let status = in_its_own
            .git([
                OsStr::new("--no-optional-locks"),
                OsStr::new("-C"),
                OsStr::from_bytes(tree),
                OsStr::new("status"),
                OsStr::new("--porcelain"),
                OsStr::new("--"),
                OsStr::new(path),
            ])
            .run()?;
        if status.success() && !beadroll_core::text::strip_bytes(&status.stdout).is_empty() {
            found.worktrees.push(printed_text(tree));
        }
    }
    Ok(found)
}

fn split_once(bytes: &[u8], separator: u8) -> Option<(&[u8], &[u8])> {
    let at = bytes.iter().position(|byte| *byte == separator)?;
    Some((bytes.get(..at)?, bytes.get(at + 1..)?))
}
