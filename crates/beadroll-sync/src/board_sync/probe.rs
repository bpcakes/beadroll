use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::time::Duration;

use beadroll_core::id::ReplicaId;
use beadroll_core::text::strip;
use beadroll_git::{
    EndpointCheck, Env, IoError, ObjectFormat, Oid, VerifiedEndpoint, display_remote_text,
    redact_urls_in_text, verify_detached_endpoint,
};
use beadroll_store::{Clock, Settings, StagedBoardDir, hex_token};

use crate::error::Error;
use crate::link::{init_bare_repo, map_endpoint_error};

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

pub(crate) fn utc_now(clock: &Clock) -> String {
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

pub(super) struct StagedProbe {
    verified: VerifiedEndpoint,
    pub(super) advertised: RemoteProbe,
}

impl StagedProbe {
    pub(super) fn display_remote(&self) -> String {
        display_remote_text(OsStr::new(&self.verified.remote))
    }

    pub(super) fn existing_format(&self, ref_name: &str) -> Result<ObjectFormat, Error> {
        self.advertised
            .exact_ref(ref_name)
            .map(Oid::format)
            .ok_or_else(|| {
                Error::ManifestMissing(format!(
                    "{ref_name} does not exist on {}",
                    self.display_remote()
                ))
            })
    }

    pub(super) fn finish(self) -> (String, String) {
        let remote = self.verified.remote.clone();
        let endpoint = self.verified.endpoint.clone();
        let _ = self.verified.finish();
        (remote, endpoint)
    }
}

pub(super) fn probe_staged_remote(
    settings: &Settings,
    staged: &StagedBoardDir,
    initial_format: ObjectFormat,
    remote: &str,
    target_ref: Option<&str>,
    caller_cwd: &Path,
    ssh_command: Option<&str>,
) -> Result<StagedProbe, Error> {
    let dir = staged.sync_git_dir();
    init_bare_repo(&settings.git, &dir, initial_format)?;
    let verified = verify_detached_endpoint(
        &settings.git,
        &hex_token(16),
        &dir,
        OsStr::new(remote),
        EndpointCheck::Initial { caller_cwd },
        ssh_command.map(OsStr::new),
    )
    .map_err(map_endpoint_error)?;
    let advertised = probe_ls_remote(&verified, target_ref, settings.net_timeout)?;
    Ok(StagedProbe {
        verified,
        advertised,
    })
}

fn probe_ls_remote(
    verified: &VerifiedEndpoint,
    target_ref: Option<&str>,
    timeout: Option<Duration>,
) -> Result<RemoteProbe, Error> {
    // Run WITHOUT `--refs` so HEAD and all advertised refs reveal remote object_format.
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("ls-remote"),
        OsStr::new("--"),
        OsStr::new(verified.remote_name()),
    ];
    if let Some(ref_name) = target_ref {
        args.push(OsStr::new(ref_name));
    }
    let output = verified.env.git(args).timeout(timeout).run()?;
    if !output.success() {
        let raw_remote = verified.remote.as_str();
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

fn parse_ls_remote(stdout: &[u8]) -> Result<RemoteProbe, Error> {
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

pub(crate) fn mint_board_replica(avoid: &BTreeSet<ReplicaId>) -> Result<ReplicaId, Error> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ls_remote_infers_sha1_and_sha256_ignores_peeled_and_matches_exact_ref() {
        let sha256_head = "a".repeat(64);
        let sha256_ref = "b".repeat(64);
        let sha256_extra = "c".repeat(64);
        let input = format!(
            "{sha256_head}\tHEAD\n\
             {sha256_ref}\trefs/beads/board\n\
             {sha256_extra}\trefs/beads/board-extra\n\
             {sha256_head}\trefs/tags/v1^{{}}\n"
        );
        let parsed = parse_ls_remote(input.as_bytes()).unwrap();
        assert_eq!(parsed.detected_format, Some(ObjectFormat::Sha256));
        assert_eq!(
            parsed.exact_ref("refs/beads/board").map(Oid::as_str),
            Some(sha256_ref.as_str())
        );
        assert_eq!(
            parsed.exact_ref("refs/beads/board-extra").map(Oid::as_str),
            Some(sha256_extra.as_str())
        );
        assert_eq!(parsed.exact_ref("refs/beads/boar"), None);
        assert_eq!(parsed.exact_ref("refs/beads/board-draft"), None);
        assert!(!parsed.refs.contains_key("refs/tags/v1^{}"));

        let head_only = parse_ls_remote(format!("{sha256_head}\tHEAD\n").as_bytes()).unwrap();
        assert_eq!(head_only.detected_format, Some(ObjectFormat::Sha256));
        assert_eq!(head_only.exact_ref("refs/beads/board"), None);

        let empty = parse_ls_remote(b"").unwrap();
        assert_eq!(empty.detected_format, None);
        assert!(empty.refs.is_empty());

        let mut with_raw_ref = Vec::new();
        with_raw_ref.extend_from_slice(sha256_head.as_bytes());
        with_raw_ref.extend_from_slice(b"\trefs/heads/raw-\xff\n");
        with_raw_ref.extend_from_slice(sha256_ref.as_bytes());
        with_raw_ref.extend_from_slice(b"\trefs/beads/board\n");
        let parsed_raw = parse_ls_remote(&with_raw_ref).unwrap();
        assert_eq!(parsed_raw.detected_format, Some(ObjectFormat::Sha256));
        assert_eq!(
            parsed_raw.exact_ref("refs/beads/board").map(Oid::as_str),
            Some(sha256_ref.as_str())
        );
    }
}
