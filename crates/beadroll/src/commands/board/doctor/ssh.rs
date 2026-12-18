use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::os::fd::AsFd;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use beadroll_core::json::Fields;
use beadroll_git::{Deadline, Env, is_local_path, with_spawn_guard};
use beadroll_store::BoardBinding;
use rustix::event::PollFlags;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{Errno, read};

use super::CheckEntry;
use crate::commands::Failure;
use crate::commands::board::BoardContext;

const SSH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CHECKOUT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_SSH_OUTPUT_BYTES: usize = 64 * 1024;
const INITIAL_EXIT_POLL: Duration = Duration::from_millis(1);
const MAX_EXIT_POLL: Duration = Duration::from_millis(10);

#[derive(Debug, PartialEq, Eq)]
enum SshHostExtract {
    NotSsh,
    Valid(String),
    Invalid(String),
}

fn extract_ssh_host(endpoint: &str) -> SshHostExtract {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() || is_local_path(OsStr::new(trimmed)) {
        return SshHostExtract::NotSsh;
    }
    if let Some(rest) = trimmed
        .strip_prefix("ssh://")
        .or_else(|| trimmed.strip_prefix("git+ssh://"))
    {
        let authority = rest.split('/').next().unwrap_or("");
        let host_port = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let host = if let Some(after_open) = host_port.strip_prefix('[') {
            after_open.split(']').next().unwrap_or("")
        } else {
            host_port.split(':').next().unwrap_or("")
        };
        return validate_ssh_host(host);
    }
    if trimmed.contains("://") {
        return SshHostExtract::NotSsh;
    }
    let Some((lhs, _path)) = trimmed.split_once(':') else {
        return SshHostExtract::NotSsh;
    };
    if lhs.contains('/') {
        return SshHostExtract::NotSsh;
    }
    let host = lhs.rsplit_once('@').map_or(lhs, |(_, h)| h);
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    validate_ssh_host(host)
}

fn validate_ssh_host(host: &str) -> SshHostExtract {
    if host.is_empty() || host.starts_with('-') || host.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return SshHostExtract::Invalid(host.to_owned());
    }
    SshHostExtract::Valid(host.to_owned())
}

pub(super) fn check_ssh_config(
    ctx: &BoardContext,
    binding: &BoardBinding,
    checks: &mut Vec<CheckEntry>,
) -> Result<(), Failure> {
    let host = match extract_ssh_host(&binding.endpoint) {
        SshHostExtract::NotSsh => {
            checks.push(CheckEntry::ok(
                "ssh",
                "remote does not use SSH; `ssh -G` skipped",
            ));
            return Ok(());
        }
        SshHostExtract::Invalid(_) => {
            checks.push(CheckEntry::error(
                "ssh",
                "refusing to run `ssh -G`: extracted SSH host is empty, contains control/whitespace characters, or starts with '-'",
            ));
            return Ok(());
        }
        SshHostExtract::Valid(host) => host,
    };

    let probe_env = ctx.detached.git.tighten_limits(
        Deadline::after(SSH_PROBE_TIMEOUT),
        ctx.detached.git.cancellation(),
    );
    match run_ssh_g(&probe_env, &host)? {
        SshProbeResult::Unavailable(reason) => {
            checks.push(CheckEntry::warn(
                "ssh",
                format!("`ssh -G -- {host}` unavailable: {reason}"),
            ));
        }
        SshProbeResult::Failed { status, stderr } => {
            let detail = stderr.trim();
            let msg = if detail.is_empty() {
                format!("`ssh -G -- {host}` exited with status {status}")
            } else {
                format!("`ssh -G -- {host}` exited with status {status}: {detail}")
            };
            checks.push(CheckEntry::warn("ssh", msg));
        }
        SshProbeResult::Resolved(parsed) => {
            let hostname = parsed.hostname.as_deref().unwrap_or(&host);
            let user = parsed.user.as_deref().unwrap_or("(default)");
            let port = parsed.port.as_deref().unwrap_or("22");
            let mut details = Fields::new()
                .with("host", host.as_str())
                .with("hostname", hostname)
                .with("port", port)
                .with("identity_files", parsed.identity_files.clone());
            if let Some(u) = &parsed.user {
                details = details.with("user", u.as_str());
            }
            if let Some(proxy) = &parsed.proxy_command {
                details = details.with("proxy_command", proxy.as_str());
            }
            checks.push(
                CheckEntry::ok(
                    "ssh",
                    format!(
                        "`ssh -G -- {host}` resolves to {user}@{hostname}:{port} ({} identity file(s))",
                        parsed.identity_files.len()
                    ),
                )
                .with_details(details.into_value()),
            );
        }
    }
    Ok(())
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Default)]
struct SshConfigSummary {
    hostname: Option<String>,
    user: Option<String>,
    port: Option<String>,
    proxy_command: Option<String>,
    identity_files: Vec<String>,
}

enum SshProbeResult {
    Unavailable(String),
    Failed { status: i32, stderr: String },
    Resolved(SshConfigSummary),
}

fn run_ssh_g(env: &Env, host: &str) -> Result<SshProbeResult, Failure> {
    env.check()?;
    let mut command = Command::new("ssh");
    command
        .args(["-G", "--", host])
        .env_clear()
        .current_dir(env.dir().unwrap_or_else(|| Path::new("/")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SSH_AUTH_SOCK",
        "SSH_AGENT_PID",
        "XDG_CONFIG_HOME",
    ] {
        if let Some(val) = env.var(key) {
            command.env(key, val);
        }
    }
    let spawned = with_spawn_guard(|| {
        env.check()?;
        Ok::<_, beadroll_git::Error>(command.spawn())
    })?;
    let child = match spawned {
        Ok(child) => child,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(SshProbeResult::Unavailable(
                "ssh binary not found on PATH".to_owned(),
            ));
        }
        Err(err) => return Ok(SshProbeResult::Unavailable(err.to_string())),
    };
    let mut guard = ChildGuard(Some(child));
    let Some(stdout) = guard.0.as_mut().and_then(|c| c.stdout.take()) else {
        return Ok(SshProbeResult::Unavailable(
            "missing stdout pipe".to_owned(),
        ));
    };
    let stderr = guard.0.as_mut().and_then(|c| c.stderr.take());
    if set_nonblocking(&stdout).is_err() {
        return Ok(SshProbeResult::Unavailable(
            "failed to configure nonblocking stdout".to_owned(),
        ));
    }
    if let Some(ref err_pipe) = stderr {
        let _ = set_nonblocking(err_pipe);
    }

    let Some(out_bytes) = drain_pipe_bounded(env, &stdout, MAX_SSH_OUTPUT_BYTES)? else {
        return Ok(SshProbeResult::Unavailable("timed out".to_owned()));
    };
    let err_bytes = drain_nonblocking_stderr(stderr.as_ref());
    let Some(status) = wait_child_bounded(env, &mut guard)? else {
        return Ok(SshProbeResult::Unavailable("timed out".to_owned()));
    };

    let code = status.code().unwrap_or(-1);
    if code != 0 {
        return Ok(SshProbeResult::Failed {
            status: code,
            stderr: String::from_utf8_lossy(&err_bytes).into_owned(),
        });
    }
    Ok(SshProbeResult::Resolved(parse_ssh_g_output(&out_bytes)))
}

fn drain_pipe_bounded(env: &Env, pipe: impl AsFd, cap: usize) -> Result<Option<Vec<u8>>, Failure> {
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        if let Err(err) = env.check() {
            if matches!(err, beadroll_git::Error::Cancelled) {
                return Err(err.into());
            }
            return Ok(None);
        }
        if let Err(err) = env.wait_fd(&pipe, PollFlags::IN) {
            if matches!(err, beadroll_git::Error::Cancelled) {
                return Err(err.into());
            }
            return Ok(None);
        }
        match read(&pipe, &mut buf) {
            Ok(0) => return Ok(Some(out)),
            Ok(n) => {
                let take = cap.saturating_sub(out.len()).min(n);
                out.extend_from_slice(&buf[..take]);
                if out.len() >= cap {
                    return Ok(Some(out));
                }
            }
            Err(Errno::AGAIN | Errno::INTR) => continue,
            Err(_) => return Ok(Some(out)),
        }
    }
}

fn drain_nonblocking_stderr(pipe: Option<&std::process::ChildStderr>) -> Vec<u8> {
    let mut err_bytes = Vec::new();
    let mut buf = [0u8; 2048];
    if let Some(err_pipe) = pipe {
        while let Ok(n) = read(err_pipe, &mut buf) {
            if n == 0 {
                break;
            }
            let take = 4096usize.saturating_sub(err_bytes.len()).min(n);
            err_bytes.extend_from_slice(&buf[..take]);
            if err_bytes.len() >= 4096 {
                break;
            }
        }
    }
    err_bytes
}

fn wait_child_bounded(
    env: &Env,
    guard: &mut ChildGuard,
) -> Result<Option<std::process::ExitStatus>, Failure> {
    let mut delay = INITIAL_EXIT_POLL;
    loop {
        let Some(child) = guard.0.as_mut() else {
            return Ok(None);
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                guard.0 = None;
                return Ok(Some(status));
            }
            Ok(None) => {
                if let Err(err) = env.sleep_for(delay) {
                    if matches!(err, beadroll_git::Error::Cancelled) {
                        return Err(err.into());
                    }
                    return Ok(None);
                }
                delay = (delay * 2).min(MAX_EXIT_POLL);
            }
            Err(_) => return Ok(None),
        }
    }
}

fn parse_ssh_g_output(out_bytes: &[u8]) -> SshConfigSummary {
    let text = String::from_utf8_lossy(out_bytes);
    let mut summary = SshConfigSummary::default();
    for line in text.lines() {
        let Some((key, val)) = line.split_once(' ') else {
            continue;
        };
        let val = val.trim();
        match key {
            "hostname" => summary.hostname = Some(val.to_owned()),
            "user" => summary.user = Some(val.to_owned()),
            "port" => summary.port = Some(val.to_owned()),
            "proxycommand" if val != "none" => summary.proxy_command = Some(val.to_owned()),
            "identityfile" => summary.identity_files.push(val.to_owned()),
            _ => {}
        }
    }
    summary
}

fn set_nonblocking(fd: impl AsFd) -> Result<(), Errno> {
    let flags = fcntl_getfl(fd.as_fd())?;
    fcntl_setfl(fd.as_fd(), flags | OFlags::NONBLOCK)
}

pub(super) fn check_checkout_config(
    ctx: &BoardContext,
    binding: &BoardBinding,
    checks: &mut Vec<CheckEntry>,
) -> Result<(), Failure> {
    let probe_env = ctx.original.git.tighten_limits(
        Deadline::after(CHECKOUT_PROBE_TIMEOUT),
        ctx.detached.git.cancellation(),
    );
    let output = match probe_env
        .git([
            "config",
            "--local",
            "--null",
            "--get-regexp",
            r"^(core\.sshcommand|url\..*\.(instead|pushinstead)of)$",
        ])
        .timeout(CHECKOUT_PROBE_TIMEOUT)
        .run()
    {
        Ok(out) => out,
        Err(err) => {
            if matches!(err, beadroll_git::Error::Cancelled) {
                return Err(err.into());
            }
            return Ok(());
        }
    };
    if !output.success() {
        return Ok(());
    }
    let mut local_entries: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for record in output.stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(record);
        let (key, val) = text.split_once('\n').unwrap_or((text.as_ref(), ""));
        local_entries
            .entry(key.to_owned())
            .or_default()
            .push(val.to_owned());
    }
    if local_entries.is_empty() {
        return Ok(());
    }
    let checkout_ssh = local_entries
        .get("core.sshcommand")
        .and_then(|vals| vals.last())
        .cloned();
    let has_url_rewrite = local_entries.keys().any(|k| k.starts_with("url."));
    let ssh_differs =
        checkout_ssh.as_deref() != binding.ssh_command.as_deref() && checkout_ssh.is_some();
    if ssh_differs || has_url_rewrite {
        let mut keys: Vec<String> = local_entries.keys().cloned().collect();
        keys.sort();
        checks.push(
            CheckEntry::warn(
                "checkout_config",
                "current checkout .git/config defines local SSH or URL rewrite rules ignored by detached boards; pin with `bead board config --ssh-command` or move to ~/.gitconfig",
            )
            .with_details(Fields::new().with("keys", keys).into_value()),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{SshHostExtract, extract_ssh_host};

    #[test]
    fn extract_ssh_host_parses_ssh_and_scp_and_rejects_leading_dash() {
        assert_eq!(
            extract_ssh_host("git@github.com:org/board.git"),
            SshHostExtract::Valid("github.com".to_owned())
        );
        assert_eq!(
            extract_ssh_host("ssh://alice@code.example.com:2222/team/board.git"),
            SshHostExtract::Valid("code.example.com".to_owned())
        );
        assert_eq!(
            extract_ssh_host("https://github.com/org/board.git"),
            SshHostExtract::NotSsh
        );
        assert_eq!(extract_ssh_host("/tmp/board.git"), SshHostExtract::NotSsh);
        assert!(matches!(
            extract_ssh_host("git@-evil.example:org/board.git"),
            SshHostExtract::Invalid(_)
        ));
        assert!(matches!(
            extract_ssh_host("ssh://-oProxyCommand=bad/org/board.git"),
            SshHostExtract::Invalid(_)
        ));
    }
}
