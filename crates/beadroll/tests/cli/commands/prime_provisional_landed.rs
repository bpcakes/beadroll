use beadroll_test_support::{Json, Machine, json, json_find, json_ids, json_line};

use super::claims_git::merge_no_ff;
use super::fixtures::empty_commit;

fn seed_merged_and_wip_branches(a: &Machine) -> (String, String) {
    a.git(&["checkout", "-q", "-b", "feat/old", "main"]);
    empty_commit(a.checkout(), "merged work");
    let old_commit = a.git(&["rev-parse", "HEAD"]);
    let merge_old = merge_no_ff(a, "feat/old");

    a.git(&["checkout", "-q", "-b", "feat/wip", "main"]);
    empty_commit(a.checkout(), "unfinished wip after merge");
    a.git(&["checkout", "-q", "main"]);

    (old_commit, merge_old)
}

#[test]
fn prime_attributes_provisional_merge_by_claim_id_across_claim_orders() {
    let (_sandbox, a) = crate::this_build_tracker("a");
    let reader_first = a.create("Reader merged, sibling wip");
    let sibling_first = a.create("Sibling wip, reader merged");
    let sibling_merged = a.create("Reader wip, sibling merged");
    let (old_commit, merge_old) = seed_merged_and_wip_branches(&a);

    // Reader claims offline on merged feat/old, then thread-b claims offline on feat/wip.
    a.git(&["checkout", "-q", "feat/old"]);
    a.cmd(["claim", &reader_first, "--offline"])
        .thread("reader")
        .expect_json();
    a.git(&["checkout", "-q", "feat/wip"]);
    a.cmd(["claim", &reader_first, "--offline"])
        .thread("thread-b")
        .expect_json();

    // Swapped order: thread-b claims offline on feat/wip first, then reader on feat/old.
    a.cmd(["claim", &sibling_first, "--offline"])
        .thread("thread-b")
        .expect_json();
    a.git(&["checkout", "-q", "feat/old"]);
    a.cmd(["claim", &sibling_first, "--offline"])
        .thread("reader")
        .expect_json();

    // Reader claims offline on feat/wip, then thread-b claims offline on merged feat/old.
    a.git(&["checkout", "-q", "feat/wip"]);
    a.cmd(["claim", &sibling_merged, "--offline"])
        .thread("reader")
        .expect_json();
    a.git(&["checkout", "-q", "feat/old"]);
    a.cmd(["claim", &sibling_merged, "--offline"])
        .thread("thread-b")
        .expect_json();
    a.git(&["checkout", "-q", "main"]);

    let doc = a.cmd(["prime", "--compact"]).thread("reader").expect_json();
    for key in [&reader_first, &sibling_first] {
        let elsewhere = json_find(&doc["held_by_other_threads"], "id", key);
        assert_eq!(elsewhere["state"].as_str(), Some("provisional"));
        assert_eq!(elsewhere["branch"].as_str(), Some("feat/wip"));
        assert_eq!(elsewhere["merged"].as_bool(), Some(false));
        assert!(elsewhere.get("merge_commit").is_none(), "{elsewhere:?}");

        let merged = json_find(&doc["merged_not_closed"], "id", key);
        assert_eq!(merged["branch"].as_str(), Some("feat/old"));
        assert_eq!(merged["commit"].as_str(), Some(old_commit.as_str()));
        assert_eq!(merged["merge_commit"].as_str(), Some(merge_old.as_str()));
    }

    let elsewhere_merged = json_find(&doc["held_by_other_threads"], "id", &sibling_merged);
    assert_eq!(elsewhere_merged["branch"].as_str(), Some("feat/old"));
    assert_eq!(elsewhere_merged["merged"].as_bool(), Some(true));
    assert_eq!(
        elsewhere_merged["merge_commit"].as_str(),
        Some(merge_old.as_str())
    );

    let human = a.cmd(["prime", "--compact"]).thread("reader").run();
    human.assert_ok();
    let held_line = human
        .stdout
        .lines()
        .find(|line| line.starts_with("Held by other threads "))
        .expect("elsewhere line");
    let merged_line = human
        .stdout
        .lines()
        .find(|line| line.starts_with("Merged into the default branch, not closed: "))
        .expect("merged line");

    for key in [&reader_first, &sibling_first] {
        assert!(held_line.contains(&format!("{key} (provisional, feat/wip, idle ")));
        assert!(merged_line.contains(&format!("{key} (feat/old)")));
    }
    assert!(held_line.contains(&format!(
        "{sibling_merged} (provisional, feat/old, merged, idle "
    )));
    assert!(!merged_line.contains(&sibling_merged));
}

#[test]
fn prime_keeps_unplaced_first_sibling_unmerged_while_surfacing_second_siblings_merge() {
    let (_sandbox, a) = crate::this_build_tracker("a");
    let unplaced_first = a.create("First sibling unplaced, second sibling merged");
    let (_, merge_old) = seed_merged_and_wip_branches(&a);

    a.git(&["checkout", "-q", "feat/old"]);
    let store = a.store();
    let workspace = store.file_name().unwrap().to_str().unwrap();
    let config_path = a.checkout().join(".beadroll.json");
    let had_config = std::fs::read(&config_path).ok();
    std::fs::write(
        &config_path,
        json_line(&json!({"workspace": workspace, "where": false})),
    )
    .unwrap();
    a.cmd(["claim", &unplaced_first, "--offline"])
        .thread("sib-unplaced")
        .expect_json();
    match had_config {
        Some(bytes) => std::fs::write(&config_path, bytes).unwrap(),
        None => std::fs::remove_file(&config_path).unwrap(),
    }
    a.cmd(["claim", &unplaced_first, "--offline"])
        .thread("sib-merged")
        .expect_json();
    a.git(&["checkout", "-q", "main"]);

    let doc = a
        .cmd(["prime", "--compact"])
        .thread("observer")
        .expect_json();
    let unplaced_row = json_find(&doc["held_by_other_threads"], "id", &unplaced_first);
    assert_eq!(unplaced_row["branch"], Json::Null, "{unplaced_row:?}");
    assert_eq!(unplaced_row["merged"].as_bool(), Some(false));
    assert!(unplaced_row.get("merge_commit").is_none());

    let unplaced_merged = json_find(&doc["merged_not_closed"], "id", &unplaced_first);
    assert_eq!(unplaced_merged["branch"].as_str(), Some("feat/old"));
    assert_eq!(
        unplaced_merged["merge_commit"].as_str(),
        Some(merge_old.as_str())
    );

    let human = a.cmd(["prime", "--compact"]).thread("observer").run();
    human.assert_ok();
    let obs_merged = human
        .stdout
        .lines()
        .find(|line| line.starts_with("Merged into the default branch, not closed: "))
        .expect("observer merged line");
    assert!(obs_merged.contains(&format!("{unplaced_first} (feat/old)")));
}

#[test]
fn prime_top_ready_ignores_surviving_provisional_claim_after_reopen() {
    let (_sandbox, a) = crate::this_build_tracker("a");
    let post_reopen = a.create_with("Post-reopen surviving provisional", &["-p", "1"]);
    let (_, _) = seed_merged_and_wip_branches(&a);

    a.git(&["checkout", "-q", "feat/old"]);
    a.cmd(["claim", &post_reopen, "--offline"])
        .thread("worker")
        .expect_json();
    a.cmd(["reopen", &post_reopen])
        .thread("worker")
        .expect_json();
    a.cmd(["comments", "add", &post_reopen, "note on old branch"])
        .thread("worker")
        .expect_json();
    a.git(&["checkout", "-q", "main"]);

    let prime_reopen = a
        .cmd(["prime", "--compact"])
        .thread("observer")
        .expect_json();
    let top_row = json_find(&prime_reopen["top_ready"], "id", &post_reopen);
    assert!(top_row.get("landed").is_none(), "{top_row:?}");
    let prime_reopen_human = a.cmd(["prime", "--compact"]).thread("observer").run();
    prime_reopen_human.assert_ok();
    let top_line = prime_reopen_human
        .stdout
        .lines()
        .find(|line| line.starts_with("Top ready: "))
        .expect("top ready line");
    assert!(!top_line.contains("[landed]"), "{top_line}");

    let ready_reopen = a.expect_json(["ready"]);
    assert!(
        json_find(&ready_reopen, "id", &post_reopen)
            .get("landed")
            .is_none(),
        "{ready_reopen:?}"
    );
    let claimed_reopen = a.cmd(["claim", "--next"]).thread("taker").expect_json();
    assert_eq!(json_ids(&claimed_reopen), [post_reopen.as_str()]);
}

#[test]
fn prime_ready_and_claim_next_agree_on_confirmed_release_with_concurrent_provisional_claim() {
    let (sandbox, a) = crate::this_build_tracker("a");
    let b = crate::this_build(&sandbox, "b").synced();
    let surviving_prov = a.create_with("Confirmed wip with surviving provisional", &["-p", "1"]);
    let concurrent_rel = a.create_with(
        "Confirmed wip with concurrent offline release",
        &["-p", "2"],
    );
    let (_, _) = seed_merged_and_wip_branches(&a);
    a.git(&["push", "-q", "origin", "main", "feat/old", "feat/wip"]);
    b.git(&["fetch", "-q", "origin"]);
    b.git(&["checkout", "-q", "-b", "feat/old", "origin/feat/old"]);
    b.git(&["checkout", "-q", "main"]);
    b.sync();

    for key in [&surviving_prov, &concurrent_rel] {
        a.git(&["checkout", "-q", "feat/wip"]);
        a.cmd(["claim", key]).thread("owner-a").expect_json();
        b.git(&["checkout", "-q", "feat/old"]);
        b.cmd(["claim", key, "--offline"])
            .thread("peer-b")
            .expect_json();
        a.cmd(["release", key]).thread("owner-a").expect_json();
    }
    a.git(&["checkout", "-q", "main"]);
    b.sync();
    a.sync();

    let prime_b = b
        .cmd(["prime", "--compact"])
        .thread("observer-b")
        .expect_json();
    assert!(
        json_find(&prime_b["top_ready"], "id", &surviving_prov)
            .get("landed")
            .is_none(),
        "{prime_b:?}"
    );
    let ready_b = b.expect_json(["ready"]);
    assert!(
        json_find(&ready_b, "id", &surviving_prov)
            .get("landed")
            .is_none(),
        "{ready_b:?}"
    );
    let claimed_surviving = a.cmd(["claim", "--next"]).thread("taker2").expect_json();
    assert_eq!(json_ids(&claimed_surviving), [surviving_prov.as_str()]);

    // peer-b releases its concurrent offline claim on feat/old after syncing rA.
    b.cmd(["release", &concurrent_rel])
        .thread("peer-b")
        .expect_json();
    b.git(&["checkout", "-q", "main"]);
    a.sync();

    let ready_after = a.expect_json(["ready"]);
    assert!(
        json_find(&ready_after, "id", &concurrent_rel)
            .get("landed")
            .is_none(),
        "{ready_after:?}"
    );
    let prime_after = a
        .cmd(["prime", "--compact"])
        .thread("observer")
        .expect_json();
    assert!(
        json_find(&prime_after["top_ready"], "id", &concurrent_rel)
            .get("landed")
            .is_none(),
        "{prime_after:?}"
    );
    assert!(!json_ids(&prime_after["merged_not_closed"]).contains(&concurrent_rel));
    let claimed_after = a.cmd(["claim", "--next"]).thread("taker3").expect_json();
    assert_eq!(json_ids(&claimed_after), [concurrent_rel.as_str()]);
}
