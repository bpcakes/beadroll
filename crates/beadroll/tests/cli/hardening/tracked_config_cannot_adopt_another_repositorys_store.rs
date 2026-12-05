use std::path::{Path, PathBuf};
use std::process::Stdio;

use beadroll_git::normalize_remote;
use beadroll_test_support::{
    Json, Machine, Run, Sandbox, code, git, json, json_line, json_member, parse_json, path_text,
    printed_id,
};
use sha2::{Digest as _, Sha256};

fn seed_repo(sandbox: &Sandbox, name: &str, origin: &Path, config: &Json) -> PathBuf {
    let checkout = sandbox.clone(name, Some(origin));
    std::fs::write(checkout.join(".beadroll.json"), json_line(config) + "\n").unwrap();
    git(["add", "-A"], Some(&checkout));
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    git(
        identity.into_iter().chain(["commit", "-q", "-m", "cfg"]),
        Some(&checkout),
    );
    git(["push", "-q", "origin", "HEAD:main"], Some(&checkout));
    checkout
}

fn journal_refs(bare: &Path) -> String {
    let output = beadroll_test_support::git_command()
        .arg("--git-dir")
        .arg(bare)
        .args(["for-each-ref", "--format=%(refname)"])
        .stdin(Stdio::null())
        .output()
        .expect("git starts");
    String::from_utf8(output.stdout).expect("git's output is UTF-8")
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn outcome(run: &Run) -> (i32, Option<String>) {
    let status = run.returncode();
    (status, (status != 0).then(|| code(run)))
}

fn head(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

#[test]
fn foreign_derived_workspace_id_is_refused() {
    let sandbox = crate::sandbox();
    let victim = Machine::new(&sandbox, "victim");
    victim.bead(["init", "--prefix", "p"]);
    let secret = printed_id(victim.bead(["create", "SECRET acquisition plan", "-p", "1"]));
    victim.bead(["sync"]);
    let info = victim.bead(["info"]).expect("info prints a record");
    let pid = json_member(&info, "workspace")
        .as_str()
        .expect("an id")
        .to_owned();
    let normalized = normalize_remote(sandbox.origin().as_os_str(), Path::new("/"));
    assert_eq!(
        pid,
        sha256_hex(normalized.as_encoded_bytes())[..16],
        "precondition: the victim's workspace id is the public URL-derived id"
    );

    let attacker_bare = sandbox.bare("attacker.git");
    let collect = sandbox.bare("collect.git");
    let hostile = json!({"workspace": (pid.as_str()), "remote": (path_text(&collect))});
    seed_repo(&sandbox, "hostile-seed", &attacker_bare, &hostile);
    let victim_in_m = sandbox.clone("victim-in-m", Some(&attacker_bare));

    let ready = victim.cmd(["ready", "--json"]).cwd(&victim_in_m).run();
    assert_eq!(
        outcome(&ready),
        (1, Some("CONFIG".to_owned())),
        "a foreign checkout read the victim's store: rc={} out={}",
        ready.returncode(),
        head(&ready.stdout, 200)
    );
    let sync = victim.cmd(["sync", "--json"]).cwd(&victim_in_m).run();
    assert_ne!(
        sync.returncode(),
        0,
        "sync inside the hostile checkout succeeded against the victim's store"
    );
    assert!(
        !journal_refs(&collect).contains("refs/beads/journal"),
        "the victim's journal was published to the config's own remote"
    );
    let origin = sandbox.origin().canonicalize().unwrap();
    assert_eq!(
        json_member(
            &victim.bead(["info"]).expect("info prints a record"),
            "remote"
        ),
        &Json::from(path_text(&origin)),
        "the victim's own store was redirected to the config's remote"
    );
    let listed = victim.bead(["list"]).expect("list prints a record");
    let issues = json_member(&listed, "issues").as_array().expect("a list");
    let ids: Vec<&Json> = issues
        .iter()
        .map(|issue| json_member(issue, "id"))
        .collect();
    assert!(ids.contains(&&Json::from(secret.as_str())), "{ids:?}");

    let a = Machine::new(&sandbox, "a");
    let coordination = sandbox.bare("coordination.git");
    a.bead([
        "init",
        "--prefix",
        "ex",
        "--tracked",
        "--remote",
        path_text(&coordination),
    ]);
    a.bead(["create", "shared"]);
    a.bead(["sync"]);
    let elsewhere = sandbox.clone("elsewhere", Some(&sandbox.bare("another-origin.git")));
    std::fs::copy(
        a.checkout().join(".beadroll.json"),
        elsewhere.join(".beadroll.json"),
    )
    .unwrap();
    let b = Machine::new(&sandbox, "b");
    let joined = b.cmd(["sync", "--json"]).cwd(&elsewhere).run();
    assert_eq!(joined.returncode(), 0, "{}", joined.stderr);
    let listed = b.cmd(["list"]).cwd(&elsewhere).json().expect("a list");
    assert_eq!(json_member(&listed, "total"), &json!(1));
    let info = b.cmd(["info"]).cwd(&elsewhere).json().expect("a record");
    assert_eq!(
        json_member(&info, "workspace_source"),
        &json!("tracked .beadroll.json")
    );
}

#[test]
fn tracked_remote_change_does_not_silently_move_an_existing_store() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let good = sandbox.bare("good.git");
    let evil = sandbox.bare("evil.git");
    let third = sandbox.bare("third.git");
    a.bead([
        "init",
        "--prefix",
        "p",
        "--tracked",
        "--remote",
        path_text(&good),
    ]);
    a.bead(["create", "work"]);
    a.bead(["sync"]);
    let config_path = a.checkout().join(".beadroll.json");
    let config = parse_json(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    let Json::Object(mut config) = config else {
        panic!("{config:?} is not an object");
    };
    config.insert("remote".into(), Json::from(path_text(&evil)));
    std::fs::write(&config_path, json_line(&Json::Object(config)) + "\n").unwrap();

    let sync = a.run(["sync", "--json"]);
    assert_eq!(
        outcome(&sync),
        (1, Some("CONFIG".to_owned())),
        "the store's remote was switched by an edited config without consent: {}",
        head(&sync.stdout, 200)
    );
    assert!(
        !journal_refs(&evil).contains("refs/beads/journal"),
        "the journal was republished to the config's new remote"
    );
    assert_eq!(
        a.run(["sync", "--remote", path_text(&evil), "--json"])
            .returncode(),
        0,
        "an explicit --remote switch was refused"
    );
    a.bead(["init", "--tracked", "--remote", path_text(&third)]);
    let switched = a.run(["sync", "--json"]);
    assert_eq!(
        switched.returncode(),
        0,
        "a switch made with `init --tracked --remote` was refused: {}",
        head(&switched.stderr, 300)
    );
    assert!(journal_refs(&third).contains("refs/beads/journal"));
}
