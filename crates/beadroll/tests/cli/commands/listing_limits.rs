//! A listing its `--limit` cut short says so in its text: how many it left out and how to see
//! them, where it used to show the page as though it were the whole list (roll-otwh).

use beadroll_test_support::{Machine, Sandbox, json, json_line};

use super::fixtures::{machine, ok, record};

/// The note that ends a listing which left `count` of a `kind` out.
fn not_shown(count: usize, kind: &str) -> String {
    let (plural, pronoun) = if count == 1 {
        ("", "it")
    } else {
        ("s", "them")
    };
    format!("{count} {kind}{plural} not shown (--limit 0 shows {pronoun})")
}

/// A machine whose tracker holds `count` open issues nobody holds, imported in one command.
fn with_open_issues(sandbox: &Sandbox, count: usize) -> Machine {
    let a = machine(sandbox, "a");
    let records: String = (1..=count)
        .map(|n| {
            json_line(&record(
                &format!("ex-{n}"),
                &format!("issue {n}"),
                json!({}),
            )) + "\n"
        })
        .collect();
    let src = sandbox.root().join("issues.jsonl");
    std::fs::write(&src, records).unwrap();
    a.bead(["import", src.to_str().expect("a path")]);
    a
}

/// The lines `bead ARGS` printed on `machine`.
fn lines(machine: &Machine, args: &[&str]) -> Vec<String> {
    ok(machine, args).lines().map(str::to_owned).collect()
}

/// A bare `bead list` past its default of fifty ends with how many more there are, one left out
/// in the singular, and a limit that leaves every issue out says that alone rather than that there
/// are none; a list that shows every issue says nothing more; and `--json` is as it was, the page
/// with its `total` and `has_more`.
#[test]
fn a_list_cut_short_by_its_limit_says_how_many_it_left_out() {
    let sandbox = crate::sandbox();
    let a = with_open_issues(&sandbox, 52);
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
    // a limit that leaves every issue out says so alone, not that there are none
    let none = lines(&a, &["list", "--limit", "-52"]);
    assert_eq!(none, [not_shown(52, "issue")]);
    let listed = a.bead(["list"]).expect("a list");
    assert_eq!(
        listed["issues"].as_array().map(|items| items.len()),
        Some(50)
    );
    assert_eq!(listed["total"].as_i64(), Some(52));
    assert_eq!(listed["has_more"].as_bool(), Some(true));
}

/// `bead ready --limit N` says how many ready issues it left out, and `bead log`, which shows the
/// last thirty events unless told otherwise, how many earlier ones; neither changes its `--json`.
#[test]
fn ready_and_log_cut_short_by_their_limit_say_how_many_they_left_out() {
    let sandbox = crate::sandbox();
    let a = with_open_issues(&sandbox, 3);
    let ready = lines(&a, &["ready", "--limit", "1"]);
    assert_eq!(ready.len(), 2, "{ready:#?}");
    assert_eq!(ready.last(), Some(&not_shown(2, "issue")));
    let ready = a.bead(["ready", "--limit", "1"]).expect("ready");
    assert_eq!(ready.as_array().map(|items| items.len()), Some(1));
    let all = lines(&a, &["ready"]);
    assert!(
        all.iter().all(|line| !line.contains("not shown")),
        "{all:#?}"
    );

    let events = a.bead(["log", "--limit", "0"]).expect("a log");
    let events = events.as_array().map_or(0, |items| items.len());
    assert!(events > 2, "{events} events");
    let log = lines(&a, &["log", "--limit", "2"]);
    assert_eq!(log.len(), 3, "{log:#?}");
    assert_eq!(log.last(), Some(&not_shown(events - 2, "earlier event")));
    let log = a.bead(["log", "--limit", "2"]).expect("a log");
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
