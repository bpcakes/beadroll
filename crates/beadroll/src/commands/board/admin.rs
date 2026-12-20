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
    LeaveTarget, RebindArgs, binding_fields, safe_remote,
};
use crate::commands::{Failure, Line, Reply, Tone, counted};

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
    let fields = binding_fields(&outcome.alias, &outcome.binding, mark)
        .with("tip", outcome.tip.as_str())
        .with("pulled", outcome.pulled)
        .with("reattached", outcome.reattached);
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
                Tone::Plain,
                format!(
                    " ({}, pulled {})",
                    outcome.binding.workspace,
                    counted(outcome.pulled as usize, "event", "events")
                ),
            ),
        Line::toned(Tone::Dim, "  remote: ").with(Tone::Plain, safe_remote(&outcome.binding)),
    ];
    Ok(BoardCommandOutput::with_config_warnings(
        fields,
        lines,
        outcome.warnings,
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
    let outcome = match args.mode {
        LeaveMode::Retain => {
            let LeaveTarget::Alias(alias) = args.target else {
                return Err(Failure::new(Code::Usage, "--store HASH requires --forget"));
            };
            leave_alias(&ctx.detached, &alias, deadline, cancel)?
        }
        LeaveMode::Forget(force) => {
            let target = match &args.target {
                LeaveTarget::Alias(alias) => ForgetTarget::Alias(alias),
                LeaveTarget::Store(hash) => ForgetTarget::StoreHash(hash),
            };
            forget_board(&ctx.detached, target, force, deadline, cancel)?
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
        .with("forgotten", matches!(args.mode, LeaveMode::Forget(_)))
        .with("default_cleared", outcome.default_cleared)
        .with("remaining", outcome.remaining.clone())
        .into_value();
    let line = match (args.mode, outcome.alias.as_deref()) {
        (LeaveMode::Forget(_), Some(alias)) => Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Forgot board ")
            .with(Tone::Id, alias)
            .with(Tone::Plain, format!(" (deleted {})", outcome.dir)),
        (LeaveMode::Forget(_), None) => Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Forgot retained board store ")
            .with(Tone::Id, &outcome.dir),
        (LeaveMode::Retain, alias) => Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Left board ")
            .with(Tone::Id, alias.unwrap_or(""))
            .with(
                Tone::Plain,
                format!(
                    " (store {} retained). To delete it, run `bead board leave --store {} --forget`.",
                    outcome.dir, outcome.dir
                ),
            ),
    };
    let mut lines = vec![line];
    if outcome.default_cleared {
        let mut notice = Line::toned(Tone::Warning, "Default board cleared.");
        match outcome.remaining.as_slice() {
            [] => {}
            [only] => notice.push(
                Tone::Plain,
                format!(" To use {only}, run `bead board config --default {only}`."),
            ),
            aliases => notice.push(
                Tone::Plain,
                format!(
                    " Run `bead board config --default ALIAS` to choose from {}.",
                    aliases.join(", ")
                ),
            ),
        }
        lines.push(notice);
    }
    Ok(BoardCommandOutput::ok(Reply::new(result, lines)))
}
