mod hints;

use beadroll_test_support::{Json, code, parse_json};

use super::fixtures::{create, machine};

#[test]
fn schema_runs_without_writable_tmp_and_exports_typed_defaults() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("schema-ro");
    std::fs::create_dir(&root).unwrap();
    let missing_tmp = root.join("no-such-tmp");

    let out = sandbox
        .cmd(["schema", "list", "--json"])
        .cwd(&root)
        .env("TMPDIR", &missing_tmp)
        .env("BEAD_HOME", root.join("state"))
        .run();
    out.assert_ok();

    let doc = parse_json(&out.stdout).unwrap();
    let args = doc["commands"][0]["args"].as_array().unwrap();
    let all_flag = args
        .iter()
        .find(|a| a["name"].as_str() == Some("all"))
        .unwrap();
    assert_eq!(all_flag["type"].as_str(), Some("boolean"));
    assert_eq!(all_flag["default"], Json::Bool(false));

    let limit_arg = args
        .iter()
        .find(|a| a["name"].as_str() == Some("limit"))
        .unwrap();
    assert_eq!(limit_arg["type"].as_str(), Some("integer"));
    assert_eq!(limit_arg["default"].as_i64(), Some(50));

    let io_entry = doc["error_codes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["code"].as_str() == Some("IO"))
        .unwrap();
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
    let out = sandbox.cmd(["schema", "--json"]).run();
    out.assert_ok();
    let schema = parse_json(&out.stdout).unwrap();
    let unresolved = schema["error_codes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["code"].as_str() == Some("UNRESOLVED"))
        .expect("UNRESOLVED present in schema");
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

    let color_global = schema["global_options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["flag"].as_str() == Some("--color"))
        .expect("--color global present");
    assert_eq!(
        color_global["default"].as_str(),
        Some("auto"),
        "{color_global:?}"
    );

    let create_cmd = schema["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"].as_str() == Some("create"))
        .expect("create command present");
    let estimate = create_cmd["args"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"].as_str() == Some("estimate"))
        .expect("estimate arg present");
    assert_eq!(estimate["minimum"].as_i64(), Some(0), "{estimate:?}");
    assert_eq!(
        estimate["maximum"].as_i64(),
        Some(2_147_483_647),
        "{estimate:?}"
    );

    let recap_cmd = schema["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"].as_str() == Some("recap"))
        .expect("recap command present");
    let recap_format = recap_cmd["args"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"].as_str() == Some("format"))
        .expect("recap format arg present");
    assert_eq!(
        recap_format["default"].as_str(),
        Some("events"),
        "{recap_format:?}"
    );

    let show_cmd = schema["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"].as_str() == Some("show"))
        .expect("show command present");
    let show_fields: Vec<&str> = show_cmd["project_target"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    let expected_show_fields: Vec<&str> = beadroll_core::view::Detail::FIELD_NAMES
        .iter()
        .copied()
        .chain(["claim_history", "reopen_reason"])
        .collect();
    assert_eq!(show_fields, expected_show_fields);
}

#[test]
fn schema_resolve_marks_take_and_value_exclusive_and_cli_rejects_both() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = create(&a, &["Any issue"]);

    let schema = a.bead(["schema", "resolve"]).unwrap();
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

    let both = a.run(["resolve", &key, "--take", "abc", "--value", "def", "--json"]);
    assert_eq!(both.returncode(), 2, "{}", both.stderr);
    assert_eq!(code(&both), "USAGE");
}

#[test]
fn schema_takeover_marks_reason_required_while_missing_reason_returns_validation() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = create(&a, &["Takeover target"]);

    let schema = a.bead(["schema", "takeover"]).unwrap();
    let args = schema["commands"][0]["args"].as_array().unwrap();
    let reason = args
        .iter()
        .find(|arg| arg["name"].as_str() == Some("reason"))
        .expect("takeover reason arg present");
    assert_eq!(reason["required"], Json::Bool(true), "{reason:?}");

    let close_schema = a.bead(["schema", "close"]).unwrap();
    let close_reason = close_schema["commands"][0]["args"]
        .as_array()
        .unwrap()
        .iter()
        .find(|arg| arg["name"].as_str() == Some("reason"))
        .expect("close reason arg present");
    assert_eq!(
        close_reason["required"],
        Json::Bool(false),
        "{close_reason:?}"
    );

    let missing = a.run(["takeover", &key, "--json"]);
    assert_eq!(missing.returncode(), 1, "{}", missing.stderr);
    assert_eq!(code(&missing), "VALIDATION");
}
#[test]
fn fields_projects_list_and_show_json_outputs() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "fields");
    let key = create(&a, &["Projected item"]);

    let listed = a.bead(["list", "--fields", "id,title"]).unwrap();
    assert_eq!(listed["total"].as_i64(), Some(1), "{listed:?}");
    let row = listed["issues"][0].as_object().unwrap();
    let keys: Vec<&str> = row.keys().map(String::as_str).collect();
    assert_eq!(keys, ["id", "title"]);

    let shown = a.bead(["show", &key, "--fields", "title,status"]).unwrap();
    let item = shown[0].as_object().unwrap();
    let shown_keys: Vec<&str> = item.keys().map(String::as_str).collect();
    assert_eq!(shown_keys, ["title", "status"]);

    let optional = a.bead(["list", "--fields", "id,assignee,branch"]).unwrap();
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
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "schema-cmds");

    let schema = a.bead(["schema"]).unwrap();
    let mut registered: std::collections::BTreeSet<&str> = schema["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|cmd| cmd["name"].as_str())
        .collect();
    registered.insert("help");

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
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "fields-guard");
    let key = create(&a, &["Guard target"]);

    let missing = a.run(["claim", &key, "--fields", "--offline", "--json"]);
    assert_eq!(missing.returncode(), 2, "{}", missing.stderr);
    assert_eq!(code(&missing), "USAGE");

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

    let flag_like = a.run(["claim", &key, "--fields=--offline", "--json"]);
    assert_eq!(flag_like.returncode(), 1, "{}", flag_like.stderr);
    assert_eq!(code(&flag_like), "VALIDATION");

    let misspelled = a.run(["claim", "--next", "--fields", "iud", "--json"]);
    assert_eq!(misspelled.returncode(), 1, "{}", misspelled.stderr);
    assert_eq!(code(&misspelled), "VALIDATION");
    assert!(
        misspelled.stderr.contains("unknown field 'iud'"),
        "{}",
        misspelled.stderr
    );

    let list_unknown = a.run(["list", "--fields", "description", "--json"]);
    assert_eq!(list_unknown.returncode(), 1, "{}", list_unknown.stderr);
    assert_eq!(code(&list_unknown), "VALIDATION");

    let shown = a.show(&key);
    assert_eq!(shown["status"].as_str(), Some("open"), "{shown:?}");
    assert!(shown.get("claim").is_none(), "{shown:?}");
}

#[test]
fn recursive_close_emits_structured_claimed_by_other_details() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "rec-close");
    let parent = create(&a, &["Parent"]);
    let child_one = create(&a, &["Child one", "--parent", &parent]);
    let child_two = create(&a, &["Child two", "--parent", &parent]);

    a.cmd(["claim", &child_one]).thread("other").json();
    let single = a.run(["close", &child_one, "--recursive", "--json"]);
    assert_eq!(single.returncode(), 1, "{}", single.stdout);
    assert_eq!(code(&single), "CLAIMED_BY_OTHER");
    let single_err = parse_json(&single.stderr).unwrap();
    assert_eq!(single_err["error"]["retryable"], Json::Bool(false));
    assert_eq!(
        single_err["error"]["details"]["issue"].as_str(),
        Some(child_one.as_str())
    );
    assert!(
        single_err["error"]["details"]["owner"].as_str().is_some(),
        "{single_err:?}"
    );
    assert!(
        single_err["error"]["details"]["uid"].as_str().is_some(),
        "{single_err:?}"
    );

    a.cmd(["claim", &child_two]).thread("other").json();
    let multi = a.run(["close", &parent, "--recursive", "--json"]);
    assert_eq!(multi.returncode(), 1, "{}", multi.stdout);
    assert_eq!(code(&multi), "CLAIMED_BY_OTHER");
    let multi_err = parse_json(&multi.stderr).unwrap();
    assert_eq!(multi_err["error"]["retryable"], Json::Bool(false));
    let claimed = multi_err["error"]["details"]["claimed"]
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
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "schema-claim");
    let claim_schema = a.bead(["schema", "claim"]).unwrap();
    let target = &claim_schema["commands"][0]["project_target"];
    assert_eq!(target["kind"].as_str(), Some("root"), "{target:?}");
    let default_fields: Vec<&str> = target["fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    let expected_default_fields: Vec<&str> = beadroll_core::view::Detail::FIELD_NAMES
        .iter()
        .copied()
        .chain(["claim_history", "reopen_reason"])
        .collect();
    assert_eq!(default_fields, expected_default_fields);

    let variants = target["variants"].as_array().expect("claim variants");
    assert_eq!(variants.len(), 1, "{target:?}");
    assert_eq!(variants[0]["when"].as_str(), Some("context"));
    assert_eq!(variants[0]["kind"].as_str(), Some("root"));
    let ctx_fields: Vec<&str> = variants[0]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    assert!(
        ctx_fields.contains(&"issue") && ctx_fields.contains(&"ancestors"),
        "{ctx_fields:?}"
    );

    let show_schema = a.bead(["schema", "show"]).unwrap();
    assert!(
        show_schema["commands"][0]["project_target"]
            .get("variants")
            .is_none(),
        "commands without mode-specific fields omit variants: {show_schema:?}"
    );
}
