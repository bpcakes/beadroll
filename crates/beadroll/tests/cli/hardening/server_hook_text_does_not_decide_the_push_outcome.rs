use std::ffi::OsString;
use std::path::{Path, PathBuf};

use beadroll_test_support::{
    Gate, Json, Machine, Sandbox, beside, executable, git_on_path, parse_json, shell_quoted,
    sync_in_order,
};

fn install_post_receive(sandbox: &Sandbox, gate: &Path) -> (OsString, PathBuf) {
    let kept = sandbox.root().join("git-stderr.log");
    let hook = sandbox.origin().join("hooks").join("post-receive");
    let lines = [
        "#!/bin/sh".to_owned(),
        "cat >/dev/null".to_owned(),
        format!("if mkdir {} 2>/dev/null; then", shell_quoted(gate)),
        "  echo 'mirror: ! [rejected]  refs/beads/journal -> refs/beads/journal (fetch first)' >&2"
            .to_owned(),
        format!(
            "  n=0\n  until grep -Fq 'remote: mirror: ! [rejected]' {}; do\n    \
             n=$((n+1)); [ \"$n\" -lt 400 ] || exit 1; sleep 0.05\n  done",
            shell_quoted(&kept)
        ),
        "  kill -9 $PPID".to_owned(),
        "fi".to_owned(),
        "exit 0".to_owned(),
    ];
    executable(&hook, lines.join("\n") + "\n");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" != push ] || [ -f {kept} ]; then exec {git} \"$@\"; fi\n\
         {git} \"$@\" 2>{kept}\nstatus=$?\ncat {kept} >&2\nexit $status\n",
        git = shell_quoted(git_on_path()),
        kept = shell_quoted(&kept),
    );
    (sandbox.git_shim("stderr-keeping-shims", script), kept)
}

fn set_up(sandbox: &Sandbox, make: fn(&Sandbox, &str) -> Machine) -> (Machine, String) {
    crate::fixtures::published_issue(sandbox, make, "hook", "ex", "one")
}

#[test]
fn applied_release_is_not_reported_not_owner_because_a_hook_printed_rejected() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox, Machine::new);
    a.bead(["claim", &key]);
    let gate = sandbox.root().join("hook-fired");
    let (path, kept) = install_post_receive(&sandbox, &gate);
    let before = sandbox.remote_journal();
    let released = a.cmd(["release", &key]).env("PATH", &path).run_json();
    assert!(gate.exists(), "the post-receive hook did not run");
    let relayed = std::fs::read_to_string(&kept).unwrap_or_default();
    assert!(
        relayed.contains("remote: mirror: ! [rejected]"),
        "the hook's line did not reach the pushing git: {relayed}"
    );
    assert_ne!(
        sandbox.remote_journal(),
        before,
        "the release did not reach the remote"
    );
    assert!(
        a.show(&key).get("claim").is_none(),
        "the release was not applied"
    );
    assert_eq!(
        released.returncode(),
        0,
        "the remote applied the release, but bead reported: {}",
        released.stderr.trim()
    );
}

fn events_under(dir: &Path, found: &mut Vec<Json>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            events_under(&path, found);
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy();
        if !name.contains(".json") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let lines = text.lines().filter(|line| !line.trim().is_empty());
        found.extend(lines.map(|line| parse_json(line).unwrap()));
    }
}

#[test]
fn applied_claiming_edit_is_not_rebuilt_over_a_later_observed_edit() {
    let sandbox = crate::sandbox();
    let (a, key) = set_up(&sandbox, crate::this_build);
    let b = crate::this_build(&sandbox, "peer").synced();
    let workspace = a.store().file_name().unwrap().to_owned();
    let fired = sandbox.root().join("hook-fired");
    let (path, _) = install_post_receive(&sandbox, &fired);
    let between = Gate::new(&sandbox, "between-rounds");
    let failpoints = format!("backoff@always={}", between.action());
    let argv = ["update", &key, "--claim", "--title", "accepted first"];
    let (updated, later) = beside(
        || {
            let update = a
                .cmd(argv)
                .env("BEAD_WORKSPACE", &workspace)
                .env("PATH", &path);
            update.env("BEAD_FAILPOINTS", &failpoints).run()
        },
        |finished| {
            between.meet(finished, || {
                b.sync();
                assert_eq!(
                    b.show(&key)["title"].as_str(),
                    Some("accepted first"),
                    "b did not see the accepted edit"
                );
                b.bead(["update", &key, "--title", "later observed edit"]);
                b.sync();
            })
        },
    );
    assert!(!updated.crashed(), "{}", updated.stderr);
    assert_eq!(
        updated.returncode(),
        0,
        "the remote accepted the update, but bead reported {}",
        updated.stderr.trim()
    );
    assert!(fired.exists(), "the post-receive hook did not run");
    sync_in_order(&[&b, &a]);
    let mut events = Vec::new();
    events_under(&a.store().join("events"), &mut events);
    let sets = events.iter().filter(|event| {
        event["op"].as_str() == Some("set")
            && event["data"]["fields"]["title"].as_str() == Some("accepted first")
    });
    assert_eq!(
        sets.count(),
        1,
        "the accepted edit was dropped as refused and emitted a second time"
    );
    let expected = if later.is_some() {
        "later observed edit"
    } else {
        "accepted first"
    };
    assert_eq!(
        a.show(&key)["title"].as_str(),
        Some(expected),
        "the rebuilt edit overwrote a later edit that had seen the accepted one"
    );
}
