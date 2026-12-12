use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use beadroll_test_support::{
    Gate, Json, Machine, ProcessGroup, Run, Sandbox, json_member, parse_json,
};

use crate::fixtures::{
    events, own_segments, pause_at, pending_attempts as pending, reject_claim, resume_json,
};

mod damaged;

type Make = fn(&Sandbox, &str) -> Machine;

fn set_up(sandbox: &Sandbox, make: Make) -> (Machine, String) {
    let a = make(sandbox, "storage-a").initialized("ex");
    let key = a.create("storage survivor");
    (a, key)
}

fn two(sandbox: &Sandbox, a: &Machine, make: Make) -> Machine {
    a.bead(["sync"]);
    make(sandbox, "storage-b").synced()
}

fn journal(machine: &Machine) -> BTreeMap<PathBuf, Vec<u8>> {
    own_segments(machine)
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(&path).expect("a segment");
            (path, bytes)
        })
        .collect()
}

fn identity_temporaries(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(home) else {
        return Vec::new();
    };
    let named = |path: &Path| {
        let name = path.file_name().expect("a name").to_string_lossy();
        name.starts_with(".replica.") && name.ends_with(".tmp")
    };
    let paths = entries.map(|entry| entry.expect("a directory entry").path());
    paths.filter(|path| named(path)).collect()
}

#[test]
fn refused_claiming_update_leaves_the_journal_untouched_under_a_reader() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox, crate::rust_only);
    let b = two(&sandbox, &a, crate::rust_only);
    let (publish, read) = (Gate::new(&sandbox, "publish"), Gate::new(&sandbox, "read"));
    let journal_before = journal(&a);
    let update = [
        "update",
        &key,
        "--claim",
        "--title",
        "refused title",
        "--add-label",
        "refused",
        "--json",
    ];
    let claiming = a.cmd(update).env("BEAD_ROTATE_BYTES", "1");
    let claimer = pause_at(claiming, &publish, "publish.before");
    let attempts = pending(&a);
    assert_eq!(attempts.len(), 1, "the attempt is one file");
    let ops: Vec<Json> = events(&attempts[0])
        .iter()
        .map(|event| json_member(event, "op").clone())
        .collect();
    assert_eq!(
        ops,
        ["claim", "set", "label_add"].map(Json::from),
        "claim, set and label_add form one attempt"
    );
    assert_eq!(journal(&a), journal_before);
    let reader = pause_at(
        a.cmd(["show", &key, "--json"]),
        &read,
        "journal.after-enumerate@always",
    );
    let accepted = reject_claim(claimer, &publish, &b, &key);
    assert_eq!(
        pending(&a),
        Vec::<PathBuf>::new(),
        "a refused attempt leaves nothing behind"
    );
    assert_eq!(journal(&a), journal_before);
    let shown = &resume_json(reader, &read)[0];
    assert_eq!(shown["title"].as_str(), Some("storage survivor"));
    let labels = shown.get("labels").and_then(Json::as_array);
    let labels = labels.unwrap_or_default();
    assert!(!labels.contains(&Json::from("refused")), "{labels:?}");
    let seen = shown.get("claim");
    assert!(
        seen.is_none() || seen == Some(&accepted),
        "the reader showed something other than nothing or the accepted claim: {seen:?}"
    );
    a.bead(["sync"]);
    assert_eq!(json_member(&a.show(&key), "claim"), &accepted);
    assert_eq!(a.show(&key)["title"].as_str(), Some("storage survivor"));
}

#[test]
fn reader_never_confirms_a_claim_whose_push_was_rejected() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox, crate::rust_only);
    let b = two(&sandbox, &a, crate::rust_only);
    let (publish, read) = (Gate::new(&sandbox, "claim"), Gate::new(&sandbox, "view"));
    let claiming = a.cmd(["claim", &key, "--json"]);
    let claimer = pause_at(claiming, &publish, "publish.before");
    let attempt = pending(&a).into_iter().next();
    let attempt = attempt.expect("the claim's pending attempt");
    let failed_id = json_member(&events(&attempt)[0], "id").clone();
    let reader = pause_at(
        a.cmd(["show", &key, "--json"]),
        &read,
        "view.before-load-pending@always",
    );
    let accepted = reject_claim(claimer, &publish, &b, &key);
    assert_eq!(pending(&a), Vec::<PathBuf>::new());
    assert_ne!(json_member(&accepted, "id"), &failed_id);
    let shown = &resume_json(reader, &read)[0];
    let shown_id = shown.get("claim").and_then(|claim| claim.get("id"));
    assert_ne!(
        shown_id,
        Some(&failed_id),
        "reader promoted an online-rejected claim to a confirmed owner: {shown:?}"
    );
}

#[test]
fn machine_identity_first_use_is_atomic_across_workspaces() {
    let sandbox = crate::sandbox();
    let _ = set_up(&sandbox, crate::rust_only);
    let fresh = crate::rust_only(&sandbox, "identity-fresh");
    let gate = Gate::new(&sandbox, "identity");
    let init = |workspace: &str| {
        let init = fresh.cmd(["init", "--offline", "--json"]);
        init.env("BEAD_WORKSPACE", workspace)
    };
    let mut first = pause_at(init("identity-one"), &gate, "identity.before-link@always");
    let mut second = init("identity-two").spawn(ProcessGroup::Own);
    let second_done = second.within(Duration::from_secs(2));
    gate.open();
    let second_out = second_done.unwrap_or_else(|| second.communicate(Duration::from_secs(10)));
    let first_out = first.communicate(Duration::from_secs(10));
    assert_eq!(first_out.returncode(), 0, "{}", first_out.stderr);
    assert_eq!(
        second_out.returncode(),
        0,
        "another workspace observed the half-written global machine id:\n{}",
        second_out.stderr
    );
    let info = |workspace: &str| {
        let info = fresh.cmd(["info", "--json"]);
        info.env("BEAD_WORKSPACE", workspace).run()
    };
    let (one, two) = (info("identity-one"), info("identity-two"));
    assert_eq!(
        (one.returncode(), two.returncode()),
        (0, 0),
        "{}{}",
        one.stderr,
        two.stderr
    );
    let machine = |run: &Run| {
        let info = parse_json(&run.stdout).expect("info prints JSON");
        json_member(&info, "machine").clone()
    };
    assert_eq!(
        machine(&one),
        machine(&two),
        "the two workspaces ended up with different machine identities"
    );
}

#[test]
fn machine_identity_can_recover_from_first_use_crash() {
    let sandbox = crate::sandbox();
    let _ = set_up(&sandbox, crate::rust_only);
    let fresh = crate::rust_only(&sandbox, "identity-killed");
    let gate = Gate::new(&sandbox, "identity-killed");
    let init = || {
        let init = fresh.cmd(["init", "--offline", "--json"]);
        init.env("BEAD_WORKSPACE", "identity-crash")
    };
    let mut process = pause_at(init(), &gate, "identity.before-link@always");
    process.kill().expect("its process group");
    let killed = process.communicate(Duration::from_secs(10));
    assert_eq!(killed.returncode(), -9, "{}", killed.stderr);
    assert!(
        !fresh.home().join("replica.json").exists(),
        "a half-made identity became visible"
    );
    assert!(
        !identity_temporaries(fresh.home()).is_empty(),
        "the interrupted write should have been in progress"
    );
    let retry = init().run();
    assert_eq!(
        retry.returncode(),
        0,
        "first-use crash left a permanent unreadable machine identity:\n{}",
        retry.stderr
    );
}
