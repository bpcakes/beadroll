use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use crate::testing::attempt as ev;
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::op::OpName;
use beadroll_core::replay::replay;
use beadroll_test_support::events::{Event, id, journal, uid};
use beadroll_test_support::json;

use super::{AnswerPolicy, IssueRef, Lookup, parse_uid_arg, parse_uid_os, recognized_targets};

fn key(name: &str) -> IssueRef {
    IssueRef::Key(OsString::from(name))
}

fn no_past(_: EventId) -> Result<Option<beadroll_core::state::State>, super::Failure> {
    Ok(None)
}

fn shifted_journal(extra: &[beadroll_core::json::Value]) -> beadroll_core::journal::Journal {
    let mut events = vec![
        Event::new(&id(1), "init")
            .without("issue")
            .data(json!({"prefix": "ex"}))
            .json(),
        Event::new(&id(2), "create")
            .deps(&[&id(1)])
            .data(json!({"key": "ex-p", "fields": {"title": "Parent", "issue_type": "epic"}}))
            .json(),
        Event::new(&id(3), "create")
            .replica("a")
            .deps(&[&id(2)])
            .data(json!({"key": "ex-p.1", "fields": {"title": "X"}}))
            .json(),
        Event::new(&id(4), "create")
            .replica("b")
            .deps(&[&id(2)])
            .data(json!({"key": "ex-p.1", "fields": {"title": "A"}}))
            .json(),
        Event::new(&id(5), "create")
            .replica("b")
            .deps(&[&id(4)])
            .data(json!({"key": "ex-p.2", "fields": {"title": "B"}}))
            .json(),
    ];
    events.extend_from_slice(extra);
    journal(&events)
}

fn past_from(
    full: &beadroll_core::journal::Journal,
) -> impl FnOnce(EventId) -> Result<Option<beadroll_core::state::State>, super::Failure> + Copy + '_
{
    move |event| {
        Ok(full
            .clone()
            .causal_past_of(event)
            .and_then(|p| replay(p).ok()))
    }
}

fn test_state() -> beadroll_core::state::State {
    replay(shifted_journal(&[])).expect("replay")
}

#[test]
fn uid_parsing_accepts_any_ascii_hex_case_and_normalizes_to_lowercase() {
    let lower = "01a11621-e285-7398-ab1c-b9af4864eaa2";
    let upper = "01A11621-E285-7398-AB1C-B9AF4864EAA2";
    let mixed = "01A11621-e285-7398-Ab1c-b9Af4864Eaa2";
    for text in [lower, upper, mixed] {
        let parsed = parse_uid_arg(OsStr::new(text)).expect("valid UID");
        assert_eq!(parsed.to_string(), lower, "{text}");
        assert_eq!(parse_uid_os(OsStr::new(text)), Some(parsed));
        assert_eq!(
            Lookup::Uid.parse(OsStr::new(text)).expect("lookup"),
            IssueRef::Uid(parsed)
        );
    }
}

#[test]
fn uid_parsing_rejects_malformed_shapes_and_non_utf8_with_validation() {
    let bad: [&[u8]; 10] = [
        b"",
        b"ex-1",
        b"01a11621e2857398ab1cb9af4864eaa2",
        b"01a1162-1e285-7398-ab1c-b9af4864eaa2",
        b" 01a11621-e285-7398-ab1c-b9af4864eaa2",
        b"01a11621-e285-7398-ab1c-b9af4864eaa2\n",
        b"01a11621-e285-7398-ab1c-b9af4864eaa",
        b"01a11621-e285-7398-ab1c-b9af4864eaag",
        b"{01a11621-e285-7398-ab1c-b9af4864eaa2}",
        b"01a11621-e285-7398-ab1c-\xff9af4864eaa2",
    ];
    for bytes in bad {
        let raw = OsStr::from_bytes(bytes);
        assert_eq!(parse_uid_os(raw), None, "{bytes:?}");
        let error = parse_uid_arg(raw).expect_err("malformed UID");
        assert_eq!(error.code, Code::Validation, "{bytes:?}: {error:?}");
    }
}

#[test]
fn recognized_targets_verify_key_operands_against_attempt_time_state() {
    let full = shifted_journal(&[
        Event::new(&id(10), "claim")
            .replica("b")
            .deps(&[&id(5)])
            .issue(&id(4))
            .data(json!({"mode": "online", "generation": 1}))
            .json(),
        Event::new(&id(11), "claim")
            .replica("b")
            .deps(&[&id(5)])
            .issue(&id(4))
            .data(json!({"mode": "online", "generation": 1}))
            .json(),
        Event::new(&id(12), "claim")
            .replica("b")
            .deps(&[&id(11)])
            .issue(&id(5))
            .data(json!({"mode": "online", "generation": 1}))
            .json(),
    ]);
    let st = replay(full.clone()).expect("replay");
    let single = [ev(10, OpName::Claim, 4)];
    assert_eq!(
        recognized_targets(
            &st,
            &single,
            &[key("ex-p.1")],
            AnswerPolicy::Claim,
            past_from(&full)
        )
        .expect("single target"),
        vec![uid(4)]
    );
    assert_eq!(
        recognized_targets(
            &st,
            &single,
            &[key("ex-p.1"), key("ex-p.1")],
            AnswerPolicy::Claim,
            past_from(&full)
        )
        .expect("duplicated target"),
        vec![uid(4), uid(4)]
    );
    let shifted = [ev(11, OpName::Claim, 4), ev(12, OpName::Claim, 5)];
    assert_eq!(
        recognized_targets(
            &st,
            &shifted,
            &[key("ex-p.1"), key("ex-p.2")],
            AnswerPolicy::Claim,
            past_from(&full)
        )
        .expect("shifted multi-target"),
        vec![uid(4), uid(5)]
    );
    // Pairing a single-key receipt with an unrelated one-event attempt must fail UNRESOLVED.
    let mismatched = recognized_targets(
        &st,
        &single,
        &[key("ex-p.2")],
        AnswerPolicy::Claim,
        past_from(&full),
    )
    .expect_err("wrong issue must not be paired by position");
    assert_eq!(mismatched.code, Code::Unresolved);
    let unverified =
        recognized_targets(&st, &single, &[key("ex-p.1")], AnswerPolicy::Claim, no_past)
            .expect_err("key retry without causal past must fail UNRESOLVED");
    assert_eq!(unverified.code, Code::Unresolved);
}

#[test]
fn retry_order_comes_from_the_events_that_cover_all_the_issues() {
    let st = test_state();
    let claim_a = ev(10, OpName::Claim, 4);
    let claim_b = ev(11, OpName::Claim, 5);
    let set_b = ev(12, OpName::Set, 5);
    let set_a = ev(13, OpName::Set, 4);
    let retry = |events: &[_], order: &[u64]| {
        let targets = order
            .iter()
            .map(|&n| IssueRef::Uid(uid(n)))
            .collect::<Vec<_>>();
        recognized_targets(&st, events, &targets, AnswerPolicy::Update(&[]), no_past)
    };
    let both = [claim_a, claim_b, set_b, set_a];
    assert_eq!(retry(&both, &[5, 5, 4]).unwrap(), [uid(5), uid(5), uid(4)]);
    assert_eq!(retry(&both, &[4, 5]).unwrap_err().code, Code::Unresolved);
    let claimed = [claim_a, claim_b, set_b];
    assert_eq!(retry(&claimed, &[5, 4]).unwrap_err().code, Code::Unresolved);
    let split = [claim_a, set_b];
    assert_eq!(retry(&split, &[5, 4]).unwrap(), [uid(5), uid(4)]);
    assert_eq!(retry(&split, &[4]).unwrap_err().code, Code::Unresolved);
}

#[test]
fn recognized_targets_preserve_order_and_require_mandatory_update_ops() {
    let full = shifted_journal(&[
        Event::new(&id(10), "claim")
            .replica("b")
            .deps(&[&id(5)])
            .issue(&id(5))
            .data(json!({"mode": "online", "generation": 1}))
            .json(),
        Event::new(&id(20), "claim")
            .replica("b")
            .deps(&[&id(5)])
            .issue(&id(4))
            .data(json!({"mode": "online", "generation": 1}))
            .json(),
    ]);
    let st = replay(full.clone()).expect("replay");
    let edits_cover = [
        ev(10, OpName::Claim, 5),
        ev(11, OpName::Set, 4),
        ev(12, OpName::Set, 5),
    ];
    assert_eq!(
        recognized_targets(
            &st,
            &edits_cover,
            &[key("ex-p.1"), key("ex-p.2")],
            AnswerPolicy::Update(&[OpName::Set]),
            past_from(&full)
        )
        .expect("edits cover claims"),
        vec![uid(4), uid(5)]
    );
    let claims_cover = [
        ev(20, OpName::Claim, 4),
        ev(21, OpName::Claim, 5),
        ev(22, OpName::LabelRemove, 5),
    ];
    assert_eq!(
        recognized_targets(
            &st,
            &claims_cover,
            &[key("ex-p.1"), key("ex-p.2")],
            AnswerPolicy::Update(&[]),
            past_from(&full)
        )
        .expect("claims cover partial edits after key shift"),
        vec![uid(4), uid(5)]
    );
    // Missing mandatory Close or second Set must fail UNRESOLVED for both UID and key retries.
    let only_claim = [ev(10, OpName::Claim, 5)];
    let missing_close = recognized_targets(
        &st,
        &only_claim,
        &[IssueRef::Uid(uid(5))],
        AnswerPolicy::Update(&[OpName::Close]),
        no_past,
    )
    .expect_err("claim-only attempt must not satisfy update --claim --status closed");
    assert_eq!(missing_close.code, Code::Unresolved);

    let claim_and_one_set = [ev(10, OpName::Claim, 5), ev(11, OpName::Set, 5)];
    let missing_second_set = recognized_targets(
        &st,
        &claim_and_one_set,
        &[IssueRef::Uid(uid(5))],
        AnswerPolicy::Update(&[OpName::Set, OpName::Set]),
        no_past,
    )
    .expect_err("single Set must not satisfy fields + non-close status update");
    assert_eq!(missing_second_set.code, Code::Unresolved);
}

#[test]
fn recognized_targets_recover_partial_claims_from_attempt_time_keys_and_reject_missing_past() {
    let full = shifted_journal(&[Event::new(&id(12), "claim")
        .replica("b")
        .deps(&[&id(5)])
        .issue(&id(5))
        .data(json!({"mode": "online", "generation": 1}))
        .json()]);
    let current = replay(full.clone()).expect("replay");
    assert_eq!(current.issue(uid(3)).unwrap().key(), "ex-p.1");
    assert_eq!(current.issue(uid(4)).unwrap().key(), "ex-p.2");
    assert_eq!(current.issue(uid(5)).unwrap().key(), "ex-p.3");

    let shifted_partial = [ev(12, OpName::Claim, 5)];
    let recovered = recognized_targets(
        &current,
        &shifted_partial,
        &[key("ex-p.1"), key("ex-p.2")],
        AnswerPolicy::Claim,
        past_from(&full),
    )
    .expect("recovered from attempt-time keys");
    assert_eq!(recovered, vec![uid(4), uid(5)]);

    let error = recognized_targets(
        &current,
        &shifted_partial,
        &[key("ex-p.1"), key("ex-p.2")],
        AnswerPolicy::Claim,
        no_past,
    )
    .expect_err("missing causal past must be unresolved");
    assert_eq!(error.code, Code::Unresolved);

    let st = test_state();
    let empty_err = recognized_targets(&st, &[], &[key("ex-p.1")], AnswerPolicy::Release, no_past)
        .expect_err("empty");
    assert_eq!(empty_err.code, Code::Unresolved);
}

#[test]
fn recognized_targets_recover_shortened_keys_after_exact_key_import_without_renames() {
    let events = vec![
        Event::new(&id(1), "init")
            .without("issue")
            .data(json!({"prefix": "ex"}))
            .json(),
        Event::new(&id(4), "create")
            .deps(&[&id(1)])
            .data(json!({"key": "ex-x", "fields": {"title": "Already owned"}}))
            .json(),
        Event::new(&id(5), "create")
            .deps(&[&id(4)])
            .data(json!({"key": "ex-y", "fields": {"title": "Newly claimed"}}))
            .json(),
        Event::new(&id(12), "claim")
            .deps(&[&id(5)])
            .issue(&id(5))
            .data(json!({"mode": "online", "generation": 1}))
            .json(),
        Event::new(&id(13), "create")
            .deps(&[&id(12)])
            .data(json!({"key": "x", "fields": {"title": "Imported exact key"}}))
            .json(),
    ];
    let full = journal(&events);
    let current = replay(full.clone()).expect("replay");
    assert!(current.renames().is_empty());
    assert_eq!(current.resolve("x").unwrap().uid(), uid(13));

    let partial = [ev(12, OpName::Claim, 5)];
    let recovered = recognized_targets(
        &current,
        &partial,
        &[key("x"), key("y")],
        AnswerPolicy::Claim,
        past_from(&full),
    )
    .expect("shortened key recovers original issue from attempt-time state");
    assert_eq!(recovered, vec![uid(4), uid(5)]);

    let unresolved = recognized_targets(
        &current,
        &partial,
        &[key("x"), key("y")],
        AnswerPolicy::Claim,
        no_past,
    )
    .expect_err("missing causal past must not fall back to shadowed short key");
    assert_eq!(unresolved.code, Code::Unresolved);
}

#[test]
fn recognized_targets_verify_release_aliases_and_reject_damaged_multi_issue_release() {
    let full = shifted_journal(&[Event::new(&id(13), "release")
        .replica("b")
        .deps(&[&id(5)])
        .issue(&id(4))
        .data(json!({}))
        .json()]);
    let current = replay(full.clone()).expect("replay");
    let released = [ev(13, OpName::Release, 4)];

    assert_eq!(
        recognized_targets(
            &current,
            &released,
            &[key("ex-p.1"), key("p.1")],
            AnswerPolicy::Release,
            past_from(&full),
        )
        .expect("verified single-issue release aliases"),
        vec![uid(4), uid(4)]
    );

    let damaged = recognized_targets(
        &current,
        &released,
        &[key("ex-p.1"), key("ex-p.2")],
        AnswerPolicy::Release,
        past_from(&full),
    )
    .expect_err("distinct release operand absent from accepted batch must fail UNRESOLVED");
    assert_eq!(damaged.code, Code::Unresolved);

    let unverified = recognized_targets(
        &current,
        &released,
        &[key("ex-p.1"), key("p.1")],
        AnswerPolicy::Release,
        no_past,
    )
    .expect_err("unverified release aliases without causal past must fail UNRESOLVED");
    assert_eq!(unverified.code, Code::Unresolved);
}

#[test]
fn recognized_targets_verify_uid_operands_against_accepted_events() {
    let st = test_state();
    let released_both = [ev(13, OpName::Release, 4), ev(14, OpName::Release, 5)];
    let released_one = [ev(13, OpName::Release, 4)];
    let claimed_one = [ev(15, OpName::Claim, 5)];

    assert_eq!(
        recognized_targets(
            &st,
            &released_both,
            &[IssueRef::Uid(uid(4)), IssueRef::Uid(uid(5))],
            AnswerPolicy::Release,
            no_past,
        )
        .expect("complete UID release"),
        vec![uid(4), uid(5)]
    );
    assert_eq!(
        recognized_targets(
            &st,
            &released_one,
            &[IssueRef::Uid(uid(4)), IssueRef::Uid(uid(4))],
            AnswerPolicy::Release,
            no_past,
        )
        .expect("duplicated UID release"),
        vec![uid(4), uid(4)]
    );

    let damaged = recognized_targets(
        &st,
        &released_one,
        &[IssueRef::Uid(uid(4)), IssueRef::Uid(uid(5))],
        AnswerPolicy::Release,
        no_past,
    )
    .expect_err("damaged UID release missing second event");
    assert_eq!(damaged.code, Code::Unresolved);

    let wrong_op = recognized_targets(
        &st,
        &claimed_one,
        &[IssueRef::Uid(uid(5))],
        AnswerPolicy::Release,
        no_past,
    )
    .expect_err("claim event must not satisfy release retry");
    assert_eq!(wrong_op.code, Code::Unresolved);

    assert_eq!(
        recognized_targets(
            &st,
            &claimed_one,
            &[IssueRef::Uid(uid(4)), IssueRef::Uid(uid(5))],
            AnswerPolicy::Claim,
            no_past,
        )
        .expect("partial UID claim"),
        vec![uid(4), uid(5)]
    );

    let wrong_issue = recognized_targets(
        &st,
        &[ev(16, OpName::Claim, 6)],
        &[IssueRef::Uid(uid(4)), IssueRef::Uid(uid(5))],
        AnswerPolicy::Claim,
        no_past,
    )
    .expect_err("unrelated accepted issue must fail UNRESOLVED");
    assert_eq!(wrong_issue.code, Code::Unresolved);

    let empty = recognized_targets(
        &st,
        &[],
        &[IssueRef::Uid(uid(4))],
        AnswerPolicy::Claim,
        no_past,
    )
    .expect_err("empty accepted events must fail UNRESOLVED");
    assert_eq!(empty.code, Code::Unresolved);
}

#[test]
fn unresolved_target_errors_carry_recovery_metadata() {
    for err in [
        super::unresolved_targets(),
        super::unresolved_attempt_targets(),
    ] {
        assert_eq!(err.code, Code::Unresolved);
        assert_eq!(
            err.retryable(),
            Some(crate::commands::Retryability::NotRetryable)
        );
        assert!(
            err.hint().is_some_and(|h| h.contains("bead claims")),
            "{err:?}"
        );
    }
}
