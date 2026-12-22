use beadroll_core::json::Fields;

use super::{
    BoardContext, BoardScope, BoardSelect, ReadSnapshot, SelectedBoard, SkippedBoard,
    for_each_joined_board, select_board,
};
use crate::commands::{ExitKind, Failure, Line, Reply};

pub(super) struct ReadBatch {
    pub(super) scope: BoardScope,
    pub(super) warnings: Vec<Failure>,
    skipped: Vec<SkippedBoard>,
    first_error: Option<Failure>,
    aliases: Vec<String>,
    stale: bool,
}

pub(super) fn select_boards(
    ctx: &BoardContext,
    select: &BoardSelect,
) -> Result<(Vec<SelectedBoard>, ReadBatch), Failure> {
    let mut batch = ReadBatch {
        scope: BoardScope::Single,
        warnings: Vec::new(),
        skipped: Vec::new(),
        first_error: None,
        aliases: Vec::new(),
        stale: false,
    };
    let mut boards = Vec::new();
    match select {
        BoardSelect::Single(flag) => boards.push(select_board(ctx, flag.as_deref())?),
        BoardSelect::All => {
            batch.scope = BoardScope::Multi;
            for_each_joined_board(ctx, |alias, board| {
                if let Some(selected) = batch.or_skip(&alias, board)? {
                    boards.push(selected);
                }
                Ok(())
            })?;
            batch.finish_phase(boards.len())?;
        }
    }
    Ok((boards, batch))
}

impl ReadBatch {
    pub(super) fn or_skip<T>(
        &mut self,
        alias: &str,
        result: Result<T, Failure>,
    ) -> Result<Option<T>, Failure> {
        let err = match result {
            Ok(value) => return Ok(Some(value)),
            Err(err) => err,
        };
        if self.scope == BoardScope::Single || err.exit_kind() == ExitKind::Interrupted {
            return Err(err);
        }
        let skipped = SkippedBoard::from_failure(alias, &err);
        self.warnings.push(skipped.warning());
        self.skipped.push(skipped);
        self.first_error.get_or_insert(err);
        Ok(None)
    }

    // Opening and reading report the first failure of their own phase.
    fn finish_phase(&mut self, successes: usize) -> Result<(), Failure> {
        if let Some(err) = self.first_error.take()
            && successes == 0
        {
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn record_snapshot(&mut self, board: &SelectedBoard, snap: &mut ReadSnapshot) {
        self.aliases.push(board.alias.clone());
        self.stale |= snap.freshness.is_stale();
        self.warnings.append(&mut snap.warnings);
    }

    pub(super) fn finish_reads(&mut self) -> Result<(), Failure> {
        self.finish_phase(self.aliases.len())
    }

    pub(super) fn reply(
        self,
        fields: Fields,
        lines: Vec<Line>,
        single_handle: Option<&str>,
    ) -> (Reply, Vec<Failure>) {
        let reply = self.scope.reply(
            fields.with("stale", self.stale),
            lines,
            self.aliases,
            single_handle,
            &self.skipped,
        );
        (reply, self.warnings)
    }
}
