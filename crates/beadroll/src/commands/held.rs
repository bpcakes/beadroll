use std::ffi::OsString;

use beadroll_store::Workspace;
use beadroll_sync::NetworkMode;
use beadroll_test_support::Machine;

use super::{
    ClaimNextArgs, CommentArgs, CommentsView, Context, ContextBundle, CreateArgs, Failure,
    FilterArgs, LogArgs, LogDetail, Lookup, Outcome, OwnershipArgs, ShowArgs, Transition,
    TransitionArgs, UpdateArgs, claim, comments, create, dep, history, import, info, show,
    transition, update,
};
use crate::testing::{actor, tracker, workspace};

fn issue(machine: &Machine, title: &str) -> OsString {
    let made = machine.bead(["create", title]).expect("an issue");
    OsString::from(made["id"].as_str().expect("a key"))
}

fn words(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

fn transit(
    ctx: &Context<'_>,
    op: Transition,
    key: &OsString,
    network: NetworkMode,
) -> Result<Outcome, Failure> {
    let args = TransitionArgs {
        ids: vec![key.clone()],
        reason: None,
        recursive: false,
        force: false,
        network,
        remote: None,
        lookup: Lookup::Key,
    };
    transition(ctx, op, &args)
}

fn holds(outcome: Result<Outcome, Failure>) -> bool {
    outcome.expect("the command answers").held.is_some()
}

#[test]
fn a_write_hands_the_command_line_its_transaction_to_keep() {
    let (sandbox, machine) = tracker();
    let (one, two) = (issue(&machine, "one"), issue(&machine, "two"));
    let ws = workspace(&machine, sandbox.origin(), &[]);
    let actor = actor(&machine);
    let ctx = Context::new(&ws, &actor, super::OutputMode::Human);
    let made = create(
        &ctx,
        &CreateArgs {
            title_pos: Some("three".into()),
            ..CreateArgs::default()
        },
    );
    assert!(holds(made), "create");
    let said = CommentArgs {
        words: [words(&["add"]), vec![one.clone()], words(&["said"])].concat(),
        message: None,
        file: None,
        author: None,
        lookup: Lookup::Key,
    };
    assert!(holds(comments(&ctx, &said)), "comments add");
    for action in ["add", "remove"] {
        let edge = [words(&[action]), vec![one.clone(), two.clone()]].concat();
        assert!(
            holds(dep(
                &ctx,
                &edge,
                None,
                beadroll_core::query::Edges::WaitsFor,
                Lookup::Key,
            )),
            "dep {action}"
        );
    }
    for op in [Transition::Close, Transition::Reopen, Transition::Delete] {
        assert!(
            holds(transit(&ctx, op, &two, NetworkMode::Offline)),
            "{op:?}"
        );
    }
    let file = sandbox.root().join("issues.jsonl");
    std::fs::write(
        &file,
        "{\"id\":\"ex-90\",\"title\":\"imported\",\"status\":\"open\"}\n",
    )
    .expect("an export");
    assert!(
        holds(import(
            &ctx,
            file.as_os_str(),
            crate::commands::ImportMode::Apply
        )),
        "import"
    );
    let retitle = UpdateArgs {
        ids: vec![one],
        title: Some("retitled".into()),
        fields: Default::default(),
        claim: false,
        force: false,
        add_label: Vec::new(),
        remove_label: Vec::new(),
        set_labels: None,
        network: NetworkMode::Offline,
        remote: None,
        asked: "{}".to_owned(),
        lookup: Lookup::Key,
    };
    assert!(holds(update(&ctx, &retitle)), "update");
}

#[test]
fn a_write_that_publishes_or_fails_hands_over_nothing() {
    let (sandbox, machine) = tracker();
    let key = issue(&machine, "claimed");
    let ws = workspace(&machine, sandbox.origin(), &[]);
    let actor = actor(&machine);
    let ctx = Context::new(&ws, &actor, super::OutputMode::Human);
    let taking = ClaimNextArgs {
        ownership: OwnershipArgs {
            ids: vec![key.clone()],
            reason: None,
            network: NetworkMode::Online,
            remote: None,
            asked: "{}".to_owned(),
            lookup: Lookup::Key,
        },
        parent: None,
        filters: FilterArgs::default(),
        bundle: ContextBundle::IssueOnly,
    };
    claim(&ctx, &taking).expect("a claim");
    let ended = transit(&ctx, Transition::Close, &key, NetworkMode::Online)
        .expect("a close that ends the claim");
    assert!(
        ended.held.is_none(),
        "it held its transaction through the publish"
    );
    assert!(!ws.wrote(), "the close was published");
    let unknown = CommentArgs {
        words: words(&["add", "ex-nothing", "said"]),
        message: None,
        file: None,
        author: None,
        lookup: Lookup::Key,
    };
    assert!(comments(&ctx, &unknown).is_err(), "no such issue");
    drop(sandbox);
}

fn reads<T>(ws: &Workspace, run: impl FnOnce() -> T) -> (u64, T) {
    let before = ws.settings.failpoints.hits("projection.read");
    let done = run();
    (
        ws.settings.failpoints.hits("projection.read") - before,
        done,
    )
}

fn closing_update(key: &OsString, network: NetworkMode) -> UpdateArgs {
    let fields = super::ContentArgs {
        status: Some("closed".into()),
        ..Default::default()
    };
    UpdateArgs {
        ids: vec![key.clone()],
        title: None,
        fields,
        claim: false,
        force: false,
        add_label: Vec::new(),
        remove_label: Vec::new(),
        set_labels: None,
        network,
        remote: None,
        asked: "{}".to_owned(),
        lookup: Lookup::Key,
    }
}

#[test]
fn a_write_with_nowhere_to_publish_itself_reads_no_state_after_it() {
    let (sandbox, machine) = tracker();
    let parent = issue(&machine, "parent");
    machine.bead(["claim", parent.to_str().expect("a key"), "--offline"]);
    let [claimed, updated, plain, other] =
        ["claimed", "updated", "plain", "other"].map(|title| issue(&machine, title));
    for key in [&claimed, &updated] {
        machine.bead(["claim", key.to_str().expect("a key")]);
    }
    let counted = [("BEAD_FAILPOINTS", "projection.read@nth(1000000)=sleep(0)")];
    let ws = workspace(&machine, sandbox.origin(), &counted);
    let actor = actor(&machine);
    let ctx = Context::new(&ws, &actor, super::OutputMode::Human);
    let offline = |title: &str, parent: Option<&OsString>| {
        let fields = super::ContentArgs {
            parent: parent.cloned(),
            ..Default::default()
        };
        CreateArgs {
            title_pos: Some(title.into()),
            fields,
            network: NetworkMode::Offline,
            ..CreateArgs::default()
        }
    };
    let (alone, made) = reads(&ws, || create(&ctx, &offline("alone", None)));
    assert!(holds(made), "create");
    let (child, made) = reads(&ws, || create(&ctx, &offline("child", Some(&parent))));
    let made = made.expect("create --parent");
    assert!(made.held.is_some(), "create --parent handed nothing over");
    let shown = {
        let (st, uid) = beadroll_store::view_selecting(&ws, |st| {
            let named = |issue: &&beadroll_core::state::Issue| issue.title() == "child";
            let uid = st.issues().find(named).expect("the child").uid();
            Ok::<_, Failure>((uid, vec![uid]))
        })
        .expect("its texts");
        let issue = st.issue(uid).expect("the child");
        beadroll_core::json::Value::from(st.detail(issue.hydrated().expect("its texts")))
    };
    assert_eq!(
        made.result.as_ref(),
        Some(&shown),
        "the answer of create --parent"
    );
    assert_eq!(alone, 1, "create read the store's state again");
    assert_eq!(child, alone, "create --parent read the store again");
    machine.bead(["close", plain.to_str().expect("a key")]);
    let (unclaimed, reopened) = reads(&ws, || {
        transit(&ctx, Transition::Reopen, &plain, NetworkMode::Offline)
    });
    assert!(holds(reopened), "reopen");
    let (ending, reopened) = reads(&ws, || {
        transit(&ctx, Transition::Reopen, &claimed, NetworkMode::Offline)
    });
    assert!(
        holds(reopened),
        "a reopen that ends a claim handed nothing over"
    );
    assert_eq!(unclaimed, 1, "reopen read the store's state again");
    assert_eq!(
        ending, unclaimed,
        "a reopen that ends a claim read the store again"
    );
    let (unclaimed, closed) = reads(&ws, || {
        update(&ctx, &closing_update(&other, NetworkMode::Offline))
    });
    closed.expect("update --status closed");
    let (ending, closed) = reads(&ws, || {
        update(&ctx, &closing_update(&updated, NetworkMode::Offline))
    });
    assert!(
        holds(closed),
        "an update that ends a claim handed nothing over"
    );
    assert_eq!(unclaimed, 1, "update read the store's state again");
    assert_eq!(
        ending, unclaimed,
        "an update that ends a claim read the store again"
    );
}

#[test]
fn an_offline_claimed_close_or_delete_reads_no_state_after_it() {
    let (sandbox, machine) = tracker();
    let [claimed_close, claimed_delete] =
        ["claimed-close", "claimed-delete"].map(|title| issue(&machine, title));
    for key in [&claimed_close, &claimed_delete] {
        machine.bead(["claim", key.to_str().expect("a key")]);
    }
    let counted = [("BEAD_FAILPOINTS", "projection.read@nth(1000000)=sleep(0)")];
    let ws = workspace(&machine, sandbox.origin(), &counted);
    let actor = actor(&machine);
    let ctx = Context::new(&ws, &actor, super::OutputMode::Human);
    let (closed_reads, closed) = reads(&ws, || {
        transit(
            &ctx,
            Transition::Close,
            &claimed_close,
            NetworkMode::Offline,
        )
    });
    assert!(
        holds(closed),
        "an offline claimed close handed nothing over"
    );
    assert_eq!(
        closed_reads, 1,
        "an offline claimed close read the store again"
    );
    let (deleted_reads, deleted) = reads(&ws, || {
        transit(
            &ctx,
            Transition::Delete,
            &claimed_delete,
            NetworkMode::Offline,
        )
    });
    assert!(
        holds(deleted),
        "an offline claimed delete handed nothing over"
    );
    assert_eq!(
        deleted_reads, 1,
        "an offline claimed delete read the store again"
    );
}

#[test]
fn info_log_and_machines_hand_over_their_state_and_info_tolerates_bad_meta() {
    let (sandbox, machine) = tracker();
    let _one = issue(&machine, "one");
    let ws = workspace(&machine, sandbox.origin(), &[]);
    let actor = actor(&machine);
    let ctx = Context::new(&ws, &actor, super::OutputMode::Human);
    assert!(holds(info::info(&ctx)), "info");
    let log_args = LogArgs {
        key: None,
        limit: None,
        detail: LogDetail::Compact,
        since: None,
        actor: None,
        op: Vec::new(),
        lookup: Lookup::Key,
    };
    assert!(holds(history::log(&ctx, &log_args)), "log");
    assert!(holds(history::machines(&ctx, None)), "machines");

    std::fs::write(ws.dir.join(beadroll_store::layout::META), b"not json").expect("corrupt meta");
    let diagnosed = info::info(&ctx).expect("info diagnoses corrupt meta.json");
    assert!(diagnosed.held.is_some(), "info with corrupt meta");
    let body = diagnosed.result.expect("info json");
    assert_eq!(
        body.get("last_sync"),
        Some(&beadroll_core::json::Value::Null)
    );
}

#[test]
fn batch_show_fails_fast_without_hydrating_and_preserves_duplicates() {
    let (sandbox, machine) = tracker();
    let made = machine
        .bead(["create", "Stored", "-d", "body in texts file"])
        .expect("an issue");
    let valid = OsString::from(made["id"].as_str().expect("a key"));
    machine.bead(["close", valid.to_str().expect("a key"), "-r", "done"]);

    let counted = [(
        "BEAD_FAILPOINTS",
        "projection.read@nth(1000000)=sleep(0);journal.before-read@nth(1000000)=sleep(0)",
    )];
    let mut built = (*crate::testing::settings(&machine, &counted)).clone();
    built.build = Some("test-build".to_owned());
    let store = machine.store();
    let id = store
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .expect("a store id");
    let ws = Workspace::new(
        std::sync::Arc::new(built),
        id,
        None,
        Some(sandbox.origin().as_os_str().to_owned()),
        beadroll_store::Configuration::default(),
    )
    .expect("the store");
    let actor = actor(&machine);
    let ctx = Context::new(&ws, &actor, super::OutputMode::Human);

    let show_ids = |ids: Vec<OsString>| ShowArgs {
        ids,
        lookup: Lookup::Key,
        last_comments: None,
        comments: CommentsView::All,
        fields: Vec::new(),
    };
    let doubled = show(&ctx, &show_ids(vec![valid.clone(), valid.clone()]))
        .expect("duplicate valid keys succeed");
    let rows = match doubled.result {
        Some(beadroll_core::json::Value::Array(rows)) => rows,
        other => panic!("expected array, got {other:?}"),
    };
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get("id"), rows[1].get("id"));
    assert_eq!(
        rows[0].get("description").and_then(|v| v.as_str()),
        Some("body in texts file")
    );

    let texts = ws.dir.join("projection-texts");
    assert!(texts.exists(), "projection-texts was cached");
    std::fs::remove_file(&texts).expect("remove projection-texts");

    let before_proj = ws.settings.failpoints.hits("projection.read");
    let before_journal = ws.settings.failpoints.hits("journal.before-read");
    let missing = show(
        &ctx,
        &show_ids(vec![
            valid,
            OsString::from("ex-missing-1"),
            OsString::from("ex-missing-2"),
        ]),
    )
    .expect_err("missing target fails");
    assert_eq!(missing.code, beadroll_core::code::Code::IssueNotFound);
    assert!(
        missing.message.contains("ex-missing-1"),
        "{}",
        missing.message
    );
    assert_eq!(
        ws.settings.failpoints.hits("projection.read") - before_proj,
        1,
        "batch show fell back to full projection instead of failing fast"
    );
    assert_eq!(
        ws.settings.failpoints.hits("journal.before-read") - before_journal,
        0,
        "batch show re-read journal segments on a missing target"
    );
}
