use beadroll_git::Ended;

use super::*;

fn ended(ended: Ended, stdout: &str, stderr: &str) -> Output {
    Output {
        ended,
        stdout: stdout.into(),
        stderr: stderr.into(),
    }
}

#[test]
fn a_blob_is_unreadable_only_when_git_failed_reading_it_and_types_it_a_blob() {
    let stream = ended(
        Ended::Exit(128),
        "",
        "fatal: unable to stream 02f5 to stdout",
    );
    let killed = ended(Ended::Signal(9), "", "");
    let blob = ended(Ended::Exit(0), "blob\n", "");
    assert!(blob_unreadable(&stream, &blob));
    assert!(!blob_unreadable(&killed, &blob));
    assert!(!blob_unreadable(
        &stream,
        &ended(Ended::Exit(0), "commit\n", "")
    ));
    assert!(!blob_unreadable(
        &stream,
        &ended(Ended::Exit(0), "tree\n", "")
    ));
    assert!(!blob_unreadable(
        &stream,
        &ended(Ended::Exit(128), "", "fatal: bad header")
    ));
    assert!(!blob_unreadable(&stream, &killed));
}

#[test]
fn a_tip_is_missing_when_git_says_so_by_its_own_exit() {
    assert!(tip_missing(&ended(Ended::Exit(1), "", "")));
    assert!(!tip_missing(&ended(Ended::Exit(0), "", "")));
    assert!(!tip_missing(&ended(Ended::Signal(9), "", "")));
}

#[test]
fn a_failed_walk_is_damage_unless_a_signal_ended_it() {
    let short = ended(Ended::Exit(128), "", "fatal: too-short tree object\n");
    assert_eq!(
        walk_failed(&short).as_deref(),
        Some("fatal: too-short tree object")
    );
    let silent = walk_failed(&ended(Ended::Exit(1), "", ""));
    assert_eq!(silent.as_deref(), Some("git rev-list ended with 1"));
    assert_eq!(walk_failed(&ended(Ended::Signal(9), "", "")), None);
}
