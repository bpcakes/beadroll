use beadroll_core::json::{Int, Value};

use super::*;
use crate::testing::{actor, tracker, workspace};

#[test]
fn unpublished_counts_follow_list_metadata_and_leave_ready_as_an_array() {
    let (sandbox, machine) = tracker();
    machine.create("Find me");
    let ws = workspace(&machine, sandbox.origin(), &[]);
    let who = actor(&machine);
    let ctx = Context::new(&ws, &who, OutputMode::Json);
    let state = ctx.tracker_outline().unwrap();
    let issues: Vec<_> = state.issues().collect();
    let names = ["title".to_owned()];
    let render = |page| {
        render::json(&state, &issues, Some(&names), None, None, page)
            .unwrap()
            .with_unpublished(Some(Int::from(3)))
            .json
            .encode()
            .unwrap()
    };
    let page = Fields::new().with("total", 1_i64).into_object();
    assert_eq!(
        render(Some(page)),
        r#"{"issues": [{"title": "Find me"}], "total": 1, "unpublished": 3}"#
    );
    assert_eq!(render(None), r#"[{"title": "Find me"}]"#);
}

#[test]
fn a_projected_ready_reply_keeps_only_present_fields_in_request_order() {
    let (sandbox, machine) = tracker();
    machine.create("One");
    machine.create("Two");
    let ws = workspace(&machine, sandbox.origin(), &[]);
    let who = actor(&machine);
    let ctx = Context::new(&ws, &who, OutputMode::Json);
    let args = ReadyArgs {
        root: None,
        epic: None,
        parent: None,
        filters: FilterArgs {
            fields: vec!["title,assignee,id,title".into()],
            sort: Some("leverage".into()),
            ..FilterArgs::default()
        },
        lookup: Lookup::Key,
    };
    let result = ready(&ctx, &args).unwrap().result();
    let rows = result.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        let names = row.as_object().unwrap().keys().collect::<Vec<_>>();
        assert_eq!(names, ["title", "id"]);
    }
}

#[test]
fn listings_build_only_the_requested_output_even_with_leverage() {
    let (sandbox, machine) = tracker();
    machine.create("Find me");
    let ws = workspace(&machine, sandbox.origin(), &[]);
    let who = actor(&machine);
    let list_args = ListArgs {
        status: Vec::new(),
        all: false,
        deferred: false,
        title_contains: None,
        id: Vec::new(),
        parent: None,
        subtree: None,
        claim: ClaimScope::Any,
        conflicted: ConflictedMode::Any,
        offset: Int::from(0),
        filters: FilterArgs::default(),
        lookup: Lookup::Key,
    };
    let ready_args = ReadyArgs {
        root: None,
        epic: None,
        parent: None,
        filters: FilterArgs {
            sort: Some("leverage".into()),
            ..FilterArgs::default()
        },
        lookup: Lookup::Key,
    };
    let human = Context::new(&ws, &who, OutputMode::Human);
    for reply in [list(&human, &list_args), ready(&human, &ready_args)] {
        let reply = reply.unwrap();
        assert_eq!(reply.lines.len(), 1);
        assert!(reply.lines[0].text().contains("Find me"));
        assert_eq!(reply.result(), Value::Null);
    }
    let json = Context::new(&ws, &who, OutputMode::Json);
    let listed = list(&json, &list_args).unwrap();
    assert!(listed.lines.is_empty());
    assert_eq!(listed.result()["total"].as_i64(), Some(1));
    let ready = ready(&json, &ready_args).unwrap();
    assert!(ready.lines.is_empty());
    assert!(ready.result()[0].get("leverage").is_some());
}

#[test]
fn requested_prefix_covers_the_window_even_when_limits_or_offsets_are_extreme() {
    let rows: Vec<_> = (0..1000).collect();
    for skip in [i128::MIN, -1, 0, 1, 19, 1000, usize::MAX as i128, i128::MAX] {
        let offset = Int::from_i128(skip);
        for size in [i128::MIN, -2, 0, 1, 20, 1000, i128::MAX] {
            let limit = Int::from_i128(size);
            let mut partial = rows.clone();
            if let Some(end) = page_end(Some(&offset), &limit) {
                if let Some(tail) = partial.get_mut(end..) {
                    tail.reverse();
                }
            } else {
                assert!(size <= 0 || size > usize::MAX as i128 || skip >= usize::MAX as i128);
            }
            assert_eq!(
                slice_window(partial, &offset, &limit),
                slice_window(rows.clone(), &offset, &limit)
            );
        }
    }
    assert_eq!(page_end(None, &Int::from(20)), Some(20));
}
