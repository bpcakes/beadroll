mod parse;

use std::collections::BTreeSet;
use std::collections::hash_map::RandomState;
use std::ffi::{OsStr, OsString};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::board_env::{SshDefault, board_sync_env, effective_protocol_allow};
use crate::error::{Error, strerror};
use crate::runner::{Ended, Env, Output};
use crate::url::redact_urls_in_text;

pub use parse::{ParsedBoardUrl, decode_file_url_path, encode_file_url_path, parse_board_url};
use parse::{has_connect_bracket_ambiguity, has_control_char};

static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

const POLICY_KEYS: &str = r"^(core\.sshcommand|protocol\.(.+\.)?allow)$";
const PROBE_SECTION_PATTERN: &str = r"^remote\.bead-probe-";
const MAX_GITFILE_BYTES: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EndpointError {
    #[error("{0}")]
    Rejected(String),
    #[error(transparent)]
    Git(#[from] Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointCheck<'a> {
    Initial { caller_cwd: &'a Path },
    Pinned { expected_endpoint: &'a str },
}

#[derive(Debug)]
#[must_use = "keep VerifiedEndpoint alive while running detached transport commands, then call finish() or drop it"]
pub struct VerifiedEndpoint {
    pub remote: String,
    pub endpoint: String,
    pub ssh_default: SshDefault,
    pub protocol_allow: Option<OsString>,
    pub env: Env,
    remote_name: String,
    guard: Option<PrivateRemoteGuard>,
}

impl VerifiedEndpoint {
    pub fn remote_name(&self) -> &str {
        &self.remote_name
    }

    pub fn finish(mut self) -> Result<(), Error> {
        match self.guard.take() {
            Some(mut guard) => guard.remove_section(),
            None => Ok(()),
        }
    }
}

fn reject(message: impl Into<String>) -> EndpointError {
    EndpointError::Rejected(message.into())
}

fn redacted_git_failure(output: &Output, args: &[&str]) -> Error {
    let os_args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    match output.failed(&os_args) {
        Error::Failed { command, said } => Error::Failed {
            command,
            said: redact_urls_in_text(&said),
        },
        other => other,
    }
}

fn is_git_dir(dir: &Path) -> bool {
    let has_head = dir.join("HEAD").is_file();
    let has_commondir = dir.join("commondir").is_file();
    let has_objects = dir.join("objects").is_dir() || has_commondir;
    let has_refs = dir.join("refs").is_dir() || dir.join("reftable").is_dir() || has_commondir;
    has_head && has_objects && has_refs
}

fn is_local_git_repo(canonical: &Path) -> bool {
    if is_git_dir(canonical) {
        return true;
    }
    let dot_git = canonical.join(".git");
    if dot_git.is_dir() {
        return is_git_dir(&dot_git);
    }
    if let Ok(fd) = rustix::fs::open(
        &dot_git,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    ) {
        let file = std::fs::File::from(fd);
        if file.metadata().is_ok_and(|meta| meta.file_type().is_file()) {
            let mut raw = Vec::new();
            if file
                .take(MAX_GITFILE_BYTES + 1)
                .read_to_end(&mut raw)
                .is_ok()
                && raw.len() as u64 <= MAX_GITFILE_BYTES
                && let Some(rest) = raw.strip_prefix(b"gitdir: ")
            {
                let trimmed = rest.strip_suffix(b"\n").unwrap_or(rest);
                let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
                let target = canonical.join(OsStr::from_bytes(trimmed));
                return is_git_dir(&target);
            }
        }
    }
    false
}

fn canonicalize_local_repo(raw_path: &str, base_dir: &Path) -> Result<String, EndpointError> {
    if !base_dir.is_absolute() {
        return Err(reject("caller working directory must be absolute"));
    }
    let joined = base_dir.join(raw_path);
    let canonical = std::fs::canonicalize(&joined).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            reject("local board remote path does not exist")
        } else {
            reject(format!(
                "cannot resolve local board remote path: {}",
                strerror(&err)
            ))
        }
    })?;
    let text = canonical
        .to_str()
        .ok_or_else(|| reject("resolved local board remote path is not valid UTF-8"))?;
    if has_control_char(text) {
        return Err(reject(
            "resolved local board remote path contains control characters",
        ));
    }
    if has_connect_bracket_ambiguity(text) {
        return Err(reject(
            "resolved local board remote path uses ambiguous `@[` host syntax",
        ));
    }
    if !is_local_git_repo(&canonical) {
        return Err(reject("local board remote path is not a Git repository"));
    }
    Ok(text.to_owned())
}

fn canonical_effective_spelling(parsed: ParsedBoardUrl) -> Result<String, EndpointError> {
    match parsed {
        ParsedBoardUrl::Network(url) => Ok(url),
        ParsedBoardUrl::Local(path) => {
            if !path.starts_with('/') {
                return Err(reject(
                    "effective local board remote rewrite must be an absolute path",
                ));
            }
            canonicalize_local_repo(&path, Path::new("/"))
        }
        ParsedBoardUrl::FileUrl { decoded_path } => {
            let canonical = canonicalize_local_repo(&decoded_path, Path::new("/"))?;
            Ok(format!("file://{}", encode_file_url_path(&canonical)))
        }
    }
}

#[derive(Debug)]
struct PrivateRemoteGuard {
    cleanup_env: Env,
    section: String,
    active: bool,
}

impl PrivateRemoteGuard {
    fn remove_section(&mut self) -> Result<(), Error> {
        if !self.active {
            return Ok(());
        }
        let args = ["config", "--local", "--remove-section", &self.section];
        let output = self.cleanup_env.git(args).run()?;
        if output.success() {
            self.active = false;
            Ok(())
        } else {
            Err(redacted_git_failure(&output, &args))
        }
    }
}

impl Drop for PrivateRemoteGuard {
    fn drop(&mut self) {
        let _ = self.remove_section();
    }
}

fn fresh_probe_name() -> String {
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u64(seq);
    format!("bead-probe-{:016x}", hasher.finish())
}

fn parse_null_config(output: &Output) -> Vec<(OsString, OsString)> {
    let mut rows = Vec::new();
    for item in output.stdout.split(|byte| *byte == 0) {
        if item.is_empty() {
            continue;
        }
        match item.iter().position(|byte| *byte == b'\n') {
            Some(at) => rows.push((
                OsStr::from_bytes(&item[..at]).to_owned(),
                OsStr::from_bytes(&item[at + 1..]).to_owned(),
            )),
            None => rows.push((OsStr::from_bytes(item).to_owned(), OsString::new())),
        }
    }
    rows
}

fn sweep_stale_probes(
    detached: &Env,
    probe_env: &Env,
    cleanup_env: &Env,
) -> Result<(), EndpointError> {
    let list_args = [
        "config",
        "--local",
        "--null",
        "--get-regexp",
        PROBE_SECTION_PATTERN,
    ];
    let existing = probe_env.git(list_args).run()?;
    let rows = match existing.ended {
        Ended::Exit(1) => return Ok(()),
        Ended::Exit(0) => parse_null_config(&existing),
        _ => return Err(redacted_git_failure(&existing, &list_args).into()),
    };
    let mut sections = BTreeSet::new();
    for (key, _) in rows {
        if let Some(text) = key.to_str()
            && let Some((section, _)) = text.rsplit_once('.')
            && section.starts_with("remote.bead-probe-")
        {
            sections.insert(section.to_owned());
        }
    }
    for section in sections {
        let args = ["config", "--local", "--remove-section", &section];
        let removed = cleanup_env.git(args).run();
        detached.check()?;
        let removed = removed?;
        if !removed.success() {
            return Err(redacted_git_failure(&removed, &args).into());
        }
    }
    Ok(())
}

fn single_remote_url(env: &Env, args: &[&str], label: &str) -> Result<String, EndpointError> {
    let output = env.git(args.iter().copied()).run()?;
    if !output.success() {
        return Err(redacted_git_failure(&output, args).into());
    }
    let text = std::str::from_utf8(&output.stdout)
        .map_err(|_| reject(format!("effective {label} URL is not valid UTF-8")))?;
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let [only] = lines.as_slice() else {
        return Err(reject(format!(
            "board remote must resolve to exactly one effective {label} URL"
        )));
    };
    if only.is_empty() {
        return Err(reject(format!(
            "board remote must resolve to exactly one effective {label} URL"
        )));
    }
    Ok((*only).to_owned())
}

fn inspect_probe_policy(
    probe_env: &Env,
    private_name: &str,
    persisted_remote: &str,
) -> Result<(SshDefault, Vec<(OsString, OsString)>), EndpointError> {
    let key = format!("remote.{private_name}.url");
    let remote_pattern = format!(r"^remote\.{private_name}\..*$");
    let remote_args = ["config", "--null", "--get-regexp", &remote_pattern];
    let remote_cfg = probe_env.git(remote_args).run()?;
    if !remote_cfg.success() {
        return Err(redacted_git_failure(&remote_cfg, &remote_args).into());
    }
    let remote_rows = parse_null_config(&remote_cfg);
    if remote_rows.len() != 1
        || remote_rows[0].0 != OsStr::new(&key)
        || remote_rows[0].1 != OsStr::new(persisted_remote)
    {
        return Err(reject(
            "unexpected effective Git remote configuration for detached board probe",
        ));
    }
    let policy_args = ["config", "--null", "--get-regexp", POLICY_KEYS];
    let policy_cfg = probe_env.git(policy_args).run()?;
    let policy_rows = match policy_cfg.ended {
        Ended::Exit(0) => parse_null_config(&policy_cfg),
        Ended::Exit(1) => Vec::new(),
        _ => return Err(redacted_git_failure(&policy_cfg, &policy_args).into()),
    };
    let has_core_ssh = policy_rows.iter().any(|(k, _)| {
        k.to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("core.sshcommand"))
    });
    let ssh_default = if has_core_ssh {
        SshDefault::PreserveConfig
    } else {
        SshDefault::Inject
    };
    Ok((ssh_default, policy_rows))
}

fn resolve_persisted_remote(
    parsed_input: ParsedBoardUrl,
    check: EndpointCheck<'_>,
) -> Result<String, EndpointError> {
    match (parsed_input, check) {
        (ParsedBoardUrl::Network(url), _) => Ok(url),
        (ParsedBoardUrl::Local(path), EndpointCheck::Initial { caller_cwd }) => {
            canonicalize_local_repo(&path, caller_cwd)
        }
        (ParsedBoardUrl::FileUrl { decoded_path }, EndpointCheck::Initial { caller_cwd }) => {
            if !caller_cwd.is_absolute() {
                return Err(reject("caller working directory must be absolute"));
            }
            let canonical = canonicalize_local_repo(&decoded_path, Path::new("/"))?;
            Ok(format!("file://{}", encode_file_url_path(&canonical)))
        }
        (ParsedBoardUrl::Local(path), EndpointCheck::Pinned { .. }) => {
            if !path.starts_with('/') {
                return Err(reject("pinned local board remote must be an absolute path"));
            }
            Ok(path)
        }
        (ParsedBoardUrl::FileUrl { decoded_path }, EndpointCheck::Pinned { .. }) => {
            Ok(format!("file://{}", encode_file_url_path(&decoded_path)))
        }
    }
}

fn install_probe_remote(
    detached: &Env,
    probe_env: &Env,
    persisted_remote: &str,
) -> Result<(String, PrivateRemoteGuard), EndpointError> {
    // Run local config mutations on an uncancelled env without a kill timer so SIGKILL
    // never strands `sync.git/config.lock`; recheck caller limits immediately afterwards.
    let cleanup_env = Env::new(
        probe_env.vars().clone(),
        probe_env.dir().map(PathBuf::from),
        probe_env.tmp().to_path_buf(),
    )?;
    sweep_stale_probes(detached, probe_env, &cleanup_env)?;
    detached.check()?;

    let private_name = fresh_probe_name();
    let key = format!("remote.{private_name}.url");
    let section = format!("remote.{private_name}");
    let guard = PrivateRemoteGuard {
        cleanup_env,
        section,
        active: true,
    };
    let write_args = ["config", "--local", "--", &key, persisted_remote];
    let written = guard.cleanup_env.git(write_args).run();
    if let Err(limit_err) = detached.check() {
        drop(guard);
        return Err(limit_err.into());
    }
    let written = written?;
    if !written.success() {
        return Err(redacted_git_failure(&written, &write_args).into());
    }
    Ok((private_name, guard))
}

pub fn verify_detached_endpoint(
    detached: &Env,
    git_dir: &Path,
    remote: &OsStr,
    check: EndpointCheck<'_>,
    ssh_override: Option<&OsStr>,
) -> Result<VerifiedEndpoint, EndpointError> {
    detached.check()?;
    let parsed_input = parse_board_url(remote)?;
    let input_was_local = parsed_input.is_local_or_file();
    let persisted_remote = resolve_persisted_remote(parsed_input, check)?;

    let probe_env = board_sync_env(
        detached,
        git_dir,
        ssh_override,
        SshDefault::PreserveConfig,
        None,
    )?;
    let (private_name, guard) = install_probe_remote(detached, &probe_env, &persisted_remote)?;

    let (ssh_default, policy_rows) =
        inspect_probe_policy(&probe_env, &private_name, &persisted_remote)?;
    let fetch_raw = single_remote_url(
        &probe_env,
        &["remote", "get-url", "--all", "--", &private_name],
        "fetch",
    )?;
    let push_raw = single_remote_url(
        &probe_env,
        &["remote", "get-url", "--push", "--all", "--", &private_name],
        "push",
    )?;
    let parsed_fetch = parse_board_url(OsStr::new(&fetch_raw))?;
    let parsed_push = parse_board_url(OsStr::new(&push_raw))?;
    let endpoint_protocol = parsed_fetch.protocol_name();
    let effective_fetch = canonical_effective_spelling(parsed_fetch)?;
    let effective_push = canonical_effective_spelling(parsed_push)?;

    if effective_fetch != effective_push {
        return Err(reject(
            "board remote fetches and pushes to different URLs (pushInsteadOf); join via the push URL directly or use insteadOf",
        ));
    }
    if input_was_local && fetch_raw != persisted_remote && effective_fetch != persisted_remote {
        return Err(reject(
            "local board remote was rewritten by Git insteadOf to a different destination",
        ));
    }
    if let EndpointCheck::Pinned { expected_endpoint } = check
        && effective_fetch != expected_endpoint
    {
        return Err(reject(
            "effective board remote URL no longer matches its pinned binding; run `bead board rebind`",
        ));
    }
    if input_was_local && effective_fetch != persisted_remote {
        return Err(reject(
            "local board remote was rewritten by Git insteadOf to a different destination",
        ));
    }

    let protocol_allow = effective_protocol_allow(detached, &policy_rows, Some(endpoint_protocol));
    let final_env = board_sync_env(
        detached,
        git_dir,
        ssh_override,
        ssh_default,
        protocol_allow.as_deref(),
    )?;
    detached.check()?;

    Ok(VerifiedEndpoint {
        remote: persisted_remote,
        endpoint: effective_fetch,
        ssh_default,
        protocol_allow,
        env: final_env,
        remote_name: private_name,
        guard: Some(guard),
    })
}

#[cfg(test)]
mod tests;
