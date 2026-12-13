use crate::json::Object;
use crate::projection::{Projection, Record};
use crate::testing::labels;

use super::super::Work;
use super::{History, SMALL, applied, counted, grows_linearly, key, one_at_a_time};

fn labelled(issues: usize) -> (History, Vec<u64>) {
    let mut history = History::new();
    let created = (1..=issues)
        .map(|n| {
            let first = n - (n - 1) % 10;
            let parent: Vec<(String, &str)> = (n != first)
                .then(|| (key(first), "parent-child"))
                .into_iter()
                .collect();
            history.create(&key(n), &parent, &["ui", "db"])
        })
        .collect();
    (history, created)
}

fn each_issue(
    issues: usize,
    op: &str,
    data: impl Fn(usize) -> Object,
) -> (Projection, Vec<Record>) {
    let (mut history, created) = labelled(issues);
    let held = history.events.len();
    let projection = history.projection();
    for (n, issue) in created.into_iter().enumerate() {
        history.add(op, Some(issue), data(n));
    }
    (projection, history.after(held))
}

#[test]
fn labels_are_built_on_first_read_and_invalidated_on_change() {
    let (mut history, ids) = labelled(SMALL);
    let (projection, replay) = counted(|| history.projection());
    assert_eq!(replay.of(Work::Relabel), 0);
    let (encoded, _) = projection.encode(0);
    let (cached, read) = counted(|| crate::projection::decode_state(&encoded.state).unwrap());
    assert_eq!(read.of(Work::Relabel), 0);
    for state in [projection.state(), &cached] {
        let first = state.resolve(&key(1)).unwrap();
        let copy = first.clone();
        let before = format!("{first:?}");
        let (names, work) = counted(|| first.labels());
        assert_eq!(names.len(), 2);
        assert_eq!(work.of(Work::Relabel), 3);
        assert_eq!(counted(|| first.labels()).1.of(Work::Relabel), 0);
        assert_eq!(*first, copy);
        assert_eq!(format!("{first:?}"), before);
    }
    let held = history.events.len();
    history.add("label_remove", Some(ids[0]), labels(&["ui"]));
    let (updated, extension) = counted(|| applied(projection, history.after(held)));
    assert_eq!(extension.of(Work::Relabel), 0);
    let first = updated.state().resolve(&key(1)).unwrap();
    let (names, work) = counted(|| first.labels());
    assert!(names.contains("db") && !names.contains("ui"));
    assert_eq!(work.of(Work::Relabel), 3);
    assert_eq!(counted(|| first.labels()).1.of(Work::Relabel), 0);
}

#[test]
fn short_label_queries_skip_the_set_and_ignore_removed_names() {
    let mut history = History::new();
    let id = history.create(&key(1), &[], &["ui", "中", "db", "api"]);
    history.add("label_remove", Some(id), labels(&["ui"]));
    let projection = history.projection();
    let (encoded, _) = projection.encode(0);
    let cached = crate::projection::decode_state(&encoded.state).unwrap();
    for state in [projection.state(), &cached] {
        let issue = state.resolve(&key(1)).unwrap();
        assert!(issue.has_label("db"));
        assert!(!issue.has_label("ui"));
        assert!(!issue.has_label("other"));
        let names = state.brief(issue).labels;
        assert_eq!(names, ["api", "db", "中"]);
        let (active, work) = counted(|| issue.labels());
        assert_eq!(work.of(Work::Relabel), 5);
        assert!(active.iter().eq(&names));
        let (again, work) = counted(|| (issue.has_label("中"), state.brief(issue).labels));
        assert_eq!(again, (true, names));
        assert_eq!(work.of(Work::Relabel), 0);
    }
}

#[test]
fn filtering_many_labels_builds_the_ordered_set_once() {
    let mut history = History::new();
    history.create(&key(1), &[], &["i", "g", "h", "c", "b", "a", "f", "d", "e"]);
    let projection = history.projection();
    let state = projection.state();
    let issue = state.resolve(&key(1)).unwrap();
    let (found, first) = counted(|| issue.has_label("f"));
    assert!(found);
    assert_eq!(first.of(Work::Relabel), 10);
    let (names, later) = counted(|| {
        assert!(!issue.has_label("other"));
        state.brief(issue).labels
    });
    assert_eq!(names, ["a", "b", "c", "d", "e", "f", "g", "h", "i"]);
    assert_eq!(later.of(Work::Relabel), 0);
}

#[test]
fn reading_one_brief_field_skips_the_other_fields() {
    let (history, _) = labelled(SMALL);
    let projection = history.projection();
    let state = projection.state();
    let issue = state.resolve(&key(1)).unwrap();
    let (id, work) = counted(|| state.brief_field(issue, "id"));
    assert_eq!(id.unwrap().as_str(), Some(issue.key()));
    assert_eq!(work.of(Work::Relabel), 0);
    assert_eq!(state.brief_field(issue, "description"), None);
    let (names, work) = counted(|| state.brief_field(issue, "labels"));
    assert_eq!(work.of(Work::Relabel), 3);
    assert_eq!(
        names,
        state.brief(issue).into_object().swap_remove("labels")
    );
}

#[test]
fn closes_applied_one_at_a_time_derive_no_labels_and_no_index() {
    grows_linearly(
        "closing every issue one event at a time",
        &[Work::Relabel, Work::Index],
        |issues| each_issue(issues, "close", |_| Object::new()),
        |(projection, closes)| drop(one_at_a_time(projection, closes)),
    );
    let (projection, closes) = each_issue(SMALL, "close", |_| Object::new());
    let ((), done) = counted(|| drop(one_at_a_time(projection, closes)));
    for work in [Work::Relabel, Work::Index] {
        assert_eq!(done.of(work), 0, "{work:?} for closes");
    }
}

#[test]
fn reading_all_labels_after_separate_additions_stays_linear() {
    grows_linearly(
        "adding a label to every issue one event at a time",
        &[Work::Relabel, Work::Index],
        |issues| each_issue(issues, "label_add", |n| labels(&[&format!("l{n}")])),
        |(projection, additions)| {
            let updated = one_at_a_time(projection, additions);
            for issue in updated.state().issues() {
                assert_eq!(issue.labels().len(), 3);
            }
        },
    );
}

#[test]
fn a_batch_that_changes_one_issues_labels_over_and_over_relabels_it_once() {
    let build = |additions: usize| {
        let (mut history, created) = labelled(SMALL);
        let held = history.events.len();
        let projection = history.projection();
        for n in 0..additions {
            history.add("label_add", Some(created[0]), labels(&[&format!("c{n}")]));
        }
        (projection, history.after(held))
    };
    grows_linearly(
        "adding labels to one issue in one batch",
        &[Work::Relabel],
        build,
        |(projection, additions)| {
            let updated = applied(projection, additions);
            let first = updated.state().resolve(&key(1)).unwrap();
            assert!(first.labels().contains("c0"));
        },
    );
}
