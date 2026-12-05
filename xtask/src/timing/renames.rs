use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::{Object, Value};
use beadroll_core::replay::replay;
use beadroll_core::state::State;

use super::history::id;
use super::world::profile;
use crate::workspace::{Failure, json_string};

const RUNS: usize = 3;

const MACHINES: [&str; 2] = ["a", "b"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shape {
    Renamed,
    Control,
    RenamedWaiting,
    ControlWaiting,
    Numbered,
    NumberedControl,
    NumberedWaiting,
    NumberedControlWaiting,
    NumberedGaps,
    NumberedGapsControl,
}

impl Shape {
    const ALL: [Shape; 10] = [
        Shape::Renamed,
        Shape::Control,
        Shape::RenamedWaiting,
        Shape::ControlWaiting,
        Shape::Numbered,
        Shape::NumberedControl,
        Shape::NumberedWaiting,
        Shape::NumberedControlWaiting,
        Shape::NumberedGaps,
        Shape::NumberedGapsControl,
    ];

    fn name(self) -> &'static str {
        match self {
            Shape::Renamed => "renamed",
            Shape::Control => "control",
            Shape::RenamedWaiting => "renamed_waiting",
            Shape::ControlWaiting => "control_waiting",
            Shape::Numbered => "numbered",
            Shape::NumberedControl => "numbered_control",
            Shape::NumberedWaiting => "numbered_waiting",
            Shape::NumberedControlWaiting => "numbered_control_waiting",
            Shape::NumberedGaps => "numbered_gaps",
            Shape::NumberedGapsControl => "numbered_gaps_control",
        }
    }

    fn copies(self) -> bool {
        matches!(
            self,
            Shape::Renamed
                | Shape::RenamedWaiting
                | Shape::Numbered
                | Shape::NumberedWaiting
                | Shape::NumberedGaps
        )
    }

    fn waits(self) -> bool {
        matches!(
            self,
            Shape::RenamedWaiting
                | Shape::ControlWaiting
                | Shape::NumberedWaiting
                | Shape::NumberedControlWaiting
        )
    }

    fn numbered(self) -> bool {
        matches!(
            self,
            Shape::Numbered
                | Shape::NumberedControl
                | Shape::NumberedWaiting
                | Shape::NumberedControlWaiting
                | Shape::NumberedGaps
                | Shape::NumberedGapsControl
        )
    }

    fn gaps(self) -> bool {
        matches!(self, Shape::NumberedGaps | Shape::NumberedGapsControl)
    }

    fn key(self, n: usize) -> String {
        if self.numbered() {
            format!("ex-1.{n}")
        } else {
            format!("ex-{n}")
        }
    }

    fn named(self, turn: usize, n: usize, issues: usize) -> String {
        if self.gaps() {
            let odd = turn == 0 || self.copies();
            return self.key(if odd { 2 * n - 1 } else { 2 * n });
        }
        let skipped = if self.numbered() && self.waits() {
            issues
        } else {
            0
        };
        let number = if turn == 0 || self.copies() {
            n
        } else {
            issues + skipped + n
        };
        self.key(number)
    }

    fn awaited(self, n: usize, issues: usize) -> String {
        if self.numbered() {
            self.key(issues + n)
        } else {
            format!("ex-gone-{n}")
        }
    }
}

fn event(n: u64, machine: &str, after: Option<u64>, op: &str, data: Object) -> Value {
    let deps = after.map(id).into_iter().collect();
    super::history::event(id(n), machine, deps, op, &id(n), Value::from(data))
}

fn create(key: &str, awaited: Option<String>) -> Object {
    let mut fields = Object::new();
    fields.insert("title".into(), Value::from(format!("issue {key}")));
    let mut data = Object::new();
    data.insert("key".into(), Value::from(key));
    data.insert("fields".into(), Value::from(fields));
    data.insert("imported".into(), Value::from(true));
    if let Some(awaited) = awaited {
        let mut dep = Object::new();
        dep.insert("depends_on_id".into(), Value::from(awaited));
        dep.insert("type".into(), Value::from("blocks"));
        data.insert("dangling".into(), Value::Array(vec![Value::from(dep)]));
    }
    data
}

pub(super) fn journal(shape: Shape, issues: usize) -> Journal {
    let mut journal = Journal::new();
    let mut data = Object::new();
    data.insert("prefix".into(), Value::from("ex"));
    journal.add(
        event(1, MACHINES[0], None, "init", data),
        MACHINES[0],
        "",
        JournalOrder::Sequenced,
    );
    for (turn, machine) in MACHINES.iter().enumerate() {
        for n in 1..=issues {
            let number = turn * issues + n;
            let id = number as u64 + 1;
            let after = if n > 1 { id - 1 } else { 1 };
            let awaited = (shape.waits() && turn == 0).then(|| shape.awaited(n, issues));
            let create = create(&shape.named(turn, n, issues), awaited);
            journal.add(
                event(id, machine, Some(after), "create", create),
                machine,
                "",
                JournalOrder::Sequenced,
            );
        }
    }
    journal
}

fn fastest(journal: &Journal) -> Result<(f64, State), Failure> {
    super::fastest_of(
        RUNS,
        || journal.clone(),
        |trial| replay(trial).map_err(|_| Failure::Failed("the probe needs a key".into())),
    )
}

fn waiting(state: &State) -> usize {
    state.issues().map(|issue| issue.dangling().len()).sum()
}

pub(crate) fn measure(issues: usize, label: Option<&str>) -> Result<String, Failure> {
    let mut figures = String::new();
    for shape in Shape::ALL {
        let (seconds, state) = fastest(&journal(shape, issues))?;
        let name = shape.name();
        figures.push_str(&format!(
            "\"{name}_seconds\": {seconds:.4}, \"{name}_issues\": {}, \"{name}_renamed\": {}, \
             \"{name}_waiting\": {}, ",
            state.issues().count(),
            state.renames().len(),
            waiting(&state),
        ));
    }
    let label = label.map_or_else(
        || {
            format!(
                "replay of {issues} copies renamed, of plain and of numbered keys, and of the same \
                 creates renamed by nobody"
            )
        },
        str::to_owned,
    );
    Ok(format!(
        "{{\"label\": {}, \"copies\": {issues}, \"profile\": {}, \"runs\": {RUNS}, {figures}",
        json_string(&label),
        json_string(profile()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replayed(shape: Shape, issues: usize) -> State {
        replay(journal(shape, issues)).unwrap()
    }

    #[test]
    fn the_second_machines_copies_are_renamed_under_keys_of_their_own() {
        let state = replayed(Shape::Renamed, 6);
        assert_eq!(state.issues().count(), 12);
        assert_eq!(state.renames().len(), 6);
        for rename in state.renames() {
            assert!(rename.from.starts_with("ex-") && rename.to.starts_with(&rename.from));
            assert_eq!(rename.replica, "b");
            assert!(state.claimed_keys().contains(rename.to.as_str()));
        }
        let keys: std::collections::HashSet<&str> = state.issues().map(|i| i.key()).collect();
        assert_eq!(keys.len(), 12, "every issue has a key of its own");
    }

    #[test]
    fn the_control_renames_nobody_and_has_as_many_issues() {
        let state = replayed(Shape::Control, 6);
        assert_eq!(state.issues().count(), 12);
        assert!(state.renames().is_empty());
        assert_eq!(waiting(&state), 0);
        let keys: Vec<String> = state.issues().map(|issue| issue.key().to_owned()).collect();
        assert_eq!(
            keys,
            (1..=12).map(|n| format!("ex-{n}")).collect::<Vec<_>>()
        );
    }

    fn keys(state: &State) -> Vec<String> {
        state.issues().map(|issue| issue.key().to_owned()).collect()
    }

    #[test]
    fn numbered_copies_count_upward_past_every_number_taken_to_the_controls_keys() {
        let numbered = |from: usize, to: usize| -> Vec<String> {
            (from..=to).map(|n| format!("ex-1.{n}")).collect()
        };
        for (shape, control, waits) in [
            (Shape::Numbered, Shape::NumberedControl, 0),
            (Shape::NumberedWaiting, Shape::NumberedControlWaiting, 6),
        ] {
            let state = replayed(shape, 6);
            let last = 6 + waits;
            let mut expected = numbered(1, 6);
            expected.extend(numbered(last + 1, last + 6));
            assert_eq!(keys(&state), expected, "{shape:?}");
            assert_eq!(state.renames().len(), 6, "{shape:?}");
            for (n, rename) in state.renames().iter().enumerate() {
                assert_eq!(rename.from, format!("ex-1.{}", n + 1), "{shape:?}");
                assert_eq!(rename.to, format!("ex-1.{}", last + n + 1), "{shape:?}");
            }
            assert_eq!(waiting(&state), waits, "{shape:?}");
            let state = replayed(control, 6);
            assert_eq!(keys(&state), expected, "{control:?}");
            assert!(state.renames().is_empty(), "{control:?}");
            assert_eq!(
                waiting(&state),
                waits,
                "{control:?}: nothing it waits for arrives"
            );
        }
        let state = replayed(Shape::NumberedGaps, 6);
        let odd: Vec<String> = (1..=6).map(|n| format!("ex-1.{}", 2 * n - 1)).collect();
        let even: Vec<String> = (1..=6).map(|n| format!("ex-1.{}", 2 * n)).collect();
        assert_eq!(keys(&state), [odd.clone(), even.clone()].concat());
        assert_eq!(state.renames().len(), 6);
        let control = replayed(Shape::NumberedGapsControl, 6);
        assert_eq!(keys(&control), [odd, even].concat());
        assert!(control.renames().is_empty());
        let state = replayed(Shape::NumberedWaiting, 6);
        assert!(state.claimed_keys().contains("ex-1.7"));
        assert!(!state.claimed_keys().contains("ex-1.19"));
    }

    #[test]
    fn issues_that_wait_for_keys_that_never_come_still_wait_in_both_shapes() {
        for (shape, renamed) in [(Shape::RenamedWaiting, 6), (Shape::ControlWaiting, 0)] {
            let state = replayed(shape, 6);
            assert_eq!(state.issues().count(), 12, "{shape:?}");
            assert_eq!(state.renames().len(), renamed, "{shape:?}");
            assert_eq!(waiting(&state), 6, "{shape:?}: the first machine's issues");
        }
    }

    #[test]
    fn a_copy_never_takes_a_key_an_import_waits_for() {
        let state = replayed(Shape::RenamedWaiting, 6);
        for rename in state.renames() {
            assert!(!rename.to.starts_with("ex-gone-"), "{rename:?}");
        }
        assert!(state.claimed_keys().contains("ex-gone-3"));
    }

    #[test]
    fn the_figures_name_every_shape_and_how_many_it_renamed() {
        let line = measure(4, Some("label")).unwrap();
        for shape in Shape::ALL {
            let name = shape.name();
            assert!(line.contains(&format!("\"{name}_seconds\"")), "{line}");
        }
        assert!(line.contains("\"renamed_renamed\": 4"), "{line}");
        assert!(line.contains("\"control_renamed\": 0"), "{line}");
        assert!(line.contains("\"renamed_waiting_waiting\": 4"), "{line}");
        assert!(line.contains("\"numbered_renamed\": 4"), "{line}");
        assert!(line.contains("\"numbered_control_renamed\": 0"), "{line}");
        assert!(line.contains("\"numbered_waiting_waiting\": 4"), "{line}");
        assert!(line.contains("\"numbered_gaps_renamed\": 4"), "{line}");
        assert!(
            line.contains("\"numbered_gaps_control_renamed\": 0"),
            "{line}"
        );
        assert!(line.contains("\"copies\": 4"), "{line}");
    }
}
