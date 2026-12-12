use super::*;

#[test]
fn claim_view_matches_claim_json_without_previous_assignee() {
    let claim = Claim {
        id: EventId::from_u128(0x0195_0000_0001_7000_8000_0000_0000_0001),
        owner: Arc::from("codex:thr@aa000001"),
        machine: Arc::from("aa000001"),
        agent: Some(Arc::from("codex")),
        thread: Some(Arc::from("thr")),
        generation: Int::from(2_i64),
        mode: Arc::from("online"),
        where_: Some(Arc::new(Fields::new().with("branch", "main").into_value())),
        assignee_before: Value::from("previous-assignee"),
    };
    let shown = ClaimView::from_claim(&claim).into_object();
    assert_eq!(shown, claim.to_value());
    assert_eq!(
        shown.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "id",
            "owner",
            "machine",
            "agent",
            "thread",
            "generation",
            "since",
            "mode",
            "where"
        ]
    );
    assert_eq!(shown["generation"], Value::from(2));
    assert_eq!(shown["where"].get("branch"), Some(&Value::from("main")));
}

#[test]
fn brief_and_detail_serialize_canonical_lowercase_uid_alongside_id() {
    let uid = EventId::parse("01950000-0001-7000-8000-0000000000ab").unwrap();
    let brief = Brief {
        id: "ex-1".to_owned(),
        uid,
        title: Value::from("Title"),
        status: Value::from("open"),
        priority: Value::from(2),
        issue_type: Value::from("task"),
        assignee: None,
        labels: Vec::new(),
        branch: None,
        conflicted: Vec::new(),
        created_at: Value::from("2026-01-01T00:00:00Z"),
        updated_at: Value::from("2026-01-01T00:00:00Z"),
    }
    .into_object();
    let brief_keys: Vec<&str> = brief.keys().map(String::as_str).collect();
    assert_eq!(&brief_keys[..2], ["id", "uid"]);
    assert_eq!(brief.get("id"), Some(&Value::from("ex-1")));
    assert_eq!(
        brief.get("uid"),
        Some(&Value::from("01950000-0001-7000-8000-0000000000ab"))
    );

    let detail = Detail {
        id: "ex-1".to_owned(),
        uid,
        fields: vec![(Field::Title, Value::from("Title"))],
        labels: Vec::new(),
        parents: Vec::new(),
        dependencies: Vec::new(),
        unresolved_dependencies: Vec::new(),
        dependents: Vec::new(),
        comments: Vec::new(),
        blocked: false,
        origin: Object::new(),
        where_: None,
        closed_on: None,
        claim: None,
        provisional_claims: Vec::new(),
        lost_claims: Vec::new(),
        stale: Vec::new(),
        unconfirmed: Vec::new(),
        conflicts: Vec::new(),
    }
    .into_object();
    let detail_keys: Vec<&str> = detail.keys().map(String::as_str).collect();
    assert_eq!(&detail_keys[..2], ["id", "uid"]);
    assert_eq!(detail.get("id"), Some(&Value::from("ex-1")));
    assert_eq!(
        detail.get("uid"),
        Some(&Value::from("01950000-0001-7000-8000-0000000000ab"))
    );
}

#[test]
fn field_names_match_every_key_emitted_by_brief_and_detail() {
    let uid = EventId::from_u128(0x0195_0000_0001_7000_8000_0000_0000_0001);
    let brief = Brief {
        id: "ex-1".to_owned(),
        uid,
        title: Value::from("Title"),
        status: Value::from("open"),
        priority: Value::from(2),
        issue_type: Value::from("task"),
        assignee: Some(Value::from("alice")),
        labels: vec!["bug".to_owned()],
        branch: Some(Value::from("main")),
        conflicted: vec!["status".to_owned()],
        created_at: Value::from("2026-01-01T00:00:00Z"),
        updated_at: Value::from("2026-01-01T00:00:00Z"),
    }
    .into_object();
    let brief_keys: Vec<&str> = brief.keys().map(String::as_str).collect();
    assert_eq!(brief_keys, Brief::FIELD_NAMES);

    let all_fields: Vec<(Field, Value)> = crate::event::EXPORT_FIELDS
        .into_iter()
        .map(|field| (field, Value::from("v")))
        .collect();
    let detail = Detail {
        id: "ex-1".to_owned(),
        uid,
        fields: all_fields,
        labels: vec!["bug".to_owned()],
        parents: vec!["ex-p1".to_owned(), "ex-p2".to_owned()],
        dependencies: Vec::new(),
        unresolved_dependencies: vec![UnresolvedDependency {
            id: "ex-missing".to_owned(),
            dependency_type: "blocks".to_owned(),
        }],
        dependents: Vec::new(),
        comments: Vec::new(),
        blocked: true,
        origin: Object::new(),
        where_: Some(Value::from("here")),
        closed_on: Some(ClosedOn {
            place: Value::from("abc123"),
            merged: Some(Merged::Yes),
        }),
        claim: Some(ClaimView {
            id: uid,
            owner: Arc::from("alice"),
            machine: Arc::from("aa000001"),
            agent: None,
            thread: None,
            generation: Int::from(1_i64),
            mode: Arc::from("online"),
            where_: None,
        }),
        provisional_claims: vec![Provisional {
            id: uid,
            owner: Arc::from("alice"),
            machine: Arc::from("aa000001"),
            agent: None,
            thread: None,
            where_: None,
        }],
        lost_claims: vec![LostClaim {
            by: Arc::from("alice"),
            held_by: Arc::from("bob"),
            event: uid,
        }],
        stale: vec![Stale {
            op: crate::op::OpName::Close,
            by: Arc::from("alice"),
            event: uid,
            claim: None,
        }],
        unconfirmed: vec![Unconfirmed {
            event: uid,
            op: crate::op::OpName::Claim,
            by: "alice".to_owned(),
            where_: None,
        }],
        conflicts: vec![(
            Field::Status,
            vec![Alternative {
                value: Value::from("open"),
                close_reason: None,
                by: "alice".to_owned(),
                at: "2026-01-01T00:00:00Z".to_owned(),
                event: uid,
            }],
        )],
    }
    .into_object();
    let detail_keys: Vec<&str> = detail.keys().map(String::as_str).collect();
    assert_eq!(detail_keys, Detail::FIELD_NAMES);
}
