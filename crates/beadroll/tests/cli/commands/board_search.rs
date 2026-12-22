use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_test_support::{Json, copy_tree, json_id, parse_json};
use unicode_width::UnicodeWidthStr as _;

use super::board_fixture::BoardCli;
use super::board_hook::cursor_entries;

const PULL: &str = "https://git.example.org/team/payments/pull/42";
const REF: &str = "team/01a1498a-18af-7aca-88bf-3c1e02664c46";

#[test]
fn sigma_matches_at_word_boundaries_and_within_words_without_changing_the_excerpt() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let body = format!("{} ΟΣΑ", "İ".repeat(200));
    let post = cli.expect_json(["board", "post", "qa", &body, "--as", "amy", "--offline"]);
    let tid = json_id(&post);
    cli.expect_json(["board", "reply", &tid, "ος", "--as", "amy", "--offline"]);
    for needle in ["ΟΣ", "οσ", "ος"] {
        let hits = cli.expect_json(["board", "search", needle, "--local"]);
        assert_eq!(hits["total"], Json::from(2i64));
        let rows = hits["matches"].as_array().unwrap();
        let root = rows.iter().find(|row| row["uid"] == post["uid"]).unwrap();
        assert!(root["excerpt"].as_str().unwrap().ends_with(" ΟΣΑ"));
        assert!(rows.iter().any(|row| row["excerpt"] == Json::from("ος")));
    }
}

#[test]
fn an_empty_search_names_all_until_it_is_given() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let post = cli.expect_json(["board", "post", "qa", "ship it", "--as", "amy", "--offline"]);
    let tid = json_id(&post);
    cli.expect_json(["board", "resolve", &tid, "--as", "amy", "--offline"]);
    let said = |args: &[&str]| {
        let found = cli
            .cmd(["board", "search", "--local"].iter().chain(args))
            .run();
        found.assert_ok();
        found.stdout
    };
    assert_eq!(
        said(&["ship"]),
        "No matching board messages (pass --all to search resolved and archived threads).\n"
    );
    assert!(said(&["ship", "--all"]).contains(&tid));
    assert_eq!(said(&["absent", "--all"]), "No matching board messages.\n");
}

#[test]
fn issue_search_checks_all_filters_before_trying_to_open_a_tracker() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    for args in [
        &["--issue", ""][..],
        &["--issue", " \t"],
        &["--issue", "app-1", "--kind", ""],
        &["--issue", "app-1", "--board", "!!"],
        &["--issue", "app-1", "--limit", "9223372036854775808000"],
    ] {
        cli.cmd(
            ["board", "search", "--local"]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .run_json()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    }
    let prefix = ["board", "search", "--issue", "app-1", "--board"];
    cli.cmd(
        prefix
            .into_iter()
            .map(OsStr::new)
            .chain([OsStr::from_bytes(b"\xff")]),
    )
    .run_json()
    .assert_exit(1)
    .assert_error_code("VALIDATION");
    cli.cmd(prefix.into_iter().chain(["ops", "--all-boards"]))
        .run_json()
        .assert_exit(2)
        .assert_error_code("USAGE");
}

#[test]
fn search_finds_later_lines_and_decoded_labels_with_safe_excerpts_without_reading_the_inbox() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let body = format!(
        "{}\n{}\n\x1b[31mCafé.* 👩‍💻\u{202e}\n{}",
        "x".repeat(33000),
        "İ".repeat(90),
        "漢".repeat(200)
    );
    let post = cli
        .cmd([
            "board",
            "post",
            "deploy",
            "--as",
            "amy",
            "--file",
            "-",
            "--ask",
            "bob",
            "--kind",
            "question",
            "--offline",
        ])
        .stdin(body)
        .expect_json();
    let tid = json_id(&post);
    let reply = cli.expect_json([
        "board",
        "reply",
        &tid,
        "Which option?",
        "--as",
        "amy",
        "--option",
        "a=Ask @bob\nfirst",
        "--option",
        "b=Wait",
        "--offline",
    ]);
    let query = ["board", "search", "CAFÉ.*", "--local"];
    let found =
        cli.expect_json(
            query
                .into_iter()
                .chain(["--channel", "deploy", "--kind", "fyi,Question"]),
        );
    assert_eq!(found["count"], Json::from(1i64));
    let row = &found["matches"][0];
    let excerpt = row["excerpt"].as_str().unwrap();
    assert!(
        excerpt.starts_with("...") && excerpt.ends_with("..."),
        "{excerpt}"
    );
    assert!(excerpt.contains("\\x1b[31mCafé.* 👩‍💻\\u202e"), "{excerpt}");
    assert!(excerpt.width() <= 120 && !excerpt.chars().any(char::is_control));
    assert_eq!(row["uid"], post["uid"]);
    assert_eq!(row["thread_uid"], post["uid"]);
    assert_eq!(row["is_root"], Json::Bool(true));
    assert_eq!(row["author"], Json::from("amy"));
    assert!(row.get("body").is_none());
    let human = cli.run(query);
    human.assert_ok();
    assert!(human.stdout.contains(excerpt));
    assert!(!human.stdout.contains('\u{202e}'));
    for (flag, value) in [("--channel", "other"), ("--kind", "approval")] {
        let empty = cli.expect_json(query.into_iter().chain([flag, value]));
        assert_eq!(empty["total"], Json::from(0i64));
    }

    check_reply_label(&cli, &post, &reply);
    let store = cli.store_path(&cli.board_dir_name("ops"));
    assert!(cursor_entries(&store).is_empty());
}

fn check_reply_label(cli: &BoardCli<'_>, post: &Json, reply: &Json) {
    let labels = cli.expect_json(["board", "search", "@BoB\nfirst", "--local"]);
    let row = &labels["matches"][0];
    assert_eq!(row["excerpt"], Json::from("[a] Ask @bob first"));
    assert_eq!(row["uid"], reply["uid"]);
    assert_eq!(row["id"], reply["id"]);
    assert_eq!(row["thread_uid"], post["uid"]);
    assert_eq!(row["thread_id"], post["id"]);
    assert_eq!(row["is_root"], Json::Bool(false));
    assert!(row["at_ms"].as_i64().is_some() && row["at"].as_str().is_some());
    assert_eq!(row["board"], Json::from("ops"));
    let list = cli.expect_json(["board", "list"]);
    for name in ["workspace", "ref_name"] {
        assert_eq!(row[name], list["boards"][0][name]);
    }
}

#[test]
fn exact_references_apply_to_one_message_and_disappear_on_retraction_even_with_all() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let post = cli.expect_json([
        "board",
        "post",
        "deploy",
        &format!("Ship? {PULL}"),
        "--issue-ref",
        REF,
        "--as",
        "amy",
        "--offline",
    ]);
    let tid = json_id(&post);
    let reply = cli.expect_json([
        "board",
        "reply",
        &tid,
        "Hold, hold",
        "--pr",
        PULL,
        "--issue-ref",
        REF,
        "--as",
        "amy",
        "--offline",
    ]);
    let rid = json_id(&reply);
    let find = |args: &[&str]| {
        cli.expect_json(
            ["board", "search", "--local"]
                .into_iter()
                .chain(args.iter().copied()),
        )
    };
    let normalized = format!("{}/", PULL.replace("git.", "GIT."));
    let hit = find(&["hold", "--pr", &normalized]);
    assert_eq!(hit["total"], Json::from(1i64));
    assert_eq!(hit["matches"][0]["uid"], reply["uid"]);
    assert_eq!(hit["reference"]["url"], Json::from(PULL));
    assert_eq!(find(&["ship", "--pr", PULL])["count"], Json::from(0i64));
    assert_eq!(
        find(&["--pr", &format!("{PULL}0")])["count"],
        Json::from(0i64)
    );
    assert_eq!(
        find(&["--issue-ref", &REF.replace("team/", "other/")])["count"],
        Json::from(0i64)
    );

    let both = || find(&["--issue-ref", REF, "--all"])["count"].clone();
    assert_eq!(both(), Json::from(2i64));
    cli.expect_json(["board", "retract", &rid, "--as", "amy", "--offline"]);
    assert_eq!(both(), Json::from(1i64));
    assert_eq!(find(&["--pr", PULL, "--all"])["count"], Json::from(0i64));
    assert_eq!(find(&["hold", "--all"])["count"], Json::from(0i64));
    cli.expect_json([
        "board",
        "retract",
        &rid,
        "--undo",
        "--as",
        "amy",
        "--offline",
    ]);
    assert_eq!(both(), Json::from(2i64));
    cli.expect_json(["board", "retract", &tid, "--as", "amy", "--offline"]);
    assert_eq!(both(), Json::from(0i64));
    assert_eq!(find(&["hold", "--all"])["count"], Json::from(0i64));
    cli.expect_json([
        "board",
        "retract",
        &tid,
        "--undo",
        "--as",
        "amy",
        "--offline",
    ]);
    assert_eq!(both(), Json::from(2i64));
    for command in ["resolve", "archive"] {
        cli.expect_json(["board", command, &tid, "--as", "amy", "--offline"]);
        assert_eq!(find(&["--issue-ref", REF])["total"], Json::from(0i64));
        assert_eq!(both(), Json::from(2i64));
    }
}

#[test]
fn identical_journals_are_ranked_by_message_time_then_uid_then_alias_with_one_global_limit() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    for alias in ["zeta", "alpha"] {
        cli.init_named_board(sandbox.root(), alias, alias, "msg");
    }
    let mut ids = Vec::new();
    for i in 0..11 {
        let post = cli.expect_json([
            "board",
            "post",
            "deploy",
            &format!("match {i}"),
            "--as",
            "amy",
            "--board",
            "zeta",
            "--offline",
        ]);
        ids.push(post["uid"].as_str().unwrap().to_owned());
    }
    let events = |alias| cli.store_path(&cli.board_dir_name(alias)).join("events");
    let alpha = events("alpha");
    fs::create_dir_all(&alpha).unwrap();
    for entry in fs::read_dir(events("zeta")).unwrap() {
        let entry = entry.unwrap();
        copy_tree(&entry.path(), &alpha.join(entry.file_name()));
    }
    let query = ["board", "search", "match", "--all-boards", "--local"];
    let limited = cli.expect_json(query);
    assert_eq!(limited["total"], Json::from(22i64));
    assert_eq!(limited["count"], Json::from(20i64));
    assert_eq!(limited["has_more"], Json::Bool(true));
    let all = cli.expect_json(query.into_iter().chain(["--limit", "0"]));
    let rows = all["matches"].as_array().unwrap();
    assert_eq!(rows.len(), 22);
    assert_eq!(&rows[..20], limited["matches"].as_array().unwrap());
    ids.sort();
    for (pair, uid) in rows.as_chunks::<2>().0.iter().zip(ids.iter().rev()) {
        assert_eq!(pair[0]["board"], Json::from("alpha"));
        assert_eq!(pair[1]["board"], Json::from("zeta"));
        assert_eq!(pair[0]["uid"].as_str(), Some(uid.as_str()));
        assert_eq!(pair[0]["uid"], pair[1]["uid"]);
        assert_ne!(pair[0]["workspace"], pair[1]["workspace"]);
    }
    let projected =
        cli.expect_json(
            query
                .into_iter()
                .chain(["--limit", "1", "--fields", "board,uid"]),
        );
    assert_eq!(projected["total"], all["total"]);
    assert_eq!(projected["count"], Json::from(1i64));
    assert_eq!(projected["matches"][0]["uid"], rows[0]["uid"]);
    assert_eq!(projected["matches"][0].as_object().unwrap().len(), 2);
}

#[test]
fn unlimited_projection_keeps_the_requested_columns_in_order_and_preserves_metadata() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let kind = "k".repeat(16_384);
    let root = cli.expect_json([
        "board",
        "post",
        "qa",
        "Match",
        "--kind",
        &kind,
        "--as",
        "amy",
        "--offline",
    ]);
    let tid = json_id(&root);
    for _ in 0..5 {
        cli.expect_json(["board", "reply", &tid, "Match", "--as", "bob", "--offline"]);
    }
    let query = ["board", "search", "match", "--local", "--limit", "0"];
    let full = cli.expect_json(query);
    let schema = cli.expect_json(["schema", "board", "search"]);
    let fields = schema["commands"][0]["project_target"]["fields"]
        .as_array()
        .unwrap();
    let projected = cli.expect_json(query.into_iter().chain(["--fields", "uid,author"]));
    for field in ["count", "total", "has_more", "stale", "board"] {
        assert_eq!(projected[field], full[field]);
    }
    let rows = projected["matches"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    for (i, entry) in rows.iter().enumerate() {
        let original = &full["matches"][i];
        assert!(
            fields
                .iter()
                .all(|field| original.get(field.as_str().unwrap()).is_some())
        );
        assert_eq!(original["kind"].as_str(), Some(kind.as_str()));
        let keys: Vec<_> = entry
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["uid", "author"]);
        for key in keys {
            assert_eq!(entry[key], original[key]);
        }
    }
}

#[test]
fn stale_and_skipped_boards_are_reported_while_local_search_never_fetches() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    for alias in ["alpha", "beta"] {
        cli.init_named_board(sandbox.root(), alias, alias, "msg");
    }
    cli.expect_json([
        "board",
        "post",
        "deploy",
        "ready",
        "--board",
        "beta",
        "--as",
        "amy",
        "--offline",
    ]);
    let alpha = cli.store_path(&cli.board_dir_name("alpha"));
    fs::write(alpha.join("binding.json"), "invalid").unwrap();
    let query = ["board", "search", "ready", "--all-boards"];
    let online = cli
        .pinned(&machine, query)
        .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
        .run_json();
    online.assert_ok();
    assert!(online.stderr.contains("skipping board alpha"));
    let data = parse_json(&online.stdout).unwrap();
    assert_eq!(data["skipped"][0]["board"], Json::from("alpha"));
    assert_eq!(data["stale"], Json::Bool(true));
    assert_eq!(data["matches"][0]["board"], Json::from("beta"));
    assert_eq!(data["matches"][0]["stale"], Json::Bool(true));
    let local = cli
        .pinned(&machine, query.into_iter().chain(["--local"]))
        .failpoints("fetch.result=exit(99)")
        .expect_json();
    assert_eq!(local["stale"], Json::Bool(false));
    assert_eq!(local["matches"][0]["uid"], data["matches"][0]["uid"]);
    cli.cmd(["board", "search", "ready", "--board", "alpha", "--local"])
        .run_json()
        .assert_exit(1);
}

#[test]
fn search_requires_text_or_one_exact_filter_and_advertises_projection_fields() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let search = |args: &[&str]| {
        cli.cmd(["board", "search"].into_iter().chain(args.iter().copied()))
            .run_json()
    };
    for args in [
        vec![],
        vec!["--all-boards"],
        vec!["--issue-ref", REF, "--pr", PULL],
        vec!["--pr", PULL, "--pr", PULL],
        vec!["--kind", "--local", "foo"],
        vec!["foo", "--all-boards", "--board", "ops"],
    ] {
        search(&args).assert_exit(2).assert_error_code("USAGE");
    }
    for args in [
        vec!["  "],
        vec!["--issue-ref", "team/key-9"],
        vec!["--pr", "https://secret@host/a/b/pull/1"],
        vec!["foo", "--limit", "-1"],
        vec!["foo", "--fields", "body"],
    ] {
        let invalid = search(&args);
        invalid.assert_exit(1).assert_error_code("VALIDATION");
        assert!(!invalid.stderr.contains("secret"));
    }
    search(&["foo", "--channel", "!!"])
        .assert_exit(1)
        .assert_error_code("INVALID_CHANNEL");
    let schema = cli.expect_json(["schema", "board", "search"]);
    let target = &schema["commands"][0]["project_target"];
    assert_eq!(target["key"], Json::from("matches"));
    for name in [
        "thread_uid",
        "uid",
        "workspace",
        "ref_name",
        "board",
        "excerpt",
    ] {
        assert!(
            target["fields"]
                .as_array()
                .unwrap()
                .contains(&Json::from(name))
        );
    }
}
