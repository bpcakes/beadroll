use beadroll_test_support::{Json, Machine, json, json_ids};

#[test]
fn search_snippets_preserve_match_after_expanding_unicode_case_fold() {
    let (_sandbox, m) = crate::tracker("uni");
    let description = format!("{}target_phrase_here", "İ".repeat(100));
    let uni_issue = m.create_with("Unicode case fold", &["-d", &description]);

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
    let (_sandbox, m) = crate::tracker("greek");
    let greek = m.create("ΟΣ");

    let greek_hits = m.bead(["search", "ΟΣ", "--snippets"]).unwrap();
    let arr = greek_hits.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{greek_hits:?}");
    assert_eq!(arr[0]["id"].as_str(), Some(greek.as_str()));
    assert_eq!(arr[0]["matches"][0]["snippet"].as_str(), Some("ΟΣ"));
}

#[test]
fn search_keeps_field_order_and_original_comment_indices_when_capping_snippets() {
    let (_sandbox, m) = crate::tracker("search");
    let key = m.create_with("Scope title", &["-d", "scope description"]);
    for text in ["preface", "scope first", "scope last"] {
        m.bead(["comments", "add", &key, text]).unwrap();
    }

    let hits = m.bead(["search", "scope"]).unwrap();
    assert_eq!(
        hits[0]["matches"],
        json!([
            {"field": "title", "snippet": "Scope title"},
            {"field": "description", "snippet": "scope description"},
            {"field": "comment[1]", "snippet": "scope first"}
        ])
    );
    let last = m.bead(["search", "last"]).unwrap();
    assert_eq!(
        last[0]["matches"],
        json!([{"field":"comment[2]", "snippet":"scope last"}])
    );
}

#[test]
fn search_limit_reports_omitted_matches_and_keeps_json_snippets() {
    let (_sandbox, m) = crate::tracker("limit");
    let c1 = m.create_with("Common alpha", &["-p", "0", "-d", "common_term alpha"]);
    let _c2 = m.create_with("Common beta", &["-p", "1", "-d", "common_term beta"]);
    let _c3 = m.create_with("Common gamma", &["-p", "2", "-d", "common_term gamma"]);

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
    let (_sandbox, m) = crate::tracker("blk");
    let blk = m.create("Subtree blocker");
    let sub_root = m.create("Scoped root");
    let sub_child = m.create_with("Scoped child", &["--parent", &sub_root]);
    m.bead(["dep", "add", &sub_root, &blk]).unwrap();
    let other_blk = m.create("Other blocker");
    let other_task = m.create("Other blocked");
    m.bead(["dep", "add", &other_task, &other_blk]).unwrap();

    let blocked = m.bead(["blocked", &sub_root]).unwrap();
    let blocked_ids = json_ids(&blocked);
    assert_eq!(blocked_ids.len(), 2, "{blocked:?}");
    assert!(blocked_ids.contains(&sub_root) && blocked_ids.contains(&sub_child));
    assert!(!blocked_ids.contains(&other_task));
}

#[test]
fn search_epic_includes_root_and_descendants() {
    let (_sandbox, m) = crate::tracker("srch");
    let epic = m.create_with("OAuth epic root", &["-t", "epic"]);
    let child = m.create_with("OAuth child step", &["--parent", &epic]);
    let leaf = m.create("OAuth solo leaf");
    let _outside = m.create("OAuth outside");

    let epic_hits = json_ids(&m.bead(["search", "OAuth", "--epic", &epic]).unwrap());
    assert_eq!(epic_hits, [epic.as_str(), child.as_str()]);

    let leaf_hits = json_ids(&m.bead(["search", "OAuth", "--epic", &leaf]).unwrap());
    assert_eq!(leaf_hits, [leaf.as_str()]);
}

#[test]
fn list_filters_and_pagination_cover_ownership_conflicts_subtree_and_offset() {
    let (sandbox, a) = crate::tracker("list-a");
    let b = Machine::new(&sandbox, "list-b");

    let epic = a.create_with("Subtree root", &["-t", "epic", "-p", "0"]);
    let mine = a.create_with("Held by me", &["--parent", &epic, "-p", "1"]);
    let peer = a.create_with("Held by peer", &["--parent", &epic, "-p", "2"]);
    let free = a.create_with("Free outside", &["-p", "3"]);
    a.bead(["sync"]).unwrap();
    b.bead(["sync"]).unwrap();

    a.bead(["claim", &mine, "--actor", "me"]).unwrap();
    a.bead(["claim", &peer, "--actor", "other"]).unwrap();
    a.bead(["update", &free, "-t", "bug", "--offline"]).unwrap();
    b.bead(["update", &free, "-t", "feature", "--offline"])
        .unwrap();
    crate::fixtures::exchange(&a, &b);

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
