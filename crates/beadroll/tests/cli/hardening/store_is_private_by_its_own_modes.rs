use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_test_support::{
    Json, Machine, Sandbox, descendants, executable, parse_json, shell_quoted,
};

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

fn replica(machine: &Machine) -> String {
    let text = std::fs::read_to_string(machine.home().join("replica.json")).unwrap();
    let identity = parse_json(&text).unwrap_or_else(|error| panic!("{error}: {text}"));
    let id = identity.get("id").and_then(Json::as_str);
    id.unwrap_or_else(|| panic!("no id in {text}")).to_owned()
}

fn names(dir: &Path) -> Vec<(PathBuf, String)> {
    let entries = std::fs::read_dir(dir).expect("a directory");
    entries
        .map(|entry| {
            let path = entry.expect("a directory entry").path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            (path, name)
        })
        .collect()
}

fn last_segment(dir: &Path) -> PathBuf {
    let mut segments: Vec<PathBuf> = names(dir)
        .into_iter()
        .filter(|(_, name)| name.ends_with(".jsonl"))
        .map(|(path, _)| path)
        .collect();
    segments.sort();
    segments.pop().expect("a segment")
}

fn beside_segments(store: &Path, mark: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for (journal, _) in names(&store.join("events")) {
        if journal.is_dir() {
            let marked = names(&journal)
                .into_iter()
                .filter(|(_, n)| n.contains(mark));
            found.extend(marked.map(|(path, _)| path));
        }
    }
    found
}

#[test]
fn every_store_path_is_owner_only_under_umask_022() {
    let sandbox = crate::sandbox();
    let (a, b) = (machine(&sandbox, "g47-a"), machine(&sandbox, "g47-b"));
    let origin = sandbox.origin().to_str().expect("a UTF-8 path");
    a.bead(["init", "--prefix", "ex", "--remote", origin]);
    let created = a.bead(["create", "one"]).expect("create prints the issue");
    let key = created["id"].as_str().expect("the issue's id").to_owned();
    a.bead(["claim", &key]);
    b.bead(["sync"]);
    b.bead(["create", "from b"]);
    b.bead(["sync"]);
    a.bead(["sync"]);
    let (own, foreign) = (replica(&a), replica(&b));
    let events = a.store().join("events");
    let segment = last_segment(&events.join(&own));
    let mut file = OpenOptions::new().append(true).open(&segment).unwrap();
    file.write_all(br#"{"torn"#).unwrap();
    drop(file);
    a.bead(["create", "after torn"]);
    let theirs = last_segment(&events.join(&foreign));
    let text = std::fs::read_to_string(&theirs).unwrap();
    std::fs::write(&theirs, text.replace("from b", "FROM B")).unwrap();
    a.bead(["sync"]);
    let store = a.store();
    assert!(
        !beside_segments(&store, ".torn-").is_empty(),
        "the scenario made no torn fragment"
    );
    assert!(
        !beside_segments(&store, ".fork-").is_empty(),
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
    let m = machine(&sandbox, "g47-first");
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
    let m = crate::rust_only(&sandbox, "g47-torn");
    m.bead(["init", "--prefix", "ex"]);
    m.bead(["create", "one"]);
    let folder = m.store().join("events").join(replica(&m));
    let segment = last_segment(&folder);
    let cuts: [(&[u8], i128); 2] = [
        (br#"{"first"#, 1_791_394_588_250_000_000),
        (br#"{"second"#, 1_791_394_588_250_000_001),
    ];
    for (fragment, at) in cuts {
        let mut file = OpenOptions::new().append(true).open(&segment).unwrap();
        file.write_all(fragment).unwrap();
        drop(file);
        let repaired = m
            .cmd(["sync", "--json"])
            .env("BEAD_FAILPOINTS", format!("clock@always=at({at})"))
            .run();
        assert_eq!(repaired.returncode(), 0, "{}", repaired.stderr);
    }
    let torn = format!("{}.torn-", segment.file_name().unwrap().to_str().unwrap());
    let mut fragments: Vec<(String, Vec<u8>)> = names(&folder)
        .into_iter()
        .filter(|(_, name)| name.starts_with(&torn))
        .map(|(path, name)| (name, std::fs::read(path).unwrap()))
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
