use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Stdio;
use std::time::Duration;

use beadroll_store::layout;
use beadroll_test_support::{Machine, Sandbox, git_on_path, parse_json, wait_until};
use rustix::process::{Pid, Signal, kill_process};

use super::super::board_fixture::pinned_board;
use super::init_board_env;

fn assert_publication_warning(
    run: &beadroll_test_support::Run,
    expected_publication: &str,
    expected_sync_cmd: &str,
) {
    run.assert_ok();
    let doc = parse_json(&run.stdout).unwrap();
    assert_eq!(
        doc["publication"].as_str(),
        Some(expected_publication),
        "{doc:?}"
    );
    let warn_doc = parse_json(&run.stderr).unwrap();
    let warn_msg = warn_doc["warning"]["message"].as_str().unwrap();
    assert!(
        warn_msg.contains(expected_sync_cmd),
        "warning must name {expected_sync_cmd}: {warn_doc:?}"
    );
    assert!(!warn_msg.contains("run `bead board sync`"), "{warn_msg}");
    if expected_publication == "unknown" {
        assert!(
            warn_msg.contains(&format!(
                "run `{expected_sync_cmd}` again once the cause is fixed"
            )),
            "{warn_msg}"
        );
    }
}

#[test]
fn board_mutations_exit_zero_with_explicit_publication_and_json_stderr_warnings() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let root = sandbox.root().join("board-durable-exit0");
    let (work, home, _remote) = init_board_env(&sandbox, &root, "pub-board", "ops");

    // 1. Confirmed online write: exit 0, publication="confirmed", empty stderr.
    let confirmed = sandbox
        .cmd([
            "board",
            "post",
            "general",
            "online ok",
            "--as",
            "alice",
            "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run();
    confirmed.assert_ok();
    assert!(
        confirmed.stderr.trim().is_empty(),
        "stderr={}",
        confirmed.stderr
    );
    let doc = parse_json(&confirmed.stdout).unwrap();
    assert_eq!(doc["publication"].as_str(), Some("confirmed"));

    // 2. `--offline` write: exit 0, publication="unconfirmed", valid JSON stderr warning.
    let offline = sandbox
        .cmd([
            "board",
            "post",
            "general",
            "offline post",
            "--offline",
            "--as",
            "alice",
            "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run();
    assert_publication_warning(&offline, "unconfirmed", "bead board sync --board ops");

    // 3. Online write falling back on unreachable pre-write pull: exit 0, publication="unconfirmed".
    let unreachable = pinned_board(
        &machine,
        &work,
        &home,
        [
            "board",
            "post",
            "general",
            "pull failed",
            "--as",
            "alice",
            "--json",
        ],
    )
    .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
    .run();
    assert_publication_warning(&unreachable, "unconfirmed", "bead board sync --board ops");

    // 4. Online write with lost push reply (`push.reply=fail-reply`): exit 0, publication="unknown",
    //    uncertain-push.json retained, valid JSON stderr warning.
    let unknown = pinned_board(
        &machine,
        &work,
        &home,
        [
            "board",
            "post",
            "general",
            "lost reply",
            "--as",
            "alice",
            "--json",
        ],
    )
    .failpoints("push.reply=fail-reply")
    .run();
    assert_publication_warning(&unknown, "unknown", "bead board sync --board ops");

    let list = sandbox
        .cmd(["board", "list"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let dir = list["boards"][0]["dir"].as_str().unwrap();
    assert!(
        home.join(".boards")
            .join(dir)
            .join(layout::BOARD_UNCERTAIN_PUSH)
            .exists(),
        "uncertain-push.json must be retained on unknown publication"
    );

    // Follow-up sync reconciles and publishes cleanly.
    let synced = sandbox
        .cmd(["board", "sync", "--board", "ops"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(synced["publication"].as_str(), Some("confirmed"));

    verify_combined_warning_and_offline_noop(&sandbox, &machine, &work, &home);
}

fn verify_combined_warning_and_offline_noop(
    sandbox: &Sandbox,
    machine: &Machine,
    work: &std::path::Path,
    home: &std::path::Path,
) {
    // 5. Combined post-append cache failure + `--offline`: stderr remains ONE valid JSON
    //    document, and `id` falls back cleanly to the unambiguous full UUID.
    let combined = pinned_board(
        machine,
        work,
        home,
        [
            "board",
            "post",
            "general",
            "cache fail offline",
            "--offline",
            "--as",
            "alice",
            "--json",
        ],
    )
    .failpoints("board.after-append=error(IO)")
    .run();
    assert_publication_warning(&combined, "unconfirmed", "bead board sync --board ops");
    let combined_doc = parse_json(&combined.stdout).unwrap();
    let combined_uid = combined_doc["uid"].as_str().unwrap();
    assert_eq!(
        combined_doc["id"].as_str(),
        Some(combined_uid),
        "cache-refresh failure must fall back to full UUID, not unverified prefix: {combined_doc:?}"
    );
    let combined_warn = parse_json(&combined.stderr).unwrap();
    assert!(
        combined_warn["warning"]["message"]
            .as_str()
            .unwrap()
            .contains("cache refresh"),
        "{combined_warn:?}"
    );

    // 6. Offline NoOp with prior unpublished writes emits accurate non-saving warning wording.
    let noop_offline = sandbox
        .cmd([
            "board",
            "reopen",
            combined_uid,
            "--offline",
            "--as",
            "alice",
            "--json",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run();
    assert_publication_warning(&noop_offline, "unconfirmed", "bead board sync --board ops");
    let noop_warn = parse_json(&noop_offline.stderr).unwrap();
    let noop_msg = noop_warn["warning"]["message"].as_str().unwrap();
    assert!(
        noop_msg.contains("no change written"),
        "expected NoOp warning wording, got {noop_msg:?}"
    );
}

#[test]
fn board_write_cancelled_after_push_started_exits_zero_with_unknown_publication() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-cancel-after-push");
    let (work, home, _remote) = init_board_env(&sandbox, &root, "cancel-board", "ops");

    let shim_dir = root.join("git-shim");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let push_started = root.join("push-started");
    let real_git = git_on_path();
    let shim = shim_dir.join("git");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\n\
             for arg in \"$@\"; do\n\
               if [ \"$arg\" = \"push\" ]; then\n\
                 echo $$ > \"{}\"\n\
                 sleep 30\n\
               fi\n\
             done\n\
             exec \"{}\" \"$@\"\n",
            push_started.display(),
            real_git.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut path_val = OsString::from(shim_dir.as_os_str());
    path_val.push(":");
    path_val.push(std::env::var_os("PATH").unwrap_or_default());

    let child = sandbox
        .cmd([
            "board",
            "post",
            "general",
            "cancel mid push",
            "--as",
            "alice",
            "--json",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("PATH", &path_val)
        .command()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let raw_pid = i32::try_from(child.id()).unwrap();
    wait_until("push starts", Duration::from_secs(10), || {
        push_started.exists()
    });
    kill_process(Pid::from_raw(raw_pid).unwrap(), Signal::TERM).unwrap();

    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "cancelled mid-push durable write must exit 0; status={:?} stdout={stdout} stderr={stderr}",
        output.status
    );
    let doc = parse_json(&stdout).unwrap();
    assert_eq!(doc["publication"].as_str(), Some("unknown"), "{doc:?}");
    assert_eq!(
        doc["id"].as_str(),
        doc["uid"].as_str(),
        "failed exchange must fall back to unambiguous full UUID: {doc:?}"
    );
    let tid = doc["id"].as_str().unwrap();
    let warn = parse_json(&stderr).unwrap();
    assert!(
        warn["warning"]["message"]
            .as_str()
            .unwrap()
            .contains("bead board sync --board ops"),
        "{warn:?}"
    );

    // Durable locally even after cancel-mid-push, and reconciles cleanly via sync.
    let read = sandbox
        .cmd(["board", "read", tid, "--local"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(
        read["thread"]["messages"][0]["body"].as_str(),
        Some("cancel mid push")
    );
    let synced = sandbox
        .cmd(["board", "sync", "--board", "ops"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(synced["publication"].as_str(), Some("confirmed"));
}
