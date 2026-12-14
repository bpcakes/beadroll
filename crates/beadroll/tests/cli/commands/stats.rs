use beadroll_core::json::{Format, write};
use beadroll_test_support::{Json, Machine, sync_in_order};

use super::fixtures::{add_coord, local_tracker, unpublished_error, workspace_dir};
use crate::fixtures::read_json;

fn epic_with_open_tasks(machine: &Machine) -> String {
    let epic = machine.create_with("Scoped epic", &["-t", "epic"]);
    machine.create_with("Missing AC", &["--parent", &epic]);
    machine.create_with(
        "Has AC",
        &["--parent", &epic, "--acceptance", "covered by tests"],
    );
    epic
}

#[track_caller]
fn assert_scoped_stats(machine: &Machine, key: &str, total: i64, missing: i64) {
    let stats = machine.expect_json(["stats", key]);
    assert_eq!(stats["scope"].as_str(), Some(key), "{stats:?}");
    assert_eq!(stats["total"].as_i64(), Some(total), "{stats:?}");
    assert_eq!(
        stats["missing_acceptance_criteria"].as_i64(),
        Some(missing),
        "only open in-scope tasks missing acceptance should count: {stats:?}"
    );
}

#[test]
fn stats_recomputes_scope_on_text_cache_fallback() {
    let (_sandbox, m) = local_tracker("stats");
    let epic = epic_with_open_tasks(&m);
    assert_scoped_stats(&m, &epic, 3, 1);
    std::fs::remove_file(workspace_dir(&m).join("projection-texts")).unwrap();
    assert_scoped_stats(&m, &epic, 3, 1);
}

#[test]
fn stats_reports_unpublished_error_on_corrupt_meta() {
    let (_sandbox, a) = crate::tracker("a");
    a.create("Any task");
    a.sync();

    let meta_path = workspace_dir(&a).join("meta.json");
    let mut meta = read_json(&meta_path);
    if let Json::Object(ref mut map) = meta
        && let Some(Json::Object(entries)) = map.get_mut("published")
    {
        for value in entries.values_mut() {
            *value = Json::from("not-a-number");
        }
    }
    let broken = write(&meta, Format::INDENTED).unwrap();
    std::fs::write(&meta_path, broken).unwrap();

    let stats = a.expect_json(["stats"]);
    unpublished_error(&stats);
}

#[test]
fn scoped_stats_hydrates_texts_only_for_open_in_scope_issues() {
    let (_sandbox, m) = local_tracker("stats");
    let epic = epic_with_open_tasks(&m);
    let scoped_closed = m.create_with("Scoped closed without ac", &["--parent", &epic]);
    m.expect_json(["close", &scoped_closed, "-r", "done"]);

    assert_scoped_stats(&m, &epic, 4, 1);

    let texts_cache = workspace_dir(&m).join("projection-texts");
    assert!(texts_cache.exists(), "stats built projection-texts cache");
    std::fs::remove_file(&texts_cache).unwrap();

    assert_scoped_stats(&m, &scoped_closed, 1, 0);
    assert!(
        !texts_cache.exists(),
        "scoped stats with no open task/bug/feature issues must not hydrate texts"
    );
}

#[test]
fn stats_cycles_counts_active_waits_for_deadlocks_and_ignores_closed_cycles() {
    let (_sandbox, a, b) = crate::tracker_with_new_peer();
    let epic = a.create_with("Deadlocked epic", &["-t", "epic"]);
    let child = a.create("Deadlocked child");
    let hist_a = a.create("Closed loop A");
    let hist_b = a.create("Closed loop B");
    sync_in_order(&[&a, &b]);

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
    crate::fixtures::exchange(&a, &b);

    assert_eq!(a.expect_json(["stats"])["cycles"].as_i64(), Some(2));

    a.expect_json(["close", &hist_a, &hist_b, "-r", "resolved"]);
    assert_eq!(a.expect_json(["stats"])["cycles"].as_i64(), Some(1));
    let human = a.cmd(["stats"]).run();
    human.assert_ok();
    assert!(
        human.stdout.contains("1 dependency cycle(s)"),
        "{}",
        human.stdout
    );

    a.expect_json(["close", &child, "-r", "unwedged"]);
    assert_eq!(a.expect_json(["stats"])["cycles"].as_i64(), Some(0));
}

#[test]
fn stats_reports_unpublished_error_on_conflicting_coordination_remote() {
    let (sandbox, a) = crate::tracker("a");
    a.create("Tracked task");
    add_coord(&sandbox, &a);
    a.expect_json(["sync", "--remote", "coord"]);
    std::fs::write(
        a.checkout().join(".beadroll.json"),
        "{\"remote\": \"origin\"}\n",
    )
    .unwrap();

    let stats = a.expect_json(["stats"]);
    let err = unpublished_error(&stats);
    assert!(err.contains("coordinates through"), "{err:?}");

    let human = a.cmd(["stats"]).run();
    human.assert_ok();
    assert!(
        human.stdout.contains("unpublished count unavailable"),
        "{}",
        human.stdout
    );

    let listed = a.run_json(["list"]);
    assert_eq!(
        listed.returncode(),
        0,
        "read commands must remain usable with conflicting remote: {}",
        listed.stderr
    );
}

#[test]
fn stats_reports_unpublished_error_on_truncated_meta_with_explicit_remote() {
    let (_sandbox, a) = crate::tracker("a");
    a.create("Published task");
    a.expect_json(["sync"]);

    std::fs::write(workspace_dir(&a).join("meta.json"), "").unwrap();

    let stats = a.cmd(["stats"]).env("BEAD_REMOTE", "origin").expect_json();
    unpublished_error(&stats);
}
