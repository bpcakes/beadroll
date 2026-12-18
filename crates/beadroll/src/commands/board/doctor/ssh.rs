use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use beadroll_core::json::Fields;
use beadroll_git::{Deadline, Ended, Env, SshEndpointHost, ssh_host_from_endpoint};
use beadroll_store::{BoardBinding, BoardStore};

use super::CheckEntry;
use crate::commands::Failure;
use crate::commands::board::BoardContext;

const SSH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CHECKOUT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_SSH_OUTPUT_BYTES: usize = 64 * 1024;
const TRANSPORT_CONFIG_REGEX: &str = r"^(core\.sshcommand|url\..*\.(instead|pushinstead)of)$";

pub(super) fn check_ssh_config(
    ctx: &BoardContext,
    binding: &BoardBinding,
    checks: &mut Vec<CheckEntry>,
) -> Result<(), Failure> {
    let host = match ssh_host_from_endpoint(&binding.endpoint) {
        SshEndpointHost::NotSsh => {
            checks.push(CheckEntry::ok(
                "ssh",
                "remote does not use SSH; `ssh -G` skipped",
            ));
            return Ok(());
        }
        SshEndpointHost::Invalid(_) => {
            checks.push(CheckEntry::error(
                "ssh",
                "refusing to run `ssh -G`: extracted SSH host is empty, contains control/whitespace characters, or starts with '-'",
            ));
            return Ok(());
        }
        SshEndpointHost::Valid(host) => host,
    };

    let pinned = binding.ssh_command.is_some();
    match run_ssh_g(&ctx.detached.git, &host)? {
        SshProbeResult::Unavailable(reason) => {
            checks.push(CheckEntry::warn(
                "ssh",
                format!("`ssh -G -- {host}` unavailable: {reason}"),
            ));
        }
        SshProbeResult::Failed { status } => {
            checks.push(CheckEntry::warn(
                "ssh",
                format!("`ssh -G -- {host}` exited with status {status}"),
            ));
        }
        SshProbeResult::Resolved(parsed) => {
            let hostname = parsed.hostname.as_deref().unwrap_or(&host);
            let user = parsed.user.as_deref().unwrap_or("(default)");
            let port = parsed.port.as_deref().unwrap_or("22");
            let mut details = Fields::new()
                .with("host", host.as_str())
                .with("hostname", hostname)
                .with("port", port)
                .with("identity_files", parsed.identity_files.clone())
                .with("has_proxy_command", parsed.has_proxy_command)
                .with("ssh_command_pinned", pinned);
            if let Some(u) = &parsed.user {
                details = details.with("user", u.as_str());
            }
            let pin_note = if pinned {
                "; board pins custom ssh_command"
            } else {
                ""
            };
            checks.push(
                CheckEntry::ok(
                    "ssh",
                    format!(
                        "`ssh -G -- {host}` resolves to {user}@{hostname}:{port} ({} identity file(s){pin_note})",
                        parsed.identity_files.len()
                    ),
                )
                .with_details(details.into_value()),
            );
        }
    }
    Ok(())
}

#[derive(Default)]
struct SshConfigSummary {
    hostname: Option<String>,
    user: Option<String>,
    port: Option<String>,
    has_proxy_command: bool,
    identity_files: Vec<String>,
}

enum SshProbeResult {
    Unavailable(String),
    Failed { status: i32 },
    Resolved(SshConfigSummary),
}

fn minimal_ssh_env(base: &Env) -> Result<Env, beadroll_git::Error> {
    let mut vars = BTreeMap::new();
    for key in [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SSH_AUTH_SOCK",
        "SSH_AGENT_PID",
        "XDG_CONFIG_HOME",
    ] {
        if let Some(val) = base.var(key) {
            vars.insert(OsString::from(key), val.to_os_string());
        }
    }
    let dir = base
        .dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| Path::new("/").to_path_buf());
    let env = Env::new(vars, Some(dir), base.tmp().to_path_buf())?;
    Ok(env.tighten_limits(
        Deadline::after(SSH_PROBE_TIMEOUT).min(base.deadline()),
        base.cancellation(),
    ))
}

fn run_ssh_g(base_env: &Env, host: &str) -> Result<SshProbeResult, Failure> {
    let probe_env = match minimal_ssh_env(base_env) {
        Ok(env) => env,
        Err(beadroll_git::Error::Cancelled) => return Err(beadroll_git::Error::Cancelled.into()),
        Err(err) => return Ok(SshProbeResult::Unavailable(err.to_string())),
    };
    let output = match probe_env.probe_program(
        "ssh",
        ["-G", "--", host],
        SSH_PROBE_TIMEOUT,
        MAX_SSH_OUTPUT_BYTES,
    ) {
        Ok(out) => out,
        Err(beadroll_git::Error::Cancelled) => return Err(beadroll_git::Error::Cancelled.into()),
        Err(beadroll_git::Error::Timeout { .. } | beadroll_git::Error::DeadlineExceeded) => {
            return Ok(SshProbeResult::Unavailable("timed out".to_owned()));
        }
        Err(beadroll_git::Error::Io(io_err))
            if io_err.errno == Some(rustix::io::Errno::NOENT.raw_os_error()) =>
        {
            return Ok(SshProbeResult::Unavailable(
                "ssh binary not found on PATH".to_owned(),
            ));
        }
        Err(err) => return Ok(SshProbeResult::Unavailable(err.to_string())),
    };
    match output.ended {
        Ended::Exit(0) => Ok(SshProbeResult::Resolved(parse_ssh_g_output(&output.stdout))),
        Ended::Exit(code) => Ok(SshProbeResult::Failed { status: code }),
        Ended::Signal(sig) => Ok(SshProbeResult::Unavailable(format!(
            "terminated by signal {sig}"
        ))),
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
            "proxycommand" if val != "none" => summary.has_proxy_command = true,
            "identityfile" => summary.identity_files.push(val.to_owned()),
            _ => {}
        }
    }
    summary
}

enum ConfigQueryResult {
    Entries(BTreeMap<String, Vec<String>>),
    Unavailable(&'static str),
}

fn query_effective_transport_config(env: &Env) -> Result<ConfigQueryResult, Failure> {
    let output = match env
        .git(["config", "--null", "--get-regexp", TRANSPORT_CONFIG_REGEX])
        .timeout(CHECKOUT_PROBE_TIMEOUT)
        .run()
    {
        Ok(out) => out,
        Err(beadroll_git::Error::Cancelled) => return Err(beadroll_git::Error::Cancelled.into()),
        Err(beadroll_git::Error::Timeout { .. } | beadroll_git::Error::DeadlineExceeded) => {
            return Ok(ConfigQueryResult::Unavailable("timed out"));
        }
        Err(beadroll_git::Error::Io(io_err))
            if io_err.errno == Some(rustix::io::Errno::NOENT.raw_os_error()) =>
        {
            return Ok(ConfigQueryResult::Unavailable("git not found"));
        }
        Err(_) => return Ok(ConfigQueryResult::Unavailable("probe failed")),
    };
    match output.ended {
        Ended::Exit(0) => {}
        // `git config --get-regexp` exits 1 when no keys match.
        Ended::Exit(1) => return Ok(ConfigQueryResult::Entries(BTreeMap::new())),
        Ended::Exit(_) | Ended::Signal(_) => {
            return Ok(ConfigQueryResult::Unavailable("git config returned error"));
        }
    }
    let mut entries: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for record in output.stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(record);
        let (key, val) = text.split_once('\n').unwrap_or((text.as_ref(), ""));
        entries
            .entry(key.to_owned())
            .or_default()
            .push(val.to_owned());
    }
    Ok(ConfigQueryResult::Entries(entries))
}

fn detached_board_config_env(ctx: &BoardContext, store: &BoardStore) -> Env {
    let mut vars = ctx.detached.git.vars().clone();
    let sync_git = store.sync_git_dir();
    if sync_git.is_dir() {
        vars.insert(OsString::from("GIT_DIR"), sync_git.into_os_string());
    }
    let env = ctx
        .detached
        .git
        .with_vars(vars)
        .unwrap_or_else(|_| ctx.detached.git.clone());
    env.tighten_limits(
        Deadline::after(CHECKOUT_PROBE_TIMEOUT),
        ctx.detached.git.cancellation(),
    )
}

pub(super) fn check_checkout_config(
    ctx: &BoardContext,
    store: &BoardStore,
    binding: &BoardBinding,
    checks: &mut Vec<CheckEntry>,
) -> Result<(), Failure> {
    let checkout_env = ctx.original.git.tighten_limits(
        Deadline::after(CHECKOUT_PROBE_TIMEOUT),
        ctx.detached.git.cancellation(),
    );
    let checkout_entries = match query_effective_transport_config(&checkout_env)? {
        ConfigQueryResult::Entries(entries) => entries,
        ConfigQueryResult::Unavailable(reason) => {
            checks.push(CheckEntry::warn(
                "checkout_config",
                format!("could not inspect checkout transport config: {reason}"),
            ));
            return Ok(());
        }
    };
    let detached_env = detached_board_config_env(ctx, store);
    let detached_entries = match query_effective_transport_config(&detached_env)? {
        ConfigQueryResult::Entries(entries) => entries,
        ConfigQueryResult::Unavailable(reason) => {
            checks.push(CheckEntry::warn(
                "checkout_config",
                format!("could not inspect detached board transport config: {reason}"),
            ));
            return Ok(());
        }
    };

    let checkout_ssh = checkout_entries
        .get("core.sshcommand")
        .and_then(|vals| vals.last())
        .map(String::as_str);
    let detached_ssh = binding.ssh_command.as_deref().or_else(|| {
        detached_entries
            .get("core.sshcommand")
            .and_then(|vals| vals.last())
            .map(String::as_str)
    });
    let ssh_differs = checkout_ssh.is_some() && checkout_ssh != detached_ssh;

    let mut url_rewrite_differences = 0usize;
    for (key, vals) in &checkout_entries {
        if key.starts_with("url.") && detached_entries.get(key) != Some(vals) {
            url_rewrite_differences += 1;
        }
    }

    if ssh_differs || url_rewrite_differences > 0 {
        // Emit normalized categories and counts only: never echo raw `url.<base>.insteadof` keys
        // or config values, which can embed tokens or credentials.
        let details = Fields::new()
            .with("ssh_command_differs", ssh_differs)
            .with("url_rewrite_differences", url_rewrite_differences as i64)
            .into_value();
        checks.push(
            CheckEntry::warn(
                "checkout_config",
                "current checkout or includeIf Git config defines SSH or URL rewrite rules not active in detached boards; pin with `bead board config --ssh-command` or move to ~/.gitconfig",
            )
            .with_details(details),
        );
    }
    Ok(())
}
