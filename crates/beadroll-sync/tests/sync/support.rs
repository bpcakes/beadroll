use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::json::{Format, Object, Value, write};
use beadroll_core::op::OpName;
use beadroll_store::{Actor, Configuration, Settings, Workspace, pending_files, read_attempt};
use beadroll_sync::{Error, Mode, NetworkMode, Tx, coordinated_for_answer};
pub(crate) use beadroll_test_support::{Gate, Open, RestoreMode, alongside};
use beadroll_test_support::{Json, Machine, Sandbox, built_bead, json};

pub(crate) fn sandbox() -> Sandbox {
    Sandbox::new(built_bead())
}

pub(crate) fn settings(machine: &Machine, vars: &[(&str, &str)]) -> Arc<Settings> {
    let mut env: BTreeMap<OsString, OsString> = machine.env(None, "codex");
    for (name, value) in vars {
        env.insert((*name).into(), (*value).into());
    }
    let settings = Settings::from_process(
        env,
        Some(machine.checkout().to_path_buf()),
        std::env::var_os("HOME").unwrap_or_default(),
        std::env::temp_dir(),
        &|_| None,
    );
    Arc::new(settings.expect("the machine's settings"))
}

pub(crate) fn workspace(machine: &Machine, origin: &Path, vars: &[(&str, &str)]) -> Workspace {
    let store = machine.store();
    let id = store
        .file_name()
        .and_then(OsStr::to_str)
        .expect("a store id");
    let origin = Some(origin.as_os_str().to_owned());
    Workspace::new(
        settings(machine, vars),
        id,
        None,
        origin,
        Configuration::default(),
    )
    .expect("the store")
}

pub(crate) fn actor(machine: &Machine) -> Actor {
    let thread = format!("{}-thread-0001", machine.name());
    Actor::writable(json!({"agent": "codex", "thread": thread}))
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

fn signature(actor: &Actor, asked: Json, request: Json) -> String {
    let receipt = json!({"actor": (actor.value.clone()), "args": asked, "request": request});
    write(&receipt, Format::SORTED_ASCII).expect("a receipt")
}

pub(crate) fn claim(tx: &mut Tx<'_>, mode: Mode, key: &str) -> Result<Mode, Error> {
    let (st, mut tx) = tx.lend()?;
    let issue = st
        .resolve(key)
        .ok_or_else(|| Error::Validation(format!("Issue not found: {key}")))?;
    let mut data = Object::new();
    data.insert("mode".into(), Value::from(mode.as_str()));
    let generation = issue
        .claim_generation()
        .plus_one()
        .expect("a generation counts on");
    data.insert("generation".into(), Value::Int(generation));
    tx.emit(OpName::Claim, Some(&issue.uid().to_string()), data, None)?;
    Ok(mode)
}

pub(crate) fn coordinated<E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    network_mode: NetworkMode,
    remote: Option<&OsStr>,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<Mode, E>,
) -> Result<Mode, E> {
    let done = coordinated_for_answer(ws, actor, network_mode, remote, signature, build)?;
    if let Some(accepted) = done.accepted {
        accepted.retire().map_err(E::from)?;
    }
    Ok(done.mode)
}

pub(crate) fn claim_command(ws: &Workspace, actor: &Actor, key: &str) -> Result<Mode, Error> {
    let asked = json!({"command": "claim", "ids": [key], "offline": false, "remote": null});
    let signature = signature(actor, asked, Json::Null);
    coordinated(
        ws,
        actor,
        NetworkMode::Online,
        None,
        &signature,
        |tx, mode| claim(tx, mode, key),
    )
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
    let signature = signature(actor, asked, request);
    coordinated(
        ws,
        actor,
        NetworkMode::Online,
        None,
        &signature,
        |tx, mode| {
            let mode = claim(tx, mode, key)?;
            let mut tx = tx.attempt();
            let uid = tx
                .state()?
                .resolve(key)
                .map(|issue| issue.uid().to_string());
            let uid = uid.unwrap_or_default();
            let mut fields = Object::new();
            fields.insert("title".into(), Value::from(title));
            let mut data = Object::new();
            data.insert("fields".into(), Value::from(fields));
            tx.emit(OpName::Set, Some(&uid), data, None)?;
            if let Some(label) = label {
                let mut data = Object::new();
                data.insert("labels".into(), json!([label]));
                tx.emit(OpName::LabelAdd, Some(&uid), data, None)?;
            }
            Ok(mode)
        },
    )
}

pub(crate) fn release_command(ws: &Workspace, actor: &Actor, key: &str) -> Result<Mode, Error> {
    let asked = json!({
        "command": "release", "ids": [key], "offline": false, "reason": null, "remote": null
    });
    let signature = signature(actor, asked, Json::Null);
    coordinated(
        ws,
        actor,
        NetworkMode::Online,
        None,
        &signature,
        |tx, mode| {
            let st = tx.state()?.clone();
            let issue = st.resolve(key);
            let held = issue.and_then(|issue| {
                let claim = issue.claim()?.id.to_string();
                Some((issue.uid().to_string(), claim))
            });
            let (uid, claim) =
                held.ok_or_else(|| Error::Validation(format!("{key} is not claimed")))?;
            let mut data = Object::new();
            data.insert("claim".into(), Value::from(claim));
            tx.emit(OpName::Release, Some(&uid), data, None)?;
            Ok(mode)
        },
    )
}

pub(crate) fn write_older_receipt(ws: &Workspace, actor: &Actor) -> PathBuf {
    let pending = ws.dir.join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let older = pending.join("00000000-0000-7000-8000-000000000001.command");
    let sig = write(
        &json!({"actor": (actor.value.clone()), "args": {"command": "older"}, "request": null}),
        Format::SORTED_ASCII,
    )
    .unwrap();
    std::fs::write(&older, sig.as_bytes()).unwrap();
    older
}
