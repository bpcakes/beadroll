use std::ffi::OsStr;

use super::parse::split_scp;
use crate::url::is_local_path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SshEndpointHost {
    NotSsh,
    Valid(String),
    Invalid(String),
}

/// Extract the SSH target host from a board endpoint using the same bracket-aware SCP and SSH URL
/// rules enforced during board URL validation.
pub fn ssh_host_from_endpoint(endpoint: &str) -> SshEndpointHost {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() || is_local_path(OsStr::new(trimmed)) {
        return SshEndpointHost::NotSsh;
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
            let Some((bracketed, tail)) = after_open.split_once(']') else {
                return SshEndpointHost::Invalid(host_port.to_owned());
            };
            if !tail.is_empty() && !tail.starts_with(':') {
                return SshEndpointHost::Invalid(host_port.to_owned());
            }
            bracketed
        } else {
            host_port.split(':').next().unwrap_or("")
        };
        return validate_ssh_host_token(host);
    }
    if trimmed.contains("://") {
        return SshEndpointHost::NotSsh;
    }
    let Some((lhs, _path)) = split_scp(trimmed) else {
        return SshEndpointHost::NotSsh;
    };
    let host = lhs.rsplit_once('@').map_or(lhs, |(_, h)| h);
    let host = if let Some(after_open) = host.strip_prefix('[') {
        let Some(bracketed) = after_open.strip_suffix(']') else {
            return SshEndpointHost::Invalid(host.to_owned());
        };
        bracketed
    } else {
        host
    };
    validate_ssh_host_token(host)
}

fn validate_ssh_host_token(host: &str) -> SshEndpointHost {
    if host.is_empty()
        || host.starts_with('-')
        || host.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || host.contains(['[', ']', '/', '@'])
    {
        return SshEndpointHost::Invalid(host.to_owned());
    }
    SshEndpointHost::Valid(host.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{SshEndpointHost, ssh_host_from_endpoint};

    #[test]
    fn ssh_host_from_endpoint_handles_scp_ipv6_urls_and_rejects_bad_hosts() {
        assert_eq!(
            ssh_host_from_endpoint("git@github.com:org/board.git"),
            SshEndpointHost::Valid("github.com".to_owned())
        );
        assert_eq!(
            ssh_host_from_endpoint("git@[::1]:org/board.git"),
            SshEndpointHost::Valid("::1".to_owned())
        );
        assert_eq!(
            ssh_host_from_endpoint("git@[2001:db8::1]:org/board.git"),
            SshEndpointHost::Valid("2001:db8::1".to_owned())
        );
        assert_eq!(
            ssh_host_from_endpoint("ssh://alice@[::1]:2222/team/board.git"),
            SshEndpointHost::Valid("::1".to_owned())
        );
        assert_eq!(
            ssh_host_from_endpoint("ssh://alice@code.example.com:2222/team/board.git"),
            SshEndpointHost::Valid("code.example.com".to_owned())
        );
        assert_eq!(
            ssh_host_from_endpoint("https://github.com/org/board.git"),
            SshEndpointHost::NotSsh
        );
        assert_eq!(
            ssh_host_from_endpoint("/tmp/board.git"),
            SshEndpointHost::NotSsh
        );
        assert!(matches!(
            ssh_host_from_endpoint("git@-evil.example:org/board.git"),
            SshEndpointHost::Invalid(_)
        ));
        assert!(matches!(
            ssh_host_from_endpoint("ssh://-oProxyCommand=bad/org/board.git"),
            SshEndpointHost::Invalid(_)
        ));
        assert!(matches!(
            ssh_host_from_endpoint("git@[::1]extra:org/board.git"),
            SshEndpointHost::Invalid(_)
        ));
    }
}
