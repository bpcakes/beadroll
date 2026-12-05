use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_test_support::{
    Json, Machine, Sandbox, git, json_member, parse_json, path_text, printed_id, skipped_as_root,
};

fn origin_refs(sandbox: &Sandbox) -> String {
    let origin = sandbox.origin().to_str().expect("a UTF-8 path");
    git(
        ["--git-dir", origin, "for-each-ref", "--format=%(refname)"],
        None,
    )
}

struct Fixture {
    sandbox: Sandbox,
    coord: PathBuf,
    a: Machine,
    b: Machine,
    key: String,
    other: String,
    meta: PathBuf,
}

fn read_json(path: &Path) -> Json {
    let read = std::fs::read_to_string(path).unwrap();
    parse_json(&read).unwrap_or_else(|error| panic!("{} ({error}): {read}", path.display()))
}

fn resolved(path: &Path) -> Json {
    Json::from(path_text(&path.canonicalize().unwrap()))
}

impl Fixture {
    fn new() -> Fixture {
        let sandbox = crate::sandbox();
        let coord = sandbox.bare("coord.git");
        let a = Machine::new(&sandbox, "a");
        a.bead(["init", "--prefix", "ex", "--remote", path_text(&coord)]);
        let key = printed_id(a.bead(["create", "contested"]));
        let other = printed_id(a.bead(["create", "uncontested"]));
        a.bead(["sync"]);
        let b = Machine::new(&sandbox, "b");
        b.bead(["sync", "--remote", path_text(&coord)]);
        let meta = b.store().join("meta.json");
        assert_eq!(json_member(&read_json(&meta), "remote"), &resolved(&coord));
        Fixture {
            sandbox,
            coord,
            a,
            b,
            key,
            other,
            meta,
        }
    }

    fn damage(&self) {
        let read = std::fs::read_to_string(&self.meta).unwrap();
        let damaged = format!("{},}}\n", read.trim_end().trim_end_matches('}'));
        std::fs::write(&self.meta, damaged).unwrap();
    }

    fn contest(&self) {
        self.a.bead(["claim", &self.key]);
        let claimed = self.b.run(["claim", &self.key, "--json"]);
        assert!(
            !origin_refs(&self.sandbox).contains("refs/beads/journal"),
            "the tracker was published to the code origin"
        );
        assert_ne!(
            claimed.returncode(),
            0,
            "b confirmed a claim that a holds, by settling it against origin: {}",
            claimed.stdout
        );
        let error = parse_json(&claimed.stderr)
            .unwrap_or_else(|error| panic!("{error}: {}", claimed.stderr));
        let message = json_member(json_member(&error, "error"), "message");
        let message = message.as_str().expect("a message");
        assert!(message.contains("meta.json"), "{message}");
    }
}

fn owner(issue: &Json) -> &Json {
    json_member(json_member(issue, "claim"), "owner")
}

#[test]
fn malformed_meta_does_not_move_coordination_to_origin() {
    let s = Fixture::new();
    s.damage();
    s.contest();
    let damaged = std::fs::read_to_string(&s.meta).unwrap();
    s.b.bead(["init"]);
    assert_eq!(
        std::fs::read_to_string(&s.meta).unwrap(),
        damaged,
        "init replaced a meta.json it could not read"
    );
    let claimed =
        s.b.run(["claim", &s.other, "--remote", path_text(&s.coord), "--json"]);
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    s.a.bead(["sync"]);
    assert_eq!(owner(&s.a.show(&s.other)), owner(&s.b.show(&s.other)));
    assert_eq!(
        json_member(&read_json(&s.meta), "remote"),
        &resolved(&s.coord)
    );
    assert!(!origin_refs(&s.sandbox).contains("refs/beads/journal"));
}

#[test]
fn unreadable_meta_does_not_move_coordination_to_origin() {
    if skipped_as_root("root reads a mode-0 file") {
        return;
    }
    let s = Fixture::new();
    std::fs::set_permissions(&s.meta, Permissions::from_mode(0o000)).unwrap();
    s.contest();
    if s.meta.exists() {
        std::fs::set_permissions(&s.meta, Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn owner_close_with_damaged_meta_stays_off_origin() {
    let s = Fixture::new();
    s.b.bead(["claim", &s.key]);
    s.damage();
    let closed = s.b.run(["close", &s.key]);
    assert!(
        !origin_refs(&s.sandbox).contains("refs/beads/journal"),
        "the owner's close published the tracker to the code origin"
    );
    assert_eq!(closed.returncode(), 0, "{}", closed.stderr);
    assert!(
        closed.stdout.contains("not yet published"),
        "{}",
        closed.stdout
    );
    assert_eq!(
        json_member(&s.b.show(&s.key), "status"),
        &Json::from("closed")
    );
    let info = s.b.run(["info", "--json"]);
    assert_eq!(info.returncode(), 0, "{}", info.stderr);
    let reported = parse_json(&info.stdout).unwrap();
    let remote = json_member(&reported, "remote").as_str().expect("a remote");
    assert!(remote.contains("meta.json"), "{remote}");
}
