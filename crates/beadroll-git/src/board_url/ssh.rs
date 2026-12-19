use std::ffi::OsStr;

use super::parse::parse_endpoint;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SshEndpointHost {
    NotSsh,
    Valid(String),
    Invalid(String),
}

/// Extract the SSH target host from a board endpoint using the same bracket-aware SCP and SSH URL
/// rules enforced during board URL validation.
pub fn ssh_host_from_endpoint(endpoint: &str) -> SshEndpointHost {
    match parse_endpoint(OsStr::new(endpoint)) {
        Ok((_, Some(host))) => SshEndpointHost::Valid(host.to_owned()),
        Ok((_, None)) => SshEndpointHost::NotSsh,
        Err(err) => SshEndpointHost::Invalid(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{SshEndpointHost, ssh_host_from_endpoint};

    #[test]
    fn ssh_probes_reject_endpoints_disallowed_by_board_transport() {
        for endpoint in [
            "git+ssh://git@example.com/org/board.git",
            "ssh://git@bad%20host/team/board.git",
            "git@bad%20host:team/board.git",
            "ssh://git@[::1]:invalid/team/board.git",
            "ssh://git@example.com:/team/board.git",
            "ssh://git@example.com",
            "ssh://git:secret@example.com/team/board.git",
            "ssh://git@example.com/repo%0a",
            " ssh://git@example.com/team/board.git",
        ] {
            let result = ssh_host_from_endpoint(endpoint);
            assert!(matches!(result, SshEndpointHost::Invalid(_)), "{result:?}");
            assert!(!format!("{result:?}").contains("secret"));
        }
    }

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
