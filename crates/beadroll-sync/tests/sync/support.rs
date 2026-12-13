use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Int, Object, Value};
use beadroll_core::op::OpName;
use beadroll_store::{Actor, Endpoint, Workspace, glob_ending, pending_files, read_attempt};
use beadroll_sync::{
    Error, Link, Mode, NetworkMode, Synced, Tx, coordinated_for_answer, synchronise,
    unpublished_count,
};
use beadroll_test_support::events::{claim_data, titled};
use beadroll_test_support::store::receipt_signature;
pub(crate) use beadroll_test_support::store::{actor, command_signature, settings, workspace};
pub(crate) use beadroll_test_support::{Gate, RestoreMode, alongside};
use beadroll_test_support::{Json, Machine, Sandbox, built_bead, json};

pub(crate) fn sandbox() -> Sandbox {
    Sandbox::new(built_bead())
}

pub(crate) fn tracker() -> (Sandbox, Machine) {
    sandbox().with_tracker("a", "ex")
}

#[track_caller]
pub(crate) fn open_link<'a>(ws: &'a Workspace, origin: &Path) -> Link<'a> {
    Link::new(ws, &Endpoint::at(origin).expect("a remote")).expect("a link")
}

#[track_caller]
pub(crate) fn sync_at(ws: &Workspace, origin: &Path) -> Result<Synced, Error> {
    synchronise(ws, &Endpoint::at(origin).expect("a remote"))
}

pub(crate) fn imported_record(sandbox: &Sandbox, creator: Option<&str>) -> PathBuf {
    let record = Fields::new()
        .with("id", "ex-a")
        .with("title", "A")
        .with("status", "open")
        .with("priority", 2)
        .with("issue_type", "task")
        .with("created_at", "2026-01-01T00:00:00Z")
        .with("updated_at", "2026-01-01T00:00:00Z")
        .with_some("created_by", creator)
        .into_value();
    sandbox.records("ext.jsonl", &[record])
}

pub(crate) fn text(value: &Json) -> String {
    value.as_str().expect("a string").to_owned()
}

pub(crate) fn pending_ids(ws: &Workspace) -> Vec<String> {
    pending_files(ws)
        .unwrap()
        .iter()
        .flat_map(|path| read_attempt(path, None))
        .map(|event| text(&event["id"]))
        .collect()
}

pub(crate) fn comments(issue: &Json) -> Vec<String> {
    let comments = issue["comments"].as_array().unwrap_or_default();
    comments.iter().map(|c| text(&c["text"])).collect()
}

pub(crate) fn claim(tx: &mut Tx<'_>, mode: Mode, key: &str) -> Result<Mode, Error> {
    let (st, mut tx) = tx.lend()?;
    let issue = st
        .resolve(key)
        .ok_or_else(|| Error::Validation(format!("Issue not found: {key}")))?;
    let generation = issue
        .claim_generation()
        .plus_one()
        .expect("a generation counts on");
    let data = claim_data(mode.as_str(), generation);
    tx.emit(OpName::Claim, Some(issue.uid()), data, None)?;
    Ok(mode)
}

pub(crate) fn coordinated(
    ws: &Workspace,
    actor: &Actor,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<Mode, Error>,
) -> Result<Mode, Error> {
    coordinated_at(ws, actor, None, signature, build)
}

pub(crate) fn coordinated_at(
    ws: &Workspace,
    actor: &Actor,
    remote: Option<&OsStr>,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<Mode, Error>,
) -> Result<Mode, Error> {
    let done = coordinated_for_answer(ws, actor, NetworkMode::Online, remote, signature, build)?;
    let mode = done.mode();
    if let Some(accepted) = done.into_accepted() {
        accepted.retire()?;
    }
    Ok(mode)
}

pub(crate) fn claim_command(ws: &Workspace, actor: &Actor, key: &str) -> Result<Mode, Error> {
    let asked = json!({"command": "claim", "ids": [key], "offline": false, "remote": null});
    let signature = receipt_signature(actor, asked, Json::Null);
    coordinated(ws, actor, &signature, |tx, mode| claim(tx, mode, key))
}

pub(crate) fn claiming_update(
    ws: &Workspace,
    actor: &Actor,
    key: &str,
    title: &str,
    label: Option<&str>,
) -> Result<Mode, Error> {
    let added = label.map_or(Json::Null, |label| json!([label]));
    let asked = json!({
        "acceptance_criteria": null, "add_label": added, "assignee": null, "claim": true,
        "command": "update", "description": null, "description_file": null, "design": null,
        "estimate": null, "external_ref": null, "force": false, "ids": [key], "notes": null,
        "offline": false, "parent": null, "priority": null, "remote": null, "remove_label": null,
        "set_labels": null, "status": null, "title": title, "type": null
    });
    let request = json!({"fields": {"title": title}, "status": null});
    let signature = receipt_signature(actor, asked, request);
    coordinated(ws, actor, &signature, |tx, mode| {
        let mode = claim(tx, mode, key)?;
        let mut tx = tx.attempt();
        let uid = tx.state()?.resolve(key).map(|issue| issue.uid());
        let uid = uid.expect("the claimed issue");
        tx.emit(OpName::Set, Some(uid), titled(title), None)?;
        if let Some(label) = label {
            let mut data = Object::new();
            data.insert("labels".into(), json!([label]));
            tx.emit(OpName::LabelAdd, Some(uid), data, None)?;
        }
        Ok(mode)
    })
}

pub(crate) fn release_command(ws: &Workspace, actor: &Actor, key: &str) -> Result<Mode, Error> {
    let asked = json!({
        "command": "release", "ids": [key], "offline": false, "reason": null, "remote": null
    });
    let signature = receipt_signature(actor, asked, Json::Null);
    coordinated(ws, actor, &signature, |tx, mode| {
        let st = tx.state()?.clone();
        let issue = st.resolve(key);
        let held = issue.and_then(|issue| {
            let claim = issue.claim()?.id.to_string();
            Some((issue.uid(), claim))
        });
        let (uid, claim) =
            held.ok_or_else(|| Error::Validation(format!("{key} is not claimed")))?;
        let mut data = Object::new();
        data.insert("claim".into(), Value::from(claim));
        tx.emit(OpName::Release, Some(uid), data, None)?;
        Ok(mode)
    })
}

pub(crate) fn write_older_receipt(ws: &Workspace, actor: &Actor) -> PathBuf {
    let pending = ws.dir.join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let older = pending.join("00000000-0000-7000-8000-000000000001.command");
    let sig = command_signature(actor, "older");
    std::fs::write(&older, sig.as_bytes()).unwrap();
    older
}

pub(crate) fn shared_issue(sandbox: &Sandbox, title: &str) -> (Machine, Machine, String) {
    let (a, b) = sandbox.initialized_pair("ex");
    let key = a.create(title);
    (a, b.synced(), key)
}

pub(crate) struct LocalIssue {
    pub(crate) a: Machine,
    pub(crate) key: String,
    pub(crate) actor: Actor,
    pub(crate) ws: Workspace,
}

pub(crate) fn local_issue(sandbox: &Sandbox, vars: &[(&str, &str)]) -> LocalIssue {
    let a = Machine::new(sandbox, "a").initialized("ex");
    let key = a.create("x");
    let actor = actor(&a);
    let ws = workspace(&a, sandbox.origin(), vars);
    LocalIssue { a, key, actor, ws }
}

pub(crate) fn stopped_after_confirmation(sandbox: &Sandbox) -> LocalIssue {
    let issue = local_issue(
        sandbox,
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    let error =
        claim_command(&issue.ws, &issue.actor, &issue.key).expect_err("stopped after confirmation");
    assert_eq!(error.code(), Code::Io);
    assert_eq!(
        issue.ws.settings.failpoints.hits("ownership.after-confirm"),
        1
    );
    issue
}

pub(crate) fn retry_without_transaction(sandbox: &Sandbox, machine: &Machine) -> Workspace {
    workspace(
        machine,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    )
}

pub(crate) fn assert_no_transaction(ws: &Workspace) {
    assert_eq!(
        ws.settings.failpoints.hits("ownership.before-transaction"),
        0
    );
}

pub(crate) fn lost_acknowledgement(sandbox: &Sandbox, machine: &Machine, gate: &Gate) -> Workspace {
    let faults = format!("push.reply=fail-reply;backoff={}", gate.action());
    workspace(machine, sandbox.origin(), &[("BEAD_FAILPOINTS", &faults)])
}

pub(crate) fn assert_claim_retry(sandbox: &Sandbox, machine: &Machine, actor: &Actor, key: &str) {
    assert_retry(sandbox, machine, |retry| claim_command(retry, actor, key));
}

pub(crate) fn assert_retry(
    sandbox: &Sandbox,
    machine: &Machine,
    repeat: impl FnOnce(&Workspace) -> Result<Mode, Error>,
) {
    let retry = retry_without_transaction(sandbox, machine);
    assert!(
        !retry.committed(),
        "a new invocation has no recorded effect yet"
    );
    assert_eq!(
        repeat(&retry).expect("retry recognises accepted receipt"),
        Mode::Online
    );
    assert!(
        retry.committed(),
        "the accepted receipt belongs to this request"
    );
    assert!(!retry.wrote());
    assert_no_transaction(&retry);
    assert_no_pending_ownership(&retry);
}

#[track_caller]
pub(crate) fn assert_no_pending_ownership(ws: &Workspace) {
    assert!(
        pending_files(ws).unwrap().is_empty(),
        "no orphan pending attempt"
    );
    assert!(
        glob_ending(&ws.dir.join("pending"), ".command").is_empty(),
        "no orphan receipt"
    );
}

pub(crate) fn assert_confirmed_only(machine: &Machine, key: &str) {
    let shown = machine.show(key);
    assert!(shown.get("claim").is_some(), "active claim must be shown");
    assert!(
        shown.get("unconfirmed").is_none(),
        "confirmed claim must not also be reported as unconfirmed: {shown:?}"
    );
    let info = machine.bead(["info"]).expect("info");
    assert_eq!(
        info["pending_ownership"].as_array().map(<[_]>::len),
        Some(0),
        "confirmed claim must not appear in pending_ownership: {info:?}"
    );
}

pub(crate) fn assert_published(ws: &Workspace, machine: &Machine) {
    assert!(!ws.wrote(), "the recovered push was already published");
    assert_eq!(
        unpublished_count(ws).expect("unpublished after recovery"),
        Some(Int::from(0)),
        "remote counts must be saved before cleanup fails"
    );
    assert!(
        machine
            .bead(["info"])
            .expect("info")
            .get("unpublished")
            .is_none(),
        "bead info must see zero unpublished events"
    );
}

pub(crate) fn fail_cleanup<T: Send>(
    gate: &Gate,
    command: impl FnOnce() -> Result<Mode, Error>,
    interrupt: impl FnOnce() -> T + Send,
) {
    let (result, met) = alongside(command, |done| gate.meet(done, interrupt));
    let _guard = met.expect("reached the gate before cleanup");
    let error = result.expect_err("receipt cleanup failed");
    assert_eq!(error.code(), Code::Io);
}

pub(crate) fn block_retirement(older: &Path) {
    std::fs::remove_file(older).unwrap();
    std::fs::create_dir(older).unwrap();
}
