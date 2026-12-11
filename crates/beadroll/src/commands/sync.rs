use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::Rename;
use beadroll_core::text::repr_bytes;
use beadroll_git::{Redaction, redact_urls_in_text, safe_display_remote};
use beadroll_store::{Endpoint, Workspace};
use beadroll_sync::{SyncFailureKind, SyncSideEffects, Synced, synchronise_into};

use super::{Context, Failure, Outcome};

pub(crate) enum ActiveWorkspace<'a> {
    Original(&'a Workspace),
    Adopted(Box<Workspace>),
}

impl ActiveWorkspace<'_> {
    pub(crate) fn as_ref(&self) -> &Workspace {
        match self {
            ActiveWorkspace::Original(ws) => ws,
            ActiveWorkspace::Adopted(ws) => ws,
        }
    }

    pub(crate) fn into_adopted(self) -> Option<Workspace> {
        match self {
            ActiveWorkspace::Original(_) => None,
            ActiveWorkspace::Adopted(ws) => Some(*ws),
        }
    }
}

pub(crate) struct ReadSync<'a> {
    pub(crate) ws: ActiveWorkspace<'a>,
    pub(crate) note: String,
    pub(crate) details: Vec<String>,
    pub(crate) renamed: Vec<Rename>,
    pub(crate) forked_journals: Vec<String>,
    pub(crate) integrity: usize,
    pub(crate) fallback_error: Option<(Code, String)>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Expected<'a> {
    pub(crate) remote: Option<&'a OsStr>,
    pub(crate) ref_name: Option<&'a OsStr>,
}

pub(crate) fn sync_for_read<'a>(
    ws: &'a Workspace,
    remote: Option<&OsStr>,
) -> Result<ReadSync<'a>, Failure> {
    let endpoint = ws.endpoint(remote)?;
    let Some(endpoint) = endpoint.filter(|ep| !ep.url.is_empty()) else {
        return Ok(ReadSync {
            ws: ActiveWorkspace::Original(ws),
            note:
                "Sync skipped (NO_REMOTE): no coordination remote configured; showing local state"
                    .to_owned(),
            details: Vec::new(),
            renamed: Vec::new(),
            forked_journals: Vec::new(),
            integrity: 0,
            fallback_error: Some((
                Code::NoRemote,
                "no coordination remote configured".to_owned(),
            )),
        });
    };
    let attempt = synchronise_into(ws, &endpoint);
    let active = match attempt.adopted {
        Some(adopted) => ActiveWorkspace::Adopted(Box::new(adopted)),
        None => ActiveWorkspace::Original(ws),
    };
    match attempt.outcome {
        Ok(synced) => {
            let note = format_read_sync_note(&synced);
            let details =
                sync_detail_lines(&synced.renamed, &synced.forked_journals, synced.integrity);
            Ok(ReadSync {
                ws: active,
                note,
                details,
                renamed: synced.renamed,
                forked_journals: synced.forked_journals,
                integrity: synced.integrity,
                fallback_error: None,
            })
        }
        Err(error) if is_fallback_sync_error(error.code()) => {
            let safe_error = redact_urls_in_text(&error.to_string());
            let code = error.code();
            let side = attempt.side_effects;
            let mut note = match attempt.failure_kind {
                SyncFailureKind::PushUncertain => format!(
                    "Sync uncertain ({}): {safe_error}; push may have reached the remote, \
                     showing local state",
                    code.as_str()
                ),
                SyncFailureKind::AfterMerge => format!(
                    "Sync incomplete ({}): {safe_error}; pulled changes merged locally, push \
                     did not complete",
                    code.as_str()
                ),
                SyncFailureKind::BeforeMerge => format!(
                    "Sync skipped ({}): {safe_error}; showing local state",
                    code.as_str()
                ),
            };
            append_side_effect_counts(
                &mut note,
                &side.renamed,
                &side.forked_journals,
                side.integrity,
            );
            let details = sync_detail_lines(&side.renamed, &side.forked_journals, side.integrity);
            Ok(ReadSync {
                ws: active,
                note,
                details,
                renamed: side.renamed,
                forked_journals: side.forked_journals,
                integrity: side.integrity,
                fallback_error: Some((code, safe_error)),
            })
        }
        Err(error) => Err(attach_sync_side_effects(
            error.into(),
            &attempt.side_effects,
        )),
    }
}

pub(crate) fn attach_sync_side_effects(mut failure: Failure, side: &SyncSideEffects) -> Failure {
    if side.is_empty() {
        return failure;
    }
    let mut summary = String::new();
    append_side_effect_counts(
        &mut summary,
        &side.renamed,
        &side.forked_journals,
        side.integrity,
    );
    let summary = summary.trim_start_matches(", ");
    failure.message.push_str(&format!(
        " (local changes already applied during sync: {summary})"
    ));
    let mut fields = match failure.details() {
        Some(Value::Object(existing)) => {
            let mut f = Fields::new();
            for (k, v) in existing.iter() {
                f.set(k.as_str(), v.clone());
            }
            f
        }
        _ => Fields::new(),
    };
    fields = fields
        .with_non_empty("renamed", side.renamed.clone())
        .with_non_empty("forked_journals", side.forked_journals.clone())
        .with_some(
            "integrity",
            (side.integrity > 0).then_some(side.integrity as i64),
        );
    failure.with_details(fields.into_value())
}

fn format_read_sync_note(synced: &Synced) -> String {
    let mut note = format!(
        "Synced: pulled {}, pushed {} event(s)",
        synced.pulled, synced.pushed
    );
    append_side_effect_counts(
        &mut note,
        &synced.renamed,
        &synced.forked_journals,
        synced.integrity,
    );
    note
}

fn append_side_effect_counts(
    note: &mut String,
    renamed: &[Rename],
    forked_journals: &[String],
    integrity: usize,
) {
    if !renamed.is_empty() {
        note.push_str(&format!(", {} renamed", renamed.len()));
    }
    if !forked_journals.is_empty() {
        note.push_str(&format!(
            ", {} forked journal(s) replaced",
            forked_journals.len()
        ));
    }
    if integrity > 0 {
        note.push_str(&format!(", {integrity} integrity problem(s)"));
    }
}

fn sync_detail_lines(
    renamed: &[Rename],
    forked_journals: &[String],
    integrity: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    for item in renamed {
        lines.push(format!(
            "  renamed {} -> {} (created on machine {})",
            item.from, item.to, item.replica
        ));
    }
    for path in forked_journals {
        lines.push(format!(
            "  ! {path} differed from the published copy; ours was kept beside it and the \
             published copy used"
        ));
    }
    if integrity > 0 {
        lines.push(format!(
            "  ! {integrity} integrity problem(s); see `bead info`"
        ));
    }
    lines
}

fn is_fallback_sync_error(code: Code) -> bool {
    matches!(
        code,
        Code::NoRemote | Code::RemoteUnreachable | Code::SyncConflict
    )
}

pub(crate) fn sync(
    ctx: &Context<'_>,
    remote: Option<&OsString>,
    expected: &Expected<'_>,
) -> Result<Outcome, Failure> {
    let remote = ctx.ws.endpoint(remote.map(OsString::as_os_str))?;
    let Some(remote) = remote.filter(|remote| !remote.url.is_empty()) else {
        if expected.remote.is_some() {
            return Err(Failure::new(
                Code::ExpectationMismatch,
                "the tracker has no coordination remote, not what --expect-remote named: nothing \
                 was exchanged",
            ));
        }
        return Err(Failure::new(
            Code::NoRemote,
            "no coordination remote known for this tracker: pass --remote",
        ));
    };
    expect_remote(ctx.ws, &remote, expected.remote)?;
    expect_ref(&ctx.ws.ref_name()?, expected.ref_name)?;
    let attempt = synchronise_into(ctx.ws, &remote);
    let synced = attempt
        .outcome
        .map_err(|error| attach_sync_side_effects(error.into(), &attempt.side_effects))?;
    let mut lines = vec![format!(
        "Synced with {}: pulled {}, pushed {} event(s)",
        remote.url.to_string_lossy(),
        synced.pulled,
        synced.pushed
    )];
    lines.extend(sync_detail_lines(
        &synced.renamed,
        &synced.forked_journals,
        synced.integrity,
    ));
    Ok(Outcome::new(synced, lines).in_workspace(attempt.adopted))
}

fn expect_remote(
    ws: &Workspace,
    actual: &Endpoint,
    expected: Option<&OsStr>,
) -> Result<(), Failure> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let expected_bytes = expected.as_bytes();
    let matched = if is_remote_id(expected_bytes) {
        expected_bytes == ws.remote_id(actual)?.as_bytes()
    } else {
        expected_bytes == actual.url.as_bytes()
    };
    if matched {
        return Ok(());
    }
    let message = match shown_actual_remote(&actual.url) {
        Some(shown) => format!(
            "the coordination remote is {shown}, not what --expect-remote named: nothing was \
             exchanged"
        ),
        None => "the coordination remote does not match --expect-remote: nothing was exchanged"
            .to_owned(),
    };
    Err(Failure::new(Code::ExpectationMismatch, message))
}

fn is_remote_id(bytes: &[u8]) -> bool {
    bytes.strip_prefix(b"sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn expect_ref(actual: &str, expected: Option<&OsStr>) -> Result<(), Failure> {
    let Some(expected) = expected else {
        return Ok(());
    };
    if expected.as_bytes() == actual.as_bytes() {
        return Ok(());
    }
    Err(Failure::new(
        Code::ExpectationMismatch,
        format!(
            "the coordination ref is {}, not the expected {}: nothing was exchanged",
            repr_bytes(actual.as_bytes()),
            repr_bytes(expected.as_bytes()),
        ),
    ))
}

fn shown_actual_remote(raw: &OsStr) -> Option<String> {
    let safe = safe_display_remote(raw)?;
    Some(match safe.redaction {
        Redaction::Omitted => format!("{} (credentials omitted)", repr_bytes(&safe.bytes)),
        Redaction::Clean => repr_bytes(&safe.bytes),
    })
}

#[cfg(test)]
mod tests {
    use beadroll_store::{Configuration, Workspace};
    use beadroll_test_support::{Machine, git};

    use super::{Expected, sync};
    use crate::commands::{Context, OutputMode};
    use crate::testing::{actor, tracker, workspace};

    #[test]
    fn sync_returns_adopted_workspace_in_outcome_for_finalization() {
        let (sandbox, a) = tracker();
        a.bead(["create", "published"]);
        let b = Machine::new(&sandbox, "b");
        b.bead(["sync"]);
        let real_ws = workspace(&b, sandbox.origin(), &[]);
        let real_id = real_ws.id.clone();

        let moved = sandbox.root().join("moved-unit.git");
        git(
            [
                "clone",
                "--mirror",
                sandbox.origin().to_str().unwrap(),
                moved.to_str().unwrap(),
            ],
            None,
        );
        git(
            ["remote", "set-url", "origin", moved.to_str().unwrap()],
            Some(b.checkout()),
        );
        let mut derived_ws = Workspace::new(
            std::sync::Arc::clone(&real_ws.settings),
            "url-derived-unit",
            None,
            Some(moved.into_os_string()),
            Configuration::default(),
        )
        .expect("derived workspace");
        derived_ws.derived = Some(derived_ws.id.clone());

        let who = actor(&b);
        let ctx = Context::new(&derived_ws, &who, OutputMode::Json);
        let outcome = sync(&ctx, None, &Expected::default()).expect("sync adopts");
        assert_eq!(
            outcome.active_workspace.as_ref().map(|ws| ws.id.as_str()),
            Some(real_id.as_str()),
            "sync must hand adopted workspace to Outcome for note_unpublished"
        );
    }
}
