mod ssh;

use beadroll_core::board::{BOARD_KIND_CURRENT, DEFAULT_BOARD_REF, TroubleKind};
use beadroll_core::json::{Fields, Value};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, inspect_recovery_artifacts, load_board_snapshot_readonly,
};

use super::{
    BoardCommandOutput, BoardContext, DoctorArgs, now_ms, safe_remote, select_board, u64_value,
};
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
    let snapshot_result = match load_board_snapshot_readonly(&selected.store) {
        Ok(pair) => Ok(pair),
        Err(beadroll_store::Error::Cancelled) => {
            return Err(beadroll_store::Error::Cancelled.into());
        }
        Err(err) => Err(err),
    };
    let binding = match &snapshot_result {
        Ok((binding, _)) => binding.clone(),
        Err(_) => selected
            .store
            .read_verified_binding()
            .unwrap_or_else(|_| selected.store.initial_binding().clone()),
    };
    let mut checks = vec![check_binding(&selected.alias, &binding)];

    check_meta_and_artifacts(&selected.alias, &selected.store, &binding, &mut checks);
    check_projection_and_stamps(
        ctx,
        &selected.alias,
        &binding,
        snapshot_result.map(|(_, proj)| proj),
        &mut checks,
    );
    ssh::check_ssh_config(ctx, &binding, &mut checks)?;
    ssh::check_checkout_config(ctx, &selected.store, &binding, &mut checks)?;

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

fn check_binding(alias: &str, binding: &BoardBinding) -> CheckEntry {
    let binding_msg = format!(
        "bound to {} ({}, {}, replica {}, epoch {})",
        safe_remote(binding),
        binding.ref_name,
        binding.object_format,
        binding.replica,
        binding.binding_epoch
    );
    let entry = if binding.kind == BOARD_KIND_CURRENT {
        CheckEntry::ok("binding", binding_msg)
    } else {
        CheckEntry::warn(
            "binding",
            format!(
                "{binding_msg}; pre-freeze kind {:?} is retired (sync if needed, then run \
                 `bead board leave {alias} --forget` and switch to {DEFAULT_BOARD_REF})",
                binding.kind
            ),
        )
    };
    entry.with_details(
        Fields::new()
            .with("kind", binding.kind.as_str())
            .with("workspace", binding.workspace.as_str())
            .with("prefix", binding.prefix.as_str())
            .with("ref_name", binding.ref_name.as_str())
            .with("object_format", binding.object_format.as_str())
            .with("replica", binding.replica.as_str())
            .with("binding_epoch", u64_value(binding.binding_epoch))
            .with("remote", safe_remote(binding))
            .with(
                "ssh_command",
                match &binding.ssh_command {
                    Some(cmd) => Value::from(cmd.as_str()),
                    None => Value::Null,
                },
            )
            .into_value(),
    )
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

    match inspect_recovery_artifacts(store.dir()) {
        Ok(artifacts) if artifacts.is_empty() => {
            checks.push(CheckEntry::ok("artifacts", "no recovery artifacts present"));
        }
        Ok(artifacts) => {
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
        Err(err) => {
            checks.push(CheckEntry::error(
                "artifacts",
                format!("failed to inspect recovery artifacts: {err}"),
            ));
        }
    }
}

fn check_projection_and_stamps(
    ctx: &BoardContext,
    alias: &str,
    binding: &BoardBinding,
    projection_result: Result<beadroll_core::board::BoardProjection, beadroll_store::Error>,
    checks: &mut Vec<CheckEntry>,
) {
    let projection = match projection_result {
        Ok(proj) => proj,
        Err(err) => {
            checks.push(CheckEntry::error(
                "projection",
                format!("failed to load board projection: {err}"),
            ));
            return;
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
    let now_ms = now_ms(&ctx.detached.clock);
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
                    .with("max_skew_ms", u64_value(max_skew_ms))
                    .with("tolerance_ms", u64_value(FUTURE_STAMP_TOLERANCE_MS))
                    .into_value(),
            ),
        );
    }
}
