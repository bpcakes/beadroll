use beadroll_test_support::{Json, Machine, json_ids};

use super::fixtures::{create, machine};

#[test]
fn search_snippets_preserve_match_after_expanding_unicode_case_fold() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "uni");
    let description = format!("{}target_phrase_here", "İ".repeat(100));
    let uni_issue = create(&m, &["Unicode case fold", "-d", &description]);

    let hits = m
        .bead(["search", "target_phrase_here", "--snippets"])
        .unwrap();
    let arr = hits.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{hits:?}");
    assert_eq!(arr[0]["id"].as_str(), Some(uni_issue.as_str()));
    let snippet = arr[0]["matches"][0]["snippet"].as_str().unwrap();
    assert!(
        snippet.contains("target_phrase_here"),
        "snippet must preserve match after expanding Unicode case-folding: {snippet:?}"
    );
}

#[test]
fn search_matches_greek_final_sigma_with_snippets() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "greek");
    let greek = create(&m, &["ΟΣ"]);

    let greek_hits = m.bead(["search", "ΟΣ", "--snippets"]).unwrap();
    let arr = greek_hits.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{greek_hits:?}");
    assert_eq!(arr[0]["id"].as_str(), Some(greek.as_str()));
    assert_eq!(arr[0]["matches"][0]["snippet"].as_str(), Some("ΟΣ"));
}

#[test]
fn search_limit_reports_omitted_matches_and_keeps_json_snippets() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "limit");
    let c1 = create(&m, &["Common alpha", "-p", "0", "-d", "common_term alpha"]);
    let _c2 = create(&m, &["Common beta", "-p", "1", "-d", "common_term beta"]);
    let _c3 = create(&m, &["Common gamma", "-p", "2", "-d", "common_term gamma"]);

    let human = m.cmd(["search", "common_term", "--limit", "1"]).run();
    human.assert_ok();
    assert!(human.stdout.contains(&c1), "{}", human.stdout);
    assert!(
        human.stdout.contains("2 matches not shown"),
        "{}",
        human.stdout
    );

    let limited = m.bead(["search", "common_term", "--limit", "1"]).unwrap();
    let limited_arr = limited.as_array().unwrap();
    assert_eq!(limited_arr.len(), 1, "{limited:?}");
    assert_eq!(limited_arr[0]["id"].as_str(), Some(c1.as_str()));
    assert!(
        !limited_arr[0]["matches"].as_array().unwrap().is_empty(),
        "retained JSON hit must still carry matches: {limited:?}"
    );
}

#[test]
fn blocked_scopes_results_to_subtree() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "blk");
    let blk = create(&m, &["Subtree blocker"]);
    let sub_root = create(&m, &["Scoped root"]);
    let sub_child = create(&m, &["Scoped child", "--parent", &sub_root]);
    m.bead(["dep", "add", &sub_root, &blk]).unwrap();
    let other_blk = create(&m, &["Other blocker"]);
    let other_task = create(&m, &["Other blocked"]);
    m.bead(["dep", "add", &other_task, &other_blk]).unwrap();

    let blocked = m.bead(["blocked", &sub_root]).unwrap();
    let blocked_ids = json_ids(&blocked);
    assert_eq!(blocked_ids.len(), 2, "{blocked:?}");
    assert!(blocked_ids.contains(&sub_root) && blocked_ids.contains(&sub_child));
    assert!(!blocked_ids.contains(&other_task));
}

#[test]
fn search_epic_includes_root_and_descendants() {
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "srch");
    let epic = create(&m, &["OAuth epic root", "-t", "epic"]);
    let child = create(&m, &["OAuth child step", "--parent", &epic]);
    let leaf = create(&m, &["OAuth solo leaf"]);
    let _outside = create(&m, &["OAuth outside"]);

    let epic_hits = json_ids(&m.bead(["search", "OAuth", "--epic", &epic]).unwrap());
    assert_eq!(epic_hits, [epic.as_str(), child.as_str()]);

    let leaf_hits = json_ids(&m.bead(["search", "OAuth", "--epic", &leaf]).unwrap());
    assert_eq!(leaf_hits, [leaf.as_str()]);
}

#[test]
fn list_filters_and_pagination_cover_ownership_conflicts_subtree_and_offset() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "list-a");
    let b = Machine::new(&sandbox, "list-b");

    let epic = create(&a, &["Subtree root", "-t", "epic", "-p", "0"]);
    let mine = create(&a, &["Held by me", "--parent", &epic, "-p", "1"]);
    let peer = create(&a, &["Held by peer", "--parent", &epic, "-p", "2"]);
    let free = create(&a, &["Free outside", "-p", "3"]);
    a.bead(["sync"]).unwrap();
    b.bead(["sync"]).unwrap();

    a.bead(["claim", &mine, "--actor", "me"]).unwrap();
    a.bead(["claim", &peer, "--actor", "other"]).unwrap();
    a.bead(["update", &free, "-t", "bug", "--offline"]).unwrap();
    b.bead(["update", &free, "-t", "feature", "--offline"])
        .unwrap();
    a.bead(["sync"]).unwrap();
    b.bead(["sync"]).unwrap();
    a.bead(["sync"]).unwrap();

    let mine_res = a.bead(["list", "--mine", "--actor", "me"]).unwrap();
    assert_eq!(
        json_ids(&mine_res["issues"]),
        [mine.as_str()],
        "{mine_res:?}"
    );

    let unclaimed_res = a.bead(["list", "--unclaimed"]).unwrap();
    let unclaimed_ids = json_ids(&unclaimed_res["issues"]);
    assert_eq!(
        unclaimed_ids,
        [epic.as_str(), free.as_str()],
        "{unclaimed_res:?}"
    );

    let conflicted_res = a.bead(["list", "--conflicted"]).unwrap();
    assert_eq!(
        json_ids(&conflicted_res["issues"]),
        [free.as_str()],
        "{conflicted_res:?}"
    );

    let subtree_res = a.bead(["list", "--subtree", &epic]).unwrap();
    assert_eq!(
        json_ids(&subtree_res["issues"]),
        [epic.as_str(), mine.as_str(), peer.as_str()],
        "{subtree_res:?}"
    );
    let leaf_subtree = a.bead(["list", "--subtree", &free]).unwrap();
    assert_eq!(
        json_ids(&leaf_subtree["issues"]),
        [free.as_str()],
        "{leaf_subtree:?}"
    );

    let page1 = a.bead(["list", "--offset", "1", "--limit", "2"]).unwrap();
    assert_eq!(
        json_ids(&page1["issues"]),
        [mine.as_str(), peer.as_str()],
        "{page1:?}"
    );
    assert_eq!(page1["total"].as_i64(), Some(4));
    assert_eq!(page1["offset"].as_i64(), Some(1));
    assert_eq!(page1["has_more"], Json::Bool(true));

    let page2 = a.bead(["list", "--offset", "2", "--limit", "2"]).unwrap();
    assert_eq!(
        json_ids(&page2["issues"]),
        [peer.as_str(), free.as_str()],
        "{page2:?}"
    );
    assert_eq!(page2["offset"].as_i64(), Some(2));
    assert_eq!(page2["has_more"], Json::Bool(false));
}
