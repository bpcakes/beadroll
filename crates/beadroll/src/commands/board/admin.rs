use std::sync::Arc;

use beadroll_core::board::BOARD_KIND_CURRENT;
use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Value};
use beadroll_git::Deadline;
use beadroll_store::{BoardRegistry, ForgetTarget, SetDefault, forget_board, leave_alias};
use beadroll_sync::{
    BoardInitRequest, BoardJoinRequest, BoardRebindRequest, init_board, join_board, rebind_board,
};

use super::{
    BoardCommandOutput, BoardContext, DefaultMark, InitArgs, JoinArgs, LeaveArgs, LeaveMode,
    LeaveTarget, RebindArgs, binding_fields, safe_remote, string_warnings,
};
use crate::commands::{Failure, Line, Reply, Tone};

fn default_mark_best_effort(
    settings: &beadroll_store::Settings,
    alias: &str,
    requested: Option<SetDefault>,
) -> DefaultMark {
    match BoardRegistry::read_and_cleanup(settings) {
        Ok(registry) => DefaultMark::for_alias(alias, registry.default.as_deref()),
        Err(_) => match requested {
            Some(SetDefault::MakeDefault) => DefaultMark::Default,
            _ => DefaultMark::NotDefault,
        },
    }
}

pub(crate) fn init(ctx: &BoardContext, args: InitArgs) -> Result<BoardCommandOutput, Failure> {
    let set_default = args.set_default;
    let outcome = init_board(
        Arc::clone(&ctx.detached),
        BoardInitRequest {
            remote: args.remote,
            caller_cwd: ctx.original.cwd.clone(),
            alias: args.alias,
            alias_handle: args.handle,
            prefix: args.prefix,
            ref_name: args.ref_name,
            kind: BOARD_KIND_CURRENT.to_owned(),
            object_format: args.object_format,
            ssh_command: args.ssh_command,
            set_default,
            lock_deadline: Deadline::Never,
        },
    )?;
    let mark = default_mark_best_effort(&ctx.detached, &outcome.alias, Some(set_default));
    let result = binding_fields(&outcome.alias, &outcome.binding, mark)
        .with("tip", outcome.tip.as_str())
        .into_value();
    let lines = vec![
        Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Initialized board ")
            .with(Tone::Id, &outcome.alias)
            .with(
                Tone::Dim,
                format!(
                    " ({}, prefix {}, ref {})",
                    outcome.binding.workspace, outcome.binding.prefix, outcome.binding.ref_name
                ),
            ),
        Line::toned(Tone::Dim, "  remote: ").with(Tone::Plain, safe_remote(&outcome.binding)),
    ];
    Ok(BoardCommandOutput::ok(Reply::new(result, lines)))
}

pub(crate) fn join(ctx: &BoardContext, args: JoinArgs) -> Result<BoardCommandOutput, Failure> {
    let set_default = args.set_default;
    let outcome = join_board(
        Arc::clone(&ctx.detached),
        BoardJoinRequest {
            remote: args.remote,
            caller_cwd: ctx.original.cwd.clone(),
            alias: args.alias,
            alias_handle: args.handle,
            ref_name: args.ref_name,
            expected_kind: BOARD_KIND_CURRENT.to_owned(),
            ssh_command: args.ssh_command,
            set_default,
            force: args.force,
            lock_deadline: Deadline::Never,
        },
    )?;
    let mark = default_mark_best_effort(&ctx.detached, &outcome.alias, Some(set_default));
    let warnings = string_warnings(&outcome.warnings);
    let mut fields = binding_fields(&outcome.alias, &outcome.binding, mark)
        .with("tip", outcome.tip.as_str())
        .with("pulled", outcome.pulled)
        .with("reattached", outcome.reattached);
    if !outcome.warnings.is_empty() {
        fields = fields.with("warnings", outcome.warnings.clone());
    }
    let verb = if outcome.reattached {
        "Re-attached"
    } else {
        "Joined"
    };
    let lines = vec![
        Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, format!(" {verb} board "))
            .with(Tone::Id, &outcome.alias)
            .with(
                Tone::Dim,
                format!(
                    " ({}, pulled {} event(s))",
                    outcome.binding.workspace, outcome.pulled
                ),
            ),
        Line::toned(Tone::Dim, "  remote: ").with(Tone::Plain, safe_remote(&outcome.binding)),
    ];
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields.into_value(), lines),
        warnings,
    ))
}

pub(crate) fn rebind(ctx: &BoardContext, args: RebindArgs) -> Result<BoardCommandOutput, Failure> {
    let alias = args.alias.clone();
    let outcome = rebind_board(
        Arc::clone(&ctx.detached),
        BoardRebindRequest {
            alias: args.alias,
            new_remote: args.new_remote,
            caller_cwd: ctx.original.cwd.clone(),
            ssh_command: args.ssh_command,
            force: args.force,
            lock_deadline: Deadline::Never,
        },
    )?;
    let mark = default_mark_best_effort(&ctx.detached, &alias, None);
    let result = binding_fields(&alias, &outcome.binding, mark)
        .with("tip", outcome.tip.as_str())
        .into_value();
    let lines = vec![
        Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Rebound board ")
            .with(Tone::Id, &alias)
            .with(
                Tone::Dim,
                format!(" (epoch {})", outcome.binding.binding_epoch),
            ),
        Line::toned(Tone::Dim, "  remote: ").with(Tone::Plain, safe_remote(&outcome.binding)),
    ];
    Ok(BoardCommandOutput::ok(Reply::new(result, lines)))
}

pub(crate) fn leave(ctx: &BoardContext, args: LeaveArgs) -> Result<BoardCommandOutput, Failure> {
    let deadline = ctx.detached.git.deadline();
    let cancel = ctx.detached.git.cancellation().map(Arc::as_ref);
    let (outcome, forgotten) = match (args.target, args.mode) {
        (LeaveTarget::Alias(alias), LeaveMode::Retain) => {
            (leave_alias(&ctx.detached, &alias, deadline, cancel)?, false)
        }
        (LeaveTarget::Alias(alias), LeaveMode::Forget(force)) => (
            forget_board(
                &ctx.detached,
                ForgetTarget::Alias(&alias),
                force,
                deadline,
                cancel,
            )?,
            true,
        ),
        (LeaveTarget::Store(hash), LeaveMode::Forget(force)) => (
            forget_board(
                &ctx.detached,
                ForgetTarget::StoreHash(&hash),
                force,
                deadline,
                cancel,
            )?,
            true,
        ),
        (LeaveTarget::Store(_), LeaveMode::Retain) => {
            return Err(Failure::new(Code::Usage, "--store HASH requires --forget"));
        }
    };
    let result = Fields::new()
        .with(
            "alias",
            match &outcome.alias {
                Some(a) => Value::from(a.as_str()),
                None => Value::Null,
            },
        )
        .with("dir", outcome.dir.as_str())
        .with("forgotten", forgotten)
        .into_value();
    let line = if forgotten {
        match &outcome.alias {
            Some(alias) => Line::toned(Tone::Done, "✓")
                .with(Tone::Plain, " Forgot board ")
                .with(Tone::Id, alias)
                .with(Tone::Dim, format!(" (deleted {})", outcome.dir)),
            None => Line::toned(Tone::Done, "✓")
                .with(Tone::Plain, " Forgot retained board store ")
                .with(Tone::Id, &outcome.dir),
        }
    } else {
        let alias = outcome.alias.as_deref().unwrap_or("");
        Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Left board ")
            .with(Tone::Id, alias)
            .with(
                Tone::Dim,
                format!(
                    " (store {} retained; run `bead board leave --store {} --forget` to delete)",
                    outcome.dir, outcome.dir
                ),
            )
    };
    Ok(BoardCommandOutput::ok(Reply::new(result, vec![line])))
}
