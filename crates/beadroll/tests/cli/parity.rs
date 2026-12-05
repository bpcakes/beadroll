use std::ffi::OsStr;
use std::process::Command;

use crate::commands::fixtures::machine_settings;
use beadroll_core::json::{Format, write};
use beadroll_core::replay::replay;
use beadroll_store::{find_workspace, load_journal};
use beadroll_test_support::{Json, Machine, git, json_id, json_ids};

mod actors;
mod inputs;
mod paths;
mod pending;
mod receipts;
mod retries;

fn json(machine: &Machine, args: &[&str]) -> Json {
    machine.bead(args).unwrap_or(Json::Null)
}

fn everything(machine: &Machine) -> String {
    let listed = json(machine, &["list", "--all", "--limit", "0"]);
    let mut args = vec!["show".to_owned()];
    args.extend(json_ids(&listed["issues"]));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    write(&json(machine, &args), Format::SORTED_ASCII).expect("bead's JSON writes back")
}

fn integrity(machine: &Machine) -> usize {
    let ws = find_workspace(&machine_settings(machine)).expect("the machine's workspace");
    let st = replay(load_journal(&ws).expect("its journal")).expect("its replay");
    st.integrity().len()
}

#[test]
fn two_machines_converge() {
    let sandbox = crate::sandbox();
    let p = crate::rust_only(&sandbox, "p");
    let r = crate::rust_only(&sandbox, "r");
    json(&p, &["init", "--prefix", "ex"]);
    let x = json_id(&json(&p, &["create", "from p", "-p", "1", "-l", "a,b"]));
    json(&r, &["sync"]);
    let y = json_id(&json(&r, &["create", "from r", "--parent", &x]));
    let deps = format!("blocks:{y}");
    json(&r, &["create", "r two", "--parent", &x, "--deps", &deps]);
    json(&p, &["sync"]);
    let description = "née\u{2028}line";
    json(&p, &["create", "p two", "--parent", &y, "-d", description]);
    for machine in [&p, &r, &p, &r] {
        json(machine, &["sync"]);
    }
    let seen = everything(&p);
    assert_eq!(everything(&r), seen, "the machines did not converge");
    assert!(seen.contains("p two") && seen.contains("r two"), "{seen}");
    for machine in [&p, &r] {
        let info = json(machine, &["info"]);
        assert_eq!(info["integrity"], Json::Array(Vec::new()), "{info:?}");
        assert_eq!(info["pending_ownership"], Json::Array(Vec::new()));
    }
    assert_eq!((integrity(&p), integrity(&r)), (0, 0));
    assert_eq!(
        json(&r, &["ready"]),
        json(&p, &["ready"]),
        "the machines disagree on readiness"
    );
}

fn on_remote(remote: &std::path::Path, args: &[&str]) -> String {
    let git_dir: [&OsStr; 2] = ["--git-dir".as_ref(), remote.as_os_str()];
    git(git_dir.into_iter().chain(args.iter().map(OsStr::new)), None)
}

#[test]
fn the_published_tree_is_format_1s() {
    let sandbox = crate::sandbox();
    let r = Machine::new(&sandbox, "r");
    json(&r, &["init", "--prefix", "ex"]);
    let x = json_id(&json(&r, &["create", "one", "-l", "x,y"]));
    json(&r, &["create", "two", "--parent", &x]);
    json(&r, &["sync"]);
    let origin = sandbox.origin();
    let tip = "refs/beads/journal^{tree}";
    let tree = on_remote(origin, &["rev-parse", tip]);
    let tree = tree.trim();
    let listed = on_remote(origin, &["ls-tree", "-r", "--name-only", tree]);
    let store = r.store();
    let replica = std::fs::read_dir(store.join("events"))
        .expect("the store's journals")
        .map(|entry| entry.expect("a journal").file_name())
        .next()
        .expect("this machine's journal");
    let replica = replica.to_str().expect("a replica id");
    let segment = format!("events/{replica}/000001.jsonl");
    assert_eq!(listed, format!("{segment}\nmanifest.json\n"));
    let blob = |path: &str| on_remote(origin, &["cat-file", "blob", &format!("{tree}:{path}")]);
    let workspace = store.file_name().expect("a store").to_str().expect("an id");
    assert_eq!(
        blob("manifest.json"),
        format!("{{\"format\": 1, \"workspace\": \"{workspace}\"}}\n")
    );
    let local = std::fs::read_to_string(store.join(&segment)).expect("the segment");
    assert_eq!(blob(&segment), local, "the published segment is not a copy");
}

const BEADS: &str = r#"{"id":"ex-m","title":"Imported epic","description":"from br","status":"open","priority":1,"issue_type":"epic","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","created_by":"seed","labels":["kept"],"source_repo":".","future_field":{"kept":true}}
{"id":"ex-m.1","title":"Imported child","status":"closed","priority":2,"issue_type":"task","created_at":"2026-01-01T01:00:00Z","updated_at":"2026-01-02T00:00:00Z","closed_at":"2026-01-02T00:00:00Z","close_reason":"done","created_by":"seed","external_ref":"gh-7","dependencies":[{"issue_id":"ex-m.1","depends_on_id":"ex-m","type":"parent-child","created_at":"2026-01-01T01:00:00Z","created_by":"seed","metadata":"{}","thread_id":""},{"issue_id":"ex-m.1","depends_on_id":"ex-later","type":"blocks","created_at":"2026-01-01T01:00:00Z","created_by":"seed"}],"comments":[{"id":41,"issue_id":"ex-m.1","author":"someone","text":"imported comment","created_at":"2026-01-01T02:00:00Z"}]}
{"id":"ex-gone","title":"Removed","status":"tombstone","priority":3,"issue_type":"bug","created_at":"2026-01-01T03:00:00Z","updated_at":"2026-01-03T00:00:00Z","deleted_at":"2026-01-03T00:00:00Z","deleted_by":"seed","delete_reason":"duplicate","created_by":"seed"}
"#;

fn export(machine: &Machine) -> Vec<u8> {
    let out = Command::new(machine.executable())
        .arg("export")
        .current_dir(machine.checkout())
        .env_clear()
        .envs(machine.env(None, "codex"))
        .output()
        .expect("bead starts");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    out.stdout
}

#[test]
fn common_writes_export_the_same_on_both_machines() {
    let sandbox = crate::sandbox();
    let (p, r) = (Machine::new(&sandbox, "p"), Machine::new(&sandbox, "r"));
    let beads = sandbox.root().join("beads.jsonl");
    std::fs::write(&beads, BEADS).unwrap();
    let beads = beads.display().to_string();
    json(&p, &["init", "--prefix", "ex", "--import", &beads]);
    let x = json_id(&json(
        &p,
        &["create", "p task", "--parent", "ex-m", "-l", "a,b"],
    ));
    json(&p, &["comments", "add", &x, "from p"]);
    json(&r, &["sync"]);
    let y = json_id(&json(&r, &["create", "r task", "-p", "0", "--deps", &x]));
    let notes = "née\u{2028}line";
    json(
        &r,
        &[
            "update",
            &y,
            "--notes",
            notes,
            "--add-label",
            "r",
            "--estimate",
            "45",
        ],
    );
    let w = json_id(&json(&r, &["create", "r parent"]));
    json(&r, &["update", &x, "--set-labels", "c", "--parent", &w]);
    let comment = [
        "comments", "add", &y, "-m", "from r", "--author", "reviewer",
    ];
    json(&r, &comment);
    json(&r, &["dep", "add", "ex-m", &y]);
    json(&r, &["dep", "remove", "ex-m", &y]);
    json(&r, &["dep", "rm", "ex-m.1", "ex-later"]);
    json(&r, &["close", &x, "-r", "done in r"]);
    json(&r, &["reopen", &x]);
    let z = json_id(&json(&r, &["create", "doomed"]));
    json(&r, &["delete", &z, "-r", "not needed"]);
    let more = sandbox.root().join("more.jsonl");
    let later = r#"{"id":"ex-later","title":"Arrived later","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-04T00:00:00Z","updated_at":"2026-01-04T00:00:00Z","created_by":"seed"}"#;
    std::fs::write(&more, later).unwrap();
    json(&r, &["import", &more.display().to_string()]);
    for machine in [&r, &p, &r] {
        json(machine, &["sync"]);
    }
    let expected = export(&p);
    assert!(!expected.is_empty());
    assert_eq!(export(&r), expected, "the machines did not converge");
    let file = r.checkout().join("out.jsonl");
    json(&r, &["export", "-o", &file.display().to_string()]);
    assert_eq!(std::fs::read(&file).unwrap(), expected);
    assert_eq!(everything(&r), everything(&p));
}
