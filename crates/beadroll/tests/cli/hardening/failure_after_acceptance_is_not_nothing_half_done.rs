use crate::hardening::status_and_owner;
use beadroll_test_support::{Machine, Run, Sandbox, parse_json, printed_id};

const META: &str = "/meta.json";

fn set_up(sandbox: &Sandbox) -> (Machine, Machine) {
    let (a, obs) = (
        crate::rust_only(sandbox, "a"),
        crate::rust_only(sandbox, "obs"),
    );
    a.bead(["init", "--prefix", "gf"]);
    (a, obs)
}

fn full(a: &Machine, part: &str, argv: &[&str]) -> Run {
    let failpoints = format!("atomic-write:{part}@always=errno(ENOSPC)");
    a.cmd(argv).env("BEAD_FAILPOINTS", failpoints).run()
}

fn remote(obs: &Machine, key: &str) -> (String, Option<String>) {
    obs.bead(["sync"]);
    status_and_owner(obs, key)
}

fn meta(a: &Machine) -> Vec<u8> {
    std::fs::read(a.store().join("meta.json")).expect("a's meta.json")
}

fn answered(run: &Run) -> (i32, String) {
    (run.returncode(), run.stderr.trim().to_owned())
}

fn replica(m: &Machine) -> String {
    let text = std::fs::read_to_string(m.home().join("replica.json")).expect("replica.json");
    let identity = parse_json(&text).unwrap_or_else(|error| panic!("{error}: {text}"));
    identity["id"].as_str().expect("a replica id").to_owned()
}

#[test]
fn accepted_command_is_not_reported_as_io_when_meta_cannot_be_written() {
    let sandbox = crate::sandbox();
    let (a, obs) = set_up(&sandbox);
    let released = printed_id(a.bead(["create", "released"]));
    let closed = printed_id(a.bead(["create", "closed"]));
    a.bead(["sync"]);
    a.bead(["claim", &released]);
    let cases: [(&str, Vec<&str>, &str); 2] = [
        ("release", vec!["release", &released], "open"),
        (
            "update --claim --status closed",
            vec!["update", &closed, "--claim", "--status", "closed"],
            "closed",
        ),
    ];
    for (name, argv, expected) in cases {
        let argv = [argv.as_slice(), &["--json"]].concat();
        let before = meta(&a);
        let first = full(&a, META, &argv);
        let kept = meta(&a) == before;
        let key = argv[1];
        assert_eq!(
            remote(&obs, key),
            (expected.to_owned(), None),
            "{name}: precondition: the remote has the {name}"
        );
        let retry = (first.returncode() != 0).then(|| answered(&a.run(&argv)));
        assert_eq!(
            first.returncode(),
            0,
            "{name} took effect on the remote, yet bead answered {}; its retry then answered \
             {retry:?}",
            first.stderr.trim()
        );
        assert!(kept, "{name}: a write of meta.json went through");
    }
}

#[test]
fn recognised_retry_is_not_reported_as_io_when_meta_cannot_be_written() {
    let sandbox = crate::sandbox();
    let (a, _) = set_up(&sandbox);
    let key = printed_id(a.bead(["create", "x"]));
    a.bead(["sync"]);
    a.bead(["claim", &key]);
    let lost = a
        .cmd(["release", &key, "--json"])
        .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
        .run();
    assert_eq!(lost.returncode(), 99, "{}", lost.stderr);
    let before = meta(&a);
    let retry = full(&a, META, &["release", &key, "--json"]);
    let kept = meta(&a) == before;
    let again = (retry.returncode() != 0).then(|| answered(&a.run(["release", &key, "--json"])));
    assert_eq!(
        retry.returncode(),
        0,
        "the retry recognised the accepted release, yet answered {}; the next retry then \
         answered {again:?}",
        retry.stderr.trim()
    );
    assert!(kept, "a write of meta.json went through");
}

#[test]
fn owner_close_whose_publish_hits_a_full_volume_is_recorded_not_failed() {
    let sandbox = crate::sandbox();
    let (a, _) = set_up(&sandbox);
    let key = printed_id(a.bead(["create", "x"]));
    a.bead(["sync"]);
    a.bead(["claim", &key]);
    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);
    b.bead(["create", "growth on b"]);
    b.bead(["sync"]);
    let foreign = format!("/events/{}/", replica(&b));
    let closed = full(&a, &foreign, &["close", &key, "--reason", "done"]);
    assert_eq!(
        status_and_owner(&a, &key),
        ("closed".to_owned(), None),
        "precondition: the close is recorded here"
    );
    let shown = if closed.stderr.trim().is_empty() {
        closed.stdout.trim()
    } else {
        closed.stderr.trim()
    };
    assert_eq!(
        (
            closed.returncode(),
            closed.stdout.contains("not yet published")
        ),
        (0, true),
        "the close was recorded, yet bead answered: {shown}"
    );
    let pulled = a.store().join(&foreign[1..]);
    assert!(
        !pulled.exists() || std::fs::read_dir(&pulled).unwrap().next().is_none(),
        "a write of b's journal went through: {}",
        pulled.display()
    );
}
