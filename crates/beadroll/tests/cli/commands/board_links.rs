use std::fs::OpenOptions;
use std::io::{Read as _, Write as _};
use std::process::Stdio;
use std::time::Duration;

use beadroll_test_support::{Json, Machine, exited_within, json_id};

use super::board_fixture::{BoardCli, ReapOnDrop};
use super::fixtures::make_pty_pair;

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

fn post_at_terminal(cli: &BoardCli<'_>, key: &str, answer: &str, expected: i32) -> String {
    let (master, path) = make_pty_pair();
    let mut master = std::fs::File::from(master);
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut cmd = cli
        .cmd([
            "board",
            "post",
            "ops",
            "Review",
            "--issue",
            key,
            "--as",
            "amy",
            "--offline",
        ])
        .command();
    cmd.stdin(slave.try_clone().unwrap())
        .stderr(slave)
        .stdout(Stdio::piped());
    let mut child = ReapOnDrop::new(cmd.spawn().unwrap());
    master.write_all(answer.as_bytes()).unwrap();
    let status = exited_within(child.as_mut(), Duration::from_secs(10)).unwrap();
    assert_eq!(status.code(), Some(expected));
    let mut id = String::new();
    child
        .as_mut()
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut id)
        .unwrap();
    id.trim().to_owned()
}

fn create_offline(m: &Machine, parent: &str, title: &str) -> Json {
    m.expect_json(["create", title, "--parent", parent, "--offline"])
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
    assert!(post_at_terminal(&cli, &original, "yes\n", 1).is_empty());
    assert!(post_at_terminal(&cli, &intermediate, "\n", 1).is_empty());
    let snapshot = late.expect_json(["snapshot"]);
    let tid = post_at_terminal(&cli, &intermediate, "yes\n", 0);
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
    assert_eq!(link["key"], Json::from(intermediate.as_str()));
    assert_eq!(link["resolution"], Json::from("found"));
    assert_eq!(link["current_id"], Json::from(current.as_str()));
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
    let unrelated = cli
        .cmd(read)
        .env("BEAD_WORKSPACE", "different")
        .expect_json();
    let other_link = &unrelated["thread"]["messages"][0]["links"][0];
    assert_eq!(other_link["resolution"], Json::from("different_workspace"));
    assert!(other_link.get("current_id").is_none());
    late.bead(["delete", &current, "--offline"]);
    let deleted = cli.expect_json(read);
    assert_eq!(
        deleted["thread"]["messages"][0]["links"][0]["resolution"],
        Json::from("deleted")
    );
    let missing = format!("{workspace}/{}", &REF[5..]);
    cli.expect_json([
        "board",
        "reply",
        &tid,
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
