use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::time::Duration;

use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::published::JournalPath;
use beadroll_core::text::strip;
use beadroll_git::{
    Env, IoError, ObjectFormat, Oid, TreeEntry, display_remote_text, redact_urls_in_text,
};
use beadroll_store::{Clock, PublishedPin, PublishedState, SegmentDigest, hex_token};

use crate::error::Error;
use crate::link::{Link, init_bare_repo};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RemoteProbe {
    pub(super) detected_format: Option<ObjectFormat>,
    pub(super) refs: BTreeMap<String, Oid>,
}

impl RemoteProbe {
    pub(super) fn exact_ref(&self, ref_name: &str) -> Option<&Oid> {
        self.refs.get(ref_name)
    }
}

pub(super) fn utc_now(clock: &Clock) -> String {
    let seconds = u64::try_from(clock.real_ns() / 1_000_000_000).unwrap_or(0);
    beadroll_core::time::utc_stamp(seconds)
}

pub(super) fn reset_bare_repo(
    detached: &Env,
    git_dir: &Path,
    format: ObjectFormat,
) -> Result<(), Error> {
    match std::fs::remove_dir_all(git_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(IoError::at(&err, git_dir).into()),
    }
    init_bare_repo(detached, git_dir, format)
}

pub(super) fn probe_ls_remote(
    env: &Env,
    remote_name: &str,
    target_ref: Option<&str>,
    timeout: Option<Duration>,
    raw_remote: &str,
) -> Result<RemoteProbe, Error> {
    // Run WITHOUT `--refs` so HEAD and all advertised refs reveal remote object_format.
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("ls-remote"),
        OsStr::new("--"),
        OsStr::new(remote_name),
    ];
    if let Some(ref_name) = target_ref {
        args.push(OsStr::new(ref_name));
    }
    let output = env.git(args).timeout(timeout).run()?;
    if !output.success() {
        let raw_stderr = String::from_utf8_lossy(&output.stderr);
        let safe_remote = display_remote_text(OsStr::new(raw_remote));
        let cleaned = if raw_remote != safe_remote {
            raw_stderr.replace(raw_remote, &safe_remote)
        } else {
            raw_stderr.into_owned()
        };
        let said = redact_urls_in_text(strip(&cleaned));
        return Err(Error::RemoteUnreachable(format!(
            "cannot reach the board remote {safe_remote}: {said}"
        )));
    }
    parse_ls_remote(&output.stdout)
}

pub(super) fn parse_ls_remote(stdout: &[u8]) -> Result<RemoteProbe, Error> {
    let mut detected_format: Option<ObjectFormat> = None;
    let mut refs = BTreeMap::new();
    for raw_line in stdout.split(|&byte| byte == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        let Some(tab) = line.iter().position(|&byte| byte == b'\t') else {
            return Err(Error::GitError(
                "git ls-remote output contained a malformed line".to_owned(),
            ));
        };
        let oid_bytes = &line[..tab];
        let ref_bytes = &line[tab + 1..];
        if ref_bytes.ends_with(b"^{}") {
            continue;
        }
        let oid_str = std::str::from_utf8(oid_bytes).map_err(|_| {
            Error::GitError("git ls-remote returned a non-UTF-8 object ID".to_owned())
        })?;
        let oid = Oid::parse(oid_str).ok_or_else(|| {
            Error::GitError(format!(
                "git ls-remote returned an invalid object ID {oid_str:?}"
            ))
        })?;
        match detected_format {
            None => detected_format = Some(oid.format()),
            Some(existing) if existing != oid.format() => {
                return Err(Error::GitError(
                    "git ls-remote advertised mixed object formats".to_owned(),
                ));
            }
            Some(_) => {}
        }
        if let Ok(ref_str) = std::str::from_utf8(ref_bytes) {
            refs.insert(ref_str.to_owned(), oid);
        }
    }
    Ok(RemoteProbe {
        detected_format,
        refs,
    })
}

pub(super) fn remote_replicas_in_listing(listing: &[TreeEntry]) -> BTreeSet<ReplicaId> {
    let mut replicas = BTreeSet::new();
    for entry in listing {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            continue;
        };
        if let Some(parsed) = JournalPath::canonical(path)
            && parsed.kind == JournalOrder::Sequenced
        {
            replicas.insert(parsed.replica);
        }
    }
    replicas
}

pub(super) fn mint_board_replica(avoid: &BTreeSet<ReplicaId>) -> Result<ReplicaId, Error> {
    for _ in 0..1024 {
        let candidate = hex_token(8);
        if let Some(id) = ReplicaId::parse(&candidate)
            && !avoid.contains(&id)
        {
            return Ok(id);
        }
    }
    Err(Error::Validation(
        "could not mint a distinct board replica identifier".to_owned(),
    ))
}

pub(super) fn published_state_from_listing(
    link: &mut Link<'_>,
    tip: &Oid,
    listing: &[TreeEntry],
    pin: PublishedPin,
) -> Result<PublishedState, Error> {
    let mut segments = BTreeMap::new();
    for entry in listing {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            continue;
        };
        if let Some(parsed) = JournalPath::canonical(path)
            && parsed.kind == JournalOrder::Sequenced
        {
            let len = link.object_size(tip, &entry.oid)?;
            segments.insert(
                path.to_owned(),
                SegmentDigest {
                    len,
                    oid: entry.oid.clone(),
                },
            );
        }
    }
    Ok(PublishedState { pin, segments })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ls_remote_infers_sha1_and_sha256_ignores_peeled_and_matches_exact_ref() {
        let sha256_head = "a".repeat(64);
        let sha256_ref = "b".repeat(64);
        let input = format!(
            "{sha256_head}\tHEAD\n\
             {sha256_ref}\trefs/beads/board-draft\n\
             {sha256_ref}\trefs/beads/board-draft-extra\n\
             {sha256_head}\trefs/tags/v1^{{}}\n"
        );
        let parsed = parse_ls_remote(input.as_bytes()).unwrap();
        assert_eq!(parsed.detected_format, Some(ObjectFormat::Sha256));
        assert_eq!(
            parsed.exact_ref("refs/beads/board-draft").map(Oid::as_str),
            Some(sha256_ref.as_str())
        );
        assert_eq!(parsed.exact_ref("refs/beads/board"), None);
        assert!(!parsed.refs.contains_key("refs/tags/v1^{}"));

        let head_only = parse_ls_remote(format!("{sha256_head}\tHEAD\n").as_bytes()).unwrap();
        assert_eq!(head_only.detected_format, Some(ObjectFormat::Sha256));
        assert_eq!(head_only.exact_ref("refs/beads/board-draft"), None);

        let empty = parse_ls_remote(b"").unwrap();
        assert_eq!(empty.detected_format, None);
        assert!(empty.refs.is_empty());

        let mut with_raw_ref = Vec::new();
        with_raw_ref.extend_from_slice(sha256_head.as_bytes());
        with_raw_ref.extend_from_slice(b"\trefs/heads/raw-\xff\n");
        with_raw_ref.extend_from_slice(sha256_ref.as_bytes());
        with_raw_ref.extend_from_slice(b"\trefs/beads/board-draft\n");
        let parsed_raw = parse_ls_remote(&with_raw_ref).unwrap();
        assert_eq!(parsed_raw.detected_format, Some(ObjectFormat::Sha256));
        assert_eq!(
            parsed_raw
                .exact_ref("refs/beads/board-draft")
                .map(Oid::as_str),
            Some(sha256_ref.as_str())
        );
    }
}
