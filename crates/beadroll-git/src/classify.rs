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

static BOARD_EXTRA_LOCAL_DAMAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"hash mismatch [0-9a-f]{40,64}|",
        r"trying to write ref .* with nonexistent object [0-9a-f]{40,64}|",
        r"bad object refs/beads/(?:remote\b|fetch/\S+)|",
        r"unable to resolve reference 'refs/beads/|reference broken|",
        r"packed-refs|not a git repository|--local can only be used inside a git repository",
    ))
    .ok()
});

static BOARD_FORMAT_MISMATCH: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)mismatched algorithms|mismatched object format|unknown object format|",
        r"unsupported object format|incompatible object format|",
        r"does not support this repository's (?:object format|hash algorithm)",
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

fn local_lines(said: &str) -> impl Iterator<Item = &str> {
    split_lines(said).filter(|line| !relayed(line))
}

pub fn local_damage(said: &str) -> bool {
    local_lines(said).any(|line| search(&LOCAL_DAMAGE, line))
}

pub fn board_local_damage(said: &str) -> bool {
    local_damage(said) || local_lines(said).any(|line| search(&BOARD_EXTRA_LOCAL_DAMAGE, line))
}

pub fn board_object_format_mismatch(said: &str) -> bool {
    local_lines(said).any(|line| search(&BOARD_FORMAT_MISMATCH, line))
}

pub fn remote_lacks_objects(said: &str) -> bool {
    split_lines(said).any(|line| relayed(line) && search(&REMOTE_LACKS, line))
}

pub fn lost_to_other_fetch(said: &str, namespace: &str) -> bool {
    let (listed, locked) = (
        format!("bad object {namespace}"),
        format!("cannot lock ref '{namespace}"),
    );
    local_lines(said).any(|line| line.contains(&listed) || line.contains(&locked))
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
    let status = split_lines(&stdout).find_map(|line| {
        let mut fields = line.split('\t');
        let flag = fields.next()?;
        (fields.next()? == refspec).then(|| (flag, fields.next().unwrap_or_default()))
    });
    let flag = status.map(|(flag, _)| flag);
    if ended == Ended::Exit(0) || matches!(flag, Some(" " | "+" | "*" | "=")) {
        return (PushOutcome::Ok, String::new());
    }
    let said = String::from_utf8_lossy(stderr);
    let summary = status.map(|(_, summary)| summary).unwrap_or_default();
    let mut parts = vec![summary];
    for line in split_lines(&said) {
        let trimmed = strip(line);
        if !trimmed.is_empty() && !line.starts_with("To ") && !line.starts_with("hint:") {
            parts.push(trimmed);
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
        for pattern in [
            &LOCAL_DAMAGE,
            &BOARD_EXTRA_LOCAL_DAMAGE,
            &BOARD_FORMAT_MISMATCH,
            &REMOTE_LACKS,
            &RACE,
            &VERDICT,
        ] {
            assert!(pattern.is_some());
        }
    }

    #[test]
    fn local_and_relayed_damage_are_classified_line_by_line() {
        let local = "remote: progress\r\nfatal: object file abc is empty";
        assert!(local_damage(local));
        assert!(!local_damage(&format!(
            "error: hash mismatch {}",
            "a".repeat(40)
        )));
        assert!(board_local_damage(&format!(
            "error: hash mismatch {}",
            "a".repeat(40)
        )));
        assert!(!board_local_damage(&format!(
            "remote: error: hash mismatch {}",
            "a".repeat(40)
        )));
        assert!(board_object_format_mismatch(
            "fatal: mismatched algorithms: client sha1; server sha256"
        ));
        assert!(board_object_format_mismatch(
            "fatal: mismatched object format: server sha256; client sha1"
        ));
        assert!(board_object_format_mismatch(
            "fatal: the receiving end does not support this repository's hash algorithm"
        ));
        assert!(board_object_format_mismatch(
            "error: Server does not support this repository's object format"
        ));
        assert!(!board_object_format_mismatch(
            "remote: fatal: mismatched algorithms: client sha1; server sha256"
        ));
        assert!(!board_object_format_mismatch("fatal: repository not found"));
        assert!(!local_damage("error: object file abc\n is empty"));
        assert!(!local_damage("remote: object file abc is empty"));
        assert!(!local_damage("fatal: upload-pack: bad object header"));
        assert!(!remote_lacks_objects("fatal: bad object abc\nremote: done"));
        assert!(remote_lacks_objects("done\u{85}remote: bad tree object"));
        assert!(remote_lacks_objects("fatal: upload-pack: not our ref"));
    }

    #[test]
    fn the_first_matching_push_status_supplies_only_its_summary() {
        let status = b" \tother\tok\n!\twanted\t[rejected]\textra\n \twanted\tok\n";
        assert_eq!(
            push_outcome(Ended::Exit(1), status, b"", "wanted"),
            (PushOutcome::Rejected, "[rejected]".into())
        );
        assert_eq!(
            push_outcome(Ended::Exit(1), b"!\twanted\n", b"error: failed", "wanted"),
            (PushOutcome::Uncertain, "error: failed".into())
        );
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
