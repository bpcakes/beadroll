use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_test_support::{Machine, Run, code, parse_json, printed_id};

fn under(m: &Machine, spec: &str, argv: &[&str]) -> Run {
    let argv = [argv, &["--json"]].concat();
    m.cmd(argv).env("BEAD_FAILPOINTS", spec).run()
}

fn io_message(run: &Run) -> String {
    assert_eq!(code(run), "IO", "{}", run.stderr);
    let document = parse_json(&run.stderr).expect("a structured error");
    let message = document["error"]["message"].as_str().expect("a message");
    message.to_owned()
}

fn names(message: &str, dir: &Path) -> bool {
    let resolved = std::fs::canonicalize(dir).unwrap_or_else(|error| panic!("{dir:?}: {error}"));
    [dir, resolved.as_path()].iter().any(|dir| {
        let named = format!(": {}", dir.display());
        message.ends_with(&named) || message.contains(&format!("{named})"))
    })
}

fn replica(m: &Machine) -> String {
    let text = std::fs::read_to_string(m.home().join("replica.json")).expect("replica.json");
    let identity = parse_json(&text).unwrap_or_else(|error| panic!("{error}: {text}"));
    identity["id"].as_str().expect("a replica id").to_owned()
}

fn ending(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{dir:?}: {error}"))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(suffix))
        .collect();
    found.sort();
    found
}

#[test]
fn each_format_one_install_fails_its_command_when_its_directory_cannot_be_flushed() {
    let sandbox = crate::sandbox();

    let identity = crate::rust_only(&sandbox, "identity");
    let run = under(&identity, "dir-flush:replica.json=errno(EIO)", &["init"]);
    assert!(names(&io_message(&run), identity.home()), "{}", run.stderr);
    assert!(identity.home().join("replica.json").is_file());

    let segment = crate::rust_only(&sandbox, "segment");
    let run = under(&segment, "dir-flush:000001.jsonl=errno(EIO)", &["init"]);
    let journal = segment.store().join("events").join(replica(&segment));
    assert!(names(&io_message(&run), &journal), "{}", run.stderr);
    assert_eq!(std::fs::read(journal.join("000001.jsonl")).unwrap(), b"");

    let tracked = crate::rust_only(&sandbox, "tracked");
    let argv = ["init", "--tracked", "--prefix", "ex"];
    let run = under(&tracked, "dir-flush:.beadroll.json=errno(EIO)", &argv);
    assert!(
        names(&io_message(&run), tracked.checkout()),
        "{}",
        run.stderr
    );
    assert!(tracked.checkout().join(".beadroll.json").is_file());

    let m = crate::rust_only(&sandbox, "m");
    m.bead(["init", "--prefix", "ex"]);
    let id = m.id();
    let naming = ["machines", "--name", &format!("{id}=renamed")];
    let run = under(&m, "dir-flush:aliases.json=errno(EIO)", &naming);
    assert!(names(&io_message(&run), m.home()), "{}", run.stderr);
    assert!(m.home().join("aliases.json").is_file());

    let key = printed_id(m.bead(["create", "claimed"]));
    let pending = m.store().join("pending");
    let run = under(&m, "dir-flush:.command=errno(EIO)", &["claim", &key]);
    assert!(names(&io_message(&run), &pending), "{}", run.stderr);
    assert_eq!(ending(&pending, ".command").len(), 1);
    assert_eq!(ending(&pending, ".json").len(), 1, "the attempt in place");
    let other = printed_id(m.bead(["create", "claimed once"]));
    let run = under(
        &m,
        "dir-flush:pending/@nth(2)=errno(EIO)",
        &["claim", &other],
    );
    assert_eq!(
        run.returncode(),
        0,
        "pending/ flushed twice: {}",
        run.stderr
    );

    let claims = m.store().join("events").join(&id).join("claims");
    let accepted = ending(&claims, ".json").len();
    let run = under(&m, "dir-flush:claims/=errno(EIO)", &["claim", &key]);
    let message = io_message(&run);
    assert!(message.contains("the remote accepted this"), "{message}");
    assert!(names(&message, &claims), "{message}");
    assert_eq!(
        ending(&claims, ".json").len(),
        accepted + 1,
        "the accepted attempt in place"
    );
    m.bead(["sync"]);
    assert_eq!(m.show(&key)["status"].as_str(), Some("in_progress"));
}

#[test]
fn caches_and_the_journal_memo_never_flush_their_directory() {
    let sandbox = crate::sandbox();
    let m = crate::rust_only(&sandbox, "m");
    let spec = "dir-flush:/projection@always=exit(97);dir-flush:/history@always=exit(97);\
                dir-flush:journal-memo@always=exit(97)";
    let run = under(&m, spec, &["init", "--prefix", "ex"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let created = under(&m, spec, &["create", "cached"]);
    assert_eq!(created.returncode(), 0, "{}", created.stderr);
    let key = printed_id(parse_json(&created.stdout).ok());
    for argv in [
        vec!["comments", "add", &key, "a comment"],
        vec!["claim", &key],
        vec!["sync"],
        vec!["list"],
        vec!["show", &key],
        vec!["log"],
    ] {
        let run = under(&m, spec, &argv);
        assert_eq!(run.returncode(), 0, "{argv:?}: {}", run.stderr);
    }
    let store = m.store();
    for cache in [
        "projection",
        "projection-texts",
        "history",
        "sync.git/journal-memo",
    ] {
        assert!(store.join(cache).is_file(), "{cache} was never written");
    }
}

#[test]
fn a_sync_flushes_each_directory_it_brought_files_into_once() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let claim_three = || {
        for n in 0..3 {
            let key = printed_id(a.bead(["create", &format!("claimed {n}")]));
            a.bead(["claim", &key]);
        }
    };
    claim_three();
    let id = a.id();
    let second = "dir-flush:claims/@nth(2)=errno(EIO)";
    let first = "dir-flush:claims/=errno(EIO)";

    let b = crate::rust_only(&sandbox, "b");
    let downloaded = under(&b, second, &["sync"]);
    assert_eq!(downloaded.returncode(), 0, "{}", downloaded.stderr);
    let claims = b.store().join("events").join(&id).join("claims");
    assert_eq!(ending(&claims, ".json").len(), 3);
    claim_three();
    let merged = under(&b, second, &["sync"]);
    assert_eq!(merged.returncode(), 0, "{}", merged.stderr);
    assert_eq!(ending(&claims, ".json").len(), 6);
    claim_three();
    let run = under(&b, first, &["sync"]);
    assert!(names(&io_message(&run), &claims), "{}", run.stderr);

    let c = crate::rust_only(&sandbox, "c");
    let run = under(&c, first, &["sync"]);
    let claims = c.store().join("events").join(&id).join("claims");
    assert!(names(&io_message(&run), &claims), "{}", run.stderr);
    assert_eq!(ending(&claims, ".json").len(), 9, "every file in place");
}

#[test]
fn a_pending_attempt_stays_until_the_copy_that_confirms_it_is_flushed() {
    let sandbox = crate::sandbox();
    let m = crate::rust_only(&sandbox, "m");
    m.bead(["init", "--prefix", "ex"]);
    let key = printed_id(m.bead(["create", "claimed"]));
    let lost = (m.cmd(["claim", &key, "--json"]))
        .env("BEAD_FAILPOINTS", "ownership.after-publish-ok=exit(99)")
        .run();
    assert_eq!(lost.returncode(), 99, "{}", lost.stderr);
    let pending = m.store().join("pending");
    assert_eq!(ending(&pending, ".json").len(), 1, "the attempt pending");
    let claims = m.store().join("events").join(m.id()).join("claims");
    let run = under(&m, "dir-flush:claims/=errno(EIO)", &["sync"]);
    assert!(names(&io_message(&run), &claims), "{}", run.stderr);
    assert_eq!(
        ending(&pending, ".json").len(),
        1,
        "kept until its copy is flushed"
    );
    m.bead(["sync"]);
    assert_eq!(ending(&pending, ".json"), Vec::<PathBuf>::new());
    assert_eq!(m.show(&key)["status"].as_str(), Some("in_progress"));
}

#[test]
fn an_export_flushes_the_directories_it_made_and_writes_where_it_cannot_read() {
    let sandbox = crate::sandbox();
    let m = crate::rust_only(&sandbox, "m");
    m.bead(["init", "--prefix", "ex"]);
    m.bead(["create", "exported"]);
    let root = sandbox.root().join("exports");
    std::fs::create_dir(&root).unwrap();
    let target = root.join("new").join("deeper").join("issues.jsonl");
    let argv = ["export", "-o", target.to_str().unwrap()];
    let run = under(&m, "dir-flush:new/deeper=errno(EIO)", &argv);
    assert!(
        names(&io_message(&run), &root.join("new")),
        "{}",
        run.stderr
    );
    let run = m.cmd([&argv[..], &["--json"]].concat()).run();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    assert!(target.is_file());

    let drop_box = sandbox.root().join("drop-box");
    std::fs::create_dir(&drop_box).unwrap();
    std::fs::set_permissions(&drop_box, Permissions::from_mode(0o300)).unwrap();
    let dropped = drop_box.join("issues.jsonl");
    let run = m.cmd(["export", "-o", dropped.to_str().unwrap()]).run();
    std::fs::set_permissions(&drop_box, Permissions::from_mode(0o700)).unwrap();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    assert!(dropped.is_file());
}
