mod duplicates;

use super::*;
use crate::board_sync::tests_support::BoardSetup;
use beadroll_core::id::ReplicaId;

struct Questions {
    dir: TestDir,
    setup: BoardSetup,
    client: Box<BoardStore>,
    author: ReplicaId,
    question: EventId,
    original: Vec<u8>,
}

impl Questions {
    fn new() -> Self {
        let dir = TestDir::new();
        let setup = dir.tx_board_setup("home-a");
        let client = setup.init().store;
        let author = setup.join_home(&dir.peer_home()).store;
        let question = emit_op(
            &author,
            "bob",
            BoardWriteMode::Online,
            open_op("release", "Launch preview?"),
        );
        pull_board(&client, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
        Self {
            dir,
            setup,
            client,
            author: author.initial_binding().replica,
            question,
            original: seg1_bytes(&author),
        }
    }

    fn answer(&self, body: &str) -> EventId {
        emit_op(
            &self.client,
            "alice",
            BoardWriteMode::Offline,
            reply_op(self.question, body, Some(self.question)),
        )
    }

    fn question_line(&self, id: EventId, body: &str) -> Vec<u8> {
        encode_board_event(&BoardEvent {
            id,
            replica: self.author,
            deps: vec![],
            actor: ActorMeta::named("bob"),
            op: open_op("release", body),
        })
        .unwrap()
    }

    fn other_replica(&self) -> ReplicaId {
        (0..3)
            .map(ReplicaId::from_u32)
            .find(|&r| r != self.author && r != self.client.initial_binding().replica)
            .unwrap()
    }

    fn replacement(&self, other: ReplicaId) -> Vec<u8> {
        encode_board_event(&BoardEvent {
            id: self.question,
            replica: other,
            deps: vec![],
            actor: ActorMeta::named("bob"),
            op: open_op("release", "Launch production?"),
        })
        .unwrap()
    }

    fn rewrite(&self, segments: &[&[u8]]) {
        rewrite_board_segments(
            &self.setup.remote,
            "replace foreign question",
            &[(self.author.as_str(), segments)],
        );
    }

    fn exchange(&self) {
        let ex = exchange_board(
            &self.client,
            &mut BoardStateValidator::new(),
            None,
            Deadline::Never,
        )
        .unwrap();
        assert_eq!(ex.publication, BoardPublication::Confirmed);
    }

    fn assert_refused(&self) {
        let before = self.client.initial_binding();
        let snapshot = projection(&self.client);
        let check = |err: Error| {
            assert!(matches!(err, Error::JournalFork(_)), "{err}");
            assert!(
                err.to_string().contains(&self.question.to_string()),
                "{err}"
            );
        };
        check(rekey_board(&self.client, ForceMode::Safe, Deadline::Never).unwrap_err());
        check(
            pull_board(
                &self.client,
                &mut BoardStateValidator::new(),
                Deadline::Never,
            )
            .unwrap_err(),
        );
        check(
            exchange_board(
                &self.client,
                &mut BoardStateValidator::new(),
                None,
                Deadline::Never,
            )
            .unwrap_err()
            .error,
        );
        check(rekey_board(&self.client, ForceMode::Force, Deadline::Never).unwrap_err());
        assert_eq!(
            self.client
                .lock_ws(Deadline::Never, None)
                .unwrap()
                .binding(),
            before
        );
        assert!(!self.client.has_pending_rekey().unwrap());
        assert_eq!(projection(&self.client), snapshot);
    }

    fn read_fresh(&self, name: &str) -> Vec<String> {
        let observer = self.setup.join_home(&self.dir.path().join(name));
        let p = projection(&observer.store);
        p.thread(self.question)
            .unwrap()
            .message_order
            .iter()
            .map(|&id| p.message(id).unwrap().body.clone())
            .collect()
    }
}

#[test]
fn redirected_reply_refuses_pull_exchange_and_rekey_before_installing_a_foreign_fork() {
    let q = Questions::new();
    q.answer("Yes to preview");
    let own = seg1_bytes(&q.client);
    q.rewrite(&[&q.question_line(q.question, "Launch production?")]);
    q.assert_refused();
    assert_eq!(seg1_bytes(&q.client), own);
    assert_eq!(
        projection(&q.client).message(q.question).unwrap().body,
        "Launch preview?"
    );
    assert_eq!(q.read_fresh("fresh"), ["Launch production?"]);
    q.rewrite(&[&q.original]);
    q.exchange();
    assert_eq!(
        q.read_fresh("recovered"),
        ["Launch preview?", "Yes to preview"]
    );
}

#[test]
fn foreign_removal_then_changed_return_cannot_retarget_an_offline_answer() {
    let q = Questions::new();
    q.answer("Yes to preview");
    let unrelated = q.question_line(uuid7(&q.client.workspace().settings.clock), "Unrelated");
    q.rewrite(&[&unrelated]);
    pull_board(&q.client, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    assert!(projection(&q.client).message(q.question).is_none());
    q.rewrite(&[
        &unrelated,
        &q.question_line(q.question, "Launch production?"),
    ]);
    q.assert_refused();
    assert_eq!(q.read_fresh("fresh"), ["Launch production?"]);
    q.rewrite(&[&unrelated, &q.original]);
    q.exchange();
    assert_eq!(
        q.read_fresh("recovered"),
        ["Launch preview?", "Yes to preview"]
    );
}

#[test]
fn reply_after_accepted_replacement_survives_rekey_and_exchange() {
    let q = Questions::new();
    q.rewrite(&[&q.question_line(q.question, "Launch production?")]);
    let changed = pull_board(&q.client, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    assert_eq!(changed.forks.len(), 1);
    q.answer("No to production");
    let next = encode_board_event(&BoardEvent {
        id: uuid7(&q.client.workspace().settings.clock),
        replica: q.author,
        deps: vec![q.question],
        actor: ActorMeta::named("bob"),
        op: reply_op(q.question, "Additional context", None),
    })
    .unwrap();
    let mut extended = q.question_line(q.question, "Launch production?");
    extended.extend(next);
    q.rewrite(&[&extended]);
    let recovery = rekey_board(&q.client, ForceMode::Safe, Deadline::Never).unwrap();
    assert_eq!(recovery.reemitted.len(), 1);
    q.exchange();
    let messages = q.read_fresh("fresh");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0], "Launch production?");
    assert!(messages.iter().any(|body| body == "No to production"));
    assert!(messages.iter().any(|body| body == "Additional context"));
}

#[test]
fn replacing_a_question_behind_a_rotated_bridge_is_refused_before_any_segments_change() {
    let q = Questions::new();
    let bridge = encode_board_event(&BoardEvent {
        id: uuid7(&q.client.workspace().settings.clock),
        replica: q.author,
        deps: vec![q.question],
        actor: ActorMeta::named("bob"),
        op: BoardOp::Checkpoint,
    })
    .unwrap();
    q.rewrite(&[&q.original, &bridge]);
    pull_board(&q.client, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    let answer = q.answer("Yes to preview");
    let before = projection(&q.client);
    assert!(
        !before
            .ancestry()
            .deps_of(answer)
            .unwrap()
            .contains(&q.question)
    );
    let unrelated = q.question_line(uuid7(&q.client.workspace().settings.clock), "Unrelated");
    q.rewrite(&[
        &unrelated,
        &q.question_line(q.question, "Launch production?"),
    ]);
    q.assert_refused();
    assert_eq!(before, projection(&q.client));
}

#[test]
fn an_appended_duplicate_cannot_hide_a_replacement_in_a_later_unchanged_segment() {
    let q = Questions::new();
    q.answer("Yes to preview");
    let changed = q.question_line(q.question, "Launch production?");
    q.rewrite(&[&q.original, &changed]);
    q.assert_refused();
    let unrelated = q.question_line(uuid7(&q.client.workspace().settings.clock), "Unrelated");
    q.rewrite(&[&unrelated, &changed]);
    q.assert_refused();
    assert_eq!(q.read_fresh("fresh"), ["Launch production?"]);
}

#[test]
fn moving_a_foreign_question_to_a_new_replica_does_not_redirect_a_local_reply() {
    let q = Questions::new();
    q.answer("Yes to preview");
    let other = q.other_replica();
    let moved = q.replacement(other);
    rewrite_board_segments(
        &q.setup.remote,
        "move question",
        &[(other.as_str(), &[&moved])],
    );
    q.assert_refused();
    assert_eq!(q.read_fresh("fresh"), ["Launch production?"]);
}
