mod discovery;

use beadroll_test_support::{Json, Machine, json_id};

use super::board_fixture::{BoardCli, confirm_at_terminal};

const PULL: &str = "https://git.example.org/team/payments/pull/42";
const REF: &str = "team/01a1498a-18af-7aca-88bf-3c1e02664c46";

#[test]
fn detached_links_are_exact_visible_and_retractable() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let post = cli.expect_json([
        "board",
        "post",
        "deploy",
        "Proceed?",
        "--as",
        "amy",
        "--ask",
        "bob",
        "--option",
        "a=Yes",
        "--option",
        "b=No",
        "--recommend",
        "b",
        "--issue-ref",
        REF,
        "--pr",
        PULL,
    ]);
    let links = &post["links"];
    assert_eq!(links[0]["type"], Json::from("issue"));
    assert_eq!(links[0]["workspace"], Json::from("team"));
    assert_eq!(links[0]["uid"], Json::from(&REF[5..]));
    assert!(links[0].get("resolution").is_none());
    assert_eq!(links[1]["type"], Json::from("pr"));
    assert_eq!(links[1]["url"], Json::from(PULL));
    let tid = json_id(&post);
    let reply = cli.expect_json([
        "board",
        "reply",
        &tid,
        "Context",
        "--issue-ref",
        REF,
        "--pr",
        PULL,
        "--as",
        "amy",
    ]);
    assert_eq!(&reply["links"], links);
    let read = || cli.expect_json(["board", "read", &tid, "--local"]);
    let messages = &read()["thread"]["messages"];
    assert_eq!(&messages[0]["links"], links);
    assert_eq!(messages[0]["options"][1]["label"], Json::from("No"));
    assert_eq!(messages[0]["recommend"], Json::from("b"));
    assert_eq!(&messages[1]["links"], links);
    check_projected_links(&cli, links);
    cli.expect_json(["board", "retract", &json_id(&reply), "--as", "amy"]);
    assert!(read()["thread"]["messages"][1].get("links").is_none());
    cli.expect_json([
        "board",
        "retract",
        &json_id(&reply),
        "--as",
        "amy",
        "--undo",
    ]);
    assert_eq!(&read()["thread"]["messages"][1]["links"], links);
    cli.expect_json(["board", "retract", &tid, "--as", "amy"]);
    assert!(read()["thread"]["messages"][0].get("links").is_none());
    let list = cli.expect_json(["board", "read", "--all", "--local"]);
    assert!(list["threads"][0].get("links").is_none());
}

#[test]
fn only_explicit_identifiers_are_accepted_in_scripts() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let post = [
        "board",
        "post",
        "deploy",
        "Task",
        "--offline",
        "--as",
        "amy",
    ];
    for invalid in [
        vec!["--pr", "42"],
        vec!["--pr", "https://secret@host/org/repo/pull/1"],
        vec!["--pr", PULL, "--pr", PULL],
        vec!["--issue-ref", REF, "--issue-ref", REF],
        vec!["--issue-ref", "../workspace/uid"],
        vec!["--issue-ref", "team/ex-22"],
    ] {
        let run = cli.cmd(post.into_iter().chain(invalid)).run_json();
        run.assert_exit(1).assert_error_code("VALIDATION");
        assert!(!run.stderr.contains("secret"));
    }
    let run = cli
        .cmd(post.into_iter().chain(["--issue", "ex-22"]))
        .run_json();
    run.assert_exit(2).assert_error_code("USAGE");
    assert!(run.stderr.contains("--issue-ref"));
    assert_eq!(
        cli.expect_json(["board", "read", "--local"])["total"],
        Json::from(0i64)
    );
}

fn post_at_terminal(
    cli: &BoardCli<'_>,
    key: &str,
    answer: Option<&str>,
    expected: i32,
) -> (String, String) {
    confirm_at_terminal(
        cli,
        &[
            "board",
            "post",
            "ops",
            "Review",
            "--issue",
            key,
            "--as",
            "amy",
            "--offline",
        ],
        answer,
        expected,
    )
}

fn create_offline(m: &Machine, parent: &str, title: &str) -> Json {
    m.expect_json(["create", title, "--parent", parent, "--offline"])
}

fn check_issue_search(
    cli: &BoardCli<'_>,
    [original, intermediate, current]: [&str; 3],
    tid: &str,
    link: &Json,
) {
    let search = |key| cli.expect_json(["board", "search", "--issue", key, "--local"]);
    let found = search(current);
    assert_eq!(found["reference"]["workspace"], link["workspace"]);
    assert_eq!(found["reference"]["uid"], link["uid"]);
    assert!(found["reference"].get("key_when_posted").is_none());
    assert_eq!(found["matches"][0]["thread_id"], Json::from(tid));
    assert_eq!(search(intermediate)["total"], Json::from(0i64));
    cli.cmd(["board", "search", "--issue", original, "--local"])
        .run_json()
        .assert_exit(1)
        .assert_error_code("AMBIGUOUS_ID");
}

#[test]
fn a_link_survives_two_key_changes_even_when_the_intermediate_key_has_no_rename() {
    let sandbox = crate::sandbox();
    let [a, b, c] = sandbox.machines(["first", "second", "third"]);
    let a = a.initialized("ops");
    let parent = json_id(&a.expect_json(["create", "Rollout", "-t", "epic"]));
    b.sync();
    c.sync();
    let mut peers = [
        (&a, create_offline(&a, &parent, "Private A")),
        (&b, create_offline(&b, &parent, "Private B")),
        (&c, create_offline(&c, &parent, "Private C")),
    ];
    peers.sort_by(|(_, x), (_, y)| x["uid"].as_str().cmp(&y["uid"].as_str()));
    let [(early, _), (middle, other), (late, desired)] = peers;
    let cli = BoardCli::new(&sandbox, late.checkout(), late.home());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    middle.sync();
    late.sync();
    let original = format!("{parent}.1");
    let intermediate = format!("{parent}.2");
    let current = format!("{parent}.3");
    let workspace = late.expect_json(["info"])["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        late.expect_json(["show", &intermediate])[0]["uid"],
        desired["uid"]
    );
    let (_, ambiguous) = post_at_terminal(&cli, &original, None, 1);
    assert!(
        ambiguous.contains("--issue-ref") && !ambiguous.contains("--by-uid"),
        "{ambiguous}"
    );
    let (nothing, shown) = post_at_terminal(&cli, &intermediate, Some("\n"), 1);
    assert!(
        nothing.is_empty() && shown.contains(desired["title"].as_str().unwrap()),
        "{shown}"
    );
    assert!(shown.contains(&workspace) && shown.contains(desired["uid"].as_str().unwrap()));
    let (nothing, _) = post_at_terminal(&cli, &intermediate, Some("ye\x04s\n"), 1);
    assert!(nothing.is_empty());
    assert_eq!(
        cli.expect_json(["board", "read", "--local"])["total"].as_i64(),
        Some(0)
    );
    let snapshot = late.expect_json(["snapshot"]);
    let (tid, _) = post_at_terminal(&cli, &intermediate, Some("yes\n"), 0);
    assert_eq!(late.expect_json(["snapshot"])["events"], snapshot["events"]);
    early.sync();
    late.sync();
    assert_eq!(
        late.expect_json(["show", &intermediate])[0]["uid"],
        other["uid"]
    );
    let read = ["board", "read", &tid, "--local", "--resolve-links"];
    let result = cli.expect_json(read);
    let message = &result["thread"]["messages"][0];
    assert!(!message["body"].as_str().unwrap().contains("Private"));
    let link = &message["links"][0];
    assert_eq!(link["workspace"], Json::from(workspace.as_str()));
    assert_eq!(link["uid"], desired["uid"]);
    assert_eq!(link["key_when_posted"], Json::from(intermediate.as_str()));
    assert!(link.get("key").is_none());
    let unresolved = cli.run(["board", "read", &tid, "--local"]);
    assert!(
        unresolved
            .stdout
            .contains(&format!("posted as {intermediate}"))
    );
    assert_eq!(link["resolution"], Json::from("found"));
    assert_eq!(link["current_id"], Json::from(current.as_str()));
    check_issue_search(&cli, [&original, &intermediate, &current], &tid, link);
    assert!(
        cli.run(read)
            .stdout
            .contains(&format!("currently {current}"))
    );
    assert!(
        cli.run(["board", "read", "--resolve-links", "--local"])
            .stdout
            .contains(&format!("currently {current}"))
    );
    check_unavailable_targets(&cli, late, &tid, &current, &workspace);
}

fn check_unavailable_targets(
    cli: &BoardCli<'_>,
    late: &Machine,
    tid: &str,
    current: &str,
    workspace: &str,
) {
    let read = ["board", "read", tid, "--local", "--resolve-links"];
    let unrelated = cli
        .cmd(read)
        .env("BEAD_WORKSPACE", "different")
        .expect_json();
    let other_link = &unrelated["thread"]["messages"][0]["links"][0];
    assert_eq!(other_link["resolution"], Json::from("different_workspace"));
    assert!(other_link.get("current_id").is_none());
    late.bead(["delete", current, "--offline"]);
    let (_, removed) = post_at_terminal(cli, current, None, 1);
    assert!(removed.contains("deleted"), "{removed}");
    let deleted = cli.expect_json(read);
    assert_eq!(
        deleted["thread"]["messages"][0]["links"][0]["resolution"],
        Json::from("deleted")
    );
    let missing = format!("{workspace}/{}", &REF[5..]);
    cli.expect_json([
        "board",
        "reply",
        tid,
        "Other",
        "--as",
        "amy",
        "--issue-ref",
        &missing,
        "--offline",
    ]);
    let answer = cli.expect_json(read);
    assert_eq!(
        answer["thread"]["messages"][1]["links"][0]["resolution"],
        Json::from("missing")
    );
}

fn check_projected_links(cli: &BoardCli<'_>, links: &Json) {
    for cmd in ["pending", "inbox"] {
        let mut args = vec!["board", cmd, "--as", "bob", "--local", "--fields", "links"];
        if cmd == "inbox" {
            args.push("--peek");
        }
        let items = cli.expect_json(args);
        assert!(
            items["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| &row["links"] == links),
            "{items:?}"
        );
    }
    let list = cli.expect_json([
        "board",
        "read",
        "--fields",
        "links",
        "--resolve-links",
        "--local",
    ]);
    assert_eq!(
        list["threads"][0]["links"][0]["resolution"],
        Json::from("unavailable")
    );
    assert!(list["threads"][0]["links"][1].get("resolution").is_none());
}

#[test]
fn interactive_short_keys_and_duplicate_links_are_checked_before_confirmation() {
    use super::fixtures::record;
    use beadroll_test_support::{json, path_text};
    let sandbox = crate::sandbox();
    let [writer] = sandbox.machines(["writer"]);
    let writer = writer.initialized("ops");
    let issue = writer.expect_json(["create", "Private task"]);
    let key = json_id(&issue);
    let short = key.strip_prefix("ops-").unwrap();
    let cli = BoardCli::new(&sandbox, writer.checkout(), writer.home());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let exact = format!(
        "{}/{}",
        writer.info()["workspace"].as_str().unwrap(),
        issue["uid"].as_str().unwrap()
    );
    for more in [
        &["--issue", key.as_str()][..],
        &["--issue-ref", &exact],
        &["--option", "a=A"],
    ] {
        let mut args = vec![
            "board", "post", "ops", "Review", "--as", "amy", "--issue", short,
        ];
        args.extend_from_slice(more);
        let (id, error) = confirm_at_terminal(&cli, &args, None, 1);
        assert!(id.is_empty() && !error.contains("Private task"), "{error}");
        assert!(
            error.contains("option") || error.contains("twice"),
            "{error}"
        );
    }

    let export = sandbox.records("shadow.jsonl", &[record(short, "Shadow key", json!({}))]);
    writer.bead(["import", path_text(&export)]);
    let (_, error) = post_at_terminal(&cli, short, None, 1);
    assert!(
        error.contains("--issue-ref") && error.contains("multiple issues"),
        "{error}"
    );
    assert_eq!(
        cli.expect_json(["board", "read", "--local"])["total"].as_i64(),
        Some(0)
    );
}

#[test]
fn issue_lookups_stay_local_in_a_partial_clone_and_reject_pipes() {
    use beadroll_test_support::loose_object;
    let sandbox = crate::sandbox();
    let [m] = sandbox.machines(["reader"]);
    let cli = BoardCli::new(&sandbox, m.checkout(), m.home());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let thread = cli.expect_json([
        "board",
        "post",
        "ops",
        "Look up",
        "--as",
        "amy",
        "--issue-ref",
        REF,
        "--offline",
    ]);
    let uid = thread["uid"].as_str().unwrap();
    let read = ["board", "read", uid, "--local", "--resolve-links"];
    let config = m.checkout().join(".beadroll.json");
    std::fs::write(&config, r#"{"workspace":"team"}"#).unwrap();
    m.git(&["add", ".beadroll.json"]);
    m.git(&["commit", "-q", "-m", "Track team"]);
    let oid = m.git(&["rev-parse", "HEAD:.beadroll.json"]);
    std::fs::remove_file(&config).unwrap();
    std::fs::remove_file(loose_object(&m.checkout().join(".git"), &oid)).unwrap();
    let trace = sandbox.root().join("trace");
    let lookup = |args: &[&str]| {
        cli.cmd(args)
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "remote.origin.promisor")
            .env("GIT_CONFIG_VALUE_0", "true")
            .env("GIT_NO_LAZY_FETCH", "0")
            .env("GIT_TRACE", &trace)
    };
    let result = lookup(&read).expect_json();
    let link = &result["thread"]["messages"][0]["links"][0];
    assert_eq!(link["resolution"].as_str(), Some("unavailable"));
    let search = lookup(&["board", "search", "--local", "--issue", "ops-1"]).run_json();
    search.assert_exit(1).assert_error_code("CONFIG");
    let trace = std::fs::read_to_string(trace).unwrap();
    assert!(!trace.is_empty());
    for remote in ["git fetch", "git push", "git ls-remote", "git-upload-pack"] {
        assert!(!trace.contains(remote), "{trace}");
    }
    let made = std::process::Command::new("mkfifo")
        .env_clear()
        .arg(&config)
        .status()
        .unwrap();
    assert!(made.success());
    let (_, error) = post_at_terminal(&cli, "ops-1", None, 1);
    assert!(error.contains("regular file"), "{error}");
    let result = cli.expect_json(read);
    assert_eq!(
        result["thread"]["messages"][0]["links"][0]["resolution"].as_str(),
        Some("unavailable")
    );
}

#[test]
fn a_moved_tracker_must_adopt_the_workspace_before_rekeyed_links_resolve() {
    use super::fixtures::clone_mirror;
    use beadroll_store::layout;
    let sandbox = crate::sandbox();
    let [writer, reader] = sandbox.machines(["writer", "reader"]);
    let writer = writer.initialized("ops");
    let issue = writer.expect_json(["create", "Private task"]);
    let workspace = writer.info()["workspace"].as_str().unwrap().to_owned();
    let exact = format!("{workspace}/{}", issue["uid"].as_str().unwrap());
    let cli = BoardCli::new(&sandbox, reader.checkout(), reader.home());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let post = cli.expect_json([
        "board",
        "post",
        "ops",
        "Look up",
        "--as",
        "amy",
        "--issue-ref",
        &exact,
        "--offline",
    ]);
    let before = cli.expect_json([
        "board",
        "read",
        &json_id(&post),
        "--local",
        "--resolve-links",
    ]);
    assert_eq!(
        before["thread"]["messages"][0]["links"][0]["resolution"].as_str(),
        Some("unavailable")
    );
    let moved = clone_mirror(&sandbox, "renamed.git");
    reader.set_origin(moved);
    assert_eq!(
        cli.expect_json(["board", "rekey"])["reemitted"].as_i64(),
        Some(1)
    );
    let list = cli.expect_json(["board", "read", "--local"]);
    assert_ne!(list["threads"][0]["uid"], post["uid"]);
    let uid = list["threads"][0]["uid"].as_str().unwrap();
    let read = || {
        cli.expect_json(["board", "read", uid, "--local", "--resolve-links"])["thread"]["messages"]
            [0]["links"][0]
            .clone()
    };
    assert_eq!(read()["resolution"].as_str(), Some("different_workspace"));
    reader.sync();
    let cache = cli
        .store_path(&cli.board_dir_name("ops"))
        .join(layout::BOARD_PROJECTION);
    std::fs::remove_file(cache).unwrap();
    let link = read();
    assert_eq!(link["resolution"].as_str(), Some("found"));
    assert_eq!(link["uid"], issue["uid"]);
    assert_eq!(link["current_id"], issue["id"]);
}

#[test]
fn local_path_derived_workspace_ids_need_an_explicit_reference() {
    use beadroll_test_support::git;
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    git(["init", "-q"], Some(&cli.work));
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    cli.expect_json(["init", "--prefix", "ops", "--offline"]);
    let issue = cli.expect_json(["create", "Private task", "--offline"]);
    let (_, shown) = post_at_terminal(&cli, &json_id(&issue), None, 1);
    assert!(
        shown.contains("local-only") && !shown.contains("Private task"),
        "{shown}"
    );
}
