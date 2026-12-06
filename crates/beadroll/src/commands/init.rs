use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use beadroll_core::code::Code;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::op::{NameOrigin, OpName};
use beadroll_core::text::repr;
use beadroll_git::{Fact, is_local_path, realpath, without_password};
use beadroll_store::{
    Endpoint, FileMode, RemoteSource, Workspace, derived_shaped, find_workspace, remembered, uuid7,
    view_outline, write_atomic,
};
use beadroll_sync::{
    Error as SyncError, Link, NetworkMode, publish_soon, publish_soon_to, synchronise, writing,
};

use super::import::{
    DryRunSource, Imported, answer_dry_run, export_records, import_read, read_only, tracker_prefix,
};
use super::{Context, Failure, ImportMode, Outcome, counted, holds_nothing, text};

struct InitResult {
    workspace: String,
    prefix: Value,
    path: String,
    imported: usize,
    taken_back: Option<usize>,
    tracked_config: bool,
    joined: bool,
    prefix_not_applied: Option<String>,
}

impl From<InitResult> for Value {
    fn from(result: InitResult) -> Value {
        Fields::new()
            .with("workspace", result.workspace)
            .with("prefix", result.prefix)
            .with("path", result.path)
            .with("imported", result.imported as i64)
            .with_some("taken_back", result.taken_back.map(|n| n as i64))
            .with("tracked_config", result.tracked_config)
            .with("joined", result.joined)
            .with_some("prefix_not_applied", result.prefix_not_applied)
            .into_value()
    }
}

struct ExportFile<'a> {
    path: &'a OsString,
    records: Vec<Value>,
}

struct InitWritten {
    prefix: Value,
    imported: Imported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceId {
    Mint,
    Keep,
}

pub(crate) struct InitArgs {
    pub(crate) prefix: Option<OsString>,
    pub(crate) import_path: Option<OsString>,
    pub(crate) tracked: bool,
    pub(crate) remote: Option<OsString>,
    pub(crate) network: NetworkMode,
    pub(crate) mode: ImportMode,
}

fn relpath(path: &Path, start: &Path) -> PathBuf {
    let parts = |p: &Path| -> Vec<Vec<u8>> {
        p.as_os_str()
            .as_bytes()
            .split(|b| *b == b'/')
            .filter(|part| !part.is_empty())
            .map(<[u8]>::to_vec)
            .collect()
    };
    let (to, from) = (parts(path), parts(start));
    let common = to.iter().zip(&from).take_while(|(a, b)| a == b).count();
    let mut out: Vec<Vec<u8>> = vec![b"..".to_vec(); from.len() - common];
    out.extend(to[common..].iter().cloned());
    if out.is_empty() {
        return PathBuf::from(".");
    }
    PathBuf::from(OsString::from_vec(out.join(&b'/')))
}

pub(super) fn default_prefix(name: &str) -> String {
    let lowered = name.to_lowercase();
    let mut out = String::new();
    let mut in_run = false;
    for c in lowered.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "bead".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn stored_remote(ws: &Workspace, typed: &OsStr, live: &Endpoint) -> Result<OsString, Failure> {
    let relative = is_local_path(typed) && !typed.as_bytes().starts_with(b"/");
    if !relative || ws.names_remote(typed)? || ws.rewrites(typed)? {
        return Ok(typed.to_owned());
    }
    let settings = &ws.settings;
    let cwd = &settings.cwd;
    let base = settings.toplevel()?.map(|top| {
        let mut base = top.into_os_string().into_vec();
        if !base.ends_with(b"/") {
            base.push(b'/');
        }
        base
    });
    if ws.rewrites(&live.url)? {
        let written = base
            .as_ref()
            .and_then(|base| live.url.as_bytes().strip_prefix(base.as_slice()));
        return Ok(written.map_or_else(
            || live.url.clone(),
            |rest| OsStr::from_bytes(rest).to_owned(),
        ));
    }
    let target = realpath(&live.url, cwd);
    let Some(base) = base else {
        return Ok(target.into_os_string());
    };
    let top_dir = realpath(OsStr::from_bytes(&base), cwd);
    Ok(relpath(&target, &top_dir).into_os_string())
}

struct Joined {
    pulled: i64,
    remote: String,
}

enum Published {
    Joined(Joined),
    Nothing,
}

fn join_published(
    ws: &Workspace,
    remote: Option<&Endpoint>,
    network: NetworkMode,
) -> Result<Published, Failure> {
    if network == NetworkMode::Offline || view_outline(ws)?.prefix().is_some() {
        return Ok(Published::Nothing);
    }
    let remote = match remote {
        Some(remote) => Some(remote.clone()),
        None => ws.endpoint(None)?,
    };
    let Some(remote) = remote.filter(|remote| !remote.url.is_empty()) else {
        return Ok(Published::Nothing);
    };
    if Link::publishes(ws, &remote)? != Some(true) {
        return Ok(Published::Nothing);
    }
    match synchronise(ws, &remote) {
        Ok(synced) => Ok(Published::Joined(Joined {
            pulled: synced.pulled,
            remote: synced.remote.to_string_lossy().into_owned(),
        })),
        Err(error @ SyncError::NotInitialized(_)) => {
            if find_workspace(&ws.settings)?.id == ws.id {
                Ok(Published::Nothing)
            } else {
                Err(error.into())
            }
        }
        Err(error) => Err(error.into()),
    }
}

fn write_tracked(ws: &Workspace, remote: Option<&OsStr>, id: WorkspaceId) -> Result<(), Failure> {
    let settings = &ws.settings;
    let Some(top) = settings.toplevel()? else {
        let args: Vec<&OsStr> = Fact::Toplevel.args().iter().map(OsStr::new).collect();
        return Err(settings.fact(Fact::Toplevel)?.failed(&args).into());
    };
    let workspace = match ws.config.get("workspace") {
        Some(value) if value.truthy() => value.clone(),
        _ if id == WorkspaceId::Keep => Value::from(ws.id.as_str()),
        _ if settings.var("BEAD_WORKSPACE").is_some() => Value::from(ws.id.as_str()),
        _ => Value::from(uuid7(&settings.clock)),
    };
    let mut config = Fields::from_object(ws.config.clone()).with("workspace", workspace);
    if let Some(remote) = remote {
        config.set("remote", text(remote)?);
    } else if let Some(Value::Str(remote)) = ws.config.get("remote").filter(|r| r.truthy()) {
        let kept = without_password(OsStr::new(remote)).0;
        config.set("remote", text(&kept)?);
    }
    let mut body = json::write(&config.into_value(), Format::INDENTED)?;
    body.push('\n');
    write_atomic(
        &Path::new(&top).join(".beadroll.json"),
        body.as_bytes(),
        FileMode::Checkout,
        &settings.failpoints,
    )?;
    Ok(())
}

struct Chosen {
    ws: Option<Workspace>,
    joined: Option<Joined>,
}

fn workspace_for(
    ctx: &Context<'_>,
    given: Option<&Given>,
    args: &InitArgs,
) -> Result<Chosen, Failure> {
    let remote = given.map(|given| given.stored.as_os_str());
    let live = given.map(|given| &given.live);
    let names_origin = given.is_some_and(|given| given.names_origin);
    let tracked = args.tracked;
    let settings = &ctx.ws.settings;
    let (ws, joined) = match join_published(ctx.ws, live, args.network)? {
        Published::Joined(joined) => (Some(find_workspace(settings)?), Some(joined)),
        Published::Nothing => (None, None),
    };
    if !tracked {
        return Ok(Chosen { ws, joined });
    }
    let base = ws.as_ref().unwrap_or(ctx.ws);
    let has_tracker = joined.is_some() || view_outline(base)?.prefix().is_some();
    if has_tracker && derived_shaped(&base.id) {
        return Err(Failure::new(
            Code::Config,
            format!(
                "this repository's tracker is URL-derived (workspace {}), and it is here; a \
                 .beadroll.json naming that id would stop working when the URL changes, and one \
                 naming a new id would start a second tracker, so none was written. Keep the \
                 URL-derived setup; a .beadroll.json without a workspace id can still hold \
                 \"where\": false or another remote",
                base.id
            ),
        ));
    }
    let origin = OsString::from("origin");
    let stored = if names_origin {
        Some(origin.as_os_str())
    } else {
        remote
    };
    write_tracked(
        base,
        stored,
        if has_tracker {
            WorkspaceId::Keep
        } else {
            WorkspaceId::Mint
        },
    )?;
    Ok(Chosen {
        ws: Some(find_workspace(settings)?),
        joined,
    })
}

fn given_remote(
    ctx: &Context<'_>,
    args: &InitArgs,
    notes: &mut Vec<String>,
) -> Result<Option<Given>, Failure> {
    let Some(remote) = args.remote.clone().filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    let (typed, had_password) = without_password(&remote);
    if had_password {
        notes.push(
            "the password was dropped from the remote URL: bead never stores one; use a git \
             credential helper"
                .to_owned(),
        );
    }
    let live = ctx.ws.resolve_endpoint(&typed, RemoteSource::Typed)?;
    let names_origin = live.name.as_deref() == Some(OsStr::new("origin"));
    let stored = if args.tracked {
        stored_remote(ctx.ws, &typed, &live)?
    } else {
        typed
    };
    Ok(Some(Given {
        names_origin,
        stored,
        live,
    }))
}

struct Given {
    stored: OsString,
    live: Endpoint,
    names_origin: bool,
}

fn publication_note(ws: &Workspace, live: Option<&Endpoint>) -> Result<Option<String>, Failure> {
    let warning = match live {
        Some(remote) => publish_soon_to(ws, remote),
        None => publish_soon(ws, NetworkMode::Online, None),
    };
    if warning.is_some() {
        return Ok(warning);
    }
    let remote = match live {
        Some(remote) => Some(remote.clone()),
        None => ws.endpoint(None)?,
    };
    let Some(remote) = remote.filter(|remote| !remote.url.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(format!(
        "Published to {} ({})",
        remote.url.to_string_lossy(),
        ws.ref_name()?
    )))
}

fn read_export(args: &InitArgs) -> Result<Option<ExportFile<'_>>, Failure> {
    let Some(path) = args.import_path.as_ref().filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(ExportFile {
        path,
        records: export_records(&super::read_utf8(path, path)?, path)?,
    }))
}

fn refuse_nothing_given(args: &InitArgs) -> Result<(), Failure> {
    if (args.prefix.as_ref()).is_some_and(holds_nothing) {
        return Err(Failure::new(
            Code::Validation,
            "--prefix needs a prefix, such as bd",
        ));
    }
    if args.remote.as_ref().is_some_and(|r| r.is_empty()) {
        return Err(Failure::new(
            Code::Validation,
            "--remote needs a remote's name or URL; leave it out for origin",
        ));
    }
    Ok(())
}

fn prefix_not_applied<'g>(given: Option<&'g str>, prefix: &Value) -> Option<&'g str> {
    given.filter(|given| !given.is_empty() && prefix.as_str() != Some(*given))
}

pub(crate) fn init(ctx: &Context<'_>, args: InitArgs) -> Result<Outcome, Failure> {
    refuse_nothing_given(&args)?;
    if args.mode == ImportMode::DryRun {
        return dry_run(ctx, &args);
    }
    let export = read_export(&args)?;
    let mut notes = Vec::new();
    let given = given_remote(ctx, &args, &mut notes)?;
    let live = given.as_ref().map(|given| given.live.clone());
    let Chosen { ws: chosen, joined } = workspace_for(ctx, given.as_ref(), &args)?;
    let ws: &Workspace = chosen.as_ref().unwrap_or(ctx.ws);
    let prefix_flag = args.prefix.as_deref().map(text).transpose()?;
    let written = writing(ws, ctx.actor, |tx| -> Result<InitWritten, Failure> {
        if tx.state()?.prefix().is_none() {
            let name = match &ws.name {
                Some(name) if !name.is_empty() => Some(text(name)?),
                _ => None,
            };
            let imported = match &export {
                Some(export) if prefix_flag.as_ref().is_none_or(String::is_empty) => {
                    tracker_prefix(export.path, &export.records, &ws.settings.cwd)?
                }
                _ => None,
            };
            let prefix = match prefix_flag.as_ref().filter(|p| !p.is_empty()) {
                Some(prefix) => prefix.clone(),
                None => {
                    imported.unwrap_or_else(|| default_prefix(name.as_deref().unwrap_or("bead")))
                }
            };
            let local_name =
                (ws.name_origin == NameOrigin::Local && name.is_some()).then_some("local");
            let data = Fields::new()
                .with("prefix", prefix.as_str())
                .with("name", name.unwrap_or(prefix))
                .with_some("name_source", local_name)
                .into_object();
            tx.emit(OpName::Init, None, data, None)?;
        }
        let prefix = tx.state()?.prefix().cloned().unwrap_or(Value::Null);
        let imported = match export.map(|export| export.records) {
            Some(records) => import_read(tx, records)?,
            None => Imported {
                issues: 0,
                taken_back: 0,
            },
        };
        Ok(InitWritten { prefix, imported })
    })?;
    let mut values = Vec::new();
    if let Some(name) = &ws.name {
        values.push(("name", Value::from(name.to_string_lossy().into_owned())));
    }
    if let Some(remote) = &live {
        values.push(("remote", remembered(remote)));
    }
    ws.save_meta(&values)?;
    let published = ws.wrote() && args.network == NetworkMode::Online;
    if published {
        notes.extend(publication_note(ws, live.as_ref())?);
    }
    let outcome = answer(
        ws,
        &args,
        prefix_flag.as_deref(),
        written,
        joined.as_ref(),
        notes,
    );
    if chosen.is_some() || live.is_some() || published {
        return outcome.published_itself(ws);
    }
    Ok(outcome)
}

fn answer(
    ws: &Workspace,
    args: &InitArgs,
    prefix_flag: Option<&str>,
    written: InitWritten,
    joined: Option<&Joined>,
    notes: Vec<String>,
) -> Outcome {
    let InitWritten { prefix, imported } = written;
    let mut said = Vec::new();
    if imported.issues > 0 {
        said.push(format!("{} issues imported", imported.issues));
    }
    if imported.taken_back > 0 {
        said.push(counted(imported.taken_back, "dependency", "dependencies") + " taken back");
    }
    let unapplied = prefix_not_applied(prefix_flag, &prefix);
    let mut lines = Vec::new();
    if let Some(Joined { pulled, remote }) = joined {
        lines.push(format!(
            "{remote} already publishes this repository's tracker: joined it (pulled {pulled} \
             event(s)), no second one started"
        ));
    }
    lines.push(format!(
        "Tracker {} at {}{}",
        repr(&prefix),
        ws.dir.display(),
        if said.is_empty() {
            String::new()
        } else {
            format!(" ({})", said.join(", "))
        }
    ));
    if let Some(given) = unapplied {
        lines.push(format!(
            "--prefix {} is not applied: this tracker's prefix is {}, given when it was started",
            repr(&Value::from(given)),
            repr(&prefix)
        ));
    }
    if args.tracked {
        lines.push(
            "Wrote .beadroll.json: commit it so every checkout and machine uses this workspace"
                .to_owned(),
        );
    }
    lines.extend(notes);
    let result = InitResult {
        workspace: ws.id.clone(),
        prefix,
        path: ws.dir.display().to_string(),
        imported: imported.issues,
        taken_back: (imported.taken_back > 0).then_some(imported.taken_back),
        tracked_config: !ws.config.is_empty(),
        joined: joined.is_some(),
        prefix_not_applied: unapplied.map(str::to_owned),
    };
    Outcome::new(result, lines)
}

fn dry_run(ctx: &Context<'_>, args: &InitArgs) -> Result<Outcome, Failure> {
    if args.tracked || args.remote.is_some() {
        return Err(Failure::usage(
            "--dry-run plans only what --import would do: drop --tracked and --remote",
            "",
        ));
    }
    let Some(path) = args.import_path.as_ref().filter(|path| !path.is_empty()) else {
        return Err(Failure::usage(
            "--dry-run says what --import would do: give it --import FILE",
            "",
        ));
    };
    let state = read_only(ctx.ws)?;
    let content = super::read_utf8(path, path)?;
    let mut notes = vec![
        "The remote was not asked: if it already publishes a tracker, init joins it and imports \
         only the records it lacks."
            .to_owned(),
    ];
    let mut refused_first = None;
    let mut unapplied = None;
    if let Some(prefix) = state.prefix() {
        notes.push(
            "This checkout has a tracker here already: the import would add to it.".to_owned(),
        );
        let given = args.prefix.as_deref().map(text).transpose()?;
        if let Some(given) = prefix_not_applied(given.as_deref(), prefix) {
            notes.push(format!(
                "--prefix {} would not be applied: this tracker's prefix is {}.",
                repr(&Value::from(given)),
                repr(prefix)
            ));
            unapplied = Some(given.to_owned());
        }
    } else if let Some(prefix) = args.prefix.as_ref().filter(|p| !p.is_empty()) {
        notes.push(format!(
            "The tracker would start under the prefix {}.",
            text(prefix)?
        ));
    } else {
        let records = export_records(&content, path);
        match records.map_or(Ok(None), |records| {
            tracker_prefix(path, &records, &ctx.ws.settings.cwd)
        }) {
            Ok(Some(prefix)) => notes.push(format!(
                "The tracker would start under the prefix {prefix}, as Beads keyed the records."
            )),
            Ok(None) => {}
            Err(failure) => refused_first = Some(failure.message),
        }
    }
    let source = DryRunSource {
        path,
        content: &content,
        notes,
        refused_first,
        prefix_not_applied: unapplied,
    };
    let answer = answer_dry_run(ctx.ws, &state, source)?;
    Ok(answer.answered_from(state))
}
