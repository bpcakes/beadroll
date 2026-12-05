use std::sync::LazyLock;

use regex_lite::Regex;

use crate::runner::Ended;
use crate::text::{split_lines, strip};

static LOCAL_DAMAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"object file .* is empty|corrupt or missing|cannot read existing object info|",
        r"invalid index-pack output|unable to mmap|object .* is corrupt|bad object header|",
        r"unable to read [0-9a-f]{40,64}|missing object [0-9a-f]{40,64} for refs/|",
        r"packfile .* (?:cannot be accessed|is corrupt)|bad packed object|corrupted pack|",
        r"index file .* is corrupt",
    ))
    .ok()
});

static REMOTE_LACKS: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"not our ref|bad (?:tree |blob |commit )?object|unable to read [0-9a-f]{40}|",
        r"does not point to a valid object",
    ))
    .ok()
});

static RACE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"cannot lock ref|failed to update ref|failed to lock|",
        r"incorrect old value|non-fast-forward|fetch first|stale info",
    ))
    .ok()
});

static VERDICT: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"declined|prohibited|not allowed|denied|deny|checked out|funny|protected").ok()
});

fn search(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    pattern.as_ref().is_some_and(|re| re.is_match(text))
}

fn relayed(line: &str) -> bool {
    line.starts_with("remote:") || line.contains("upload-pack:")
}

pub fn local_damage(said: &str) -> bool {
    let local: Vec<&str> = split_lines(said)
        .into_iter()
        .filter(|line| !relayed(line))
        .collect();
    search(&LOCAL_DAMAGE, &local.join("\n"))
}

pub fn remote_lacks_objects(said: &str) -> bool {
    let relayed: Vec<&str> = split_lines(said)
        .into_iter()
        .filter(|line| relayed(line))
        .collect();
    search(&REMOTE_LACKS, &relayed.join("\n"))
}

pub fn lost_to_other_fetch(said: &str, namespace: &str) -> bool {
    let (listed, locked) = (
        format!("bad object {namespace}"),
        format!("cannot lock ref '{namespace}"),
    );
    split_lines(said)
        .into_iter()
        .filter(|line| !relayed(line))
        .any(|line| line.contains(&listed) || line.contains(&locked))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    Ok,
    Rejected,
    Refused,
    Uncertain,
}

pub fn push_outcome(
    ended: Ended,
    stdout: &[u8],
    stderr: &[u8],
    refspec: &str,
) -> (PushOutcome, String) {
    let stdout = String::from_utf8_lossy(stdout);
    let status: Option<Vec<&str>> = split_lines(&stdout)
        .into_iter()
        .map(|line| line.split('\t').collect::<Vec<&str>>())
        .find(|fields| fields.get(1) == Some(&refspec));
    let flag = status.as_ref().and_then(|s| s.first()).copied();
    if ended == Ended::Exit(0) || matches!(flag, Some(" " | "+" | "*" | "=")) {
        return (PushOutcome::Ok, String::new());
    }
    let said = String::from_utf8_lossy(stderr);
    let summary = status
        .as_ref()
        .and_then(|s| s.get(2))
        .copied()
        .unwrap_or_default();
    let mut parts = vec![summary.to_owned()];
    for line in split_lines(&said) {
        let trimmed = strip(line);
        if !trimmed.is_empty() && !line.starts_with("To ") && !line.starts_with("hint:") {
            parts.push(trimmed.to_owned());
        }
    }
    let joined = parts.join(" ");
    let mut error = strip(&joined).to_owned();
    if error.is_empty() {
        error = format!("git push exited {ended}");
    }
    let outcome = if flag == Some("!") {
        if summary.starts_with("[rejected]") || search(&RACE, summary) {
            PushOutcome::Rejected
        } else if summary.starts_with("[remote rejected]") {
            if search(&VERDICT, summary) {
                PushOutcome::Refused
            } else {
                PushOutcome::Rejected
            }
        } else {
            PushOutcome::Uncertain
        }
    } else {
        PushOutcome::Uncertain
    };
    (outcome, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_patterns_compile() {
        for pattern in [&LOCAL_DAMAGE, &REMOTE_LACKS, &RACE, &VERDICT] {
            assert!(pattern.is_some());
        }
    }

    #[test]
    fn a_fetch_lost_to_another_is_told_by_its_own_fetch_refs() {
        let fetch = "refs/beads/fetch/";
        let listed = "fatal: bad object refs/beads/fetch/4242-0a1b2c3d\n\
                      error: /srv/r.git did not send all necessary objects\n";
        assert!(lost_to_other_fetch(listed, fetch));
        let made = "error: cannot lock ref 'refs/beads/fetch/4243-0a1b2c3d': unable to create \
                    directory for /s/sync.git/refs/beads/fetch/4243-0a1b2c3d\n \
                    ! [new ref] refs/beads/journal -> refs/beads/fetch/4243-0a1b2c3d (unable to \
                    update local ref)\n";
        assert!(lost_to_other_fetch(made, fetch));
        let relayed = "remote: fatal: bad object refs/beads/fetch/1-00\n";
        assert!(!lost_to_other_fetch(relayed, fetch));
        let elsewhere = "fatal: bad object refs/beads/remote\n";
        assert!(!lost_to_other_fetch(elsewhere, fetch));
        let unreachable = "fatal: '/srv/gone.git' does not appear to be a git repository\n";
        assert!(!lost_to_other_fetch(unreachable, fetch));
    }

    #[test]
    fn a_status_line_decides_a_push() {
        let refspec = "abc:refs/beads/journal";
        let ok = push_outcome(
            Ended::Exit(1),
            b"To x\n \tabc:refs/beads/journal\t[new]\nDone\n",
            b"",
            refspec,
        );
        assert_eq!(ok.0, PushOutcome::Ok);
        let raced = push_outcome(
            Ended::Exit(1),
            b"!\tabc:refs/beads/journal\t[rejected] (fetch first)\n",
            b"To /x\nhint: pull\nerror: failed to push\n",
            refspec,
        );
        assert_eq!(
            raced,
            (
                PushOutcome::Rejected,
                "[rejected] (fetch first) error: failed to push".into()
            )
        );
        let refused = push_outcome(
            Ended::Exit(1),
            b"!\tabc:refs/beads/journal\t[remote rejected] (pre-receive hook declined)\n",
            b"",
            refspec,
        );
        assert_eq!(refused.0, PushOutcome::Refused);
        let unpacker = push_outcome(
            Ended::Exit(1),
            b"!\tabc:refs/beads/journal\t[remote rejected] (unpacker error)\n",
            b"",
            refspec,
        );
        assert_eq!(unpacker.0, PushOutcome::Rejected);
        assert_eq!(
            push_outcome(Ended::Exit(128), b"", b"", refspec),
            (PushOutcome::Uncertain, "git push exited 128".into())
        );
    }
}
