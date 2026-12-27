use std::path::{Path, PathBuf};

use beadroll_store::{Endpoint, Workspace, claim_files, read_attempt};
use beadroll_sync::{
    Error, ExchangeOutcome, NetworkMode, SyncFailureKind, Synced, Tx, locked, publish_exchange_to,
    synchronise_into, unpublished_count,
};
use beadroll_test_support::{Machine, Sandbox, git, sync_in_order};

use super::damage_tip;
use crate::support::{
    Gate, actor, alongside, imported_record, sandbox, shared_issue, sync_at, text, workspace,
};

fn imported_twice(sandbox: &Sandbox, network: NetworkMode) -> (Machine, Machine) {
    let [m1, m2, m3] = sandbox.machines(["m1", "m2", "m3"]);
    m1.bead(["init", "--prefix", "ex"]);
    sync_in_order(&[&m2, &m3]);
    let path = imported_record(sandbox, None);
    let path = path.to_str().expect("a UTF-8 path");
    match network {
        NetworkMode::Online => m3.bead(["import", path]),
        NetworkMode::Offline => m3.bead(["import", path, "--offline"]),
    };
    m2.bead(["import", path, "--offline"]);
    (m2, m3)
}

fn journal_listing(sandbox: &Sandbox) -> (String, String) {
    let tip = sandbox.journal_tip();
    let listed = sandbox.origin_git(["ls-tree", "-r", "--name-only", &tip]);
    (tip, listed)
}

fn segments(listing: &str) -> impl Iterator<Item = &str> {
    listing
        .lines()
        .filter(|path| path.ends_with(".jsonl") && !path.contains("/claims/"))
}

fn damage_segment(
    sandbox: &Sandbox,
    machine: &Machine,
    tip: &str,
    segment: &str,
) -> (Workspace, Gate) {
    let retry = Gate::new(sandbox, "retry");
    let faults = format!(
        "fetch.fetched@nth(2)={};backoff@always=skip",
        retry.action()
    );
    let ws = workspace(machine, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let sync_git = ws.dir.join("sync.git");
    git(
        [
            "--git-dir",
            sync_git.to_str().unwrap(),
            "fetch",
            "-q",
            sandbox.origin().to_str().unwrap(),
            "+refs/beads/journal:refs/beads/held",
        ],
        None,
    );
    let blob = sandbox.origin_git(["rev-parse", &format!("{tip}:{segment}")]);
    damage_tip(&sync_git, blob.trim());
    (ws, retry)
}

fn sync_during_rebuild(sandbox: &Sandbox, machine: &Machine, tip: &str, segment: &str) -> Synced {
    let (ws, retry) = damage_segment(sandbox, machine, tip, segment);
    let (result, met) = alongside(
        || sync_at(&ws, sandbox.origin()),
        |done| retry.meet(done, || machine.sync()),
    );
    assert!(met.is_some(), "the rebuilt round fetched");
    let synced = result.expect("the rebuilt round succeeds");
    assert!(
        synced.sync_repo_rebuilt.is_some(),
        "the first merge found sync.git damaged"
    );
    synced
}

struct Retry<'a> {
    ws: Workspace,
    origin: &'a Path,
    publishing: Gate,
    backoff: Gate,
}

impl<'a> Retry<'a> {
    fn new(sandbox: &'a Sandbox, machine: &Machine) -> Self {
        let origin = sandbox.origin();
        let publishing = Gate::new(sandbox, "publishing");
        let backoff = Gate::new(sandbox, "backoff");
        let faults = format!(
            "publish.before={};backoff={}",
            publishing.action(),
            backoff.action()
        );
        let ws = workspace(machine, origin, &[("BEAD_FAILPOINTS", &faults)]);
        Self {
            ws,
            origin,
            publishing,
            backoff,
        }
    }

    fn run<T: Send>(
        &self,
        before_publish: impl FnOnce() + Send,
        before_retry: impl FnOnce() -> T + Send,
    ) -> (Synced, T) {
        let (publishing, backoff) = (&self.publishing, &self.backoff);
        let (result, (published, retried)) = alongside(
            || sync_at(&self.ws, self.origin),
            |done| {
                let published = publishing.meet(done, before_publish);
                let retried = backoff.meet(done, before_retry);
                (published, retried)
            },
        );
        published.expect("the first round reached publication");
        let value = retried.expect("the first round reached backoff");
        (result.expect("the retried round succeeds"), value)
    }
}

fn pending_twin(store: &Path, accepted: &Path) -> PathBuf {
    let pending = store.join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let twin = pending.join(accepted.file_name().unwrap());
    std::fs::copy(accepted, &twin).unwrap();
    twin
}

#[test]
fn a_cleanup_failure_keeps_every_unreported_damaged_twin_for_the_next_sync() {
    for failed in [0, 1] {
        let sandbox = sandbox();
        let (a, _, key) = shared_issue(&sandbox, "pending reports");
        a.bead(["claim", &key]);
        a.bead(["release", &key]);
        a.bead(["create", "local edit", "--offline"]);
        let gate = Gate::new(&sandbox, "cleanup");
        let faults = gate.at("publish.before");
        let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
        let mut twins = Vec::new();
        for accepted in claim_files(&ws).unwrap().iter() {
            let twin = pending_twin(&ws.dir, accepted);
            std::fs::write(&twin, "{").unwrap();
            twins.push(twin);
        }
        twins.sort();
        assert_eq!(twins.len(), 2);
        let blocked = &twins[failed];
        let endpoint = Endpoint::at(sandbox.origin()).unwrap();
        let (result, met) = alongside(
            || synchronise_into(&ws, &endpoint),
            |done| {
                gate.meet(done, || {
                    std::fs::remove_file(blocked).unwrap();
                    std::fs::create_dir(blocked).unwrap();
                })
            },
        );
        met.expect("reached publication");
        let error = result
            .outcome
            .expect_err("cleanup must report the unlink error");
        assert!(
            error.to_string().contains(&blocked.display().to_string()),
            "{error}"
        );
        std::fs::remove_dir(blocked).unwrap();
        std::fs::write(blocked, "{").unwrap();
        assert_eq!(result.failure_kind, SyncFailureKind::AfterPublish);
        assert_eq!(unpublished_count(&ws).unwrap(), Some(0.into()));
        assert_eq!(std::fs::read(&twins[1 - failed]).unwrap(), b"{");
        let ids: Vec<_> = twins
            .iter()
            .map(|p| p.file_stem().unwrap().to_str().unwrap())
            .collect();
        let retry = workspace(&a, sandbox.origin(), &[]);
        assert_eq!(sync_at(&retry, sandbox.origin()).unwrap().confirmed, ids);
        assert!(
            sync_at(&retry, sandbox.origin())
                .unwrap()
                .confirmed
                .is_empty()
        );
    }
}

#[test]
fn a_local_cleanup_failure_does_not_make_an_automatic_push_unpublished() {
    let sandbox = sandbox();
    let (a, b, key) = shared_issue(&sandbox, "automatic publication");
    a.bead(["claim", &key]);
    let offline = a.create_with("local edit", &["--offline"]);
    let gate = Gate::new(&sandbox, "automatic");
    let faults = gate.at("publish.before");
    let ws = workspace(&a, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)]);
    let twin = pending_twin(&ws.dir, &claim_files(&ws).unwrap()[0]);
    std::fs::write(&twin, "{").unwrap();
    let endpoint = Endpoint::at(sandbox.origin()).unwrap();
    let (result, met) = alongside(
        || publish_exchange_to(&ws, &endpoint),
        |done| {
            gate.meet(done, || {
                std::fs::remove_file(&twin).unwrap();
                std::fs::create_dir(&twin).unwrap();
            })
        },
    );
    met.expect("reached publication");
    std::fs::remove_dir(&twin).unwrap();
    b.sync();
    assert_eq!(text(&b.show(&offline)["title"]), "local edit");
    assert_eq!(result, ExchangeOutcome::Synchronized);
    assert_eq!(unpublished_count(&ws).unwrap(), Some(0.into()));
}

#[test]
fn a_retry_reports_only_its_final_confirmations_and_all_incoming_events() {
    let sandbox = sandbox();
    let (a, b) = sandbox.initialized_pair("ex");
    let key = a.create("owned here");
    a.bead(["claim", &key]);
    a.bead(["release", &key]);
    b.sync();
    a.bead(["create", "local edit", "--offline"]);
    b.bead(["create", "before the first merge"]);

    let retry = Retry::new(&sandbox, &a);
    let ws = &retry.ws;
    let attempts = claim_files(ws).unwrap();
    let attempt = |op: &str| {
        attempts
            .iter()
            .find(|path| read_attempt(path, None)[0]["op"].as_str() == Some(op))
            .unwrap()
    };
    let first = attempt("claim");
    let last = attempt("release");
    let first_id = text(&read_attempt(first, None)[0]["id"]);
    let last_id = text(&read_attempt(last, None)[0]["id"]);
    assert_ne!(first_id, last_id);
    let store = &ws.dir;
    let first_pending = pending_twin(store, first);

    let (synced, last_pending) = retry.run(
        || {
            assert!(
                !first_pending.exists(),
                "the first merge confirmed its twin"
            );
            b.bead(["create", "after the first merge"]);
        },
        || pending_twin(store, last),
    );
    assert_eq!((synced.attempts, synced.pulled, synced.pushed), (2, 2, 1));
    assert_eq!(synced.confirmed, [last_id]);
    assert!(!last_pending.exists(), "the final merge confirmed its twin");
    assert_eq!(ws.settings.failpoints.hits("publish.before"), 2);
    assert_eq!(ws.settings.failpoints.hits("backoff"), 1);
    b.sync();
    assert_eq!(a.export(), b.export());
}

#[test]
fn a_rebuilt_round_reports_the_rename_its_first_merge_made() {
    let sandbox = sandbox();
    let [mut m1, m2] = sandbox.machines(["m1", "m2"]);
    m1.extra.insert("BEAD_ROTATE_BYTES".into(), "1".into());
    m1.bead(["init", "--prefix", "ex"]);
    m2.sync();
    let path = imported_record(&sandbox, None);
    let path = path.to_str().expect("a UTF-8 path");
    m1.bead(["import", path]);
    m1.bead(["create", "later"]);
    m2.bead(["import", path, "--offline"]);
    let (tip, listed) = journal_listing(&sandbox);
    let last = segments(&listed)
        .max()
        .expect("m1's last segment")
        .to_owned();
    let import = segments(&listed)
        .filter(|path| *path != last)
        .find(|path| {
            sandbox
                .origin_git(["show", &format!("{tip}:{path}")])
                .contains("ex-a")
        })
        .expect("m1's import segment")
        .to_owned();
    let (ws, retry) = damage_segment(&sandbox, &m2, &tip, &last);
    let (result, met) = alongside(
        || sync_at(&ws, sandbox.origin()),
        |done| {
            retry.meet(done, || {
                (ws.dir.join(&import).exists(), ws.dir.join(&last).exists())
            })
        },
    );
    assert_eq!(
        met,
        Some((true, false)),
        "the first merge wrote before it failed"
    );
    let synced = result.expect("the rebuilt round succeeds");
    assert!(
        synced.sync_repo_rebuilt.is_some(),
        "the merge found sync.git damaged"
    );
    reports_the_copy_that_gave_way(&m2, sandbox.origin(), &synced.renamed);
}

#[test]
fn a_retried_round_reports_against_the_keys_the_sync_began_with() {
    let sandbox = sandbox();
    let (m2, m3) = imported_twice(&sandbox, NetworkMode::Offline);
    let retry = Retry::new(&sandbox, &m2);
    let (synced, ()) = retry.run(|| m3.sync(), || m2.sync());
    reports_the_copy_that_gave_way(&m2, sandbox.origin(), &synced.renamed);
}

#[test]
fn a_merge_that_fails_before_writing_keeps_the_keys_the_sync_began_with() {
    let sandbox = sandbox();
    let (m2, _m3) = imported_twice(&sandbox, NetworkMode::Online);
    let (tip, listed) = journal_listing(&sandbox);
    let ws = workspace(&m2, sandbox.origin(), &[]);
    let m3_segment = segments(&listed)
        .find(|path| !ws.dir.join(path).exists())
        .expect("a segment m2 lacks");
    let synced = sync_during_rebuild(&sandbox, &m2, &tip, m3_segment);
    reports_the_copy_that_gave_way(&m2, sandbox.origin(), &synced.renamed);
}

#[test]
fn a_key_restored_between_rounds_without_a_rename_is_reported() {
    let sandbox = sandbox();
    let (_a, b, key) = shared_issue(&sandbox, "the issue");
    let (tip, listed) = journal_listing(&sandbox);
    let ws = workspace(&b, sandbox.origin(), &[]);
    let segment = segments(&listed)
        .find(|path| std::fs::read_to_string(ws.dir.join(path)).is_ok_and(|t| t.contains(&key)))
        .expect("a's segment")
        .to_owned();
    let forged = format!("{key}-forged");
    let held = std::fs::read_to_string(ws.dir.join(&segment)).unwrap();
    let rewritten = held.replace(
        &format!("\"key\":\"{key}\""),
        &format!("\"key\":\"{forged}\""),
    );
    assert_ne!(rewritten, held, "the create names the key");
    std::fs::write(ws.dir.join(&segment), rewritten).unwrap();
    assert_eq!(text(&b.show(&forged)["title"]), "the issue");
    let synced = sync_during_rebuild(&sandbox, &b, &tip, &segment);
    let back = |r: &beadroll_core::state::Rename| r.from == forged && r.to == key;
    assert!(synced.renamed.iter().any(back), "{:?}", synced.renamed);
}

fn uid_of(machine: &Machine, origin: &Path, key: &str) -> Option<String> {
    let ws = workspace(machine, origin, &[]);
    let actor = actor(machine);
    locked(&ws, || -> Result<_, Error> {
        let mut tx = Tx::new(&ws, &actor)?;
        Ok(tx
            .state()?
            .resolve(key)
            .map(|issue| issue.uid().to_string()))
    })
    .expect("the store, read")
}

fn reports_the_copy_that_gave_way(
    machine: &Machine,
    origin: &Path,
    renamed: &[beadroll_core::state::Rename],
) {
    let moved: Vec<&beadroll_core::state::Rename> =
        (renamed.iter()).filter(|row| row.from == "ex-a").collect();
    let [row] = moved[..] else {
        panic!("one move of ex-a: {renamed:?}");
    };
    let uid = row.uid.to_string();
    let to = row.to.as_str();
    assert_ne!(to, "ex-a", "{row:?}");
    assert_eq!(
        uid_of(machine, origin, to).as_deref(),
        Some(uid.as_str()),
        "{row:?}"
    );
    let kept = uid_of(machine, origin, "ex-a");
    assert!(kept.is_some_and(|kept| kept != uid), "{row:?}");
}
