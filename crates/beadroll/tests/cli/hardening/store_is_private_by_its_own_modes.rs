use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use beadroll_test_support::{Machine, Sandbox, descendants, executable, segments_in, shell_quoted};

use crate::fixtures::{append_bytes, last_own_segment, side_files};

fn machine(sandbox: &Sandbox, name: &str) -> Machine {
    let wrapper = sandbox.root().join("bead-umask-022");
    if !wrapper.exists() {
        let script = format!(
            "#!/bin/sh\numask 022 && exec {} \"$@\"\n",
            shell_quoted(sandbox.bead())
        );
        executable(&wrapper, script);
    }
    Machine::new(sandbox, name).with_bead(wrapper)
}

fn loose(root: &Path) -> Vec<String> {
    let mut paths = vec![root.to_path_buf()];
    paths.extend(descendants(root));
    let mut out = Vec::new();
    for path in paths {
        let mode = std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode();
        if mode & 0o7777 & 0o077 != 0 {
            let relative = path.strip_prefix(root).unwrap();
            out.push(format!("{mode:o} {}", relative.display()));
        }
    }
    out
}

#[test]
fn every_store_path_is_owner_only_under_umask_022() {
    let sandbox = crate::sandbox();
    let (a, b) = (machine(&sandbox, "umask-a"), machine(&sandbox, "umask-b"));
    let origin = sandbox.origin().to_str().expect("a UTF-8 path");
    a.bead(["init", "--prefix", "ex", "--remote", origin]);
    let key = a.create("one");
    a.bead(["claim", &key]);
    b.bead(["sync"]);
    b.bead(["create", "from b"]);
    b.bead(["sync"]);
    a.bead(["sync"]);
    let segment = last_own_segment(&a);
    append_bytes(&segment, br#"{"torn"#);
    a.bead(["create", "after torn"]);
    let folder = a.store().join("events").join(b.replica_id());
    let theirs = segments_in(&folder).pop().expect("a segment");
    let text = std::fs::read_to_string(&theirs).unwrap();
    std::fs::write(&theirs, text.replace("from b", "FROM B")).unwrap();
    a.bead(["sync"]);
    assert!(
        !side_files(&segment, ".torn-").is_empty(),
        "the scenario made no torn fragment"
    );
    assert!(
        !side_files(&theirs, ".fork-").is_empty(),
        "the scenario made no fork copy"
    );
    let loose = loose(a.home());
    assert!(
        loose.is_empty(),
        "{} store paths are not owner-only: {loose:#?}",
        loose.len()
    );
}

#[test]
fn machines_name_as_first_command_makes_a_private_home() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "first");
    let named = m.run(["machines", "--name", "deadbeef=laptop", "--json"]);
    assert_eq!(
        beadroll_test_support::code(&named),
        "NOT_INITIALIZED",
        "{}",
        named.stderr
    );
    assert!(
        !m.home().join("aliases.json").exists(),
        "a refused name was written"
    );
    if m.home().exists() {
        assert_eq!(loose(m.home()), Vec::<String>::new());
    }
    m.bead(["init", "--prefix", "ex"]);
    let own = m.id();
    let named = m.run(["machines", "--name", &format!("{own}=laptop"), "--json"]);
    assert_eq!(named.returncode(), 0, "{}", named.stderr);
    assert!(m.home().join("aliases.json").exists());
    assert_eq!(loose(m.home()), Vec::<String>::new());
}

#[test]
fn two_torn_fragments_in_one_second_are_both_kept() {
    let sandbox = crate::sandbox();
    let m = crate::rust_only(&sandbox, "torn").initialized("ex");
    m.bead(["create", "one"]);
    let segment = last_own_segment(&m);
    let cuts: [(&[u8], i128); 2] = [
        (br#"{"first"#, 1_791_394_588_250_000_000),
        (br#"{"second"#, 1_791_394_588_250_000_001),
    ];
    for (fragment, at) in cuts {
        append_bytes(&segment, fragment);
        let repaired = m
            .cmd(["sync", "--json"])
            .env("BEAD_FAILPOINTS", format!("clock@always=at({at})"))
            .run();
        assert_eq!(repaired.returncode(), 0, "{}", repaired.stderr);
    }
    let torn = format!("{}.torn-", segment.file_name().unwrap().to_str().unwrap());
    let mut fragments: Vec<(String, Vec<u8>)> = side_files(&segment, ".torn-")
        .into_iter()
        .map(|path| {
            (
                path.file_name().unwrap().to_str().unwrap().to_owned(),
                std::fs::read(path).unwrap(),
            )
        })
        .filter(|(name, _)| name.starts_with(&torn))
        .collect();
    fragments.sort();
    let (stamped, mut kept): (Vec<String>, Vec<Vec<u8>>) = fragments.into_iter().unzip();
    kept.sort();
    assert_eq!(
        kept,
        [br#"{"first"#.to_vec(), br#"{"second"#.to_vec()],
        "a torn fragment was overwritten by a later one"
    );
    let stamps: Vec<&str> = (stamped.iter()).map(|name| &name[torn.len()..]).collect();
    assert!(
        (stamps.iter()).all(|stamp| !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit())),
        "{stamped:?}"
    );
    assert_ne!(stamps[0], stamps[1], "two copies named alike");
}
