use super::fixture::Builder;
use super::*;

#[test]
fn listing_prefix_matches_full_sort_with_ties_and_preserves_every_issue() {
    let mut builder = Builder::new("x");
    for i in 0..513 {
        builder.create(&format!("x-{i}"), "task", i * 31 % 5);
    }
    let st = builder.build();
    let mut issues: Vec<_> = st.issues().cloned().collect();
    assert_eq!(issues.len(), 513);
    let mut ranked: Vec<_> = issues.iter().collect();
    sort_for_listing(&mut ranked);
    let mut near = ranked.clone();
    near.swap(511, 512);
    for mut rows in [ranked.clone(), ranked.iter().rev().copied().collect(), near] {
        sort_for_listing_prefix(&mut rows, 20);
        assert!(
            rows[..20]
                .iter()
                .zip(&ranked)
                .all(|(a, b)| a.uid() == b.uid())
        );
    }
    for (i, issue) in issues.iter_mut().enumerate() {
        issue.key = format!("x-{}", i % 3);
        issue.stamps.created_at = Value::from(if i % 2 == 0 { "first" } else { "second" });
    }
    let uids = |rows: &[&Issue]| rows.iter().map(|issue| issue.uid()).collect::<Vec<_>>();
    let mut tied: Vec<_> = issues.iter().rev().collect();
    tied.sort_by_cached_key(|issue| std::cmp::Reverse(listing_key(issue)));
    let mut sorted = tied.clone();
    sort_for_listing(&mut sorted);
    sort_for_listing_prefix(&mut tied, 20);
    assert_eq!(uids(&tied[..20]), uids(&sorted[..20]));
    for n in [0, 1, 4, 5, 255, 256, 257, 513] {
        let mut original: Vec<_> = issues[..n].iter().rev().collect();
        for _ in 0..3 {
            let mut sorted = original.clone();
            sort_for_listing(&mut sorted);
            let mut all = uids(&original);
            all.sort_unstable();
            for end in [0, 1, 2, 20, n / 8, n / 8 + 1, n, usize::MAX] {
                let mut actual = original.clone();
                sort_for_listing_prefix(&mut actual, end);
                let take = n.min(end);
                assert_eq!(uids(&actual[..take]), uids(&sorted[..take]));
                let mut kept = uids(&actual);
                kept.sort_unstable();
                assert_eq!(kept, all);
            }
            if !original.is_empty() {
                original.rotate_left(n / 3);
            }
        }
    }
}

#[test]
fn listing_prefix_creation_key_matches_nullable_field_lookup() -> Result<(), &'static str> {
    let mut builder = Builder::new("x");
    builder.create("x-1", "task", 1);
    let st = builder.build();
    let mut issue = st.issues().next().ok_or("missing test issue")?.clone();
    for stamp in [
        Value::Null,
        Value::Bool(false),
        Value::Int(Int::from(1)),
        Value::Float(1.5),
        Value::from(""),
        Value::from("2026-03-05T05:30:02Z"),
        Value::Array(Vec::new()),
        Value::Object(Box::default()),
    ] {
        issue.stamps.created_at = stamp;
        let created = issue
            .get(Field::CreatedAt)
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert_eq!(creation_and_key(&issue), (created, issue.key()));
    }
    Ok(())
}
