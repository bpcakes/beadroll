use std::sync::atomic::Ordering;

use beadroll_core::json::Value;
use beadroll_store::{PublicationState, Workspace};
use beadroll_sync::{NetworkMode, Spent};

use super::{Dispatched, Held, Line, OutputMode, Reply, Tone, ended_with, finish, paint};
use crate::cli::{AfterCommand, RunLifetime};
use crate::testing::{
    Probe, check_release_before_read, conflicting_remotes, probe, tracker, tracker_without_remote,
    without_origin, workspace,
};

fn holding(probe: Probe) -> Reply {
    let mut outcome = Reply::new(Value::Null, Vec::<String>::new());
    outcome.held = Some(Box::new(probe));
    outcome
}

fn ending(after_command: AfterCommand, run_lifetime: RunLifetime) -> (bool, usize) {
    let (probe, freed) = probe();
    let reply = holding(probe);
    let kept = ended_with(reply.held, after_command, run_lifetime);
    (kept, freed.load(Ordering::SeqCst))
}

#[test]
fn what_a_command_held_is_kept_only_by_a_process_that_ends_with_it_and_publishes_nothing() {
    assert_eq!(
        ending(AfterCommand::Return, RunLifetime::Process),
        (true, 0)
    );
    assert_eq!(
        ending(AfterCommand::Publish, RunLifetime::Process),
        (false, 1)
    );
    assert_eq!(
        ending(AfterCommand::Return, RunLifetime::Embedded),
        (false, 1)
    );
    assert_eq!(
        ending(AfterCommand::Publish, RunLifetime::Embedded),
        (false, 1)
    );
    assert!(!ended_with(
        None,
        crate::cli::AfterCommand::Return,
        crate::cli::RunLifetime::Process
    ));
    let spent: Option<Box<dyn Held>> = Some(Box::new(Spent::default()));
    assert!(ended_with(
        spent,
        crate::cli::AfterCommand::Return,
        crate::cli::RunLifetime::Process
    ));
}

fn retained_in_process(ws: &Workspace, state: PublicationState, network: NetworkMode) -> Reply {
    let run = |lifetime, drops| {
        let (probe, freed) = probe();
        ws.set_wrote(state);
        let answer = finish(
            Dispatched {
                outcome: holding(probe).into(),
                network,
                remote: None,
            },
            Some(ws),
            lifetime,
            OutputMode::Human,
            paint::Color::Plain,
            |_| {},
        )
        .expect("finished")
        .expect("answered");
        assert_eq!(freed.load(Ordering::SeqCst), drops, "{lifetime:?}");
        answer
    };
    let answer = run(RunLifetime::Process, 0);
    run(RunLifetime::Embedded, 1);
    answer
}

#[test]
fn a_write_that_is_not_published_keeps_what_it_held_when_the_process_ends_with_it() {
    let (sandbox, machine) = tracker();
    let ws = workspace(&machine, sandbox.origin(), &[]);
    retained_in_process(&ws, PublicationState::Unpublished, NetworkMode::Offline);
}

#[test]
fn a_command_that_wrote_nothing_keeps_what_it_held_though_it_is_not_offline() {
    let (sandbox, machine) = tracker();
    let ws = workspace(&machine, sandbox.origin(), &[]);
    retained_in_process(&ws, PublicationState::Published, NetworkMode::Online);
}

#[test]
fn a_write_on_a_tracker_with_no_remote_keeps_what_it_held_when_the_process_ends_with_it() {
    let (_sandbox, machine) = tracker_without_remote();
    let ws = without_origin(&machine, beadroll_store::Configuration::default());
    assert!(
        matches!(ws.endpoint(None), Ok(None)),
        "a tracker with no remote"
    );
    let answer = retained_in_process(&ws, PublicationState::Unpublished, NetworkMode::Online);
    assert_eq!(
        answer.lines,
        Vec::<Line>::new(),
        "nothing to say of publishing"
    );
}

#[test]
fn a_write_whose_remote_cannot_be_chosen_keeps_what_it_held_and_says_why() {
    let (_sandbox, ws) = conflicting_remotes();
    assert!(ws.endpoint(None).is_err(), "two remotes chosen");
    let answer = retained_in_process(&ws, PublicationState::Unpublished, NetworkMode::Online);
    let said = Line::toned(
        Tone::Warning,
        "recorded locally, not yet published (CONFIG)",
    );
    assert_eq!(answer.lines, vec![said]);
}

#[test]
fn a_write_given_an_unreachable_remote_tries_it_and_lets_go_of_what_it_held() {
    let (sandbox, machine) = tracker();
    let nowhere = Some(sandbox.root().join("nowhere.git").into_os_string());
    let said = Line::toned(
        Tone::Warning,
        "recorded locally, not yet published (REMOTE_UNREACHABLE)",
    );
    let with_origin = workspace(&machine, sandbox.origin(), &[]);
    for ws in [
        with_origin,
        without_origin(&machine, beadroll_store::Configuration::default()),
    ] {
        let (probe, freed) = probe();
        let outcome = holding(probe);
        ws.set_wrote(PublicationState::Unpublished);
        let answer = finish(
            Dispatched {
                outcome: outcome.into(),
                network: NetworkMode::Online,
                remote: nowhere.clone(),
            },
            Some(&ws),
            RunLifetime::Process,
            OutputMode::Human,
            paint::Color::Plain,
            |_| {},
        );
        let answer = answer.expect("finished").expect("answered");
        assert_eq!(
            freed.load(Ordering::SeqCst),
            1,
            "freed: a remote was chosen"
        );
        assert_eq!(answer.lines, vec![said.clone()]);
    }
}

#[test]
fn a_write_that_publishes_lets_go_of_what_it_held_before_the_publish_reads_a_state() {
    let answer = check_release_before_read(|ws, probe| {
        ws.set_wrote(PublicationState::Unpublished);
        finish(
            Dispatched {
                outcome: holding(probe).into(),
                network: NetworkMode::Online,
                remote: None,
            },
            Some(ws),
            RunLifetime::Process,
            OutputMode::Human,
            paint::Color::Plain,
            |_| {},
        )
    });
    assert!(answer.is_ok_and(|answer| answer.is_some()));
}
