use beadroll_core::json::{Format, write};
use beadroll_test_support::{Json, Machine, git, parse_json, path_text};

use super::fixtures::{create, machine, workspace_dir};

#[test]
fn stats_recomputes_scope_on_text_cache_fallback() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "stats");
    let epic = create(&m, &["Root epic", "-t", "epic"]);
    let _child_missing = create(&m, &["Missing AC", "--parent", &epic]);
    let _child_with_ac = create(
        &m,
        &[
            "Has AC",
            "--parent",
            &epic,
            "--acceptance",
            "covered by tests",
        ],
    );

    let first = m.bead(["stats", &epic]).unwrap();
    assert_eq!(first["total"].as_i64(), Some(3), "{first:?}");
    assert_eq!(first["missing_acceptance_criteria"].as_i64(), Some(1));

    let texts_cache = workspace_dir(&m).join("projection-texts");
    std::fs::remove_file(&texts_cache).unwrap();

    let after_fallback = m.bead(["stats", &epic]).unwrap();
    assert_eq!(after_fallback["scope"].as_str(), Some(epic.as_str()));
    assert_eq!(
        after_fallback["total"].as_i64(),
        Some(3),
        "{after_fallback:?}"
    );
    assert_eq!(
        after_fallback["missing_acceptance_criteria"].as_i64(),
        Some(1),
        "{after_fallback:?}"
    );
}

#[test]
fn stats_reports_unpublished_error_on_corrupt_meta() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    create(&a, &["Any task"]);
    a.bead(["sync"]);

    let meta_path = workspace_dir(&a).join("meta.json");
    let raw_meta = std::fs::read_to_string(&meta_path).unwrap();
    let mut meta = parse_json(&raw_meta).unwrap();
    if let Json::Object(ref mut map) = meta
        && let Some(Json::Object(entries)) = map.get_mut("published")
    {
        for value in entries.values_mut() {
            *value = Json::from("not-a-number");
        }
    }
    let broken = write(&meta, Format::INDENTED).unwrap();
    std::fs::write(&meta_path, broken).unwrap();

    let stats = a.bead(["stats"]).unwrap();
    assert_eq!(stats["unpublished"], Json::Null, "{stats:?}");
    assert!(
        stats["unpublished_error"].as_str().is_some(),
        "stats must return unpublished_error instead of failing: {stats:?}"
    );
}

#[test]
fn scoped_stats_hydrates_texts_only_for_open_in_scope_issues() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "stats");
    let epic = create(&m, &["Scoped epic", "-t", "epic"]);
    let _scoped_open = create(&m, &["Scoped open without ac", "--parent", &epic]);
    let _scoped_ac = create(
        &m,
        &[
            "Scoped open with ac",
            "--parent",
            &epic,
            "--acceptance",
            "tests pass",
        ],
    );
    let scoped_closed = create(&m, &["Scoped closed without ac", "--parent", &epic]);
    m.bead(["close", &scoped_closed, "-r", "done"]).unwrap();

    let scoped = m.bead(["stats", &epic]).unwrap();
    assert_eq!(scoped["scope"].as_str(), Some(epic.as_str()));
    assert_eq!(scoped["total"].as_i64(), Some(4), "{scoped:?}");
    assert_eq!(
        scoped["missing_acceptance_criteria"].as_i64(),
        Some(1),
        "only open non-epic in-scope tasks missing acceptance should count: {scoped:?}"
    );

    let texts_cache = workspace_dir(&m).join("projection-texts");
    assert!(texts_cache.exists(), "stats built projection-texts cache");
    std::fs::remove_file(&texts_cache).unwrap();

    let closed_only = m.bead(["stats", &scoped_closed]).unwrap();
    assert_eq!(closed_only["total"].as_i64(), Some(1), "{closed_only:?}");
    assert_eq!(
        closed_only["missing_acceptance_criteria"].as_i64(),
        Some(0),
        "{closed_only:?}"
    );
    assert!(
        !texts_cache.exists(),
        "scoped stats with no open task/bug/feature issues must not hydrate texts"
    );
}

#[test]
fn stats_cycles_counts_active_waits_for_deadlocks_and_ignores_closed_cycles() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let epic = create(&a, &["Deadlocked epic", "-t", "epic"]);
    let child = create(&a, &["Deadlocked child"]);
    let hist_a = create(&a, &["Closed loop A"]);
    let hist_b = create(&a, &["Closed loop B"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead([
        "dep",
        "add",
        &child,
        &epic,
        "--type",
        "parent-child",
        "--offline",
    ]);
    b.bead(["dep", "add", &child, &epic, "--type", "blocks", "--offline"]);
    a.bead(["dep", "add", &hist_a, &hist_b, "--offline"]);
    b.bead(["dep", "add", &hist_b, &hist_a, "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    assert_eq!(a.bead(["stats"]).unwrap()["cycles"].as_i64(), Some(2));

    a.bead(["close", &hist_a, &hist_b, "-r", "resolved"])
        .unwrap();
    assert_eq!(a.bead(["stats"]).unwrap()["cycles"].as_i64(), Some(1));
    let human = a.cmd(["stats"]).run();
    human.assert_ok();
    assert!(
        human.stdout.contains("1 dependency cycle(s)"),
        "{}",
        human.stdout
    );

    a.bead(["close", &child, "-r", "unwedged"]).unwrap();
    assert_eq!(a.bead(["stats"]).unwrap()["cycles"].as_i64(), Some(0));
}

#[test]
fn stats_reports_unpublished_error_on_conflicting_coordination_remote() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    create(&a, &["Tracked task"]);
    let coord = sandbox.root().join("coord.git");
    git(["init", "-q", "--bare", path_text(&coord)], None);
    git(
        ["remote", "add", "coord", path_text(&coord)],
        Some(a.checkout()),
    );
    a.bead(["sync", "--remote", "coord"]).unwrap();
    std::fs::write(
        a.checkout().join(".beadroll.json"),
        "{\"remote\": \"origin\"}\n",
    )
    .unwrap();

    let stats = a.bead(["stats"]).unwrap();
    assert_eq!(stats["unpublished"], Json::Null, "{stats:?}");
    let err = stats["unpublished_error"]
        .as_str()
        .expect("conflicting remote must populate unpublished_error");
    assert!(err.contains("coordinates through"), "{err:?}");

    let human = a.cmd(["stats"]).run();
    human.assert_ok();
    assert!(
        human.stdout.contains("unpublished count unavailable"),
        "{}",
        human.stdout
    );

    let listed = a.run(["list", "--json"]);
    assert_eq!(
        listed.returncode(),
        0,
        "read commands must remain usable with conflicting remote: {}",
        listed.stderr
    );
}

#[test]
fn stats_reports_unpublished_error_on_truncated_meta_with_explicit_remote() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    create(&a, &["Published task"]);
    a.bead(["sync"]).unwrap();

    std::fs::write(workspace_dir(&a).join("meta.json"), "").unwrap();

    let stats = a
        .cmd(["stats"])
        .env("BEAD_REMOTE", "origin")
        .json()
        .unwrap();
    assert_eq!(stats["unpublished"], Json::Null, "{stats:?}");
    assert!(
        stats["unpublished_error"].as_str().is_some(),
        "truncated meta.json must surface unpublished_error even with BEAD_REMOTE set: {stats:?}"
    );
}
