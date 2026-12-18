mod fault_sweep;
mod rekey_foreign_fork;
mod rekey_recovery;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_git::ObjectFormat;
use beadroll_test_support::{Json, Machine, git, git_command, json_find, path_text};

pub(super) fn make_bare_remote(root: &Path, name: &str, format: ObjectFormat) -> PathBuf {
    let remote = root.join(name);
    std::fs::create_dir_all(&remote).unwrap();
    match format {
        ObjectFormat::Sha256 => {
            git(["init", "--bare", "--object-format=sha256"], Some(&remote));
        }
        ObjectFormat::Sha1 => {
            git(["init", "--bare"], Some(&remote));
        }
    }
    remote
}

pub(super) fn make_checkout(root: &Path, name: &str, format: ObjectFormat) -> PathBuf {
    let checkout = root.join(name);
    std::fs::create_dir_all(&checkout).unwrap();
    match format {
        ObjectFormat::Sha256 => {
            git(["init", "-q", "--object-format=sha256"], Some(&checkout));
        }
        ObjectFormat::Sha1 => {
            git(["init", "-q"], Some(&checkout));
        }
    }
    checkout
}

pub(super) fn remote_ref_oid(remote: &Path) -> String {
    git(["rev-parse", DEFAULT_BOARD_REF], Some(remote))
        .trim()
        .to_owned()
}

pub(super) fn run_remote_git(remote: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    let mut cmd = git_command();
    cmd.arg("--git-dir")
        .arg(remote)
        .env("GIT_AUTHOR_NAME", "bead")
        .env("GIT_AUTHOR_EMAIL", "bead@localhost")
        .env("GIT_COMMITTER_NAME", "bead")
        .env("GIT_COMMITTER_EMAIL", "bead@localhost")
        .args(args);
    let out = if let Some(bytes) = input {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        child.wait_with_output().unwrap()
    } else {
        cmd.output().unwrap()
    };
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

pub(super) fn rewrite_remote_replicas(remote: &Path, replicas: &[(&str, &[u8])]) {
    let old_tip = remote_ref_oid(remote);
    let manifest_out = git_command()
        .arg("--git-dir")
        .arg(remote)
        .args(["show", &format!("{old_tip}:manifest.json")])
        .output()
        .unwrap();
    assert!(manifest_out.status.success());
    let manifest_oid = run_remote_git(
        remote,
        &["hash-object", "-w", "--stdin"],
        Some(&manifest_out.stdout),
    );
    let mut entries: Vec<String> = replicas
        .iter()
        .map(|(rep, bytes)| {
            let blob = run_remote_git(remote, &["hash-object", "-w", "--stdin"], Some(bytes));
            let tree = run_remote_git(
                remote,
                &["mktree"],
                Some(format!("100644 blob {blob}\t000001.jsonl\n").as_bytes()),
            );
            format!("040000 tree {tree}\t{rep}\n")
        })
        .collect();
    entries.sort();
    let events_tree = run_remote_git(remote, &["mktree"], Some(entries.concat().as_bytes()));
    let root_tree = run_remote_git(
        remote,
        &["mktree"],
        Some(
            format!(
                "040000 tree {events_tree}\tevents\n100644 blob {manifest_oid}\tmanifest.json\n"
            )
            .as_bytes(),
        ),
    );
    let commit = run_remote_git(
        remote,
        &[
            "commit-tree",
            &root_tree,
            "-p",
            &old_tip,
            "-m",
            "test rewrite board replicas",
        ],
        None,
    );
    run_remote_git(remote, &["update-ref", DEFAULT_BOARD_REF, &commit], None);
}

pub(super) fn read_all_threads_canonical(machine: &Machine, cwd: &Path) -> Vec<(String, Json)> {
    let list = machine
        .cmd(["board", "read", "--all", "--local", "--limit", "0"])
        .cwd(cwd)
        .expect_json();
    assert_eq!(
        list["has_more"],
        Json::Bool(false),
        "expected full thread listing with --limit 0: {list:?}"
    );
    let mut rows = Vec::new();
    for thread in list["threads"].as_array().unwrap() {
        let uid = thread["uid"].as_str().unwrap().to_owned();
        let detail = machine
            .cmd(["board", "read", uid.as_str(), "--local"])
            .cwd(cwd)
            .expect_json();
        rows.push((uid, detail["thread"].clone()));
    }
    assert_eq!(
        rows.len() as i64,
        list["total"].as_i64().unwrap(),
        "thread count mismatch in {list:?}"
    );
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

fn init_board_on(
    machine: &Machine,
    cwd: &Path,
    remote: &Path,
    alias: &str,
    format: ObjectFormat,
) -> Json {
    let remote_str = path_text(remote);
    let mut args = vec![
        "board", "init", "--remote", remote_str, "--alias", alias, "--prefix", "brd", "--handle",
        "alice",
    ];
    if format == ObjectFormat::Sha256 {
        args.extend(["--object-format", "sha256"]);
    }
    machine.cmd(args).cwd(cwd).expect_json()
}

fn run_multi_machine_vertical_slice(remote_format: ObjectFormat, checkout_format: ObjectFormat) {
    let sandbox = crate::sandbox();
    let root = sandbox
        .root()
        .join(format!("slice-{remote_format}-{checkout_format}"));
    let remote = make_bare_remote(&root, "board-origin.git", remote_format);
    let remote_str = path_text(&remote);
    let cwd_a = make_checkout(&root, "checkout-a", checkout_format);
    let cwd_b = make_checkout(&root, "checkout-b", checkout_format);
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");

    let expected_fmt = remote_format.as_str();
    let init = init_board_on(&a, &cwd_a, &remote, "team", remote_format);
    assert_eq!(init["object_format"].as_str(), Some(expected_fmt));

    let joined = b
        .cmd([
            "board", "join", remote_str, "--alias", "team", "--handle", "bob",
        ])
        .cwd(&cwd_b)
        .expect_json();
    assert_eq!(joined["object_format"].as_str(), Some(expected_fmt));
    assert_ne!(init["replica"], joined["replica"]);

    // 1. Machine A posts an approval awaiting bob and carol.
    let opened = a
        .cmd([
            "board",
            "post",
            "alpha/decisions",
            "Ship release? @bob @carol",
            "--kind",
            "approval",
            "--ask",
            "bob",
            "--ask",
            "carol",
            "--as",
            "orch-alpha",
        ])
        .cwd(&cwd_a)
        .expect_json();
    assert_eq!(opened["publication"].as_str(), Some("confirmed"));
    let tid = opened["id"].as_str().unwrap().to_owned();

    // 2. Machine B sees it in pending & inbox, then replies as bob.
    let pending_bob = b
        .cmd(["board", "pending", "--as", "bob"])
        .cwd(&cwd_b)
        .expect_json();
    assert_eq!(pending_bob["count"].as_i64(), Some(1));
    let inbox_bob = b
        .cmd(["board", "inbox", "--as", "bob"])
        .cwd(&cwd_b)
        .expect_json();
    assert_eq!(inbox_bob["delivered"].as_i64(), Some(1));
    assert_eq!(
        inbox_bob["items"][0]["priority"].as_str(),
        Some("awaiting_you")
    );
    let bob_reply = b
        .cmd([
            "board",
            "reply",
            tid.as_str(),
            "Approved by Bob",
            "--as",
            "bob",
        ])
        .cwd(&cwd_b)
        .expect_json();
    assert_eq!(bob_reply["publication"].as_str(), Some("confirmed"));

    // 3. Machine A replies as carol -> triggers auto-return to orch-alpha on Machine B!
    let carol_reply = a
        .cmd([
            "board",
            "reply",
            tid.as_str(),
            "Approved by Carol",
            "--as",
            "carol",
        ])
        .cwd(&cwd_a)
        .expect_json();
    let carol_mid = carol_reply["id"].as_str().unwrap().to_owned();
    let pending_orch = b
        .cmd(["board", "pending", "--as", "orch-alpha"])
        .cwd(&cwd_b)
        .expect_json();
    assert_eq!(pending_orch["count"].as_i64(), Some(1), "{pending_orch:?}");

    // 4. Ask, escalate, retract/undo, concurrent offline writes, resolve, and sync converge.
    verify_vertical_slice_mutations_and_convergence(&a, &cwd_a, &b, &cwd_b, &tid, &carol_mid);
}

fn verify_vertical_slice_mutations_and_convergence(
    a: &Machine,
    cwd_a: &Path,
    b: &Machine,
    cwd_b: &Path,
    tid: &str,
    carol_mid: &str,
) {
    a.cmd(["board", "ask", tid, "dave", "--as", "alice"])
        .cwd(cwd_a)
        .expect_json();
    a.cmd(["board", "escalate", tid, "--as", "alice"])
        .cwd(cwd_a)
        .expect_json();
    let pending_dave = b
        .cmd(["board", "pending", "--kind", "blocker", "--as", "dave"])
        .cwd(cwd_b)
        .expect_json();
    assert_eq!(pending_dave["count"].as_i64(), Some(1));

    a.cmd(["board", "retract", carol_mid, "oops", "--as", "carol"])
        .cwd(cwd_a)
        .expect_json();
    let retracted_view = b.cmd(["board", "read", tid]).cwd(cwd_b).expect_json();
    let retracted_msg = json_find(&retracted_view["thread"]["messages"], "id", carol_mid);
    assert_eq!(retracted_msg["retracted"], Json::Bool(true));

    a.cmd(["board", "retract", carol_mid, "--undo", "--as", "carol"])
        .cwd(cwd_a)
        .expect_json();
    let restored_view = b.cmd(["board", "read", tid]).cwd(cwd_b).expect_json();
    let restored_msg = json_find(&restored_view["thread"]["messages"], "id", carol_mid);
    assert_eq!(restored_msg["retracted"], Json::Bool(false));

    // Concurrent offline writes on both machines followed by convergence syncs.
    let off_a = a
        .cmd([
            "board",
            "post",
            "ops/status",
            "Offline thread from A",
            "--offline",
            "--as",
            "alice",
        ])
        .cwd(cwd_a)
        .expect_json();
    assert_eq!(off_a["publication"].as_str(), Some("unconfirmed"));
    let off_b = b
        .cmd([
            "board",
            "reply",
            tid,
            "Offline reply from B",
            "--offline",
            "--as",
            "bob",
        ])
        .cwd(cwd_b)
        .expect_json();
    assert_eq!(off_b["publication"].as_str(), Some("unconfirmed"));

    for (machine, cwd) in [(a, cwd_a), (b, cwd_b), (a, cwd_a)] {
        let synced = machine.cmd(["board", "sync"]).cwd(cwd).expect_json();
        assert_eq!(synced["publication"].as_str(), Some("confirmed"));
    }

    let resolved = b
        .cmd(["board", "resolve", tid, "shipped", "--as", "bob"])
        .cwd(cwd_b)
        .expect_json();
    assert_eq!(resolved["status"].as_str(), Some("resolved"));
    let final_sync = a.cmd(["board", "sync"]).cwd(cwd_a).expect_json();
    assert_eq!(final_sync["publication"].as_str(), Some("confirmed"));

    let state_a = read_all_threads_canonical(a, cwd_a);
    let state_b = read_all_threads_canonical(b, cwd_b);
    assert_eq!(state_a.len(), 2);
    assert_eq!(state_a, state_b, "both machines must converge identically");
}

#[test]
fn multi_machine_board_vertical_slice_converges_on_sha1_remote_from_sha256_checkouts() {
    run_multi_machine_vertical_slice(ObjectFormat::Sha1, ObjectFormat::Sha256);
}

#[test]
fn multi_machine_board_vertical_slice_converges_on_sha256_remote_from_sha1_checkouts() {
    run_multi_machine_vertical_slice(ObjectFormat::Sha256, ObjectFormat::Sha1);
}
