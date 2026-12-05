use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use beadroll_test_support::{Json, Machine, Sandbox, git, parse_json};

struct Setup {
    a: Machine,
    b: Machine,
    key: String,
}

fn set_up(sandbox: &Sandbox) -> Setup {
    let a = Machine::new(sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "x"]).unwrap();
    let key = created["id"].as_str().unwrap().to_owned();
    a.bead(["sync"]);
    let b = Machine::new(sandbox, "b");
    b.bead(["sync"]);
    Setup { a, b, key }
}

fn damage(a: &Machine) -> PathBuf {
    let sync_git = a.store().join("sync.git");
    let head = git(
        [
            "--git-dir",
            sync_git.to_str().unwrap(),
            "rev-parse",
            "refs/beads/remote",
        ],
        None,
    );
    let head = head.trim();
    let loose = sync_git.join("objects").join(&head[..2]).join(&head[2..]);
    assert!(
        loose.exists(),
        "the head commit is a loose object in a fresh sync.git"
    );
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(&loose, b"").unwrap();
    sync_git
}

#[test]
fn sync_rebuilds_a_damaged_sync_repo_once_and_info_lists_the_copy() {
    let sandbox = crate::sandbox();
    let Setup { a, b, .. } = set_up(&sandbox);
    b.bead(["create", "from b"]);
    b.bead(["sync"]);
    let sync_git = damage(&a);
    let synced = a.run(["sync", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    let result = parse_json(&synced.stdout).unwrap();
    let rebuilt = result.get("sync_repo_rebuilt").and_then(Json::as_str);
    let aside = format!("{}.damaged-", sync_git.to_str().unwrap());
    assert!(
        rebuilt.unwrap_or_default().starts_with(&aside),
        "{result:?}"
    );
    assert_eq!(result["pulled"].as_i64(), Some(1));
    let listed = a.bead(["list"]).unwrap();
    let mut titles: Vec<&str> = listed["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap())
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, ["from b", "x"]);
    assert_eq!(
        a.bead(["info"]).unwrap()["integrity"],
        Json::Array(Vec::new())
    );
    let info = a.bead(["info"]).unwrap();
    let copies = info["damaged_sync_repos"].as_array().unwrap();
    assert_eq!(copies.len(), 1);
    assert!(
        a.store()
            .join(copies[0].as_str().unwrap())
            .join("HEAD")
            .exists(),
        "the damaged repository is kept for a look"
    );
    assert_eq!(a.run(["sync", "--json"]).returncode(), 0);
    let again = parse_json(&a.run(["sync", "--json"]).stdout).unwrap();
    assert!(again.get("sync_repo_rebuilt").is_none(), "{again:?}");
}

#[test]
fn a_claim_rebuilds_a_damaged_sync_repo_and_goes_through_it() {
    let sandbox = crate::sandbox();
    let Setup { a, b, key } = set_up(&sandbox);
    damage(&a);
    let claimed = a.run(["claim", &key, "--json"]);
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    b.bead(["sync"]);
    let shown = b.show(&key);
    let owner = shown["claim"]["owner"].as_str().unwrap_or_default();
    assert!(
        owner.contains("codex:"),
        "the claim went through the rebuilt sync.git: {shown:?}"
    );
    let info = a.bead(["info"]).unwrap();
    assert_eq!(
        info["damaged_sync_repos"].as_array().map(<[Json]>::len),
        Some(1)
    );
}
