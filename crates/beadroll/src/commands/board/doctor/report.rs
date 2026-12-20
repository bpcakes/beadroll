use beadroll_core::json::{Fields, Value};
use beadroll_git::redact_urls_in_text;

use super::{CheckEntry, CheckStatus, inspect};
use crate::commands::board::{
    BoardCommandOutput, BoardContext, BoardSelect, SelectedBoard, for_each_joined_board,
    select_board,
};
use crate::commands::{ExitKind, Failure, Line, Reply, Tone, counted};

#[derive(Default)]
struct Summary {
    ok: usize,
    warn: usize,
    error: usize,
}

impl Summary {
    fn value(&self) -> Value {
        Fields::new()
            .with("ok", self.ok as i64)
            .with("warn", self.warn as i64)
            .with("error", self.error as i64)
            .into_value()
    }

    fn verdict(&self) -> Line {
        let label = if self.error == 0 {
            Line::toned(Tone::Done, "Healthy")
        } else {
            Line::toned(Tone::Error, "Unhealthy")
        };
        label.with(
            Tone::Plain,
            format!(
                ": {}, {}",
                counted(self.error, "error", "errors"),
                counted(self.warn, "warning", "warnings"),
            ),
        )
    }
}

struct Report {
    value: Value,
    lines: Vec<Line>,
    summary: Summary,
}

fn report(ctx: &BoardContext, selected: SelectedBoard) -> Result<Report, Failure> {
    let (binding, checks) = inspect(ctx, &selected)?;
    Ok(render(
        &selected.alias,
        Some((&binding.workspace, selected.store.dir_name())),
        &checks,
    ))
}

fn render(alias: &str, location: Option<(&str, &str)>, checks: &[CheckEntry]) -> Report {
    let mut fields = Fields::new().with("alias", alias);
    let mut title = Line::toned(Tone::Heading, format!("Board doctor: {alias}"));
    if let Some((workspace, dir)) = location {
        fields = fields.with("workspace", workspace).with("dir", dir);
        title.push(Tone::Dim, format!(" ({workspace}, {dir})"));
    }
    let mut lines = vec![title];
    let mut summary = Summary::default();
    for check in checks {
        match check.status {
            CheckStatus::Ok => summary.ok += 1,
            CheckStatus::Warn => summary.warn += 1,
            CheckStatus::Error => summary.error += 1,
        }
        lines.push(
            Line::from("  ")
                .with(check.status.tone(), check.status.glyph())
                .with(Tone::Strong, format!(" {}: ", check.name))
                .with(Tone::Plain, &check.message),
        );
    }
    lines.push(summary.verdict());
    let value = fields
        .with("healthy", summary.error == 0)
        .with(
            "checks",
            checks.iter().map(CheckEntry::to_value).collect::<Vec<_>>(),
        )
        .with("summary", summary.value())
        .into_value();
    Report {
        value,
        lines,
        summary,
    }
}

pub(crate) fn doctor(
    ctx: &BoardContext,
    select: BoardSelect,
) -> Result<BoardCommandOutput, Failure> {
    if let BoardSelect::Single(flag) = select {
        let report = report(ctx, select_board(ctx, flag.as_deref())?)?;
        return Ok(BoardCommandOutput::ok(Reply::new(
            report.value,
            report.lines,
        )));
    }

    let mut summary = Summary::default();
    let mut boards = Vec::new();
    let mut lines = Vec::new();
    for_each_joined_board(ctx, |alias, board| {
        let result = match board.and_then(|selected| report(ctx, selected)) {
            Ok(report) => report,
            Err(error) if error.exit_kind() == ExitKind::Interrupted => return Err(error),
            Err(error) => {
                let check = CheckEntry::error("store", redact_urls_in_text(&error.message));
                render(&alias, None, &[check])
            }
        };
        boards.push(result.value);
        lines.extend(result.lines);
        lines.push(Line::new());
        summary.ok += result.summary.ok;
        summary.warn += result.summary.warn;
        summary.error += result.summary.error;
        Ok(())
    })?;
    lines.push(Line::from("All boards · ").then(summary.verdict()));
    let value = Fields::new()
        .with("healthy", summary.error == 0)
        .with("boards", boards)
        .with("summary", summary.value())
        .into_value();
    Ok(BoardCommandOutput::ok(Reply::new(value, lines)))
}
