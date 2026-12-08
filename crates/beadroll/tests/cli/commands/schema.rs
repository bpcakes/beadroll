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
    assert_eq!(unresolved["retryable"], Json::Bool(false), "{unresolved:?}");
    assert!(
        unresolved["recovery"]
            .as_str()
            .is_some_and(|r| r.contains("retryable")
                && r.contains("hint")
                && r.contains("bead claims")),
        "schema UNRESOLVED recovery must mention retryable, hint, and bead claims: {unresolved:?}"
    );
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
