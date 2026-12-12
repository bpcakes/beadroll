use super::*;
use crate::fixtures::{assert_fallback_ran, refuse_kept_reader};

fn assert_tree_read(log: &Path, tree: &str) {
    let reads = assert_fallback_ran(log, tree);
    let expected = format!("cat-file tree {tree}");
    assert!(reads.lines().any(|line| line == expected), "{reads}");
}

fn assert_recovered(sandbox: &Sandbox, run: &Run, machine: &Machine) -> Machine {
    assert_rebuilt_and_synced(run, machine);
    let fresh = Machine::new(sandbox, "c").synced();
    assert_eq!(machine.export(), fresh.export());
    fresh
}

#[test]
fn a_mismatched_root_is_local_damage_with_or_without_its_manifest() {
    for how in [Harm::OtherTree { empty: true }, Harm::OnlyManifest] {
        for kept_reader in [true, false] {
            let sandbox = crate::sandbox();
            let log = sandbox.root().join("root-reads.log");
            let mut tree = String::new();
            let (run, a) = sync_harming_with(&sandbox, TREE, how, |origin, a| {
                tree = plumbing(origin, &["rev-parse", TREE], None);
                if !kept_reader {
                    a.extra
                        .insert("PATH".into(), refuse_kept_reader(&sandbox, "damaged", &log));
                }
            });
            if !kept_reader {
                assert_tree_read(&log, &tree);
            }
            assert_recovered(&sandbox, &run, &a);
        }
    }
}

#[test]
fn a_mismatched_subtree_is_rebuilt_before_a_fresh_machine_syncs() {
    for empty in [true, false] {
        let sandbox = crate::sandbox();
        let (run, a) = sync_harming(&sandbox, B_FOLDER, Harm::OtherTree { empty });
        let c = assert_recovered(&sandbox, &run, &a);
        a.bead(["sync"]);
        assert_eq!(a.export(), c.export());
    }
}

#[test]
fn a_mismatched_subtree_reached_only_by_git_is_local_damage() {
    let sandbox = crate::sandbox();
    let (run, a) = sync_harming_with(
        &sandbox,
        B_FOLDER,
        Harm::OtherTree { empty: true },
        |origin, _| {
            let tip = plumbing(origin, &["rev-parse", TIP], None);
            let tree = plumbing(origin, &["rev-parse", TREE], None);
            let commit = plumbing(origin, &["cat-file", "commit", &tip], None);
            let commit = commit.replacen(&tree, &tree.to_uppercase(), 1);
            let made = plumbing(
                origin,
                &["hash-object", "-t", "commit", "-w", "--stdin"],
                Some(&commit),
            );
            plumbing(origin, &["update-ref", TIP, &made, &tip], None);
        },
    );
    assert_recovered(&sandbox, &run, &a);
}

#[test]
fn a_mismatched_subtree_without_a_kept_reader_is_local_damage() {
    for empty in [true, false] {
        let sandbox = crate::sandbox();
        let log = sandbox.root().join("tree-reads.log");
        let mut tree = String::new();
        let (run, a) = sync_harming_with(
            &sandbox,
            B_FOLDER,
            Harm::OtherTree { empty },
            |origin, a| {
                let theirs = folders(&a.store().join("sync.git"), "refs/beads/remote");
                let folder = folders(origin, TIP)
                    .into_iter()
                    .find(|folder| !theirs.contains(folder))
                    .expect("b's folder, which a has not fetched");
                tree = plumbing(
                    origin,
                    &["rev-parse", &B_FOLDER.replace("{b}", &folder)],
                    None,
                );
                a.extra
                    .insert("PATH".into(), refuse_kept_reader(&sandbox, "damaged", &log));
            },
        );
        assert_tree_read(&log, &tree);
        assert_recovered(&sandbox, &run, &a);
    }
}
