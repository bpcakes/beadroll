//! The statuses each command's `--status` takes, and the refusal of a value that is none of them:
//! it names the value, what the option takes and, for a near miss, the one that was meant.

use std::collections::BTreeSet;

use beadroll_core::code::Code;
use beadroll_core::event::{STATUSES, status};
use beadroll_core::state::State;
use beadroll_core::text::repr_bytes;

use super::Failure;

/// What `list --status` takes besides a status: every one of them.
pub(crate) const EVERY_STATUS: &str = "all";

/// The statuses `create` and `update` set as they are. `tombstone` is `bead delete`'s, and
/// `in_progress` is reached only through a claim.
const SETTABLE: [&str; 4] = [
    status::OPEN,
    status::BLOCKED,
    status::DEFERRED,
    status::CLOSED,
];

/// The command a status to set was given to: each takes its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusOf {
    /// `create --status`: the statuses an issue can be created with.
    Create,
    /// `update --status`: those, and `in_progress`, which claims the issue.
    Update,
}

impl StatusOf {
    /// The word this command takes besides the statuses it sets, and what it asks for.
    fn besides(self) -> Option<(&'static str, &'static str)> {
        match self {
            StatusOf::Create => None,
            StatusOf::Update => Some((status::IN_PROGRESS, "to claim the issue")),
        }
    }
}

/// The refusal of `given`, which is no status at all, as the status `command` is to set.
pub(crate) fn not_settable(given: &[u8], command: StatusOf) -> Failure {
    unknown_status(given, &SETTABLE, command.besides())
}

/// Refuses a status filter that can match nothing: a value that is neither a status bead sets,
/// nor one an issue of this tracker has (Beads tools write their own, which an import keeps as
/// they are), nor `all`. A mistyped status is then never read as "No issues".
///
/// `given` holds only the values `list` kept: one that is not UTF-8 is dropped before this, and
/// matches nothing without an error as every filter's does (`parity::inputs` pins it), and a
/// blank one is no filter at all. Neither is refused here.
pub(crate) fn filterable(st: &State, given: &[String]) -> Result<(), Failure> {
    let named = |value: &str| value == EVERY_STATUS || STATUSES.contains(&value);
    if given.iter().all(|value| named(value)) {
        return Ok(());
    }
    let others: BTreeSet<&str> = st
        .issues()
        .map(|issue| issue.status())
        .filter(|status| !named(status))
        .collect();
    match given
        .iter()
        .find(|value| !named(value) && !others.contains(value.as_str()))
    {
        None => Ok(()),
        Some(unknown) => {
            let statuses: Vec<&str> = STATUSES.iter().copied().chain(others).collect();
            let besides = Some((EVERY_STATUS, "for every status"));
            Err(unknown_status(unknown.as_bytes(), &statuses, besides))
        }
    }
}

/// `unknown status 'GIVEN': --status takes A, B or C`, then `, or WORD PURPOSE` for the word taken
/// `besides` the statuses, then `; did you mean B?` when `given` is close to one of them.
fn unknown_status(given: &[u8], statuses: &[&str], besides: Option<(&str, &str)>) -> Failure {
    let mut message = format!(
        "unknown status {}: --status takes {}",
        repr_bytes(given),
        either(statuses)
    );
    if let Some((word, purpose)) = besides {
        message.push_str(&format!(", or {word} {purpose}"));
    }
    let taken = statuses
        .iter()
        .copied()
        .chain(besides.map(|(word, _)| word));
    if let Some(meant) = std::str::from_utf8(given)
        .ok()
        .and_then(|given| nearest(given, taken))
    {
        message.push_str(&format!("; did you mean {meant}?"));
    }
    Failure::new(Code::Validation, message)
}

/// `a`, `a or b`, `a, b or c`.
fn either(names: &[&str]) -> String {
    match names.split_last() {
        None => String::new(),
        Some((last, [])) => (*last).to_owned(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
    }
}

/// The name `given` most likely meant: the first of those nearest to it, letters and digits
/// alone compared whatever their case (`in-progress` and `Open` are `in_progress` and `open`),
/// when at most a third of the longer of the two differs, one character at least and never all of
/// them (`close` is `closed`; `done` is nothing). A name whose length alone differs by more than
/// that is passed over before any distance is counted, so a long value set against many statuses
/// costs no more than its length times theirs.
fn nearest<'n>(given: &str, names: impl Iterator<Item = &'n str>) -> Option<&'n str> {
    let given = folded(given);
    let given_len = given.chars().count();
    names
        .filter_map(|name| {
            let other = folded(name);
            let other_len = other.chars().count();
            let longer = given_len.max(other_len);
            let allowed = within(longer);
            // `distance` is never less than the difference in length
            (given_len.abs_diff(other_len) <= allowed)
                .then(|| (distance(&given, &other), longer, allowed, name))
        })
        .filter(|(distance, longer, allowed, _)| distance <= allowed && distance < longer)
        .min_by_key(|(distance, _, _, _)| *distance)
        .map(|(_, _, _, name)| name)
}

/// How many characters may differ between a value and a name the longer of which has `longer`:
/// a third of it, and one at least.
fn within(longer: usize) -> usize {
    (longer / 3).max(1)
}

/// The letters and digits of `text`, in lower case.
fn folded(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// How many characters must be added, dropped or replaced to turn `a` into `b`.
fn distance(a: &str, b: &str) -> usize {
    let mut row: Vec<usize> = (0..=b.chars().count()).collect();
    for (at, x) in a.chars().enumerate() {
        let mut next = vec![at + 1];
        for ((y, replaced), dropped) in b.chars().zip(&row).zip(row.iter().skip(1)) {
            let added = next.last().map_or(0, |n| n + 1);
            next.push((replaced + usize::from(x != y)).min(dropped + 1).min(added));
        }
        row = next;
    }
    row.last().copied().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{StatusOf, distance, either, nearest, not_settable, unknown_status};

    const NAMES: [&str; 7] = [
        "open",
        "in_progress",
        "blocked",
        "deferred",
        "closed",
        "tombstone",
        "all",
    ];

    #[test]
    fn distance_counts_characters_added_dropped_and_replaced() {
        for (a, b, wanted) in [
            ("", "", 0),
            ("open", "open", 0),
            ("", "all", 3),
            ("all", "", 3),
            ("close", "closed", 1),
            ("opened", "open", 2),
            ("opne", "open", 2),
            ("done", "open", 3),
            ("kitten", "sitting", 3),
        ] {
            assert_eq!(distance(a, b), wanted, "{a:?} to {b:?}");
        }
    }

    #[test]
    fn a_near_miss_is_answered_with_the_status_it_meant() {
        for (given, meant) in [
            ("in-progress", Some("in_progress")),
            ("In Progress", Some("in_progress")),
            ("inprogress", Some("in_progress")),
            ("Open", Some("open")),
            ("CLOSED", Some("closed")),
            ("close", Some("closed")),
            ("opened", Some("open")),
            ("block", Some("blocked")),
            ("deffered", Some("deferred")),
            ("al", Some("all")),
            ("done", None),
            ("bogus", None),
            ("wip", None),
            ("todo", None),
            ("deleted", None),
            ("x", None),
            ("--", None),
            ("", None),
        ] {
            assert_eq!(nearest(given, NAMES.into_iter()), meant, "{given:?}");
        }
    }

    #[test]
    fn a_name_whose_length_alone_is_too_far_off_is_never_the_nearest() {
        // against `abcdefghi`, 9 long, a third of the longer may differ: a name of 5 (3 may
        // differ) or 14 (4 may) is too far off whatever its letters; one of 6 or 12 is near
        let long = "abcdefghi";
        assert_eq!(nearest(long, ["abcde"].into_iter()), None);
        assert_eq!(nearest(long, ["abcdefghijklmn"].into_iter()), None);
        assert_eq!(nearest(long, ["abcdef"].into_iter()), Some("abcdef"));
        assert_eq!(
            nearest(long, ["abcdefghijkl"].into_iter()),
            Some("abcdefghijkl")
        );
        // a value thousands of characters long is near none of many short names
        let huge = "x".repeat(16_000);
        let many: Vec<String> = (0..1_000).map(|n| format!("status{n}")).collect();
        assert_eq!(nearest(&huge, many.iter().map(String::as_str)), None);
    }

    #[test]
    fn names_are_joined_as_a_choice() {
        assert_eq!(either(&[]), "");
        assert_eq!(either(&["open"]), "open");
        assert_eq!(either(&["open", "closed"]), "open or closed");
        assert_eq!(either(&["a", "b", "c"]), "a, b or c");
    }

    #[test]
    fn the_refusal_names_the_value_what_is_taken_and_the_nearest() {
        let said = |failure: super::Failure| failure.message;
        assert_eq!(
            said(not_settable(b"done", StatusOf::Create)),
            "unknown status 'done': --status takes open, blocked, deferred or closed"
        );
        assert_eq!(
            said(not_settable(b"in-progress", StatusOf::Update)),
            "unknown status 'in-progress': --status takes open, blocked, deferred or closed, \
             or in_progress to claim the issue; did you mean in_progress?"
        );
        // create takes no in_progress, so it is never what was meant there
        assert_eq!(
            said(not_settable(b"in-progress", StatusOf::Create)),
            "unknown status 'in-progress': --status takes open, blocked, deferred or closed"
        );
        // bytes that are not UTF-8 are shown escaped and are near nothing
        assert_eq!(
            said(unknown_status(b"ope\xff", &["open"], None)),
            "unknown status 'ope\\udcff': --status takes open"
        );
    }
}
