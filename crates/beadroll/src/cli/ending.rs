use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use beadroll_core::json::Value;
use beadroll_store::{PublicationState, Workspace};
use beadroll_sync::{NetworkMode, Spent};
use beadroll_test_support::Gate;

use super::{Failure, Held, Line, Reply, Tone, ended_with, finish};
use crate::cli::{AfterCommand, RunLifetime};
use crate::testing::{probe, tracker, tracker_without_remote, without_origin, workspace};

fn holding_a_probe() -> (Reply, Arc<AtomicUsize>) {
    let (probe, freed) = probe();
    let mut outcome = Reply::new(Value::Null, Vec::<String>::new());
    outcome.held = Some(Box::new(probe));
    (outcome, freed)
}

fn ending(after_command: AfterCommand, run_lifetime: RunLifetime) -> (bool, usize) {
    let (reply, freed) = holding_a_probe();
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

fn finishing(
    ws: &Workspace,
    publication_state: PublicationState,
    network_mode: NetworkMode,
    run_lifetime: RunLifetime,
) -> (Result<Option<Reply>, Failure>, Arc<AtomicUsize>) {
    let (outcome, freed) = holding_a_probe();
    ws.set_wrote(publication_state);
    (
        finish(
            outcome.into(),
            Some(ws),
            network_mode,
            &None,
            run_lifetime,
            |_| {},
        ),
        freed,
    )
}

#[test]
fn a_write_that_is_not_published_keeps_what_it_held_when_the_process_ends_with_it() {
    let (sandbox, machine) = tracker();
    let ws = workspace(&machine, sandbox.origin(), &[]);
    let (answer, freed) = finishing(
        &ws,
        PublicationState::Unpublished,
        NetworkMode::Offline,
        RunLifetime::Process,
    );
    assert!(answer.is_ok_and(|answer| answer.is_some()));
    assert_eq!(freed.load(Ordering::SeqCst), 0, "kept: the process ends");
    let (answer, freed) = finishing(
        &ws,
        PublicationState::Unpublished,
        NetworkMode::Offline,
        RunLifetime::Embedded,
    );
    assert!(answer.is_ok_and(|answer| answer.is_some()));
    assert_eq!(
        freed.load(Ordering::SeqCst),
        1,
        "freed: the process goes on"
    );
}

#[test]
fn a_command_that_wrote_nothing_keeps_what_it_held_though_it_is_not_offline() {
    let (sandbox, machine) = tracker();
    let ws = workspace(&machine, sandbox.origin(), &[]);
    let (answer, freed) = finishing(
        &ws,
        PublicationState::Published,
        NetworkMode::Online,
        RunLifetime::Process,
    );
    assert!(answer.is_ok_and(|answer| answer.is_some()));
    assert_eq!(freed.load(Ordering::SeqCst), 0, "kept: nothing to publish");
    let (answer, freed) = finishing(
        &ws,
        PublicationState::Published,
        NetworkMode::Online,
        RunLifetime::Embedded,
    );
    assert!(answer.is_ok_and(|answer| answer.is_some()));
    assert_eq!(
        freed.load(Ordering::SeqCst),
        1,
        "freed: the process goes on"
    );
}

#[test]
fn a_write_on_a_tracker_with_no_remote_keeps_what_it_held_when_the_process_ends_with_it() {
    let (_sandbox, machine) = tracker_without_remote();
    let ws = without_origin(&machine, beadroll_store::Configuration::default());
    assert!(
        matches!(ws.endpoint(None), Ok(None)),
        "a tracker with no remote"
    );
    let (answer, freed) = finishing(
        &ws,
        PublicationState::Unpublished,
        NetworkMode::Online,
        RunLifetime::Process,
    );
    let answer = answer.expect("finished").expect("answered");
    assert_eq!(freed.load(Ordering::SeqCst), 0, "kept: the process ends");
    assert_eq!(
        answer.lines,
        Vec::<Line>::new(),
        "nothing to say of publishing"
    );
    let (answer, freed) = finishing(
        &ws,
        PublicationState::Unpublished,
        NetworkMode::Online,
        RunLifetime::Embedded,
    );
    assert!(answer.is_ok_and(|answer| answer.is_some()));
    assert_eq!(
        freed.load(Ordering::SeqCst),
        1,
        "freed: the process goes on"
    );
}

#[test]
fn a_write_whose_remote_cannot_be_chosen_keeps_what_it_held_and_says_why() {
    let (sandbox, machine) = tracker();
    let other = sandbox.bare("other.git");
    machine.bead(["sync", "--remote", other.to_str().expect("a path")]);
    let elsewhere = sandbox.root().join("elsewhere.git");
    let elsewhere = elsewhere.to_str().expect("a path");
    let config = beadroll_store::Configuration::default()
        .with_remote(elsewhere)
        .unwrap();
    let ws = without_origin(&machine, config);
    assert!(ws.endpoint(None).is_err(), "two remotes chosen");
    let (answer, freed) = finishing(
        &ws,
        PublicationState::Unpublished,
        NetworkMode::Online,
        RunLifetime::Process,
    );
    let answer = answer.expect("finished").expect("answered");
    assert_eq!(
        freed.load(Ordering::SeqCst),
        0,
        "kept: nothing is published"
    );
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
        let (outcome, freed) = holding_a_probe();
        ws.set_wrote(PublicationState::Unpublished);
        let answer = finish(
            outcome.into(),
            Some(&ws),
            NetworkMode::Online,
            &nowhere,
            RunLifetime::Process,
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
    let (sandbox, machine) = tracker();
    let gate = Gate::new(&sandbox, "publish-reads");
    let held = gate.at("projection.read");
    let ws = workspace(&machine, sandbox.origin(), &[("BEAD_FAILPOINTS", &held)]);
    let (outcome, freed) = holding_a_probe();
    ws.set_wrote(PublicationState::Unpublished);
    let finished = AtomicUsize::new(0);
    let (answer, met) = std::thread::scope(|scope| {
        let meeting = scope.spawn(|| {
            let done = || finished.load(Ordering::SeqCst) > 0;
            gate.meet(&done, || freed.load(Ordering::SeqCst))
        });
        let answer = finish(
            outcome.into(),
            Some(&ws),
            NetworkMode::Online,
            &None,
            RunLifetime::Process,
            |_| {},
        );
        finished.store(1, Ordering::SeqCst);
        let met = meeting
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (answer, met)
    });
    assert_eq!(met, Some(1), "freed by the time the publish read a state");
    assert_eq!(ws.settings.failpoints.hits("projection.read"), 1);
    assert!(answer.is_ok_and(|answer| answer.is_some()));
    assert_eq!(freed.load(Ordering::SeqCst), 1, "and not again");
}
