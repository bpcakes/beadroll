use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_test_support::board::run_remote_git;

use super::*;

impl Questions {
    fn own(&self) -> ReplicaId {
        self.client.initial_binding().replica
    }

    fn local_file(&self, replica: ReplicaId, file: &str) -> std::path::PathBuf {
        self.client
            .dir()
            .join(layout::EVENTS)
            .join(replica.as_str())
            .join(file)
    }

    fn unrelated(&self) -> Vec<u8> {
        self.question_line(uuid7(&self.client.workspace().settings.clock), "Unrelated")
    }

    fn add_remote_segment_zero(&self, data: &[u8]) {
        let git =
            |args: &[&str], input: Option<&[u8]>| run_remote_git(&self.setup.remote, args, input);
        let parent = git(&["rev-parse", DEFAULT_BOARD_REF], None);
        let path = format!("events/{}/000000.jsonl", self.own());
        let blob = git(&["hash-object", "-w", "--stdin"], Some(data));
        git(&["read-tree", &parent], None);
        git(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "100644",
                &blob,
                &path,
            ],
            None,
        );
        let tree = git(&["write-tree"], None);
        let commit = git(
            &[
                "commit-tree",
                &tree,
                "-p",
                &parent,
                "-m",
                "prepend duplicate",
            ],
            None,
        );
        git(&["update-ref", DEFAULT_BOARD_REF, &commit, &parent], None);
    }
}

#[test]
fn a_published_answer_blocks_new_variants_before_the_original_is_displaced() {
    let q = Questions::new();
    q.answer("Yes to preview");
    q.exchange();
    let own = seg1_bytes(&q.client);
    let alternative = q.question_line(q.question, "Launch production?");
    rewrite_board_segments(
        &q.setup.remote,
        "append a second version",
        &[
            (q.author.as_str(), &[&q.original, &alternative]),
            (q.own().as_str(), &[&own]),
        ],
    );
    q.assert_refused();
    assert!(!q.local_file(q.author, "000002.jsonl").exists());

    q.rewrite(&[&q.unrelated(), &alternative]);
    q.assert_refused();
    assert_eq!(seg1_bytes(&q.client), own);
}

#[test]
fn a_lower_own_segment_cannot_insert_a_variant_behind_an_offline_answer() {
    let q = Questions::new();
    emit_op(
        &q.client,
        "alice",
        BoardWriteMode::Online,
        open_op("other", "Published"),
    );
    let published = seg1_bytes(&q.client);
    let reply = q.answer("Yes to preview");
    let alternative = q.replacement(q.own());
    q.add_remote_segment_zero(&alternative);
    q.assert_refused();
    assert!(!q.local_file(q.own(), "000000.jsonl").exists());

    rewrite_board_segments(
        &q.setup.remote,
        "displace the foreign question",
        &[
            (q.author.as_str(), &[&q.unrelated()]),
            (q.own().as_str(), &[&published]),
        ],
    );
    q.add_remote_segment_zero(&alternative);
    q.assert_refused();
    assert!(projection(&q.client).message(reply).is_some());

    // Simulate an earlier client having accepted the first pull.
    std::fs::write(q.local_file(q.own(), "000000.jsonl"), &alternative).unwrap();
    q.assert_refused();
    assert!(projection(&q.client).message(reply).is_none());
}

#[test]
fn a_new_foreign_append_can_preserve_a_cross_replica_conflict() {
    let q = Questions::new();
    q.answer("Yes to preview");
    q.exchange();
    let published = seg1_bytes(&q.client);
    let other = q.other_replica();
    let alternative = q.replacement(other);
    let duplicate = q.local_file(other, "000001.jsonl");
    std::fs::create_dir(duplicate.parent().unwrap()).unwrap();
    std::fs::write(&duplicate, &alternative).unwrap();
    let edit = emit_op(
        &q.client,
        "alice",
        BoardWriteMode::Offline,
        open_op("other", "Local edit"),
    );
    let mut extended = q.original.clone();
    extended.extend(q.unrelated());
    rewrite_board_segments(
        &q.setup.remote,
        "extend the original segment",
        &[
            (q.author.as_str(), &[&extended]),
            (other.as_str(), &[&alternative]),
            (q.own().as_str(), &[&published]),
        ],
    );
    let pulled = pull_board(&q.client, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    assert!(pulled.forks.is_empty());
    assert_eq!(
        std::fs::read(q.local_file(q.author, "000001.jsonl")).unwrap(),
        extended
    );
    assert!(pulled.state.projection().message(q.question).is_none());
    assert!(pulled.state.projection().message(edit).is_some());
}

#[test]
fn existing_variants_accept_an_append_but_cannot_be_promoted_by_a_later_fork() {
    let q = Questions::new();
    q.answer("Yes to preview");
    let alternative = q.question_line(q.question, "Launch production?");
    let second = q.local_file(q.author, "000002.jsonl");
    // A client from before the guard could have installed the duplicate.
    std::fs::write(&second, &alternative).unwrap();
    let mut extended = alternative;
    extended.extend(q.unrelated());
    q.rewrite(&[&q.original, &extended]);
    let pulled = pull_board(&q.client, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    assert!(pulled.forks.is_empty());
    assert_eq!(std::fs::read(&second).unwrap(), extended);
    assert!(pulled.state.projection().message(q.question).is_none());

    q.rewrite(&[&q.unrelated(), &extended]);
    q.assert_refused();
    assert_eq!(
        std::fs::read(q.local_file(q.author, "000001.jsonl")).unwrap(),
        q.original
    );
}

#[test]
fn archiving_a_higher_segment_cannot_promote_a_quarantined_ancestor() {
    let q = Questions::new();
    q.answer("Yes to preview");
    let alternative = q.question_line(q.question, "Launch production?");
    std::fs::write(q.local_file(q.author, "000002.jsonl"), q.unrelated()).unwrap();
    let third = q.local_file(q.author, "000003.jsonl");
    std::fs::write(&third, &alternative).unwrap();
    q.rewrite(&[&q.original, &q.unrelated()]);
    q.assert_refused();
    assert_eq!(std::fs::read(third).unwrap(), alternative);
}

#[test]
fn rekey_cannot_promote_a_variant_by_dropping_the_old_replica() {
    let q = Questions::new();
    q.answer("Yes to preview");
    let zero = q.local_file(q.own(), "000000.jsonl");
    let alternative = q.replacement(q.own());
    std::fs::write(&zero, &alternative).unwrap();
    let err = rekey_board(&q.client, ForceMode::Safe, Deadline::Never).unwrap_err();
    assert!(matches!(err, Error::JournalFork(_)), "{err}");
    assert!(err.to_string().contains(&q.question.to_string()), "{err}");
    assert_eq!(std::fs::read(zero).unwrap(), alternative);
    assert!(!q.client.has_pending_rekey().unwrap());
}

#[test]
fn ambiguity_in_archives_alone_cannot_choose_a_replacement() {
    let q = Questions::new();
    q.answer("Yes to preview");
    let unrelated = q.unrelated();
    q.rewrite(&[&unrelated]);
    pull_board(&q.client, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    std::fs::write(
        q.local_file(q.author, "000001.jsonl.fork-123"),
        q.question_line(q.question, "Launch production?"),
    )
    .unwrap();
    q.rewrite(&[&unrelated, &q.original]);
    q.assert_refused();
}

#[test]
fn duplicates_outside_the_observed_past_do_not_block_foreign_recovery() {
    let q = Questions::new();
    let answer = q.answer("Yes to preview");
    let other = uuid7(&q.client.workspace().settings.clock);
    let first = q.question_line(other, "First");
    let second = q.question_line(other, "Second");
    q.rewrite(&[&q.original, &first, &second]);
    pull_board(&q.client, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    q.rewrite(&[&q.original, &q.unrelated(), &second]);
    let recovered =
        pull_board(&q.client, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    let projection = recovered.state.projection();
    assert_eq!(projection.message(other).unwrap().body, "Second");
    assert_eq!(projection.message(answer).unwrap().body, "Yes to preview");
}

#[test]
fn rekey_cannot_abandon_a_published_answer_to_a_conflicted_question() {
    let q = Questions::new();
    let answer = q.answer("Yes to preview");
    q.exchange();
    let published = seg1_bytes(&q.client);
    let other = q.other_replica();
    let alternative = q.replacement(other);
    let duplicate = q.local_file(other, "000001.jsonl");
    // A client from before the guard installed the second variant.
    std::fs::create_dir(duplicate.parent().unwrap()).unwrap();
    std::fs::write(&duplicate, &alternative).unwrap();
    let mut extended = alternative.clone();
    extended.extend(
        encode_board_event(&BoardEvent {
            id: uuid7(&q.client.workspace().settings.clock),
            replica: other,
            deps: vec![q.question],
            actor: ActorMeta::named("dana"),
            op: open_op("other", "Unrelated"),
        })
        .unwrap(),
    );
    rewrite_board_segments(
        &q.setup.remote,
        "extend the competing segment",
        &[
            (q.author.as_str(), &[&q.original]),
            (other.as_str(), &[&extended]),
            (q.own().as_str(), &[&published]),
        ],
    );

    let assert_rekey_refused = || {
        for mode in [ForceMode::Safe, ForceMode::Force] {
            let err = rekey_board(&q.client, mode, Deadline::Never).unwrap_err();
            assert!(matches!(err, Error::JournalFork(_)), "{err}");
            assert!(err.to_string().contains(&q.question.to_string()), "{err}");
            assert_eq!(
                q.client.lock_ws(Deadline::Never, None).unwrap().binding(),
                q.client.initial_binding(),
            );
            assert!(!q.client.has_pending_rekey().unwrap());
        }
    };
    assert_rekey_refused();
    assert_eq!(std::fs::read(&duplicate).unwrap(), alternative);

    let pulled = pull_board(&q.client, &mut BoardStateValidator::new(), Deadline::Never).unwrap();
    assert!(pulled.forks.is_empty());
    assert_eq!(std::fs::read(&duplicate).unwrap(), extended);
    assert!(pulled.state.projection().message(q.question).is_none());
    assert!(pulled.state.projection().message(answer).is_none());
    assert_rekey_refused();

    rewrite_board_segments(
        &q.setup.remote,
        "remove the original question and the published answer",
        &[
            (q.author.as_str(), &[&q.unrelated()]),
            (other.as_str(), &[&extended]),
        ],
    );
    q.assert_refused();
    assert_eq!(seg1_bytes(&q.client), published);
    assert_eq!(q.read_fresh("fresh"), ["Launch production?"]);
}
