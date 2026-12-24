mod hints;

use std::collections::BTreeSet;

use beadroll_test_support::{Json, code, json_find, parse_json};

use super::fixtures::{HELP_COMMANDS, non_retryable_error};

fn fields(target: &Json) -> Vec<&str> {
    target["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|field| field.as_str().unwrap())
        .collect()
}

#[track_caller]
fn assert_detail_fields(target: &Json) {
    let expected: Vec<_> = beadroll_core::view::Detail::FIELD_NAMES
        .iter()
        .copied()
        .chain(["claim_history", "reopen_reason"])
        .collect();
    assert_eq!(fields(target), expected);
}

#[test]
fn schema_runs_without_writable_tmp_and_exports_typed_defaults() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("schema-ro");
    std::fs::create_dir(&root).unwrap();
    let missing_tmp = root.join("no-such-tmp");

    let doc = sandbox
        .cmd(["schema", "list"])
        .cwd(&root)
        .env("TMPDIR", &missing_tmp)
        .env("BEAD_HOME", root.join("state"))
        .expect_json();

    let args = &doc["commands"][0]["args"];
    let all_flag = json_find(args, "name", "all");
    assert_eq!(all_flag["type"].as_str(), Some("boolean"));
    assert_eq!(all_flag["default"], Json::Bool(false));

    let limit_arg = json_find(args, "name", "limit");
    assert_eq!(limit_arg["type"].as_str(), Some("integer"));
    assert_eq!(limit_arg["default"].as_i64(), Some(50));

    let io_entry = json_find(&doc["error_codes"], "code", "IO");
    assert!(
        !io_entry["description"]
            .as_str()
            .unwrap()
            .contains("nothing was left half-done"),
        "{io_entry:?}"
    );
}

#[test]
fn schema_unresolved_guides_retryable_hint_and_claims() {
    let sandbox = crate::sandbox();
    let schema = sandbox.cmd(["schema"]).expect_json();
    let unresolved = json_find(&schema["error_codes"], "code", "UNRESOLVED");
    assert!(unresolved.get("retryable").is_none(), "{unresolved:?}");
    assert_eq!(
        unresolved["retryability"].as_str(),
        Some("conditional"),
        "{unresolved:?}"
    );
    assert!(
        unresolved["recovery"]
            .as_str()
            .is_some_and(|r| r.contains("retryable")
                && r.contains("hint")
                && r.contains("bead claims")),
        "schema UNRESOLVED recovery must mention retryable, hint, and bead claims: {unresolved:?}"
    );

    let color_global = json_find(&schema["global_options"], "flag", "--color");
    assert_eq!(
        color_global["default"].as_str(),
        Some("auto"),
        "{color_global:?}"
    );

    let create_cmd = json_find(&schema["commands"], "name", "create");
    let estimate = json_find(&create_cmd["args"], "name", "estimate");
    assert_eq!(estimate["minimum"].as_i64(), Some(0), "{estimate:?}");
    assert_eq!(
        estimate["maximum"].as_i64(),
        Some(2_147_483_647),
        "{estimate:?}"
    );

    let recap_cmd = json_find(&schema["commands"], "name", "recap");
    let recap_format = json_find(&recap_cmd["args"], "name", "format");
    assert_eq!(
        recap_format["default"].as_str(),
        Some("events"),
        "{recap_format:?}"
    );

    let show_cmd = json_find(&schema["commands"], "name", "show");
    assert_detail_fields(&show_cmd["project_target"]);
}

#[test]
fn schema_resolve_marks_take_and_value_exclusive_and_cli_rejects_both() {
    let (_sandbox, a) = crate::tracker("a");
    let key = a.create("Any issue");

    let schema = a.expect_json(["schema", "resolve"]);
    let options = schema["commands"][0]["args"].as_array().unwrap();
    for flag in ["--take", "--value"] {
        let entry = options
            .iter()
            .find(|opt| {
                opt["flags"]
                    .as_array()
                    .is_some_and(|flags| flags.iter().any(|f| f.as_str() == Some(flag)))
            })
            .unwrap_or_else(|| panic!("missing {flag} in resolve schema: {schema:?}"));
        assert_eq!(
            entry["exclusive"],
            Json::Bool(true),
            "{flag} must be marked exclusive: {entry:?}"
        );
    }

    let both = a.run_json(["resolve", &key, "--take", "abc", "--value", "def"]);
    both.assert_exit(2).assert_error_code("USAGE");
}

#[test]
fn schema_exposes_owner_guards_reclaim_modes_and_stale_threshold() {
    let sandbox = crate::sandbox();
    let schema = sandbox.cmd(["schema"]).expect_json();
    let args = |command: &str| &json_find(&schema["commands"], "name", command)["args"];
    for name in [
        "takeover",
        "reclaim",
        "close",
        "duplicate",
        "supersede",
        "reopen",
        "delete",
    ] {
        let guard = json_find(args(name), "name", "expect_owner");
        assert_eq!(guard["type"].as_str(), Some("string"));
        assert_eq!(guard["required"], Json::Bool(false));
    }
    let if_absent = json_find(args("create"), "name", "if_absent");
    assert_eq!(if_absent["type"].as_str(), Some("boolean"));
    assert_eq!(if_absent["requires"].as_str(), Some("external_ref"));
    assert_eq!(
        json_find(args("duplicate"), "name", "id")["metavar"].as_str(),
        Some("ID")
    );
    assert_eq!(
        json_find(args("supersede"), "name", "id")["metavar"].as_str(),
        Some("OLD")
    );
    let reclaim = args("reclaim");
    assert_eq!(
        json_find(reclaim, "name", "reason")["required"],
        Json::Bool(true)
    );
    for name in ["apply", "dry_run"] {
        assert_eq!(
            json_find(reclaim, "name", name)["exclusive"],
            Json::Bool(true)
        );
    }
    for name in ["landed", "not_local"] {
        assert_eq!(
            json_find(reclaim, "name", name)["type"].as_str(),
            Some("boolean")
        );
    }
    assert_eq!(
        json_find(reclaim, "name", "idle")["type"].as_str(),
        Some("string")
    );
    let days = json_find(args("stale"), "name", "days");
    assert_eq!(days["required"], Json::Bool(true));
    assert_eq!(days["minimum"].as_i64(), Some(0));
}

#[test]
fn schema_takeover_marks_reason_required_while_missing_reason_returns_validation() {
    let (_sandbox, a) = crate::tracker("a");
    let key = a.create("Takeover target");

    let schema = a.expect_json(["schema", "takeover"]);
    let reason = json_find(&schema["commands"][0]["args"], "name", "reason");
    assert_eq!(reason["required"], Json::Bool(true), "{reason:?}");

    let close_schema = a.expect_json(["schema", "close"]);
    let close_reason = json_find(&close_schema["commands"][0]["args"], "name", "reason");
    assert_eq!(
        close_reason["required"],
        Json::Bool(false),
        "{close_reason:?}"
    );

    let missing = a.run_json(["takeover", &key]);
    missing.assert_exit(1).assert_error_code("VALIDATION");
}

#[test]
fn fields_projects_list_and_show_json_outputs() {
    let (_sandbox, a) = crate::tracker("fields");
    let key = a.create("Projected item");

    let listed = a.list(&["--fields", "id,title"]);
    assert_eq!(listed["total"].as_i64(), Some(1), "{listed:?}");
    let row = listed["issues"][0].as_object().unwrap();
    let keys: Vec<&str> = row.keys().map(String::as_str).collect();
    assert_eq!(keys, ["id", "title"]);

    let shown = a.expect_json(["show", &key, "--fields", "title,status"]);
    let item = shown[0].as_object().unwrap();
    let shown_keys: Vec<&str> = item.keys().map(String::as_str).collect();
    assert_eq!(shown_keys, ["title", "status"]);

    let optional = a.list(&["--fields", "id,assignee,branch"]);
    assert_eq!(optional["issues"][0]["id"].as_str(), Some(key.as_str()));
}

fn referenced_bead_commands(text: &str) -> Vec<&str> {
    let mut commands = Vec::new();
    let mut rest = text;
    while let Some((_, after)) = rest.split_once("`bead ") {
        let Some((inside, tail)) = after.split_once('`') else {
            break;
        };
        if let Some(word) = inside.split_whitespace().next()
            && !word.starts_with('-')
        {
            commands.push(word);
        }
        rest = tail;
    }
    commands
}

#[test]
fn schema_error_recovery_and_prime_only_reference_registered_commands() {
    let (_sandbox, a) = crate::tracker("schema-cmds");

    let schema = a.expect_json(["schema"]);
    let registered: BTreeSet<&str> = schema["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cmd| cmd["name"].as_str().unwrap())
        .collect();
    assert_eq!(registered, HELP_COMMANDS.into_iter().collect());

    for entry in schema["error_codes"].as_array().unwrap() {
        let code_name = entry["code"].as_str().unwrap();
        let recovery = entry["recovery"].as_str().unwrap();
        for cmd in referenced_bead_commands(recovery) {
            assert!(
                registered.contains(cmd),
                "{code_name} recovery references unregistered command `{cmd}`: {recovery}"
            );
        }
    }

    let prime = a.run(["prime"]);
    prime.assert_ok();
    let errors_section = prime
        .stdout
        .split_once("Errors ")
        .map(|(_, tail)| tail)
        .expect("prime includes Errors section");
    for cmd in referenced_bead_commands(errors_section) {
        assert!(
            registered.contains(cmd),
            "prime Errors section references unregistered command `{cmd}`:\n{errors_section}"
        );
    }
}

#[test]
fn fields_rejects_missing_or_flag_like_values_before_claiming() {
    let (_sandbox, a) = crate::tracker("fields-guard");
    let key = a.create("Guard target");

    let missing = a.run_json(["claim", &key, "--fields", "--offline"]);
    missing.assert_exit(2).assert_error_code("USAGE");

    for argv in [
        &["list", "--fields", "--json"][..],
        &["claim", "--next", "--fields", "--json"][..],
    ] {
        let missing_before_json = a.run(argv);
        assert_eq!(
            missing_before_json.returncode(),
            2,
            "{argv:?}: {}",
            missing_before_json.stderr
        );
        assert_eq!(code(&missing_before_json), "USAGE", "{argv:?}");
        let err = parse_json(&missing_before_json.stderr).expect("JSON usage error on stderr");
        assert_eq!(err["error"]["code"].as_str(), Some("USAGE"), "{err:?}");
    }

    let flag_like = a.run_json(["claim", &key, "--fields=--offline"]);
    flag_like.assert_exit(1).assert_error_code("VALIDATION");

    let misspelled = a.run_json(["claim", "--next", "--fields", "iud"]);
    misspelled.assert_exit(1).assert_error_code("VALIDATION");
    assert!(
        misspelled.stderr.contains("unknown field 'iud'"),
        "{}",
        misspelled.stderr
    );

    let list_unknown = a.run_json(["list", "--fields", "description"]);
    list_unknown.assert_exit(1).assert_error_code("VALIDATION");

    let shown = a.show(&key);
    assert_eq!(shown["status"].as_str(), Some("open"), "{shown:?}");
    assert!(shown.get("claim").is_none(), "{shown:?}");
}

#[test]
fn recursive_close_emits_structured_claimed_by_other_details() {
    let (_sandbox, a) = crate::tracker("rec-close");
    let parent = a.create("Parent");
    let child_one = a.create_with("Child one", &["--parent", &parent]);
    let child_two = a.create_with("Child two", &["--parent", &parent]);

    a.cmd(["claim", &child_one]).thread("other").json();
    let single = a.run_json(["close", &child_one, "--recursive"]);
    let single_err = non_retryable_error(&single, "CLAIMED_BY_OTHER");
    assert_eq!(
        single_err["details"]["issue"].as_str(),
        Some(child_one.as_str())
    );
    assert!(
        single_err["details"]["owner"].as_str().is_some(),
        "{single_err:?}"
    );
    assert!(
        single_err["details"]["uid"].as_str().is_some(),
        "{single_err:?}"
    );

    a.cmd(["claim", &child_two]).thread("other").json();
    let multi = a.run_json(["close", &parent, "--recursive"]);
    let multi_err = non_retryable_error(&multi, "CLAIMED_BY_OTHER");
    let claimed = multi_err["details"]["claimed"]
        .as_array()
        .expect("details.claimed array");
    assert_eq!(claimed.len(), 2, "{multi_err:?}");
    for item in claimed {
        assert!(item["issue"].as_str().is_some(), "{item:?}");
        assert!(item["uid"].as_str().is_some(), "{item:?}");
        assert!(item["owner"].as_str().is_some(), "{item:?}");
    }
}

#[test]
fn schema_claim_declares_context_projection_variant() {
    let (_sandbox, a) = crate::tracker("schema-claim");
    let claim_schema = a.expect_json(["schema", "claim"]);
    let target = &claim_schema["commands"][0]["project_target"];
    assert_eq!(target["kind"].as_str(), Some("root"), "{target:?}");
    assert_detail_fields(target);

    let variants = target["variants"].as_array().expect("claim variants");
    assert_eq!(variants.len(), 1, "{target:?}");
    assert_eq!(variants[0]["when"].as_str(), Some("context"));
    assert_eq!(variants[0]["kind"].as_str(), Some("root"));
    let ctx_fields = fields(&variants[0]);
    assert!(
        ctx_fields.contains(&"issue") && ctx_fields.contains(&"ancestors"),
        "{ctx_fields:?}"
    );

    let show_schema = a.expect_json(["schema", "show"]);
    assert!(
        show_schema["commands"][0]["project_target"]
            .get("variants")
            .is_none(),
        "commands without mode-specific fields omit variants: {show_schema:?}"
    );
}

#[test]
fn schema_exports_all_board_error_codes_in_wire_order_and_resolves_board_help() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-schema-ro");
    std::fs::create_dir(&root).unwrap();
    let state = root.join("state");

    let doc = sandbox
        .cmd(["schema", "--json"])
        .cwd(&root)
        .env("BEAD_HOME", &state)
        .expect_json();

    let exported: Vec<&str> = doc["error_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["code"].as_str().unwrap())
        .collect();
    let expected: Vec<&str> = beadroll_core::code::Code::ALL
        .iter()
        .map(|code| code.as_str())
        .collect();
    assert_eq!(exported, expected);

    let timeout = json_find(&doc["error_codes"], "code", "TIMEOUT");
    assert_eq!(
        timeout["retryability"].as_str(),
        Some("always"),
        "{timeout:?}"
    );

    for name in [
        "AMBIGUOUS_ID",
        "AMBIGUOUS_TARGET",
        "INVALID_CHANNEL",
        "MESSAGE_NOT_FOUND",
        "NOT_JOINED",
        "THREAD_NOT_FOUND",
    ] {
        let entry = json_find(&doc["error_codes"], "code", name);
        assert_eq!(entry["retryability"].as_str(), Some("never"), "{entry:?}");
    }

    let board_schema = sandbox
        .cmd(["schema", "board", "--json"])
        .cwd(&root)
        .env("BEAD_HOME", &state)
        .expect_json();
    assert_eq!(
        board_schema["commands"][0]["name"].as_str(),
        Some("board"),
        "{board_schema:?}"
    );

    for sub in ["init", "join"] {
        let sub_schema = sandbox
            .cmd(["schema", "board", sub, "--json"])
            .cwd(&root)
            .env("BEAD_HOME", &state)
            .expect_json();
        let ref_arg = json_find(&sub_schema["commands"][0]["args"], "name", "ref_name");
        assert_eq!(
            ref_arg["default"].as_str(),
            Some("refs/beads/board"),
            "board {sub} --ref default must be frozen refs/beads/board: {ref_arg:?}"
        );
    }

    let board_help = sandbox
        .cmd(["help", "board"])
        .cwd(&root)
        .env("BEAD_HOME", &state)
        .run();
    board_help.assert_ok();
    assert!(
        board_help.stdout.contains("Usage: bead board"),
        "{}",
        board_help.stdout
    );
    assert!(!state.exists(), "help/schema board must create no state");
}

#[test]
fn schema_exposes_board_mine_scope_and_reply_expect_read_flags() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-schema-flags");
    std::fs::create_dir(&root).unwrap();
    let state = root.join("state");
    let query = |sub: &str| {
        sandbox
            .cmd(["schema", "board", sub, "--json"])
            .cwd(&root)
            .env("BEAD_HOME", &state)
            .expect_json()
    };

    let inbox_schema = query("inbox");
    assert_eq!(
        json_find(&inbox_schema["commands"][0]["args"], "name", "mine")["default"],
        Json::Bool(false)
    );
    let wait_schema = query("wait");
    assert_eq!(
        json_find(&wait_schema["commands"][0]["args"], "name", "mine")["requires"].as_str(),
        Some("inbox")
    );
    let hook_schema = query("hook");
    for flag in ["mine", "all"] {
        assert_eq!(
            json_find(&hook_schema["commands"][0]["args"], "name", flag)["exclusive"],
            Json::Bool(true)
        );
    }
    let reply_schema = query("reply");
    assert_eq!(
        json_find(&reply_schema["commands"][0]["args"], "name", "expect_read")["default"],
        Json::Bool(false)
    );
    assert!(
        !state.exists(),
        "schema board subcommands must create no state"
    );
}
