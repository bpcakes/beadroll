use beadroll_core::code::Code;
use beadroll_store::Endpoint;
use beadroll_sync::synchronise;
use beadroll_test_support::{Json, PublishedPair};

use crate::support::{
    Gate, actor, alongside, claim_command, claiming_update, comments, pending_ids, sandbox,
};

const UNREACHABLE: &str = "publish.result@always=error(REMOTE_UNREACHABLE)";

fn setup() -> PublishedPair {
    PublishedPair::ownership(sandbox())
}

fn interrupted_claim(s: &PublishedPair, update: Option<(&str, &str)>) {
    let ws = s.ws(UNREACHABLE);
    let actor = actor(&s.a);
    let result = match update {
        Some((title, label)) => claiming_update(&ws, &actor, &s.key, title, Some(label)),
        None => claim_command(&ws, &actor, &s.key),
    };
    assert!(result.is_err(), "{result:?}");
    assert!(s.a.show(&s.key).get("claim").is_none());
    assert!(
        !pending_ids(&ws).is_empty(),
        "the interrupted claim left no attempt pending"
    );
}

fn failed_sync(s: &PublishedPair) {
    let ws = s.ws(UNREACHABLE);
    let error = synchronise(&ws, &Endpoint::at(s.sandbox.origin()).unwrap()).unwrap_err();
    assert_eq!(error.code(), Code::RemoteUnreachable, "{error}");
}

#[test]
fn refused_void_publish_must_not_activate_unaccepted_claim() {
    let s = setup();
    interrupted_claim(&s, None);
    let note = "local work after failed claim";
    s.a.bead(["comments", "add", &s.key, note, "--offline"]);
    let gate = Gate::new(&s.sandbox, "publish");
    let ws = s.ws(&format!(
        "publish.before={};backoff@always=skip",
        gate.action()
    ));
    let (report, accepted) = alongside(
        || synchronise(&ws, &Endpoint::at(s.sandbox.origin()).unwrap()),
        |done| {
            gate.meet(done, || {
                s.b.bead(["claim", &s.key]).unwrap()[0]["claim"].clone()
            })
        },
    );
    let accepted = accepted.expect("a's sync published");
    assert!(report.unwrap().attempts >= 2);
    let last = s.settle();
    assert_eq!(
        last["claim"], accepted,
        "failed A claim displaced the claim B actually acquired online after void publication \
         lost a CAS race"
    );
}

#[test]
fn failed_void_publish_retry_must_not_activate_unaccepted_claim() {
    let s = setup();
    interrupted_claim(&s, None);
    let note = "local work after failed claim";
    s.a.bead(["comments", "add", &s.key, note, "--offline"]);
    failed_sync(&s);
    let accepted = s.b.bead(["claim", &s.key]).unwrap()[0]["claim"].clone();
    let last = s.settle();
    assert_eq!(
        last["claim"], accepted,
        "retry took back only the void and permanently activated original unaccepted claim"
    );
}

#[test]
fn failed_void_push_must_leave_original_claim_unconfirmed() {
    let s = setup();
    interrupted_claim(&s, None);
    let note = "local work after failed claim";
    s.a.bead(["comments", "add", &s.key, note, "--offline"]);
    failed_sync(&s);
    assert!(
        s.a.show(&s.key).get("claim").is_none(),
        "unconfirmed void masks itself but unmasks original claim while remote never accepted \
         either"
    );
}

#[test]
fn failed_multievent_update_void_retry_must_not_commit_edits() {
    let s = setup();
    interrupted_claim(&s, Some(("unaccepted title", "unaccepted")));
    s.a.bead(["comments", "add", &s.key, "independent work"]);
    failed_sync(&s);
    let last = s.settle();
    assert_eq!(
        last["title"].as_str(),
        Some("ownership target"),
        "failed atomic update edits revived when retry rolled back their void records"
    );
    let labels = last["labels"].as_array().unwrap_or_default();
    assert!(!labels.contains(&Json::from("unaccepted")));
    assert!(last.get("claim").is_none());
}

#[test]
fn quiet_reconcile_of_unaccepted_claim_preserves_independent_work() {
    let s = setup();
    interrupted_claim(&s, None);
    s.a.bead(["comments", "add", &s.key, "independent work"]);
    let last = s.settle();
    assert!(last.get("claim").is_none());
    assert_eq!(comments(&last), ["independent work"]);
    assert_eq!(
        s.a.bead(["info"]).unwrap()["integrity"],
        Json::Array(Vec::new())
    );
}

#[test]
fn nonzero_applied_push_with_interleaved_writer_must_not_fork() {
    let s = setup();
    let gate = Gate::new(&s.sandbox, "backoff");
    let ws = s.ws(&format!("push.reply=fail-reply;backoff={}", gate.action()));
    let actor = actor(&s.a);
    let (result, written) = alongside(
        || claim_command(&ws, &actor, &s.key),
        |done| {
            gate.meet(done, || {
                let note = "writer acquires lock between retries";
                s.a.bead(["comments", "add", &s.key, note]);
            })
        },
    );
    assert_eq!(ws.settings.failpoints.hits("push.reply"), 1);
    assert!(
        written.is_some(),
        "no round followed the lost acknowledgement"
    );
    s.b.bead(["sync"]);
    assert!(s.b.show(&s.key).get("claim").is_some());
    assert!(
        result.is_ok(),
        "accepted claim was rolled back on ambiguous git failure; local writer now forks the \
         journal: {result:?}"
    );
    s.a.bead(["sync"]);
    s.b.bead(["sync"]);
    assert_eq!(
        s.a.export(),
        s.b.export(),
        "the two machines' trackers differ"
    );
    for machine in [&s.a, &s.b] {
        let info = machine.bead(["info"]).expect("info");
        assert_eq!(
            info["integrity"].as_array().map(|rows| rows.len()),
            Some(0),
            "{info:?}"
        );
    }
}
