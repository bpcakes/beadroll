use beadroll_test_support::{Json, Machine, code, git, json_ids, parse_json};

use super::fixtures::{create, machine as init_machine};

fn git_in(m: &Machine, args: &[&str]) -> String {
    let id = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    git(id.iter().chain(args), Some(m.checkout()))
        .trim()
        .to_owned()
}

#[test]
fn prime_reports_branch_match_active_peers_anomalies_epics_top_ready_cursor_compact_and_sync() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let epic = create(&a, &["Core epic", "-t", "epic", "-p", "1"]);
    let branch_task = create(&a, &["Work on feature", "--parent", &epic, "-p", "1"]);
    let peer_task = create(&a, &["Peer work", "--parent", &epic, "-p", "2"]);
    let ready_task = create(&a, &["Ready work", "--parent", &epic, "-p", "1"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    git_in(&a, &["checkout", "-q", "-b", "feat/work"]);
    a.bead(["claim", &branch_task]);
    a.bead(["release", &branch_task, "-r", "pausing"]);

    b.bead(["claim", &peer_task]);
    let peer_only = create(&b, &["Created on B"]);
    b.bead(["sync"]);

    let before_sync = a.bead(["prime"]).unwrap();
    assert_eq!(before_sync["current_branch"].as_str(), Some("feat/work"));
    assert_eq!(
        json_ids(&before_sync["branch_matches"]),
        [branch_task.as_str()]
    );
    assert!(
        before_sync["cursor"]
            .as_str()
            .is_some_and(|c| c.starts_with("v1:"))
    );
    assert!(!before_sync["epics"].as_array().unwrap().is_empty());
    assert!(!before_sync["top_ready"].as_array().unwrap().is_empty());
    assert!(before_sync["active_peers"].as_array().unwrap().is_empty());

    let after_sync = a.bead(["prime", "--sync"]).unwrap();
    assert!(after_sync["sync_note"].as_str().is_some());
    assert_eq!(json_ids(&after_sync["active_peers"]), [peer_task.as_str()]);
    assert!(a.show(&peer_only)["id"].as_str() == Some(peer_only.as_str()));

    let compact = a.run(["prime", "--compact"]);
    assert_eq!(compact.returncode(), 0, "{}", compact.stderr);
    assert!(
        compact.stdout.contains("Active peers:"),
        "{}",
        compact.stdout
    );
    assert!(
        compact.stdout.contains("On branch feat/work:"),
        "{}",
        compact.stdout
    );
    assert!(
        !compact.stdout.contains("1. Find work"),
        "{}",
        compact.stdout
    );
    let _ = ready_task;
}

#[test]
fn schema_describes_all_commands_and_error_codes_without_creating_state() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("schema-outside");
    std::fs::create_dir(&root).unwrap();
    let state = root.join("state");

    let out = sandbox
        .cmd(["schema", "--json"])
        .cwd(&root)
        .env("BEAD_HOME", &state)
        .run();
    out.assert_ok();
    assert!(!state.exists(), "schema must not create BEAD_HOME");

    let doc = parse_json(&out.stdout).unwrap();
    assert_eq!(doc["format"].as_i64(), Some(1));
    let cmd_names: Vec<&str> = doc["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    for expected in [
        "claim",
        "context",
        "diff",
        "tree",
        "stats",
        "conflicts",
        "resolve",
        "schema",
    ] {
        assert!(cmd_names.contains(&expected), "missing {expected}");
    }
    let error_codes: Vec<&str> = doc["error_codes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["code"].as_str())
        .collect();
    for code in beadroll_core::code::Code::ALL {
        assert!(error_codes.contains(&code.as_str()), "missing {code:?}");
    }

    let one = sandbox
        .cmd(["schema", "claim", "--json"])
        .cwd(&root)
        .env("BEAD_HOME", &state)
        .run();
    one.assert_ok();
    let single = parse_json(&one.stdout).unwrap();
    assert_eq!(single["commands"].as_array().unwrap().len(), 1);
    assert_eq!(single["commands"][0]["name"].as_str(), Some("claim"));
    let ids_arg = &single["commands"][0]["args"][0];
    assert_eq!(ids_arg["scope_with"].as_str(), Some("next"));
    assert_eq!(ids_arg["format"].as_str(), Some("issue_ref"));
    assert_eq!(
        ids_arg["scoped_cardinality"]["flag"].as_str(),
        Some("--next")
    );
    assert_eq!(ids_arg["scoped_cardinality"]["min"].as_i64(), Some(0));
    assert_eq!(ids_arg["scoped_cardinality"]["max"].as_i64(), Some(1));
    assert_declarative_schema_metadata(&doc, &single["commands"][0]);
}

fn schema_entry<'a>(items: &'a Json, field: &str, wanted: &str) -> &'a Json {
    items
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item[field].as_str() == Some(wanted))
        .unwrap()
}

fn assert_declarative_schema_metadata(doc: &Json, claim_cmd: &Json) {
    assert_eq!(claim_cmd["project_target"]["kind"].as_str(), Some("root"));
    let sort_arg = schema_entry(&claim_cmd["args"], "name", "sort");
    assert_eq!(sort_arg["requires"].as_str(), Some("next"));
    assert_eq!(sort_arg["enum"].as_array().map(<[_]>::len), Some(4));
    assert_eq!(
        schema_entry(&claim_cmd["args"], "name", "context")["role"].as_str(),
        Some("presentation")
    );
    let list_cmd = schema_entry(&doc["commands"], "name", "list");
    assert_eq!(
        list_cmd["project_target"]["kind"].as_str(),
        Some("array_key")
    );
    assert_eq!(list_cmd["project_target"]["key"].as_str(), Some("issues"));
    assert_eq!(
        schema_entry(&list_cmd["args"], "name", "offset")["minimum"].as_i64(),
        Some(0)
    );
    assert_eq!(
        schema_entry(&doc["commands"], "name", "tree")["project_target"]["key"].as_str(),
        Some("nodes")
    );
    assert!(
        schema_entry(&doc["commands"], "name", "dep")["epilog"]
            .as_str()
            .is_some_and(|e| e.contains("dep add"))
    );
    for cond in ["ALREADY_CLAIMED", "UNRESOLVED"] {
        assert_eq!(
            schema_entry(&doc["error_codes"], "code", cond)["retryability"].as_str(),
            Some("conditional")
        );
    }
}

#[test]
fn context_bundles_issue_ancestors_predecessors_dependents_siblings_and_git() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let epic = create(
        &a,
        &[
            "Storage overhaul",
            "-t",
            "epic",
            "--design",
            "Use append-only logs",
        ],
    );
    let pred = create(&a, &["Design schema", "--parent", &epic]);
    a.bead(["comments", "add", &pred, "decided on v1 layout"]);
    a.bead(["close", &pred, "-r", "schema finalized"]);

    let target = create(&a, &["Implement reader", "--parent", &epic]);
    a.bead(["dep", "add", &target, &pred]);
    let dependent = create(
        &a,
        &[
            "Wire CLI",
            "--parent",
            &epic,
            "--acceptance",
            "all flags work",
        ],
    );
    a.bead(["dep", "add", &dependent, &target]);
    let sibling = create(&a, &["Write docs", "--parent", &epic]);
    a.cmd(["claim", &sibling]).thread("sib").json().unwrap();

    let bundle = a.bead(["context", &target]).unwrap();
    assert_eq!(bundle["issue"]["id"].as_str(), Some(target.as_str()));
    assert_eq!(bundle["ancestors"][0]["id"].as_str(), Some(epic.as_str()));
    assert_eq!(
        bundle["ancestors"][0]["design"].as_str(),
        Some("Use append-only logs")
    );
    assert_eq!(
        bundle["predecessors"][0]["id"].as_str(),
        Some(pred.as_str())
    );
    assert_eq!(
        bundle["predecessors"][0]["close_reason"].as_str(),
        Some("schema finalized")
    );
    assert_eq!(
        bundle["predecessors"][0]["last_comment"].as_str(),
        Some("decided on v1 layout")
    );
    assert_eq!(
        bundle["dependents"][0]["id"].as_str(),
        Some(dependent.as_str())
    );
    assert_eq!(
        bundle["dependents"][0]["acceptance_criteria"].as_str(),
        Some("all flags work")
    );
    assert_eq!(
        bundle["active_siblings"][0]["id"].as_str(),
        Some(sibling.as_str())
    );
    assert!(bundle["git"]["current_branch"].as_str().is_some());

    let no_git = a
        .bead([
            "context",
            &target,
            "--no-git",
            "--fields",
            "issue,ancestors",
        ])
        .unwrap();
    assert!(no_git.get("git").is_none());
    assert!(no_git.get("issue").is_some() && no_git.get("ancestors").is_some());
    assert!(no_git.get("dependents").is_none());
}

#[test]
fn diff_returns_causal_delta_since_cursor_and_scopes_by_epic() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let epic = create(&a, &["Tracked epic", "-t", "epic"]);
    let child = create(&a, &["Child task", "--parent", &epic]);
    let unrelated = create(&a, &["Unrelated"]);
    let synced = a.bead(["sync"]).unwrap();
    let cursor = synced["cursor"].as_str().expect("sync cursor").to_owned();
    assert!(cursor.starts_with("v1:"));
    b.bead(["sync"]);

    b.bead(["comments", "add", &child, "progress on child"]);
    b.bead(["comments", "add", &unrelated, "progress elsewhere"]);
    b.bead(["sync"]);

    let delta = a
        .bead(["diff", "--since", &cursor, "--epic", &epic, "--sync"])
        .unwrap();
    assert_eq!(delta["count"].as_i64(), Some(1));
    assert_eq!(
        delta["issues_touched"][0]["id"].as_str(),
        Some(child.as_str())
    );
    let next_cursor = delta["cursor"].as_str().unwrap().to_owned();
    let empty = a.bead(["diff", "--since", &next_cursor]).unwrap();
    assert_eq!(empty["count"].as_i64(), Some(0));

    let bad = a.run(["diff", "--since", "not-a-cursor", "--json"]);
    assert_eq!(code(&bad), "VALIDATION");

    let peer_only = create(&b, &["Must not sync on bad args"]);
    b.bead(["sync"]);
    let bad_sync = a.run(["diff", "--sync", "--since", "not-a-cursor", "--json"]);
    assert_eq!(code(&bad_sync), "VALIDATION");
    let unseen_locally = a.run(["show", &peer_only, "--json"]);
    assert_eq!(code(&unseen_locally), "ISSUE_NOT_FOUND");
}

#[test]
fn diff_and_log_reject_ahead_of_local_cursor_until_synced() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Shared"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    b.bead(["comments", "add", &key, "seen on b only"]);
    let cursor_b = b.bead(["prime"]).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();

    let diff_before = a.run(["diff", "--since", &cursor_b, "--json"]);
    assert_eq!(code(&diff_before), "VALIDATION", "{}", diff_before.stdout);
    let diff_err = parse_json(&diff_before.stderr).unwrap();
    assert!(
        diff_err["error"]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("bead sync")),
        "{diff_err:?}"
    );
    assert!(
        !diff_err["error"]["details"]["unknown_events"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{diff_err:?}"
    );

    let log_before = a.run(["log", "--since", &cursor_b, "--json"]);
    assert_eq!(code(&log_before), "VALIDATION", "{}", log_before.stdout);

    b.bead(["sync"]);
    let after_sync = a.bead(["diff", "--sync", "--since", &cursor_b]).unwrap();
    assert_eq!(after_sync["count"].as_i64(), Some(0), "{after_sync:?}");
    let log_after = a.bead(["log", "--since", &cursor_b]).unwrap();
    assert!(log_after.as_array().unwrap().is_empty(), "{log_after:?}");
}

#[test]
fn local_only_prime_and_stats_report_unknown_publication_and_no_remote_sync_note() {
    let sandbox = crate::sandbox();
    let local = Machine::new(&sandbox, "local");
    git_in(&local, &["remote", "remove", "origin"]);
    local.bead(["init", "--prefix", "ex"]);
    create(&local, &["Local item"]);

    let prime = local.bead(["prime", "--sync"]).unwrap();
    assert_eq!(prime["unpublished"], Json::Null, "{prime:?}");
    assert!(
        prime["sync_note"]
            .as_str()
            .is_some_and(|n| n.contains("NO_REMOTE")),
        "{prime:?}"
    );
    let stats = local.bead(["stats"]).unwrap();
    assert_eq!(stats["unpublished"], Json::Null, "{stats:?}");
    let diff = local.bead(["diff", "--sync"]).unwrap();
    assert!(
        diff["sync_note"]
            .as_str()
            .is_some_and(|n| n.contains("NO_REMOTE")),
        "{diff:?}"
    );
}

#[test]
fn list_search_and_log_support_pagination_filters_snippets_and_verbose_summaries() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let epic = create(&a, &["Search epic", "-t", "epic", "-p", "2"]);
    let i1 = create(
        &a,
        &[
            "Alpha parser",
            "--parent",
            &epic,
            "-t",
            "bug",
            "-p",
            "1",
            "-l",
            "core",
            "-d",
            "Fails when parsing quantum flux tokens",
        ],
    );
    let i2 = create(
        &a,
        &[
            "Beta handler",
            "--parent",
            &epic,
            "-t",
            "task",
            "-p",
            "3",
            "-l",
            "core,skip",
        ],
    );
    a.bead(["claim", &i1]);
    let cursor = a.bead(["prime"]).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    a.bead(["comments", "add", &i1, "verified quantum fix"]);

    let page = a
        .bead([
            "list",
            "--subtree",
            &epic,
            "--limit",
            "1",
            "--offset",
            "2",
            "--fields",
            "id,title",
        ])
        .unwrap();
    assert_eq!(page["total"].as_i64(), Some(3));
    assert_eq!(page["limit"].as_i64(), Some(1));
    assert_eq!(page["offset"].as_i64(), Some(2));
    assert_eq!(page["has_more"].as_bool(), Some(false));
    let page_issues = page["issues"].as_array().unwrap();
    assert_eq!(page_issues.len(), 1);
    let projected_keys: Vec<&str> = page_issues[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(projected_keys, ["id", "title"]);
    assert_eq!(page_issues[0]["id"].as_str(), Some(i2.as_str()));
    assert_eq!(page_issues[0]["title"].as_str(), Some("Beta handler"));

    let mine = a.bead(["list", "--mine"]).unwrap();
    assert_eq!(json_ids(&mine["issues"]), [i1.as_str()]);
    let unclaimed = a.bead(["list", "--unclaimed", "--subtree", &epic]).unwrap();
    assert_eq!(json_ids(&unclaimed["issues"]), [epic.as_str(), i2.as_str()]);

    let hits = a
        .bead(["search", "quantum", "-t", "bug", "--epic", &epic])
        .unwrap();
    assert_eq!(json_ids(&hits), [i1.as_str()]);
    let matches = hits[0]["matches"].as_array().unwrap();
    assert!(!matches.is_empty(), "{hits:?}");
    let human_snippets = a.run(["search", "quantum", "--snippets"]);
    assert!(
        human_snippets.stdout.contains("↳ description:"),
        "{}",
        human_snippets.stdout
    );

    let vlog = a
        .bead([
            "log", &i1, "-v", "--since", &cursor, "--op", "comment", "--by", "codex",
        ])
        .unwrap();
    let entries = vlog.as_array().unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(entries[0]["summary"].as_str().is_some());
    assert!(entries[0].get("commit").is_some());
    let _ = Json::Null;
}

#[test]
fn log_parses_timestamp_cutoffs_and_matches_canonical_actor_labels() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let key = create(&a, &["Log target"]);
    a.bead(["comments", "add", &key, "noted"]);

    let actor = a.bead(["prime"]).unwrap()["actor"]
        .as_str()
        .unwrap()
        .to_owned();
    let by_canonical = a.bead(["log", &key, "--by", &actor]).unwrap();
    let rows = by_canonical.as_array().unwrap();
    assert!(!rows.is_empty(), "canonical actor {actor} should match");

    let last = rows.last().unwrap();
    let at = last["at"].as_str().unwrap();
    let whole_second = format!("{}Z", &at[..19]);
    let at_whole = a.bead(["log", &key, "--since", &whole_second]).unwrap();
    assert!(
        at_whole
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["event"] == last["event"]),
        "whole-second cutoff {whole_second} must include subsecond event {at}"
    );
    let bad_since = a.run(["log", "--since", "not-a-timestamp", "--json"]);
    assert_eq!(code(&bad_since), "VALIDATION");
}
