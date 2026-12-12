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

#[test]
fn mismatched_root_bounded_rejects_oversized_root_tree_before_reading() {
    use beadroll_store::Endpoint;
    use beadroll_test_support::{Machine, Sandbox, built_bead};

    use crate::testing::machine_workspace;

    let sandbox = Sandbox::new(built_bead());
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "canonical"]);
    a.bead(["sync"]);

    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let events_tree = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:events")], None);
    let root_without_manifest = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("040000 tree {events_tree}\tevents\n").as_bytes()),
    );
    let no_manifest_tip = sandbox.origin_plumbing(
        &[
            "commit-tree",
            &root_without_manifest,
            "-p",
            &tip,
            "-m",
            "no manifest",
        ],
        None,
    );
    sandbox.origin_plumbing(
        &["update-ref", "refs/beads/journal", &no_manifest_tip, &tip],
        None,
    );

    let ws = machine_workspace(&sandbox, &a, "");
    let mut link = Link::new(&ws, &Endpoint::at(sandbox.origin()).unwrap()).unwrap();
    let fetch_err = link.fetch().unwrap_err();
    assert_eq!(fetch_err.code().as_str(), "MANIFEST_MISSING", "{fetch_err}");

    let tree_size: usize = sandbox
        .origin_plumbing(&["cat-file", "-s", &root_without_manifest], None)
        .parse()
        .unwrap();
    let no_manifest_tip = Oid::parse(&no_manifest_tip).unwrap();
    let too_large = link
        .mismatched_root_bounded(&no_manifest_tip, tree_size - 1)
        .unwrap_err();
    assert_eq!(too_large.code().as_str(), "GIT_ERROR", "{too_large}");
    assert!(
        too_large
            .to_string()
            .contains("exceeds the maximum tree listing size"),
        "{too_large}"
    );
    assert_eq!(
        link.mismatched_root_bounded(&no_manifest_tip, tree_size)
            .unwrap(),
        None
    );

    let sha = Oid::parse(&"a".repeat(40)).unwrap();
    assert!(matches!(
        ObjectHeader::for_object(&format!("{sha} tree 99999999999999999999999999"), &sha),
        Some(ObjectHeader { size: None, .. })
    ));
    assert!(ObjectHeader::for_object(&format!("{sha} missing"), &sha).is_none());
}
