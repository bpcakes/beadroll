use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use beadroll_git::{Env, normalize_remote};
use beadroll_store::{Endpoint, Workspace};

use crate::error::Error;

pub(super) fn one_repository(ws: &Workspace, env: &Env, remote: &Endpoint) -> Result<(), Error> {
    if remote.own_push_url {
        return Ok(());
    }
    let vars = env.vars();
    let mut fetch_rules = Vec::new();
    let mut push_rules = Vec::new();
    for (key, rule) in vars {
        let Some(at) = key
            .to_str()
            .and_then(|key| key.strip_prefix("GIT_CONFIG_KEY_"))
        else {
            continue;
        };
        let Some(prefix) = vars.get(OsStr::new(&format!("GIT_CONFIG_VALUE_{at}"))) else {
            continue;
        };
        let rule = rule.as_bytes();
        let Some(rest) = rule.strip_prefix(b"url.") else {
            continue;
        };
        if let Some(base) = rest.strip_suffix(b".pushinsteadof") {
            push_rules.push((base, prefix.as_bytes()));
        } else if let Some(base) = rest.strip_suffix(b".insteadof") {
            fetch_rules.push((base, prefix.as_bytes()));
        }
    }
    let url = remote.url.as_bytes();
    let Some(pushed) = rewrite(&push_rules, url) else {
        return Ok(());
    };
    let fetched = rewrite(&fetch_rules, url).unwrap_or_else(|| url.to_vec());
    let (fetched, pushed) = (OsString::from_vec(fetched), OsString::from_vec(pushed));
    let cwd = &ws.settings.cwd;
    let place = |url: &OsStr| place(url, cwd);
    if place(&fetched) == place(&pushed) {
        return Ok(());
    }
    let shown = beadroll_git::display_remote_text;
    let named = remote.name.as_deref().map_or_else(
        || shown(&remote.url),
        |name| name.to_string_lossy().into_owned(),
    );
    Err(Error::Store(beadroll_store::Error::Config(format!(
        "{named} fetches from {} and pushes to {} (a url.*.pushInsteadOf rule): bead reads back \
         what it publishes, so it needs one repository: set remote.{named}.pushurl, or drop the rule",
        shown(&fetched),
        shown(&pushed)
    ))))
}

fn place(url: &OsStr, cwd: &std::path::Path) -> Vec<u8> {
    let normalized = normalize_remote(url, cwd);
    if url.as_bytes().windows(3).any(|w| w == b"://") {
        let portless = without_port(url.as_bytes());
        return home_as_root(normalize_remote(OsStr::from_bytes(&portless), cwd).as_bytes());
    }
    if beadroll_git::is_local_path(url) {
        return normalized.into_vec();
    }
    match scp_as_ssh(beadroll_git::strip_text_bytes(url.as_bytes())) {
        Some(ssh) => place(OsStr::from_bytes(&ssh), cwd),
        None => normalized.into_vec(),
    }
}

fn home_as_root(place: &[u8]) -> Vec<u8> {
    if place.starts_with(b"/") {
        return place.to_vec();
    }
    let host_end = place.iter().position(|b| *b == b'/').unwrap_or(place.len());
    match place[host_end..].strip_prefix(b"/~/") {
        Some(path) => [&place[..host_end], b"/", path].concat(),
        None => place.to_vec(),
    }
}

fn scp_as_ssh(url: &[u8]) -> Option<Vec<u8>> {
    let user_end = (url.iter())
        .position(|b| matches!(b, b'@' | b':' | b'/' | b'['))
        .filter(|at| url[*at] == b'@')
        .map_or(0, |at| at + 1);
    let (user, rest) = url.split_at(user_end);
    let host_end = if rest.starts_with(b"[") {
        rest.iter().position(|b| *b == b']')? + 1
    } else {
        rest.iter().position(|b| matches!(b, b':' | b'/'))?
    };
    let (host, path) = rest.split_at(host_end);
    let path = path.strip_prefix(b":")?;
    if host.is_empty() {
        return None;
    }
    let slash: &[u8] = if path.starts_with(b"/") { b"" } else { b"/" };
    Some([b"ssh://", user, host, slash, path].concat())
}

fn without_port(url: &[u8]) -> Vec<u8> {
    let Some(start) = url.windows(3).position(|w| w == b"://").map(|at| at + 3) else {
        return url.to_vec();
    };
    let end = (url[start..].iter())
        .position(|b| *b == b'/')
        .map_or(url.len(), |at| start + at);
    let authority = &url[start..end];
    let host_start = authority
        .iter()
        .rposition(|b| *b == b'@')
        .map_or(0, |at| at + 1);
    let host = &authority[host_start..];
    let after_host = if host.starts_with(b"[") {
        host.iter()
            .position(|b| *b == b']')
            .map_or(host.len(), |at| at + 1)
    } else {
        host.iter().position(|b| *b == b':').unwrap_or(host.len())
    };
    let port = &host[after_host..];
    match port.strip_prefix(b":") {
        Some(digits) if digits.iter().all(u8::is_ascii_digit) => {
            let cut = start + host_start + after_host;
            [&url[..cut], &url[end..]].concat()
        }
        _ => url.to_vec(),
    }
}

fn rewrite(rules: &[(&[u8], &[u8])], url: &[u8]) -> Option<Vec<u8>> {
    let (base, prefix) = (rules.iter())
        .filter(|(_, prefix)| !prefix.is_empty() && url.starts_with(prefix))
        .max_by_key(|(_, prefix)| prefix.len())?;
    Some([base, &url[prefix.len()..]].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_does_not_make_another_place() {
        let cwd = std::path::Path::new("/");
        let place = |url: &str| place(OsStr::new(url), cwd);
        let https = place("https://forge.example/o/r.git");
        assert_eq!(place("ssh://git@forge.example:2222/o/r.git"), https);
        assert_eq!(place("git@forge.example:o/r.git"), https);
        assert_ne!(place("ssh://git@other.example:2222/o/r.git"), https);
        assert_ne!(place("https://forge.example/o/other.git"), https);
        assert_eq!(place("/srv/git/r.git"), place("/srv/git/r.git/"));
        assert_ne!(place("git@forge.example:2222/o/r.git"), https);
        assert_eq!(place("forge.example:r"), place("ssh://forge.example/~/r"));
        assert_eq!(place("forge.example:~/r"), place("ssh://forge.example/r"));
        assert_ne!(place("forge.example:~u/r"), place("ssh://forge.example/r"));
        let v6 = place("ssh://git@[fd00::1]/srv/r.git");
        assert_eq!(place("git@[fd00::1]:/srv/r.git"), v6);
        assert_eq!(place("ssh://git@[fd00::1]:22/srv/r.git"), v6);
        assert_ne!(place("git@[fd00::2]:/srv/r.git"), v6);
        assert_eq!(
            place("git@forge.example:2222/o/r.git"),
            place("https://forge.example/2222/o/r")
        );
        assert_eq!(
            place("git@forge.example:/srv/r.git"),
            place("ssh://git@forge.example/srv/r.git")
        );
    }
}
