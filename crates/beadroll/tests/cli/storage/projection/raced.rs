use std::os::unix::fs::MetadataExt as _;

use beadroll_test_support::{Gate, Machine, Run, Sandbox, beside};

use super::{answers, projection, texts, tracker};
use crate::storage::projection::ReadPath;

fn generation(machine: &Machine) -> Vec<u8> {
    std::fs::read(texts(machine)).unwrap()[16..32].to_vec()
}

#[derive(Debug, PartialEq, Eq)]
struct ProjectionFiles {
    projection: Vec<u8>,
    texts: Vec<u8>,
    projection_inode: u64,
    texts_inode: u64,
}

fn files(machine: &Machine) -> ProjectionFiles {
    let inode = |path| std::fs::metadata(path).unwrap().ino();
    ProjectionFiles {
        projection: std::fs::read(projection(machine)).unwrap(),
        texts: std::fs::read(texts(machine)).unwrap(),
        projection_inode: inode(projection(machine)),
        texts_inode: inode(texts(machine)),
    }
}

fn overtaken(
    sandbox: &Sandbox,
    machine: &Machine,
    key: &str,
    gate: &str,
) -> (Run, ProjectionFiles) {
    let _ = machine.run(["list", "--json"]);
    machine.bead(["comments", "add", key, "taken in by the list", "--offline"]);
    let read = generation(machine);
    let gate = Gate::new(sandbox, gate);
    let failpoints = format!("projection.before-save={}", gate.action());
    let (list, met) = beside(
        || {
            (machine.cmd(["list", "--json"]))
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                std::fs::remove_file(projection(machine)).unwrap();
                let replayed = machine.run(["list", "--json"]);
                assert_eq!(replayed.returncode(), 0, "{}", replayed.stderr);
                assert_ne!(generation(machine), read, "the text file was started again");
                files(machine)
            })
        },
    );
    let left = met.unwrap_or_else(|| panic!("the list wrote nothing back: {}", list.stderr));
    assert_eq!(list.returncode(), 0, "{}", list.stderr);
    (list, left)
}

fn assert_list_matches_replay(machine: &Machine, keys: &[String], list: &Run) {
    let replayed = answers(machine, keys, ReadPath::Replay);
    assert_eq!(list.stdout, replayed[0]);
    assert_eq!(answers(machine, keys, ReadPath::Projection), replayed);
}

#[test]
fn a_write_back_overtaken_by_a_text_file_started_again_writes_nothing_or_every_text_anew() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "raced-a");
    let keys = tracker(&a);
    let (list, left) = overtaken(&sandbox, &a, &keys[0], "raced-a");
    assert_eq!(files(&a), left, "the overtaken write-back wrote nothing");
    assert_list_matches_replay(&a, &keys, &list);
    let sandbox = crate::sandbox();
    let b = crate::rust_only(&sandbox, "raced-b").initialized("ex");
    let only = b.bead(["create", "only"]).expect("an issue");
    let only = vec![only["id"].as_str().expect("its key").to_owned()];
    let (list, left) = overtaken(&sandbox, &b, &only[0], "raced-b");
    let now = files(&b);
    assert_ne!(
        now.projection_inode, left.projection_inode,
        "projection file written again"
    );
    assert_ne!(
        now.texts_inode, left.texts_inode,
        "texts file written again"
    );
    assert_list_matches_replay(&b, &only, &list);
}

#[test]
fn a_write_back_whose_text_file_grew_under_it_writes_every_record_anew() {
    let sandbox = crate::sandbox();
    let c = crate::rust_only(&sandbox, "raced-c");
    let keys = tracker(&c);
    let _ = c.run(["list", "--json"]);
    c.bead([
        "comments",
        "add",
        &keys[0],
        "taken in by the list",
        "--offline",
    ]);
    let long = sandbox.root().join("long.txt");
    std::fs::write(&long, "x".repeat(1_200_000)).unwrap();
    let long = long.to_str().unwrap().to_owned();
    let gate = Gate::new(&sandbox, "raced-c");
    let failpoints = format!("projection.before-save={}", gate.action());
    let (list, grown) = beside(
        || {
            (c.cmd(["list", "--json"]))
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                c.bead(["update", &keys[2], "--description-file", &long, "--offline"]);
                let _ = c.run(["list", "--json"]);
                std::fs::metadata(texts(&c)).unwrap().len()
            })
        },
    );
    let grown = grown.unwrap_or_else(|| panic!("the list wrote nothing back: {}", list.stderr));
    assert_eq!(list.returncode(), 0, "{}", list.stderr);
    assert!(grown > 1 << 20, "the text file grew to {grown} bytes");
    let started = files(&c);
    assert!(started.texts.len() < 1 << 20, "a text file of its own");
    let shown = c.run(["show", &keys[2], "--json"]);
    assert_eq!(shown.returncode(), 0, "{}", shown.stderr);
    assert_eq!(
        files(&c).texts_inode,
        started.texts_inode,
        "the texts read where the write-back placed them"
    );
    let replayed = answers(&c, &keys, ReadPath::Replay);
    assert_eq!(answers(&c, &keys, ReadPath::Projection), replayed);
}
