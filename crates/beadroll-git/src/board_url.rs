mod parse;

use std::collections::hash_map::RandomState;
use std::ffi::{OsStr, OsString};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::board_env::{SshDefault, board_sync_env, effective_protocol_allow};
use crate::error::{Error, strerror};
use crate::path::realpath;
use crate::runner::{Ended, Env, Output};
use crate::url::redact_urls_in_text;

use parse::has_control_char;
pub use parse::{ParsedBoardUrl, decode_file_url_path, encode_file_url_path, parse_board_url};

static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

const POLICY_KEYS: &str = r"^(core\.sshcommand|protocol\.([^.]+\.)?allow)$";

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalTarget {
    MustExist,
    ResolvedOnly,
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

fn canonicalize_local_path(
    raw_path: &str,
    base_dir: &Path,
    target: LocalTarget,
) -> Result<String, EndpointError> {
    if !base_dir.is_absolute() {
        return Err(reject("caller working directory must be absolute"));
    }
    let joined = base_dir.join(raw_path);
    let canonical = match target {
        LocalTarget::MustExist => std::fs::canonicalize(&joined).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                reject("local board remote path does not exist")
            } else {
                reject(format!(
                    "cannot resolve local board remote path: {}",
                    strerror(&err)
                ))
            }
        })?,
        LocalTarget::ResolvedOnly => realpath(joined.as_os_str(), Path::new("/")),
    };
    let text = canonical
        .to_str()
        .ok_or_else(|| reject("resolved local board remote path is not valid UTF-8"))?;
    if has_control_char(text) {
        return Err(reject(
            "resolved local board remote path contains control characters",
        ));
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
            canonicalize_local_path(&path, Path::new("/"), LocalTarget::ResolvedOnly)
        }
        ParsedBoardUrl::FileUrl { decoded_path } => {
            let canonical =
                canonicalize_local_path(&decoded_path, Path::new("/"), LocalTarget::ResolvedOnly)?;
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
        self.active = false;
        let args = ["config", "--local", "--remove-section", &self.section];
        let output = self
            .cleanup_env
            .git(args)
            .timeout(Duration::from_secs(5))
            .run()?;
        if output.success() {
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

fn allocate_probe_name(probe_env: &Env) -> Result<String, EndpointError> {
    for _ in 0..16 {
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        hasher.write_u64(seq);
        if let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) {
            hasher.write_u128(since.as_nanos());
        }
        let candidate = format!("bead-probe-{:016x}", hasher.finish());
        let pattern = format!(r"^remote\.{candidate}\..*$");
        let args = ["config", "--local", "--get-regexp", &pattern];
        let existing = probe_env.git(args).run()?;
        match existing.ended {
            Ended::Exit(1) => return Ok(candidate),
            Ended::Exit(0) => continue,
            _ => return Err(redacted_git_failure(&existing, &args).into()),
        }
    }
    Err(reject(
        "could not allocate an unused detached board probe remote",
    ))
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
    detached: &Env,
    private_name: &str,
    persisted_remote: &str,
) -> Result<(SshDefault, Option<OsString>), EndpointError> {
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
    let mut has_core_ssh = false;
    for (k, v) in &policy_rows {
        if k.to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("core.sshcommand"))
        {
            has_core_ssh = !v.is_empty();
        }
    }
    let ssh_default = if has_core_ssh {
        SshDefault::PreserveConfig
    } else {
        SshDefault::Inject
    };
    Ok((
        ssh_default,
        effective_protocol_allow(detached, &policy_rows),
    ))
}

fn resolve_persisted_remote(
    parsed_input: ParsedBoardUrl,
    check: EndpointCheck<'_>,
) -> Result<String, EndpointError> {
    match (parsed_input, check) {
        (ParsedBoardUrl::Network(url), _) => Ok(url),
        (ParsedBoardUrl::Local(path), EndpointCheck::Initial { caller_cwd }) => {
            canonicalize_local_path(&path, caller_cwd, LocalTarget::MustExist)
        }
        (ParsedBoardUrl::FileUrl { decoded_path }, EndpointCheck::Initial { caller_cwd }) => {
            if !caller_cwd.is_absolute() {
                return Err(reject("caller working directory must be absolute"));
            }
            let canonical =
                canonicalize_local_path(&decoded_path, Path::new("/"), LocalTarget::MustExist)?;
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
    probe_env: &Env,
    persisted_remote: &str,
) -> Result<(String, PrivateRemoteGuard), EndpointError> {
    let private_name = allocate_probe_name(probe_env)?;
    let key = format!("remote.{private_name}.url");
    let section = format!("remote.{private_name}");
    // Run local config mutations on an uncancelled env so SIGKILL cannot strand `config.lock`.
    let cleanup_env = Env::new(
        probe_env.vars().clone(),
        probe_env.dir().map(PathBuf::from),
        probe_env.tmp().to_path_buf(),
    )?;
    let guard = PrivateRemoteGuard {
        cleanup_env,
        section,
        active: true,
    };
    let write_args = ["config", "--local", "--", &key, persisted_remote];
    let written = guard
        .cleanup_env
        .git(write_args)
        .timeout(Duration::from_secs(5))
        .run()?;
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
    let (private_name, guard) = install_probe_remote(&probe_env, &persisted_remote)?;
    detached.check()?;

    let (ssh_default, protocol_allow) =
        inspect_probe_policy(&probe_env, detached, &private_name, &persisted_remote)?;
    let final_env = board_sync_env(
        detached,
        git_dir,
        ssh_override,
        ssh_default,
        protocol_allow.as_deref(),
    )?;

    let fetch_raw = single_remote_url(
        &final_env,
        &["remote", "get-url", "--all", "--", &private_name],
        "fetch",
    )?;
    let push_raw = single_remote_url(
        &final_env,
        &["remote", "get-url", "--push", "--all", "--", &private_name],
        "push",
    )?;
    let effective_fetch = canonical_effective_spelling(parse_board_url(OsStr::new(&fetch_raw))?)?;
    let effective_push = canonical_effective_spelling(parse_board_url(OsStr::new(&push_raw))?)?;

    if effective_fetch != effective_push {
        return Err(reject(
            "board remote fetches and pushes to different URLs (pushInsteadOf); join via the push URL directly or use insteadOf",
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
