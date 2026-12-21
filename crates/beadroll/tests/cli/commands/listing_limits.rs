use beadroll_test_support::{Machine, Sandbox, json, json_record};

use super::fixtures::{lines, local_tracker, record};

fn not_shown(count: usize, kind: &str) -> String {
    let (plural, pronoun) = if count == 1 {
        ("", "it")
    } else {
        ("s", "them")
    };
    format!("{count} {kind}{plural} not shown (--limit 0 shows {pronoun})")
}

fn with_open_issues(count: usize) -> (Sandbox, Machine) {
    let (sandbox, a) = local_tracker("a");
    let records: String = (1..=count)
        .map(|n| {
            json_record(&record(
                &format!("ex-{n}"),
                &format!("issue {n}"),
                json!({}),
            ))
        })
        .collect();
    let src = sandbox.root().join("issues.jsonl");
    std::fs::write(&src, records).unwrap();
    a.bead(["import", src.to_str().expect("a path")]);
    (sandbox, a)
}

#[test]
fn a_list_cut_short_by_its_limit_says_how_many_it_left_out() {
    let (_sandbox, a) = with_open_issues(52);
    let page = lines(&a, &["list"]);
    assert_eq!(page.len(), 51, "{page:#?}");
    assert_eq!(page.last(), Some(&not_shown(2, "issue")));
    let page = lines(&a, &["list", "--limit", "51"]);
    assert_eq!(
        page.last().map(String::as_str),
        Some("1 issue not shown (--limit 0 shows it)")
    );
    for args in [&["list", "--limit", "0"][..], &["list", "--limit", "52"]] {
        let all = lines(&a, args);
        assert_eq!(all.len(), 52, "{args:?}: {all:#?}");
        assert!(
            all.iter().all(|line| !line.contains("not shown")),
            "{args:?}"
        );
    }
    let none = lines(&a, &["list", "--limit", "-52"]);
    assert_eq!(none, [not_shown(52, "issue")]);
    let listed = a.list(&[]);
    assert_eq!(
        listed["issues"].as_array().map(|items| items.len()),
        Some(50)
    );
    assert_eq!(listed["total"].as_i64(), Some(52));
    assert_eq!(listed["has_more"].as_bool(), Some(true));
    assert_eq!(a.expect_json(["count"]), json!({"count": 52}));
}

#[test]
fn ready_stops_at_fifty_lines_and_gives_programs_every_issue() {
    let (_sandbox, a) = with_open_issues(52);
    let page = lines(&a, &["ready"]);
    assert_eq!(page.len(), 51, "{page:#?}");
    assert_eq!(page.last(), Some(&not_shown(2, "issue")));
    for args in [&["ready", "--limit", "0"][..], &["ready", "--limit", "52"]] {
        assert_eq!(lines(&a, args).len(), 52, "{args:?}");
    }
    let ready = a.expect_json(["ready"]);
    assert_eq!(ready.as_array().map(|items| items.len()), Some(52));
}

#[test]
fn ready_and_log_cut_short_by_their_limit_say_how_many_they_left_out() {
    let (_sandbox, a) = with_open_issues(3);
    let ready = lines(&a, &["ready", "--limit", "1"]);
    assert_eq!(ready.len(), 2, "{ready:#?}");
    assert_eq!(ready.last(), Some(&not_shown(2, "issue")));
    let ready = a.expect_json(["ready", "--limit", "1"]);
    assert_eq!(ready.as_array().map(|items| items.len()), Some(1));
    let all = lines(&a, &["ready"]);
    assert!(
        all.iter().all(|line| !line.contains("not shown")),
        "{all:#?}"
    );

    let events = a.expect_json(["log", "--limit", "0"]);
    let events = events.as_array().map_or(0, |items| items.len());
    assert!(events > 2, "{events} events");
    let log = lines(&a, &["log", "--limit", "2"]);
    assert_eq!(log.len(), 3, "{log:#?}");
    assert_eq!(log.last(), Some(&not_shown(events - 2, "earlier event")));
    let log = a.expect_json(["log", "--limit", "2"]);
    assert_eq!(log.as_array().map(|items| items.len()), Some(2));
    let log = lines(&a, &["log", "--limit", "-1"]);
    assert_eq!(
        log.last().map(String::as_str),
        Some("1 earlier event not shown (--limit 0 shows it)")
    );
    let all = lines(&a, &["log", "--limit", "0"]);
    assert_eq!(all.len(), events, "{all:#?}");
    let none = lines(&a, &["log", "--limit", &format!("-{events}")]);
    assert_eq!(none, [not_shown(events, "event")]);
}
