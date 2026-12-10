pub(crate) use seeded_random::Rng;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

use crate::commands::fixtures::machine_settings;
use beadroll_core::json::{Format, write};
use beadroll_core::replay::replay;
use beadroll_core::state::State;
use beadroll_store::{Workspace, load_journal, view};
use beadroll_test_support::{Json, Machine, Run, Sandbox, parse_json};

pub(crate) fn machines(sandbox: &Sandbox, name: &str) -> Vec<Machine> {
    (0..6)
        .map(|n| crate::rust_only(sandbox, &format!("{name}{n}")))
        .collect()
}

pub(crate) fn words<const N: usize>(parts: [&str; N]) -> Vec<String> {
    parts.map(str::to_owned).to_vec()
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
    let settings = machine_settings(machine);
    let store = machine.store();
    let wid = store.file_name().and_then(OsStr::to_str);
    let wid = wid.unwrap_or_else(|| panic!("{} names no workspace", store.display()));
    Workspace::new(
        settings,
        wid,
        None,
        None,
        beadroll_store::Configuration::default(),
    )
    .expect("the workspace")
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
