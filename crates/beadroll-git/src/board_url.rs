mod parse;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::board_env::{SshDefault, board_sync_env, effective_protocol_allow};
use crate::error::Error;
use crate::path::realpath;
use crate::runner::{Ended, Env, Output};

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

#[derive(Clone, Debug)]
pub struct VerifiedEndpoint {
    pub remote: String,
    pub endpoint: String,
    pub ssh_default: SshDefault,
    pub protocol_allow: Option<OsString>,
    pub env: Env,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalTarget {
    MustExist,
    ResolvedOnly,
}

fn reject(message: impl Into<String>) -> EndpointError {
    EndpointError::Rejected(message.into())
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
    let canonical = realpath(joined.as_os_str(), Path::new("/"));
    if target == LocalTarget::MustExist && std::fs::metadata(&canonical).is_err() {
        return Err(reject(format!(
            "local board remote path does not exist: {}",
            canonical.display()
        )));
    }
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

struct PrivateRemoteGuard {
    cleanup_env: Env,
    section: String,
}

impl Drop for PrivateRemoteGuard {
    fn drop(&mut self) {
        let _ = self
            .cleanup_env
            .git(["config", "--local", "--remove-section", &self.section])
            .timeout(Duration::from_secs(5))
            .run();
    }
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
        return Err(Error::Failed {
            command: "remote".to_owned(),
            said: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        }
        .into());
    }
    let text = std::str::from_utf8(&output.stdout)
        .map_err(|_| reject(format!("effective {label} URL is not valid UTF-8")))?;
    let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    let [only] = lines.as_slice() else {
        return Err(reject(format!(
            "board remote must resolve to exactly one effective {label} URL"
        )));
    };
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
    let remote_cfg = probe_env
        .git(["config", "--null", "--get-regexp", &remote_pattern])
        .run()?;
    if !remote_cfg.success() {
        return Err(Error::Failed {
            command: "config".to_owned(),
            said: String::from_utf8_lossy(&remote_cfg.stderr)
                .trim()
                .to_owned(),
        }
        .into());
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
    let policy_cfg = probe_env
        .git(["config", "--null", "--get-regexp", POLICY_KEYS])
        .run()?;
    let policy_rows = match policy_cfg.ended {
        Ended::Exit(0) => parse_null_config(&policy_cfg),
        Ended::Exit(1) => Vec::new(),
        _ => {
            return Err(Error::Failed {
                command: "config".to_owned(),
                said: String::from_utf8_lossy(&policy_cfg.stderr)
                    .trim()
                    .to_owned(),
            }
            .into());
        }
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

pub fn verify_detached_endpoint(
    detached: &Env,
    git_dir: &Path,
    remote: &OsStr,
    check: EndpointCheck<'_>,
    ssh_override: Option<&OsStr>,
) -> Result<VerifiedEndpoint, EndpointError> {
    let parsed_input = parse_board_url(remote)?;
    let input_was_local = parsed_input.is_local_or_file();
    let persisted_remote = match (parsed_input, check) {
        (ParsedBoardUrl::Network(url), _) => url,
        (ParsedBoardUrl::Local(path), EndpointCheck::Initial { caller_cwd }) => {
            canonicalize_local_path(&path, caller_cwd, LocalTarget::MustExist)?
        }
        (ParsedBoardUrl::FileUrl { decoded_path }, EndpointCheck::Initial { caller_cwd }) => {
            if !caller_cwd.is_absolute() {
                return Err(reject("caller working directory must be absolute"));
            }
            let canonical =
                canonicalize_local_path(&decoded_path, Path::new("/"), LocalTarget::MustExist)?;
            format!("file://{}", encode_file_url_path(&canonical))
        }
        (ParsedBoardUrl::Local(path), EndpointCheck::Pinned { .. }) => {
            if !path.starts_with('/') {
                return Err(reject("pinned local board remote must be an absolute path"));
            }
            path
        }
        (ParsedBoardUrl::FileUrl { decoded_path }, EndpointCheck::Pinned { .. }) => {
            format!("file://{}", encode_file_url_path(&decoded_path))
        }
    };

    let probe_env = board_sync_env(
        detached,
        git_dir,
        ssh_override,
        SshDefault::PreserveConfig,
        None,
    )?;
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let private_name = format!("bead-probe-{}-{seq}", std::process::id());
    let key = format!("remote.{private_name}.url");
    let section = format!("remote.{private_name}");
    let cleanup_env = Env::new(
        probe_env.vars().clone(),
        probe_env.dir().map(PathBuf::from),
        probe_env.tmp().to_path_buf(),
    )?;
    probe_env
        .git(["config", "--local", "--", &key, &persisted_remote])
        .check()?;
    let _guard = PrivateRemoteGuard {
        cleanup_env,
        section,
    };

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
    if input_was_local && effective_fetch != persisted_remote {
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

    Ok(VerifiedEndpoint {
        remote: persisted_remote,
        endpoint: effective_fetch,
        ssh_default,
        protocol_allow,
        env: final_env,
    })
}

#[cfg(test)]
mod tests;
