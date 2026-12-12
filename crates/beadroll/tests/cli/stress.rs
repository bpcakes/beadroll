pub(crate) use seeded_random::Rng;

use std::collections::BTreeSet;
use std::path::Path;

use beadroll_core::json::{Format, write};
use beadroll_core::replay::replay;
use beadroll_core::state::State;
use beadroll_store::{Workspace, load_journal, view};
use beadroll_test_support::{Json, Machine, Run, Sandbox, parse_json, reported_code};

use crate::fixtures::words;

const MACHINES: usize = 6;

fn seed_machines<const N: usize>(
    sandbox: &Sandbox,
    prefix: &str,
    groups: [(&str, usize); N],
) -> (Vec<Machine>, [Vec<String>; N]) {
    let machines: Vec<_> = (0..MACHINES)
        .map(|n| crate::rust_only(sandbox, &format!("{prefix}{n}")))
        .collect();
    let first = &machines[0];
    first.bead(["init", "--prefix", prefix]);
    let keys = groups.map(|(title, count)| {
        (0..count)
            .map(|n| first.create(&format!("{title} {n}")))
            .collect()
    });
    for machine in &machines {
        machine.bead(["sync"]);
    }
    (machines, keys)
}

fn random_update(rng: &mut Rng, key: &str, notes: &str, labels: &[&str]) -> Vec<String> {
    let priority = rng.below(5).to_string();
    let edit = *rng.choice(&["--add-label", "--remove-label"]);
    let label = *rng.choice(labels);
    words([
        "update",
        key,
        "--notes",
        notes,
        "--priority",
        &priority,
        edit,
        label,
    ])
}

fn expected_error(run: &Run, row: &dyn std::fmt::Debug, extra: &[&str]) -> String {
    let code =
        reported_code(run).unwrap_or_else(|| panic!("{row:?}: unstructured error: {}", run.stderr));
    let domain = matches!(
        code.as_str(),
        "ISSUE_NOT_FOUND"
            | "VALIDATION"
            | "STATUS_CONFLICT"
            | "ALREADY_CLAIMED"
            | "NOT_OWNER"
            | "CLAIMED_BY_OTHER"
            | "CYCLE"
    );
    assert!(
        domain || extra.contains(&code.as_str()),
        "{row:?}: {}",
        run.stderr
    );
    code
}

pub(crate) fn run_json(machine: &Machine, args: &[String]) -> Run {
    machine.run(args.iter().map(String::as_str).chain(["--json"]))
}

pub(crate) fn reply(run: &Run, context: &dyn std::fmt::Debug) -> Json {
    parse_json(&run.stdout).unwrap_or_else(|error| {
        panic!(
            "{context:?}: bead printed no JSON ({error}): {}",
            run.stdout
        )
    })
}

pub(crate) fn sorted(value: &Json) -> String {
    write(value, Format::SORTED_ASCII).expect("bead's JSON writes back")
}

pub(crate) fn status_disputed(issue: &Json) -> bool {
    issue
        .get("conflicts")
        .and_then(|c| c.get("status"))
        .is_some()
}

pub(crate) fn details(machine: &Machine, keys: &[String]) -> Json {
    let args = std::iter::once("show").chain(keys.iter().map(String::as_str));
    machine.bead(args).expect("bead show prints a list")
}

pub(crate) fn each<'m, R, F>(machines: &'m [Machine], f: F) -> Vec<R>
where
    R: Send,
    F: Fn(usize, &'m Machine) -> R + Sync,
{
    std::thread::scope(|scope| {
        let f = &f;
        let threads: Vec<_> = machines
            .iter()
            .enumerate()
            .map(|(n, machine)| scope.spawn(move || f(n, machine)))
            .collect();
        threads.into_iter().map(joined).collect()
    })
}

pub(crate) fn joined<R>(thread: std::thread::ScopedJoinHandle<'_, R>) -> R {
    thread
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn workspace(machine: &Machine) -> Workspace {
    beadroll_test_support::store::without_origin(machine, beadroll_store::Configuration::default())
}

pub(crate) fn replayed(machine: &Machine) -> State {
    let journal = load_journal(&workspace(machine)).expect("the machine's journal");
    replay(journal).expect("the machine's journal replays")
}

pub(crate) fn viewed(machine: &Machine) -> State {
    view(&workspace(machine)).expect("the machine's view")
}

pub(crate) fn realized(state: &State) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for issue in state.issues() {
        ids.extend(
            issue
                .hydrated()
                .unwrap()
                .claim_history()
                .iter()
                .map(|e| e.claim.id.to_string()),
        );
        ids.extend(issue.claim().map(|claim| claim.id.to_string()));
    }
    ids
}

pub(crate) fn missing<'a>(
    accepted: &'a BTreeSet<String>,
    realized: &BTreeSet<String>,
) -> Vec<&'a String> {
    (accepted.iter())
        .filter(|claim| !realized.contains(*claim))
        .collect()
}

pub(crate) fn json_file(path: &Path) -> Option<Json> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("{}: {error}", path.display()),
    };
    Some(parse_json(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display())))
}

mod concurrent_commands;
mod reference_model;
mod seeded_random;
