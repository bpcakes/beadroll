mod ssh;

use std::path::Path;

use beadroll_core::board::TroubleKind;
use beadroll_core::json::{Fields, Value};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, dir_entries, layout, load_board_projection_readonly,
};

use super::{BoardCommandOutput, BoardContext, DoctorArgs, safe_remote, select_board};
use crate::commands::{Failure, Line, Reply, Tone};

const FUTURE_STAMP_TOLERANCE_MS: u64 = 5 * 60 * 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CheckStatus {
    Ok,
    Warn,
    Error,
}

impl CheckStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    const fn tone(self) -> Tone {
        match self {
            Self::Ok => Tone::Done,
            Self::Warn => Tone::Warning,
            Self::Error => Tone::Error,
        }
    }

    const fn glyph(self) -> &'static str {
        match self {
            Self::Ok => "✓",
            Self::Warn => "!",
            Self::Error => "✗",
        }
    }
}

pub(super) struct CheckEntry {
    pub(super) name: &'static str,
    pub(super) status: CheckStatus,
    pub(super) message: String,
    pub(super) details: Option<Value>,
}

impl CheckEntry {
    pub(super) fn ok(name: &'static str, message: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Ok,
            message: message.into(),
            details: None,
        }
    }

    pub(super) fn warn(name: &'static str, message: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Warn,
            message: message.into(),
            details: None,
        }
    }

    pub(super) fn error(name: &'static str, message: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Error,
            message: message.into(),
            details: None,
        }
    }

    pub(super) fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    fn to_value(&self) -> Value {
        let mut fields = Fields::new()
            .with("name", self.name)
            .with("status", self.status.as_str())
            .with("message", self.message.as_str());
        if let Some(details) = &self.details {
            fields = fields.with("details", details.clone());
        }
        fields.into_value()
    }
}

pub(crate) fn doctor(ctx: &BoardContext, args: DoctorArgs) -> Result<BoardCommandOutput, Failure> {
    let selected = select_board(ctx, args.board.as_deref())?;
    let binding = selected.store.initial_binding().clone();
    let mut checks = Vec::new();

    checks.push(
        CheckEntry::ok(
            "binding",
            format!(
                "bound to {} ({}, {}, replica {}, epoch {})",
                safe_remote(&binding),
                binding.ref_name,
                binding.object_format,
                binding.replica,
                binding.binding_epoch
            ),
        )
        .with_details(
            Fields::new()
                .with("workspace", binding.workspace.as_str())
                .with("prefix", binding.prefix.as_str())
                .with("ref_name", binding.ref_name.as_str())
                .with("object_format", binding.object_format.as_str())
                .with("replica", binding.replica.as_str())
                .with("binding_epoch", binding.binding_epoch as i64)
                .with("remote", safe_remote(&binding))
                .with(
                    "ssh_command",
                    match &binding.ssh_command {
                        Some(cmd) => Value::from(cmd.as_str()),
                        None => Value::Null,
                    },
                )
                .into_value(),
        ),
    );

    check_meta_and_artifacts(&selected.alias, &selected.store, &binding, &mut checks);
    check_projection_and_stamps(ctx, &selected.alias, &selected.store, &binding, &mut checks)?;
    ssh::check_ssh_config(ctx, &binding, &mut checks)?;
    ssh::check_checkout_config(ctx, &binding, &mut checks)?;

    let ok_count = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Ok)
        .count();
    let warn_count = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Warn)
        .count();
    let error_count = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Error)
        .count();
    let healthy = error_count == 0;

    let check_values: Vec<Value> = checks.iter().map(CheckEntry::to_value).collect();
    let summary = Fields::new()
        .with("ok", ok_count as i64)
        .with("warn", warn_count as i64)
        .with("error", error_count as i64)
        .into_value();
    let result = Fields::new()
        .with("alias", selected.alias.as_str())
        .with("workspace", binding.workspace.as_str())
        .with("dir", selected.store.dir_name())
        .with("healthy", healthy)
        .with("checks", check_values)
        .with("summary", summary)
        .into_value();

    let mut lines = vec![
        Line::toned(Tone::Heading, format!("Board doctor: {}", selected.alias)).with(
            Tone::Dim,
            format!(" ({}, {})", binding.workspace, selected.store.dir_name()),
        ),
    ];
    for check in &checks {
        lines.push(
            Line::toned(Tone::Plain, "  ")
                .with(check.status.tone(), check.status.glyph())
                .with(Tone::Strong, format!(" {}: ", check.name))
                .with(Tone::Plain, &check.message),
        );
    }
    Ok(BoardCommandOutput::ok(Reply::new(result, lines)))
}

fn check_meta_and_artifacts(
    alias: &str,
    store: &BoardStore,
    binding: &BoardBinding,
    checks: &mut Vec<CheckEntry>,
) {
    match BoardMeta::read(store.dir()) {
        Ok(meta) => {
            if meta.published_state.is_none() && meta.last_sync.is_none() {
                checks.push(CheckEntry::warn(
                    "meta",
                    "meta.json has no recorded sync state yet; run `bead board sync`",
                ));
            } else if meta
                .published_state
                .as_ref()
                .is_some_and(|ps| ps.matches_binding(binding))
            {
                let sync_note = meta.last_sync.as_deref().unwrap_or("never synced");
                checks.push(CheckEntry::ok(
                    "meta",
                    format!("meta.json valid (last sync: {sync_note})"),
                ));
            } else {
                checks.push(CheckEntry::warn(
                    "meta",
                    format!(
                        "published_state does not match current binding; run `bead board sync --board {alias}`"
                    ),
                ));
            }
        }
        Err(err) => checks.push(CheckEntry::error(
            "meta",
            format!("meta.json could not be read: {err}"),
        )),
    }

    let mut artifacts = Vec::new();
    if store.dir().join(layout::BOARD_UNCERTAIN_PUSH).exists() {
        artifacts.push(layout::BOARD_UNCERTAIN_PUSH.to_owned());
    }
    if store.dir().join(layout::BOARD_PUBLICATION_DIRTY).exists() {
        artifacts.push(layout::BOARD_PUBLICATION_DIRTY.to_owned());
    }
    if store.has_pending_rekey().unwrap_or(false) {
        artifacts.push("pending .rekey-* staging directory".to_owned());
    }
    collect_recovery_files(store.dir(), &mut artifacts);
    artifacts.sort();
    artifacts.dedup();

    if artifacts.is_empty() {
        checks.push(CheckEntry::ok("artifacts", "no recovery artifacts present"));
    } else {
        checks.push(
            CheckEntry::warn(
                "artifacts",
                format!(
                    "{} recovery artifact(s) present: {}",
                    artifacts.len(),
                    artifacts.join(", ")
                ),
            )
            .with_details(Fields::new().with("files", artifacts).into_value()),
        );
    }
}

fn collect_recovery_files(store_dir: &Path, out: &mut Vec<String>) {
    if let Ok(entries) = dir_entries(store_dir) {
        for entry in entries {
            let name = entry.file_name().unwrap_or_default().to_string_lossy();
            if name.contains(".fork-") || name.contains(".torn-") {
                out.push(name.into_owned());
            }
        }
    }
    let events_dir = store_dir.join(layout::EVENTS);
    let Ok(replicas) = dir_entries(&events_dir) else {
        return;
    };
    for rep in replicas {
        let rep_name = rep.file_name().unwrap_or_default().to_string_lossy();
        if rep_name.contains(".fork-") || rep_name.contains(".torn-") {
            out.push(format!("events/{rep_name}"));
            continue;
        }
        if let Ok(files) = dir_entries(&rep) {
            for file in files {
                let fname = file.file_name().unwrap_or_default().to_string_lossy();
                if fname.contains(".fork-") || fname.contains(".torn-") {
                    out.push(format!("events/{rep_name}/{fname}"));
                }
            }
        }
    }
}

fn check_projection_and_stamps(
    ctx: &BoardContext,
    alias: &str,
    store: &BoardStore,
    binding: &BoardBinding,
    checks: &mut Vec<CheckEntry>,
) -> Result<(), Failure> {
    let projection = match load_board_projection_readonly(store) {
        Ok(proj) => proj,
        Err(err) => {
            if matches!(err, beadroll_store::Error::Cancelled) {
                return Err(err.into());
            }
            checks.push(CheckEntry::error(
                "projection",
                format!("failed to load board projection: {err}"),
            ));
            return Ok(());
        }
    };

    let causes = projection.causes_for(binding.replica);
    if causes.has_chain_break {
        checks.push(CheckEntry::error(
            "chain",
            format!(
                "own replica {} has a chain break; run `bead board rekey --board {alias}`",
                binding.replica
            ),
        ));
    } else if !causes.predecessor_placed {
        checks.push(CheckEntry::error(
            "chain",
            format!(
                "own replica {} last event has an unplaced dependency; run `bead board sync --board {alias}` or `bead board rekey --board {alias}`",
                binding.replica
            ),
        ));
    } else if !projection.chain_breaks().is_empty() {
        checks.push(CheckEntry::warn(
            "chain",
            format!(
                "{} foreign replica(s) have chain breaks",
                projection.chain_breaks().len()
            ),
        ));
    } else {
        checks.push(CheckEntry::ok(
            "chain",
            format!(
                "journal chain intact ({} placed event(s), {} thread(s))",
                projection.ancestry().len(),
                projection.threads().len()
            ),
        ));
    }

    if projection.pending().is_empty() {
        checks.push(CheckEntry::ok("pending", "no unplaced events"));
    } else {
        checks.push(
            CheckEntry::warn(
                "pending",
                format!(
                    "{} event(s) waiting on missing dependencies",
                    projection.pending().len()
                ),
            )
            .with_details(
                Fields::new()
                    .with("count", projection.pending().len() as i64)
                    .into_value(),
            ),
        );
    }

    check_diagnostics(projection.diagnostics(), checks);
    check_future_stamps(ctx, projection.ancestry().placed_ids(), checks);
    Ok(())
}

fn check_diagnostics(
    diagnostics: &[beadroll_core::board::BoardDiagnostic],
    checks: &mut Vec<CheckEntry>,
) {
    let mut invalid = 0usize;
    let mut quarantined = 0usize;
    let mut flaws = 0usize;
    for diag in diagnostics {
        match diag.kind {
            TroubleKind::Invalid => invalid += 1,
            TroubleKind::Quarantined => quarantined += 1,
            TroubleKind::Flaw => flaws += 1,
        }
    }
    if invalid + quarantined + flaws == 0 {
        checks.push(CheckEntry::ok("diagnostics", "no replay diagnostics"));
    } else {
        checks.push(
            CheckEntry::warn(
                "diagnostics",
                format!(
                    "replay recorded {invalid} invalid, {quarantined} quarantined, {flaws} flaw diagnostic(s)"
                ),
            )
            .with_details(
                Fields::new()
                    .with("invalid", invalid as i64)
                    .with("quarantined", quarantined as i64)
                    .with("flaw", flaws as i64)
                    .into_value(),
            ),
        );
    }
}

fn check_future_stamps(
    ctx: &BoardContext,
    placed_ids: impl Iterator<Item = beadroll_core::id::EventId>,
    checks: &mut Vec<CheckEntry>,
) {
    let now_ms = (ctx.detached.clock.real_ns() / 1_000_000) as u64;
    let cutoff = now_ms.saturating_add(FUTURE_STAMP_TOLERANCE_MS);
    let mut future_count = 0usize;
    let mut max_skew_ms = 0u64;
    for id in placed_ids {
        let millis = id.millis();
        if millis > cutoff {
            future_count += 1;
            max_skew_ms = max_skew_ms.max(millis.saturating_sub(now_ms));
        }
    }
    if future_count == 0 {
        checks.push(CheckEntry::ok("future_stamps", "no future-stamped events"));
    } else {
        let max_skew_secs = max_skew_ms / 1_000;
        checks.push(
            CheckEntry::warn(
                "future_stamps",
                format!(
                    "{future_count} placed event(s) stamped more than 5 minutes in the future (max skew: {max_skew_secs}s)"
                ),
            )
            .with_details(
                Fields::new()
                    .with("count", future_count as i64)
                    .with("max_skew_ms", max_skew_ms as i64)
                    .with("tolerance_ms", FUTURE_STAMP_TOLERANCE_MS as i64)
                    .into_value(),
            ),
        );
    }
}
