use std::fmt;

use crate::configuration::is_workspace_id;
use crate::id::EventId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoardLink {
    Issue {
        workspace: String,
        uid: EventId,
        key: Option<String>,
    },
    PullRequest(String),
}

impl BoardLink {
    pub fn issue_ref(pair: &str) -> Option<Self> {
        let (workspace, uid) = pair.split_once('/')?;
        is_workspace_id(workspace).then_some(())?;
        Some(Self::Issue {
            workspace: workspace.to_owned(),
            uid: EventId::parse(uid)?,
            key: None,
        })
    }

    pub fn pull_request(url: &str) -> Option<Self> {
        if url.len() > 2048 {
            return None;
        }
        let (host, path) = url.strip_prefix("https://")?.split_once('/')?;
        let (domain, port) = match host.split_once(':') {
            Some((domain, port)) => {
                if !port.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let port = port.parse::<u16>().ok()?;
                if port == 0 {
                    return None;
                }
                (domain, port)
            }
            None => (host, 443),
        };
        if domain.len() > 253
            || !domain.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return None;
        }
        let path = path.strip_suffix('/').unwrap_or(path);
        let (project, number) = path.rsplit_once("/pull/")?;
        if number.is_empty()
            || number.starts_with('0')
            || !number.bytes().all(|b| b.is_ascii_digit())
            || !project.contains('/')
            || !project.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
            })
        {
            return None;
        }
        let mut host = domain.to_ascii_lowercase();
        if port != 443 {
            host.push(':');
            host.push_str(&port.to_string());
        }
        Some(Self::PullRequest(format!("https://{host}/{path}")))
    }

    pub fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Issue {
                    workspace: a,
                    uid: left,
                    ..
                },
                Self::Issue {
                    workspace: b,
                    uid: right,
                    ..
                },
            ) => a == b && left == right,
            _ => self == other,
        }
    }

    pub(super) fn parse(line: &str) -> Option<Self> {
        if let Some(url) = line.strip_prefix("pr ") {
            return Self::pull_request(url);
        }
        let issue = line.strip_prefix("issue ")?;
        let Some((pair, label)) = issue.split_once(' ') else {
            return Self::issue_ref(issue);
        };
        let mut link = Self::issue_ref(pair)?;
        if let Self::Issue { key, .. } = &mut link {
            if !is_workspace_id(label) {
                return None;
            }
            *key = Some(label.to_owned());
        }
        Some(link)
    }
}

impl fmt::Display for BoardLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Issue {
                workspace,
                uid,
                key,
            } => {
                write!(f, "issue {workspace}/{uid}")?;
                if let Some(key) = key {
                    write!(f, " {key}")?;
                }
                Ok(())
            }
            Self::PullRequest(url) => write!(f, "pr {url}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_workspace_and_exact_uid_identify_an_issue() {
        let pair = "Team_1/01a1498a-18af-7aca-88bf-3c1e02664c46";
        let target = BoardLink::issue_ref(pair).unwrap();
        let labeled = BoardLink::parse(&format!("issue {pair} ops-123.4")).unwrap();
        assert_eq!(labeled.to_string(), format!("issue {pair} ops-123.4"));
        assert!(target.same_target(&labeled));
        for other in [pair.replace("Team_1", "Team_2"), pair.replace("c46", "c47")] {
            assert!(!target.same_target(&BoardLink::issue_ref(&other).unwrap()));
        }
        for bad in [
            "ops-123",
            "team/ops-123",
            &pair.replace("Team_1", ".."),
            &format!("{pair} ops-123"),
        ] {
            assert!(BoardLink::issue_ref(bad).is_none());
        }
        for bad in ["", "ops-1 junk", "@all", "a\nb", "a\u{202e}b"] {
            assert!(BoardLink::parse(&format!("issue {pair} {bad}")).is_none());
        }
    }

    #[test]
    fn pull_requests_have_a_full_url_without_credentials_or_ambient_context() {
        let url = "https://git.example.org:8443/org/my.repo/pull/42";
        let link = BoardLink::pull_request(&format!("{}/", url.replace("git.", "GIT."))).unwrap();
        assert_eq!(link.to_string(), format!("pr {url}"));
        assert!(
            link.same_target(&BoardLink::pull_request(&url.replace(":8443", ":08443")).unwrap())
        );
        let default = BoardLink::pull_request(&url.replace(":8443", ":443")).unwrap();
        assert_eq!(
            default,
            BoardLink::pull_request(&url.replace(":8443", "")).unwrap()
        );
        assert_ne!(default, link);
        assert_eq!(BoardLink::parse(&link.to_string()).unwrap(), link);
        for bad in [
            "42",
            "#42",
            "http://host/org/repo/pull/1",
            "https:///org/repo/pull/1",
            "https://user:pw@host/org/repo/pull/1",
            "https://ex%40host/org/repo/pull/1",
            "https://x:0/org/repo/pull/1",
            "https://host/project/pull/1",
            "https://x/o/../pull/1",
            "https://host/o/r/issues/1",
            "https://x/o/r/pull/0",
            "https://x/o/r/pull/01",
            "https://x/o/r/pull/1?token=example",
            "https://x/o/r/pull/1#discussion",
            "https://x/org/@all/pull/1",
            "https://x/org/repo/pull/1\n",
        ] {
            assert!(BoardLink::pull_request(bad).is_none(), "{bad:?}");
        }
    }
}
