use beadroll_test_support::{Json, json, json_id};

mod scale;

use beadroll_core::event::{Field, FieldType, REGISTERS, REQUIRED_FIELDS};
use beadroll_core::journal::{Journal, JournalOrder, Problem};
use beadroll_core::json::{Format, Int, write};
use beadroll_core::replay::replay;
use beadroll_core::state::State;
use beadroll_test_support::events::{journal, state as replayed};

use super::builders::actors::{
    Fixture,
    Target::{Itself, Named},
};
use super::builders::{id_of, uid, with};

pub(crate) fn projection(journal: Journal) -> String {
    let st = replay(journal).unwrap();
    let canonical = |value: &Json| write(value, Format::CANONICAL).unwrap();
    let records = Json::Array(
        st.hydrated()
            .unwrap()
            .export_records()
            .into_iter()
            .map(Json::from)
            .collect(),
    );
    let details = Json::Array(
        st.issues()
            .map(|issue| Json::from(st.detail(issue.hydrated().unwrap())))
            .collect(),
    );
    let mut integrity: Vec<Json> = st.integrity().iter().map(Json::from).collect();
    integrity.sort_by_key(|row| canonical(row));
    let mut pending: Vec<String> = st.pending().iter().map(ToString::to_string).collect();
    pending.sort();
    canonical(&json!({
        "records": records,
        "details": details,
        "integrity": (Json::Array(integrity)),
        "pending": (Json::Array(pending.into_iter().map(Json::from).collect()))
    }))
}

fn issue<'a>(st: &'a State, event: &Json) -> &'a beadroll_core::state::Issue {
    st.issue_named(&json_id(event)).unwrap()
}

#[test]
fn resettling_preserves_reports_and_replaces_placement_findings() {
    let (init, _) = Fixture::scoped().base();
    let mut journal = Journal::new();
    let reported = Problem {
        event: Some(uid(&init)),
        origin: "reader".into(),
        problem: "reported for the init".into(),
    };
    journal.report(reported.clone());
    journal.add(init.clone(), "b", "copy", JournalOrder::Sequenced);
    let misplaced = Problem {
        event: Some(uid(&init)),
        origin: "copy".into(),
        problem: "written by machine a but found only in machine b's journal".into(),
    };
    assert_eq!(
        journal.settled_view().invalid(),
        [reported.clone(), misplaced.clone()]
    );

    journal.add_segment(b"invalid JSON\n", "a", "segment");
    let unreadable = Problem {
        event: None,
        origin: "segment:1".into(),
        problem: "line is not valid JSON".into(),
    };
    assert_eq!(
        journal.settled_view().invalid(),
        [reported.clone(), misplaced.clone(), unreadable.clone()]
    );
    journal.add(init.clone(), "b", "another copy", JournalOrder::Sequenced);
    assert_eq!(
        journal.settled_view().invalid(),
        [reported.clone(), unreadable.clone(), misplaced.clone()]
    );

    journal.report(misplaced.clone());
    journal.add(init, "a", "original", JournalOrder::Sequenced);
    let state = replay(journal).unwrap();
    let problems: Vec<_> = state
        .integrity()
        .iter()
        .map(|p| (p.event, p.origin.as_deref(), p.problem.as_str()))
        .collect();
    let expected = [&reported, &unreadable, &misplaced]
        .map(|p| (p.event, Some(p.origin.as_str()), p.problem.as_str()));
    assert_eq!(problems, expected);
}

#[test]
fn malformed_duplicate_order_does_not_change_projection() {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let malformed = with(&create, "op", json!(["create"]));
    let build = |variant_first: bool| {
        let mut j = Journal::new();
        j.add(init.clone(), "a", "", JournalOrder::Sequenced);
        let mut rows = vec![(malformed.clone(), "b"), (create.clone(), "a")];
        if !variant_first {
            rows.reverse();
        }
        for (event, machine) in rows {
            j.add(event, machine, "", JournalOrder::Sequenced);
        }
        j
    };
    let (left, right) = (replay(build(true)).unwrap(), replay(build(false)).unwrap());
    assert_eq!(
        left.hydrated().unwrap().export_records(),
        right.hydrated().unwrap().export_records()
    );
    assert_eq!(projection(build(true)), projection(build(false)));
    for state in [&left, &right] {
        assert!(
            state.issue_named(&json_id(&create)).is_none(),
            "ambiguous event must be ignored in either order"
        );
    }
}

#[test]
fn quarantined_variant_cannot_hold_descendants_in_cycle() {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let child = f.event(
        "create",
        "a",
        &[id_of(&create)],
        Itself,
        json!({"key": "ex-child", "fields": {"title": "unrelated survivor"}}),
    );
    let variant = with(&create, "deps", json!([(json_id(&child))]));
    let st = replayed(&[init, create, child.clone(), variant]);
    assert!(
        st.pending().is_empty(),
        "quarantined event must not hold later frontier events"
    );
    assert!(st.issue_named(&json_id(&child)).is_some());
    assert_eq!(st.integrity().len(), 1);
}

#[test]
fn invalid_timestamp_is_scoped_even_when_event_is_inert() {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let invalid = f.event("future_op", "b", &[id_of(&create)], Itself, json!({}));
    let invalid = with(
        &invalid,
        "id",
        json!("ffffffff-ffff-7000-8000-000000000000"),
    );
    let st = replayed(&[init, create.clone(), invalid]);
    assert_eq!(issue(&st, &create).title(), "survivor");
    assert!(!st.integrity().is_empty());
}

#[test]
fn non_scalar_actor_thread_is_scoped() {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let invalid = f.event(
        "comment",
        "b",
        &[id_of(&create)],
        Named(id_of(&create)),
        json!({"text": "bad"}),
    );
    let invalid = with(
        &invalid,
        "actor",
        json!({"agent": "codex", "thread": ["not", "scalar"]}),
    );
    let st = replayed(&[init, create.clone(), invalid]);
    assert!(
        issue(&st, &create)
            .hydrated()
            .unwrap()
            .comments()
            .is_empty()
    );
    assert!(!st.integrity().is_empty());
}

#[test]
fn malformed_set_is_atomic_and_cannot_overwrite_internal_state() {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let invalid = f.event(
        "set",
        "b",
        &[id_of(&create)],
        Named(id_of(&create)),
        json!({"fields": {"title": "partial poison", "reg": null}}),
    );
    let st = replayed(&[init, create.clone(), invalid]);
    let survivor = issue(&st, &create);
    assert_eq!(survivor.title(), "survivor");
    assert_eq!(
        survivor
            .hydrated()
            .unwrap()
            .registers()
            .get(Field::Title)
            .map(|register| register.len()),
        Some(1)
    );
    assert!(!st.integrity().is_empty());
}

#[test]
fn duplicate_create_uid_does_not_destroy_issue() {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let overwrite = f.event(
        "create",
        "b",
        &[id_of(&create)],
        Named(id_of(&create)),
        json!({"key": "ex-other", "fields": {"title": "replacement"}}),
    );
    let st = replayed(&[init, create, overwrite]);
    assert_eq!(st.resolve("ex-ok").unwrap().title(), "survivor");
    assert!(!st.integrity().is_empty());
}

fn online_claim(f: &mut Fixture, replica: &str, uid: &str) -> Json {
    f.event(
        "claim",
        replica,
        &[uid],
        Named(uid),
        json!({"mode": "online", "generation": 1}),
    )
}

fn close(f: &mut Fixture, replica: &str, uid: &str, claim: &Json) -> Json {
    f.event(
        "close",
        replica,
        &[id_of(claim)],
        Named(uid),
        json!({"claim": (id_of(claim))}),
    )
}

fn assert_unfenced_close(takeover: impl FnOnce(&mut Fixture, &str, &str) -> Json) {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let uid = id_of(&create);
    let claim = online_claim(&mut f, "a", uid);
    let competing = takeover(&mut f, uid, id_of(&claim));
    let close = close(&mut f, "a", uid, &claim);
    let st = replayed(&[init, create.clone(), claim, competing, close]);
    let issue = issue(&st, &create);
    assert_eq!(issue.status(), "closed");
    assert!(issue.claim().is_none());
    assert!(issue.hydrated().unwrap().stale().is_empty());
    assert_eq!(*issue.claim_generation(), Int::from(1));
}

#[test]
fn offline_forged_takeover_stays_provisional_and_does_not_fence_close() {
    assert_unfenced_close(|f, uid, claim| {
        f.event(
            "claim",
            "b",
            &[claim],
            Named(uid),
            json!({"mode": "offline", "generation": 999, "takeover": claim, "reason": "offline"}),
        )
    });
}

#[test]
fn orphan_takeover_does_not_fence_another_issues_close() {
    assert_unfenced_close(|f, _, claim| {
        f.event(
            "claim",
            "b",
            &[claim],
            Named("019a1111-1111-7000-8000-111111111111"),
            json!({"mode": "online", "generation": 2, "takeover": claim, "reason": "wrong target"}),
        )
    });
}

#[test]
fn partially_invalid_label_add_applies_nothing() {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let uid = json_id(&create);
    let bad = f.event(
        "label_add",
        "b",
        &[&uid],
        Named(&uid),
        json!({"labels": ["must-not-stick", {}]}),
    );
    let st = replayed(&[init, create.clone(), bad]);
    assert!(!st.integrity().is_empty());
    assert!(
        issue(&st, &create).labels().is_empty(),
        "event reported as invalid must not mutate valid state"
    );
}

#[test]
fn every_clearable_register_preserves_none_against_concurrent_value() {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let uid = json_id(&create);
    let clearable: Vec<Field> = REGISTERS
        .into_iter()
        .filter(|field| !REQUIRED_FIELDS.contains(field))
        .collect();
    let fields = |value: &dyn Fn(Field) -> Json| {
        let members = clearable
            .iter()
            .map(|field| (field.name().to_owned(), value(*field)));
        json!({"fields": (Json::Object(Box::new(members.collect())))})
    };
    let left = f.event("set", "b", &[&uid], Named(&uid), fields(&|_| Json::Null));
    let a_value = |field: Field| {
        if field.kind() == FieldType::Int {
            json!(1)
        } else {
            json!("a value")
        }
    };
    let right = f.event("set", "c", &[&uid], Named(&uid), fields(&a_value));
    let mut j = journal(&[init, create.clone(), left.clone(), right.clone()]);
    let st = replay(j.clone()).unwrap();
    let mut disputed: Vec<Field> = st
        .conflicts(issue(&st, &create).hydrated().unwrap())
        .into_iter()
        .map(|(field, _)| field)
        .collect();
    disputed.sort();
    assert_eq!(disputed, clearable);
    let settled = f.event(
        "set",
        "d",
        &[&json_id(&left), &json_id(&right)],
        Named(&uid),
        fields(&|_| Json::Null),
    );
    j.add(settled, "d", "", JournalOrder::Sequenced);
    let st = replay(j).unwrap();
    assert!(
        st.conflicts(issue(&st, &create).hydrated().unwrap())
            .is_empty()
    );
}

#[test]
fn missing_predecessor_holds_claim_and_close_then_recovers() {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let uid = id_of(&create);
    let claim = online_claim(&mut f, "b", uid);
    let close = close(&mut f, "b", uid, &claim);
    let mut j = journal(&[init, claim.clone(), close.clone()]);
    let st = replay(j.clone()).unwrap();
    let mut pending: Vec<String> = st.pending().iter().map(ToString::to_string).collect();
    pending.sort();
    let mut expected = vec![json_id(&claim), json_id(&close)];
    expected.sort();
    assert_eq!(pending, expected);
    assert_eq!(st.issues().count(), 0);
    j.add(create.clone(), "a", "", JournalOrder::Sequenced);
    let st = replay(j).unwrap();
    assert!(st.pending().is_empty());
    assert_eq!(issue(&st, &create).status(), "closed");
    assert!(issue(&st, &create).claim().is_none());
}

#[test]
fn ignored_op_with_valid_id_does_not_hold_descendant() {
    let mut f = Fixture::scoped();
    let (init, create) = f.base();
    let unknown = f.event("future_op", "a", &[id_of(&create)], Itself, json!({}));
    let child = f.event(
        "comment",
        "a",
        &[id_of(&unknown)],
        Named(id_of(&create)),
        json!({"text": "survivor"}),
    );
    let st = replayed(&[init, create.clone(), unknown, child]);
    assert!(st.pending().is_empty());
    assert_eq!(st.integrity().len(), 1);
    let texts: Vec<Json> = issue(&st, &create)
        .hydrated()
        .unwrap()
        .comments()
        .iter()
        .filter_map(|c| c.get("text"))
        .collect();
    assert_eq!(texts, vec![json!("survivor")]);
}
