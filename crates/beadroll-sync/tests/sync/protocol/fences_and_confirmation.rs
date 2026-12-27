use beadroll_store::{Endpoint, segment_files, write_attempt_file};
use beadroll_sync::{Error, Link, Mode, PublishMode, PushOutcome, Tx, locked};
use beadroll_test_support::{
    GIVE_UP_ON_A_HELD_PUSH, Json, Machine, PublishedPair, REMOTE_SETTLES, sync_in_order, wait_until,
};

use super::during_lost_reply;
use crate::support::{
    Gate, actor, alongside, claim, claiming_update, comments, pending_ids, release_command,
    sandbox, sync_at, workspace,
};

fn setup() -> PublishedPair {
    PublishedPair::for_claim_update(sandbox(), Machine::new)
}

#[test]
fn fence_wins_against_a_real_push_still_running_after_timeout() {
    let s = setup();
    let held = s.sandbox.hold_first_push();
    let origin = s.sandbox.origin();
    let ws = workspace(&s.a, origin, &[]);
    let short = workspace(
        &s.a,
        origin,
        &[("BEAD_NET_TIMEOUT", GIVE_UP_ON_A_HELD_PUSH)],
    );
    let actor = actor(&s.a);
    let outcome = locked(&ws, || -> Result<PushOutcome, Error> {
        let mut link = Link::new(&ws, &Endpoint::at(origin).unwrap())?;
        let tip = link.fetch()?;
        link.merge(tip.as_ref())?;
        let mut tx = Tx::new(&ws, &actor)?;
        claim(&mut tx, Mode::Online, &s.key)?;
        let id = tx.ownership().summary()[0].id;
        let pending = ws.dir.join("pending").join(format!("{id}.json"));
        write_attempt_file(&ws, &pending, tx.ownership().payload()?.events())?;
        Link::new(&short, &Endpoint::at(origin).unwrap())?.publish(
            tip.as_ref(),
            "claim",
            Some(tx.ownership().payload()?),
            PublishMode::IfChanged,
        )
    })
    .unwrap();
    assert_eq!(outcome, PushOutcome::Uncertain);
    assert!(held.started.exists());
    assert!(!held.finished.exists());
    assert_eq!(pending_ids(&ws).len(), 1);
    assert!(s.a.show(&s.key).get("claim").is_none());
    s.a.bead(["comments", "add", &s.key, "independent local work"]);
    let synced = sync_at(&ws, origin).unwrap();
    let fenced = synced.tip.unwrap();
    assert_eq!(pending_ids(&ws), Vec::<String>::new());
    held.release();
    wait_until("the released hook to finish", REMOTE_SETTLES, || {
        held.finished.exists()
    });
    s.sandbox.await_remote_settled();
    assert_eq!(s.remote_tip(), fenced.as_str());
    sync_in_order(&[&s.b, &s.a]);
    assert!(s.a.show(&s.key).get("claim").is_none());
    assert!(s.b.show(&s.key).get("claim").is_none());
    assert_eq!(s.a.export(), s.b.export());
    assert_eq!(comments(&s.a.show(&s.key)), ["independent local work"]);
    assert_eq!(s.a.info()["integrity"], Json::Array(Vec::new()));
}

#[test]
fn reader_sees_all_or_none_of_accepted_claim_and_bundled_edits() {
    let s = setup();
    let (writing, written) = (
        Gate::new(&s.sandbox, "confirming"),
        Gate::new(&s.sandbox, "confirmed"),
    );
    let ws = s.ws(&format!(
        "atomic-write:claims/@always={};atomic-written:claims/@always={}",
        writing.action(),
        written.action()
    ));
    let actor = actor(&s.a);
    let (result, observed) = alongside(
        || claiming_update(&ws, &actor, &s.key, "after", Some("accepted")),
        |done| {
            let before = writing.meet(done, || s.a.show(&s.key));
            let after = written.meet(done, || s.a.show(&s.key));
            [before, after]
        },
    );
    result.unwrap();
    assert_eq!(
        ws.settings.failpoints.hits("atomic-write:claims/"),
        1,
        "the attempt must be confirmed by exactly one write"
    );
    let observed: Vec<Json> = observed.into_iter().flatten().collect();
    assert_eq!(observed.len(), 2, "the reader did not run around the write");
    for current in &observed {
        PublishedPair::assert_atomic_update(current);
    }
    assert_eq!(observed[1]["title"].as_str(), Some("after"));
}

#[test]
fn recovered_atomic_update_is_not_applied_again_after_a_later_observed_edit() {
    let s = setup();
    let (result, title) = during_lost_reply(
        &s,
        |ws, actor, key| claiming_update(ws, actor, key, "accepted first", None),
        || {
            s.a.sync();
            let title = s.a.show(&s.key)["title"].clone();
            s.a.bead(["update", &s.key, "--title", "later observed edit"]);
            title
        },
    );
    result.unwrap();
    assert_eq!(title.as_str(), Some("accepted first"));
    sync_in_order(&[&s.b, &s.a]);
    assert_eq!(
        s.a.show(&s.key)["title"].as_str(),
        Some("later observed edit"),
        "acknowledgement recovery executes the already accepted bundled edit again, overwriting \
         later work that had seen it"
    );
}

#[test]
fn release_recovers_a_successful_push_with_lost_acknowledgement() {
    let s = setup();
    s.a.bead(["claim", &s.key]);
    let ws = s.ws("push.reply=fail-reply;backoff@always=skip");
    let result = release_command(&ws, &actor(&s.a), &s.key);
    assert_eq!(ws.settings.failpoints.hits("push.reply"), 1);
    assert_eq!(ws.settings.failpoints.hits("backoff"), 1);
    s.b.sync();
    assert!(s.b.show(&s.key).get("claim").is_none());
    assert!(s.a.show(&s.key).get("claim").is_none());
    assert_eq!(pending_ids(&ws), Vec::<String>::new());
    assert!(
        ws.committed(),
        "recovering our accepted release records its effect"
    );
    assert!(!ws.wrote(), "the recovered release is already published");
    assert!(
        result.is_ok(),
        "accepted release recovered from remote but command reports {result:?}"
    );
}

#[test]
fn an_accepted_release_succeeds_when_what_is_published_cannot_be_noted() {
    let s = setup();
    s.a.bead(["claim", &s.key]);
    let confirmed = Gate::new(&s.sandbox, "confirmed");
    let ws = s.ws(&confirmed.at("ownership.after-confirm"));
    let journal = segment_files(&ws).unwrap().swap_remove(0);
    let unreadable = journal.with_file_name("000002.jsonl");
    let actor = actor(&s.a);
    let (released, stopped) = alongside(
        || release_command(&ws, &actor, &s.key),
        |done| {
            confirmed.meet(done, || {
                std::os::unix::fs::symlink("elsewhere", &unreadable).unwrap();
            })
        },
    );
    stopped.expect("the release was accepted");
    std::fs::remove_file(&unreadable).unwrap();
    assert_eq!(
        released.expect("nobody else can answer for it"),
        Mode::Online
    );
    s.b.sync();
    assert!(s.b.show(&s.key).get("claim").is_none());
}
