use crate::replay::replay;
use crate::state::{Rename, State};

use super::super::{Extended, Record, project};
use super::awaiting::{CHAINED, THERE, asks_making, at, base, by_key, creating, every_way, on};
use super::hostile::{HERE, journal};

const MOST: &str = "170141183460469231731687303715884105727";
const BELOW: &str = "170141183460469231731687303715884105726";

pub(super) fn renames(state: &State) -> Vec<(String, String)> {
    (state.renames().iter())
        .map(|Rename { from, to, .. }| (from.clone(), to.clone()))
        .collect()
}

pub(super) fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    (pairs.iter())
        .map(|(from, to)| ((*from).to_owned(), (*to).to_owned()))
        .collect()
}

fn make(n: u128, replica: &str, after: u128, key: &str) -> Record {
    at(n, replica, &[after], "create", n, creating(key, vec![]))
}

fn chain(replica: &str, first: u128, after: u128, keys: &[&str]) -> Vec<Record> {
    (keys.iter().zip(first..))
        .map(|(key, n)| make(n, replica, if n == first { after } else { n - 1 }, key))
        .collect()
}

fn asked_of(rest: &[Record]) -> Vec<(String, bool)> {
    let mut all = base();
    all.extend_from_slice(rest);
    let replayed = asks_making(|| replay(journal(&all)).unwrap());
    let in_one_batch =
        asks_making(
            || match project(journal(&base())).unwrap().extend(rest.to_vec()) {
                Ok(Extended::Applied(extended)) => extended.state().clone(),
                _ => panic!("a projection takes them in one batch"),
            },
        );
    assert_eq!(replayed, in_one_batch);
    (replayed.into_iter())
        .map(|(key, claimed, _, _)| (key, claimed))
        .collect()
}

fn asks(asks: &[&str]) -> Vec<(String, bool)> {
    (asks.iter())
        .map(|ask| (format!("pr-k.{}", &ask[1..]), ask.starts_with('+')))
        .collect()
}

#[test]
fn a_copy_counts_past_the_numbers_taken_and_a_later_one_can_take_a_lower_gap() {
    let mut rest = chain(HERE, 3, 2, &["pr-k.1", "pr-k.2", "pr-k.3"]);
    rest.extend(chain(HERE, 6, 5, &["pr-k.5", "pr-k.6", "pr-k.7"]));
    let copies = ["pr-k.5", "pr-k.1", "pr-k.2", "pr-k.7", "pr-k.3"];
    rest.extend(chain(THERE, 9, 2, &copies));
    let (state, taken) = every_way(&base(), &rest);
    assert!(taken.in_one_batch);
    assert_eq!(
        renames(&state),
        pairs(&[
            ("pr-k.5", "pr-k.8"),
            ("pr-k.1", "pr-k.4"),
            ("pr-k.2", "pr-k.9"),
            ("pr-k.7", "pr-k.10"),
            ("pr-k.3", "pr-k.11"),
        ])
    );
    let first = ["+5", "+6", "+7", "-8", "+1", "+2", "+3", "-4"];
    let after = ["+4", "+8", "-9", "+9", "-10", "+10", "-11"];
    assert_eq!(asked_of(&rest), asks(&[&first[..], &after[..]].concat()));
}

#[test]
fn stems_count_apart_and_a_copy_counts_from_its_number_without_leading_zeros() {
    let mine = [
        "pr-k.1",
        "pr-k.1.1",
        "pr-k.10",
        "pr-k.08",
        "pr-k.000",
        "pr-k.007",
        "pr-j.9",
        "pr-a\nb.5",
    ];
    let mut rest = chain(HERE, 3, 2, &mine);
    let copies = [
        "pr-a\nb.5",
        "pr-k.1",
        "pr-k.1.1",
        "pr-k.08",
        "pr-k.000",
        "pr-k.007",
        "pr-k.007",
        "pr-k.000",
        "pr-j.9",
        "pr-k.10",
        "pr-k.1",
    ];
    rest.extend(chain(THERE, 11, 2, &copies));
    let (state, taken) = every_way(&base(), &rest);
    assert!(taken.in_one_batch);
    let mut renamed = renames(&state);
    let (from, digested) = renamed.remove(0);
    assert_eq!(from, "pr-a\nb.5");
    assert!(digested.starts_with("pr-a\nb.5") && digested.len() == from.len() + 1);
    assert_eq!(
        renamed,
        pairs(&[
            ("pr-k.1", "pr-k.2"),
            ("pr-k.1.1", "pr-k.1.2"),
            ("pr-k.08", "pr-k.8"),
            ("pr-k.000", "pr-k.0"),
            ("pr-k.007", "pr-k.7"),
            ("pr-k.007", "pr-k.9"),
            ("pr-k.000", "pr-k.3"),
            ("pr-j.9", "pr-j.10"),
            ("pr-k.10", "pr-k.11"),
            ("pr-k.1", "pr-k.4"),
        ])
    );
}

#[test]
fn a_copy_counts_past_the_keys_imports_wait_for_and_takes_one_no_longer_waited_for() {
    let waits = |key: &str, named: &[&str]| {
        creating(
            key,
            (named.iter()).map(|named| on(named, None, &[])).collect(),
        )
    };
    let rest = vec![
        at(
            3,
            HERE,
            &[2],
            "create",
            3,
            waits("pr-v", &["pr-k.2", "pr-k.3", "pr-k.5"]),
        ),
        make(4, HERE, 3, "pr-k.1"),
        make(5, THERE, 2, "pr-k.1"),
        at(6, HERE, &[4], "dep_remove", 3, by_key("pr-k.3", None)),
        make(7, THERE, 5, "pr-k.1"),
        make(8, THERE, 7, "pr-k.2"),
        make(9, THERE, 8, "pr-k.1"),
        at(10, HERE, &[6], "create", 10, waits("pr-w", &["pr-k.7"])),
        make(11, THERE, 9, "pr-k.4"),
        at(12, HERE, &[10], "dep_remove", 10, by_key("pr-k.7", None)),
        at(13, HERE, &[12], "dep_remove", 3, by_key("pr-k.5", None)),
        make(14, THERE, 11, "pr-k.1"),
        make(15, THERE, 14, "pr-k.1"),
        make(16, THERE, 15, "pr-k.1"),
    ];
    let (state, taken) = every_way(&base(), &rest);
    assert!(taken.in_one_batch);
    assert_eq!(
        renames(&state),
        pairs(&[
            ("pr-k.1", "pr-k.4"),
            ("pr-k.1", "pr-k.3"),
            ("pr-k.1", "pr-k.6"),
            ("pr-k.4", "pr-k.8"),
            ("pr-k.1", "pr-k.5"),
            ("pr-k.1", "pr-k.7"),
            ("pr-k.1", "pr-k.9"),
        ])
    );
}

#[test]
fn a_key_two_imports_wait_for_stays_claimed_until_both_are_taken_back() {
    let waits = |key: &str| creating(key, vec![on("pr-k.2", None, &[])]);
    let rest = vec![
        at(3, HERE, &[2], "create", 3, waits("pr-v")),
        at(4, HERE, &[3], "create", 4, waits("pr-w")),
        make(5, HERE, 4, "pr-k.1"),
        make(6, THERE, 2, "pr-k.1"),
        at(7, HERE, &[5], "dep_remove", 3, by_key("pr-k.2", None)),
        make(8, THERE, 6, "pr-k.1"),
        at(
            9,
            HERE,
            &[7],
            "dep_remove",
            4,
            by_key("pr-k.2", Some("blocks")),
        ),
        make(10, THERE, 8, "pr-k.1"),
    ];
    let (state, taken) = every_way(&base(), &rest);
    assert!(taken.in_one_batch);
    assert_eq!(
        renames(&state),
        pairs(&[
            ("pr-k.1", "pr-k.3"),
            ("pr-k.1", "pr-k.4"),
            ("pr-k.1", "pr-k.2"),
        ])
    );
}

#[test]
fn copies_count_on_past_an_i128_and_carry_as_text() {
    let nines = "9".repeat(40);
    let longest = "9".repeat(4299);
    let key = |number: &str| format!("pr-k.{number}");
    let next = |number: &str| key(&format!("{}{number}", &MOST[..MOST.len() - 3]));
    let waited = next("730");
    let rest = vec![
        at(
            3,
            HERE,
            &[2],
            "create",
            3,
            creating("pr-v", vec![on(&waited, None, &[])]),
        ),
        make(4, HERE, 3, &key(BELOW)),
        make(5, HERE, 4, &key(MOST)),
        make(6, HERE, 5, &key(&nines)),
        make(7, HERE, 6, &key(&format!("0{nines}"))),
        make(8, HERE, 7, &key(&longest)),
        make(9, THERE, 2, &key(MOST)),
        make(10, THERE, 9, &key(BELOW)),
        make(11, THERE, 10, &key(BELOW)),
        make(12, THERE, 11, &key(&nines)),
        make(13, THERE, 12, &key(&format!("0{nines}"))),
        make(14, THERE, 13, &key(&longest)),
        make(15, THERE, 14, &key(&longest)),
        at(16, HERE, &[8], "dep_remove", 3, by_key(&waited, None)),
        make(17, THERE, 15, &key(MOST)),
    ];
    let (state, taken) = every_way(&base(), &rest);
    assert!(taken.in_one_batch);
    let tens = |zeros: usize, last: &str| key(&format!("1{}{last}", "0".repeat(zeros)));
    let expected = [
        (key(MOST), next("728")),
        (key(BELOW), next("729")),
        (key(BELOW), next("731")),
        (key(&nines), tens(40, "")),
        (key(&format!("0{nines}")), tens(39, "1")),
        (key(&longest), tens(4299, "")),
        (key(&longest), tens(4298, "1")),
        (key(MOST), waited),
    ];
    assert_eq!(renames(&state), expected.to_vec());
}

#[test]
fn runs_a_projection_keeps_between_batches_follow_the_imports_taken_back() {
    let waits = |key: &str, named: &[&str]| {
        creating(
            key,
            (named.iter()).map(|named| on(named, None, &[])).collect(),
        )
    };
    let removal = |n: u128, issue: u128, key: &str| {
        at(n, HERE, &[n - 1], "dep_remove", issue, by_key(key, None))
    };
    let waited = ["pr-k.2", "pr-k.3", "pr-k.4", "pr-k.5", "pr-k.6"];
    let rest = vec![
        at(3, HERE, &[2], "create", 3, waits("pr-v", &waited)),
        make(4, HERE, 3, "pr-k.1"),
        make(5, HERE, 4, "pr-k.1"),
        removal(6, 3, "pr-k.6"),
        make(7, HERE, 6, "pr-k.1"),
        removal(8, 3, "pr-k.3"),
        make(9, HERE, 8, "pr-k.1"),
        removal(10, 3, "pr-k.4"),
        make(11, HERE, 10, "pr-k.1"),
        make(12, HERE, 11, "pr-k.1"),
        at(13, HERE, &[12], "create", 13, waits("pr-w", &["pr-k.09"])),
        make(14, HERE, 13, "pr-k.9"),
        make(15, HERE, 14, "pr-k.10"),
        make(16, HERE, 15, "pr-k.8"),
        removal(17, 13, "pr-k.09"),
        make(18, HERE, 17, "pr-k.8"),
    ];
    let (state, taken) = every_way(&base(), &rest);
    assert_eq!(taken, CHAINED);
    assert_eq!(
        renames(&state),
        pairs(&[
            ("pr-k.1", "pr-k.7"),
            ("pr-k.1", "pr-k.6"),
            ("pr-k.1", "pr-k.3"),
            ("pr-k.1", "pr-k.4"),
            ("pr-k.1", "pr-k.8"),
            ("pr-k.8", "pr-k.11"),
            ("pr-k.8", "pr-k.12"),
        ])
    );
}

mod histories;
