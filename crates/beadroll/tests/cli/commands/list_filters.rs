//! `list`'s filters: an issue matches `--parent` through any of its parents, and a status no
//! issue can have is refused, never answered "No issues".

use beadroll_test_support::{Machine, code, json, json_ids, json_lines, parse_json, printed_id};

use super::fixtures::{machine, record};

/// The statuses `list --status` takes whatever the tracker holds, as its refusal lists them.
const TAKEN: &str = "open, in_progress, blocked, deferred, closed or tombstone";

/// `bead ARGS` refused as invalid in text and in JSON, nothing listed: the message, which both
/// give.
fn refused(machine: &Machine, args: &[&str]) -> String {
    let human = machine.run(args);
    assert_eq!(human.returncode(), 1, "{args:?}: {human:?}");
    assert!(human.stdout.is_empty(), "{args:?}: {human:?}");
    let json = machine.run(args.iter().copied().chain(["--json"]));
    assert_eq!(json.returncode(), 1, "{args:?}: {json:?}");
    assert!(json.stdout.is_empty(), "{args:?}: {json:?}");
    assert_eq!(code(&json), "VALIDATION", "{args:?}");
    let error = parse_json(&json.stderr).expect("a structured error");
    let message = error["error"]["message"].as_str().expect("a message");
    assert_eq!(human.stderr.trim_end(), format!("Error: {message}"));
    message.to_owned()
}

/// The ids `bead list ARGS` answers, sorted.
fn listed(machine: &Machine, args: &[&str]) -> Vec<String> {
    let answer = machine.bead(["list"].into_iter().chain(args.iter().copied()));
    let mut ids = json_ids(&answer.expect("a list")["issues"]);
    ids.sort();
    ids
}

/// E11: --parent must match any parent represented in the issue's dependency set.
#[test]
fn parent_filter_matches_every_direct_parent() {
    let sandbox = crate::sandbox();
    let machine = machine(&sandbox, "e11-parents");
    let first = printed_id(machine.bead(["create", "parent one"]));
    let second = printed_id(machine.bead(["create", "parent two"]));
    let child = printed_id(machine.bead(["create", "child"]));
    machine.bead(["dep", "add", &child, &first, "--type", "parent-child"]);
    machine.bead(["dep", "add", &child, &second, "--type", "parent-child"]);
    for parent in [&first, &second] {
        let result = machine
            .bead(["list", "--all", "--parent", parent, "--limit", "0"])
            .unwrap();
        let ids = json_ids(&result["issues"]);
        assert!(ids.contains(&child), "parent {parent}: {ids:?}");
    }
}

/// `--all` lifts only the default that leaves done issues out: a status named beside it still
/// filters, as it does without it.
#[test]
fn a_status_named_beside_all_still_filters() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let open = printed_id(a.bead(["create", "open one"]));
    let closed = printed_id(a.bead(["create", "closed one"]));
    a.bead(["close", &closed, "--reason", "done"]);
    for args in [
        &["list", "-s", "closed"][..],
        &["list", "-a", "-s", "closed"],
    ] {
        let listed = a.bead(args).expect("a list");
        assert_eq!(
            json_ids(&listed["issues"]),
            std::slice::from_ref(&closed),
            "{args:?}"
        );
    }
    let everything = a.bead(["list", "-a"]).expect("a list");
    let mut ids = json_ids(&everything["issues"]);
    ids.sort();
    let mut both = vec![open, closed];
    both.sort();
    assert_eq!(ids, both);
}

/// A status that is none bead sets, that no issue has and that is not `all` is a mistake: it is
/// refused with the statuses there are, in text and in JSON, where it used to answer "No issues"
/// as an empty tracker does.
#[test]
fn a_status_no_issue_can_have_is_refused_with_the_statuses_there_are() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    a.bead(["create", "open one"]);
    for flag in ["-s", "--status"] {
        assert_eq!(
            refused(&a, &["list", flag, "bogus"]),
            format!("unknown status 'bogus': --status takes {TAKEN}, or all for every status")
        );
    }
}

/// One value that is no status fails the filter whatever is given beside it: in a comma list,
/// in a repeated option, next to `all` and under `--all`.
#[test]
fn one_unknown_status_among_those_given_is_refused() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    a.bead(["create", "open one"]);
    for args in [
        &["list", "-s", "open,bogus"][..],
        &["list", "-s", "bogus,open"],
        &["list", "-s", "open", "-s", "bogus"],
        &["list", "--status", "open", "--status", "closed,bogus"],
        &["list", "-s", "all,bogus"],
        &["list", "-a", "-s", "bogus"],
    ] {
        let message = refused(&a, args);
        assert!(
            message.starts_with("unknown status 'bogus': "),
            "{args:?}: {message}"
        );
    }
}

/// A value that differs from a status by its case, its separators or a letter is answered with
/// the status it meant; one that is near none is answered with the list alone.
#[test]
fn a_near_miss_of_a_status_is_answered_with_the_one_it_meant() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    for (given, meant) in [
        ("in-progress", "in_progress"),
        ("Open", "open"),
        ("close", "closed"),
        ("ALL", "all"),
    ] {
        assert_eq!(
            refused(&a, &["list", "-s", given]),
            format!(
                "unknown status '{given}': --status takes {TAKEN}, or all for every status; \
                 did you mean {meant}?"
            )
        );
    }
    let far = refused(&a, &["list", "-s", "done"]);
    assert!(!far.contains("did you mean"), "{far}");
}

/// Every status bead sets filters as it did, alone, in a comma list and repeated, whether or not
/// an issue has it; `all` is every status, deleted issues included.
#[test]
fn every_status_bead_sets_and_all_still_filter() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let made = |title: &str| printed_id(a.bead(["create", title]));
    let open = made("open one");
    let claimed = made("claimed one");
    a.bead(["claim", &claimed]);
    let blocked = made("blocked one");
    a.bead(["update", &blocked, "--status", "blocked"]);
    let closed = made("closed one");
    a.bead(["close", &closed, "--reason", "done"]);
    let deleted = made("deleted one");
    a.bead(["delete", &deleted, "--reason", "a mistake"]);
    let sorted = |ids: &[&String]| {
        let mut ids: Vec<String> = ids.iter().map(|id| (*id).clone()).collect();
        ids.sort();
        ids
    };
    for (status, has) in [
        ("open", vec![&open]),
        ("in_progress", vec![&claimed]),
        ("blocked", vec![&blocked]),
        ("deferred", vec![]),
        ("closed", vec![&closed]),
        ("tombstone", vec![&deleted]),
        ("all", vec![&open, &claimed, &blocked, &closed, &deleted]),
        ("open,closed", vec![&open, &closed]),
        ("deferred,tombstone", vec![&deleted]),
    ] {
        assert_eq!(listed(&a, &["-s", status]), sorted(&has), "{status}");
    }
    assert_eq!(
        listed(&a, &["-s", "blocked", "--status", "in_progress"]),
        sorted(&[&claimed, &blocked])
    );
}

/// Beads tools write statuses of their own, which an import keeps: such a status is a filter
/// while an issue of the tracker has it, the refusal of another value lists it, and it is refused
/// as any unknown word is where no issue has it.
#[test]
fn a_status_of_another_tool_filters_while_an_issue_has_it() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    a.bead(["create", "open one"]);
    assert_eq!(
        refused(&a, &["list", "-s", "pinned"]),
        format!("unknown status 'pinned': --status takes {TAKEN}, or all for every status")
    );
    let source = sandbox.root().join("pinned.jsonl");
    let pinned = record("ex-pin", "Pinned", json!({"status": "pinned"}));
    std::fs::write(&source, json_lines(&[pinned])).expect("the Beads export");
    a.bead(["import", source.to_str().expect("a UTF-8 path")]);
    assert_eq!(listed(&a, &["-s", "pinned"]), ["ex-pin"]);
    assert_eq!(listed(&a, &["-s", "pinned,closed"]), ["ex-pin"]);
    let taken = "open, in_progress, blocked, deferred, closed, tombstone or pinned";
    assert_eq!(
        refused(&a, &["list", "-s", "pinned,bogus"]),
        format!("unknown status 'bogus': --status takes {taken}, or all for every status")
    );
    assert_eq!(
        refused(&a, &["list", "-s", "pined"]),
        format!(
            "unknown status 'pined': --status takes {taken}, or all for every status; \
             did you mean pinned?"
        )
    );
}

/// A blank `--status`, alone or after a comma, is no filter: `-s ''` and `-s ' '` list what plain
/// `list` does and `-s 'open,'` what `-s open` does, in text and in JSON, never a refusal.
#[test]
fn a_blank_status_is_no_filter() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let open = printed_id(a.bead(["create", "open one"]));
    let blocked = printed_id(a.bead(["create", "blocked one"]));
    a.bead(["update", &blocked, "--status", "blocked"]);
    let closed = printed_id(a.bead(["create", "closed one"]));
    a.bead(["close", &closed, "--reason", "done"]);
    // the default lists the blocked issue and leaves the closed one out, so no filter, `open`
    // alone, nothing matched and every status all answer differently
    let mut shown = vec![open.clone(), blocked.clone()];
    shown.sort();
    assert_eq!(listed(&a, &[]), shown);
    for (status, wanted) in [("", &shown), (" ", &shown), ("open,", &vec![open.clone()])] {
        assert_eq!(&listed(&a, &["-s", status]), wanted, "{status:?}");
        let human = a.run(["list", "-s", status]);
        assert_eq!(human.returncode(), 0, "{status:?}: {human:?}");
        for id in [&open, &blocked, &closed] {
            assert_eq!(
                human.stdout.contains(id.as_str()),
                wanted.contains(id),
                "{status:?} {id}: {human:?}"
            );
        }
    }
}

/// `-s deferred` names deferred issues, which `list` otherwise leaves out: they are listed without
/// `--deferred`.
#[test]
fn a_status_of_deferred_lists_deferred_issues() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let open = printed_id(a.bead(["create", "open one"]));
    let deferred = printed_id(a.bead(["create", "deferred one"]));
    a.bead(["update", &deferred, "--status", "deferred"]);
    assert_eq!(listed(&a, &[]), std::slice::from_ref(&open));
    assert_eq!(
        listed(&a, &["-s", "deferred"]),
        std::slice::from_ref(&deferred)
    );
    let mut both = vec![open, deferred];
    both.sort();
    assert_eq!(listed(&a, &["-s", "open,deferred"]), both);
}
