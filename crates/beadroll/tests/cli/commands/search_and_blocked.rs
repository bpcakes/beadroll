use beadroll_test_support::{Json, Machine, json, json_ids};

use super::fixtures::local_tracker;

#[test]
fn search_snippets_preserve_match_after_expanding_unicode_case_fold() {
    let (_sandbox, m) = local_tracker("uni");
    let description = format!("{}target_phrase_here", "İ".repeat(100));
    let uni_issue = m.create_with("Unicode case fold", &["-d", &description]);

    let hits = m.expect_json(["search", "target_phrase_here", "--snippets"]);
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
    let (_sandbox, m) = local_tracker("greek");
    let greek = m.create("ΟΣ");

    let greek_hits = m.expect_json(["search", "ΟΣ", "--snippets"]);
    let arr = greek_hits.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{greek_hits:?}");
    assert_eq!(arr[0]["id"].as_str(), Some(greek.as_str()));
    assert_eq!(arr[0]["matches"][0]["snippet"].as_str(), Some("ΟΣ"));
}

#[test]
fn search_keeps_field_order_and_original_comment_indices_when_capping_snippets() {
    let (_sandbox, m) = local_tracker("search");
    let key = m.create_with("Scope title", &["-d", "scope description"]);
    for text in ["preface", "scope first", "scope last"] {
        m.expect_json(["comments", "add", &key, text]);
    }

    let hits = m.expect_json(["search", "scope"]);
    assert_eq!(
        hits[0]["matches"],
        json!([
            {"field": "title", "snippet": "Scope title"},
            {"field": "description", "snippet": "scope description"},
            {"field": "comment[1]", "snippet": "scope first"}
        ])
    );
    let last = m.expect_json(["search", "last"]);
    assert_eq!(
        last[0]["matches"],
        json!([{"field":"comment[2]", "snippet":"scope last"}])
    );
}

#[test]
fn search_limit_reports_omitted_matches_and_keeps_json_snippets() {
    let (_sandbox, m) = local_tracker("limit");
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

    let limited = m.expect_json(["search", "common_term", "--limit", "1"]);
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
    let (_sandbox, m) = local_tracker("blk");
    let blk = m.create("Subtree blocker");
    let sub_root = m.create("Scoped root");
    let sub_child = m.create_with("Scoped child", &["--parent", &sub_root]);
    m.expect_json(["dep", "add", &sub_root, &blk]);
    let other_blk = m.create("Other blocker");
    let other_task = m.create("Other blocked");
    m.expect_json(["dep", "add", &other_task, &other_blk]);

    let blocked = m.expect_json(["blocked", &sub_root]);
    let blocked_ids = json_ids(&blocked);
    assert_eq!(blocked_ids.len(), 2, "{blocked:?}");
    assert!(blocked_ids.contains(&sub_root) && blocked_ids.contains(&sub_child));
    assert!(!blocked_ids.contains(&other_task));
}

#[test]
fn search_epic_includes_root_and_descendants() {
    let (_sandbox, m) = local_tracker("srch");
    let epic = m.create_with("OAuth epic root", &["-t", "epic"]);
    let child = m.create_with("OAuth child step", &["--parent", &epic]);
    let leaf = m.create("OAuth solo leaf");
    let _outside = m.create("OAuth outside");

    let epic_hits = json_ids(&m.expect_json(["search", "OAuth", "--epic", &epic]));
    assert_eq!(epic_hits, [epic.as_str(), child.as_str()]);

    let leaf_hits = json_ids(&m.expect_json(["search", "OAuth", "--epic", &leaf]));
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
    a.expect_json(["sync"]);
    b.expect_json(["sync"]);

    a.expect_json(["claim", &mine, "--actor", "me"]);
    a.expect_json(["claim", &peer, "--actor", "other"]);
    a.expect_json(["update", &free, "-t", "bug", "--offline"]);
    b.expect_json(["update", &free, "-t", "feature", "--offline"]);
    crate::fixtures::exchange(&a, &b);

    let check = |options: &[&str], expected: &[&str]| {
        let listed = a.list(options);
        assert_eq!(
            json_ids(&listed["issues"]),
            expected,
            "{options:?} {listed:?}"
        );
        listed
    };
    check(&["--mine", "--actor", "me"], &[&mine]);
    check(&["--unclaimed"], &[&epic, &free]);
    check(&["--conflicted"], &[&free]);
    check(&["--subtree", &epic], &[&epic, &mine, &peer]);
    check(&["--subtree", &free], &[&free]);

    for (offset, expected, more) in [
        (1, [mine.as_str(), peer.as_str()], true),
        (2, [peer.as_str(), free.as_str()], false),
    ] {
        let page = check(
            &["--offset", &offset.to_string(), "--limit", "2"],
            &expected,
        );
        assert_eq!(page["total"].as_i64(), Some(4), "{page:?}");
        assert_eq!(page["offset"].as_i64(), Some(offset), "{page:?}");
        assert_eq!(page["has_more"], Json::Bool(more), "{page:?}");
    }
}

#[test]
fn mine_counts_an_offline_claim_until_someone_else_holds_the_issue() {
    let (sandbox, a) = crate::tracker("mine-a");
    let b = Machine::new(&sandbox, "mine-b");
    let contested = a.create("Claimed by both");
    a.expect_json(["sync"]);
    b.expect_json(["sync"]);
    let mine = |machine: &Machine| json_ids(&machine.list(&["--mine"])["issues"]);

    a.expect_json(["claim", &contested, "--offline"]);
    assert_eq!(mine(&a), [contested.as_str()]);

    b.expect_json(["claim", &contested]);
    a.expect_json(["sync"]);
    assert!(mine(&a).is_empty(), "{:?}", a.show(&contested));
    assert_eq!(a.expect_json(["count", "--mine"]), json!({"count": 0}));
    assert_eq!(mine(&b), [contested.as_str()]);
}
