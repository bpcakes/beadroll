use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::is_valid_board_handle;
use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Value};
use beadroll_git::{Cancel, Deadline};
use beadroll_store::{
    BoardBinding, BoardConfigError, BoardMeta, BoardRegistry, BoardRegistryLock, BoardStore,
    list_retained_stores, validate_board_ssh_command,
};
use beadroll_sync::SshCommandUpdate;

use super::{
    BoardCommandOutput, BoardContext, ConfigArgs, DefaultMark, FieldChange, ListArgs, ListScope,
    binding_fields, env_board_alias, not_joined_alias, resolve_alias_in, safe_remote, u64_value,
};
use crate::commands::{Failure, Line, Reply, Tone};

const CONFIG_STORE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

fn validate_config_inputs(args: &ConfigArgs) -> Result<(), Failure> {
    if let FieldChange::Set(handle) = &args.handle
        && !is_valid_board_handle(handle)
    {
        return Err(Failure::new(
            Code::Config,
            format!(
                "invalid board handle {handle:?}; use lowercase [a-z0-9._-] (max 64 bytes, not \"all\")"
            ),
        ));
    }
    if let SshCommandUpdate::Set(cmd) = &args.ssh_command {
        validate_board_ssh_command(cmd)?;
    }
    Ok(())
}

fn resolve_optional_config_board(
    ctx: &BoardContext,
    registry: &BoardRegistry,
    board_flag: Option<&str>,
) -> Result<Option<(String, BoardBinding)>, Failure> {
    if let Some(alias) = board_flag {
        let Some(entry) = registry.boards.get(alias) else {
            return Err(not_joined_alias(alias, registry));
        };
        let store = BoardStore::open(Arc::clone(&ctx.detached), &entry.dir, &entry.generation)?;
        let binding = store.read_verified_binding()?;
        return Ok(Some((alias.to_owned(), binding)));
    }
    // Ambient display-only lookup for machine-level `config` / `config --handle` is strictly
    // best-effort so an unrelated broken store or bad BEAD_BOARD never fails machine config.
    let fallback = match env_board_alias(ctx) {
        Ok(Some(alias)) => Some(alias),
        Ok(None) => registry.default.clone(),
        Err(_) => return Ok(None),
    };
    let Some(alias) = fallback else {
        return Ok(None);
    };
    let Some(entry) = registry.boards.get(&alias) else {
        return Ok(None);
    };
    let Ok(store) = BoardStore::open(Arc::clone(&ctx.detached), &entry.dir, &entry.generation)
    else {
        return Ok(None);
    };
    let Ok(binding) = store.read_verified_binding() else {
        return Ok(None);
    };
    Ok(Some((alias, binding)))
}

fn apply_ssh_command_on_store(
    reg_lock: &BoardRegistryLock,
    registry: Option<&BoardRegistry>,
    store: &BoardStore,
    deadline: Deadline,
    cancel: Option<&Cancel>,
    update: &SshCommandUpdate,
) -> Result<BoardBinding, BoardConfigError> {
    let mut transport = store.lock_transport(deadline, cancel)?;
    let mut ws_lock = store.lock_ws(deadline, cancel)?;
    let target_ssh = match update {
        SshCommandUpdate::Keep => return Ok(ws_lock.binding().clone()),
        SshCommandUpdate::Set(cmd) => Some(cmd.clone()),
        SshCommandUpdate::Clear => None,
    };
    reg_lock.save_ssh_config(registry, &mut ws_lock, &mut transport, target_ssh)?;
    Ok(ws_lock.binding().clone())
}

fn config_failure(error: BoardConfigError, alias: &str) -> Failure {
    let (source, hint) = match error {
        BoardConfigError::Store(source) => return Failure::from(source),
        BoardConfigError::WithHint { source, hint } => (
            source,
            format!("{hint} Check `bead board config --board {alias}` before retrying."),
        ),
        BoardConfigError::RollbackFailed { source, hint } => (
            source,
            format!(
                "{hint} Check `bead board config --board {alias}` and run `bead board sync --board {alias}` before retrying."
            ),
        ),
    };
    let mut failure = Failure::from(source).with_hint(hint.clone());
    failure.after = Some(hint);
    failure
}

fn read_or_update_config(
    ctx: &BoardContext,
    args: &ConfigArgs,
) -> Result<(BoardRegistry, Option<(String, BoardBinding)>), Failure> {
    let mutates_registry = args.handle != FieldChange::Keep || args.default != FieldChange::Keep;
    if !mutates_registry && args.ssh_command == SshCommandUpdate::Keep {
        return Ok((BoardRegistry::read_and_cleanup(&ctx.detached)?, None));
    }
    let deadline = ctx.detached.git.deadline();
    let cancel = ctx.detached.git.cancellation().map(Arc::as_ref);
    let reg_lock = BoardRegistryLock::acquire(&ctx.detached, deadline, cancel)?;
    let mut registry = reg_lock.load()?;

    if let Some(alias) = &args.board
        && !registry.boards.contains_key(alias)
    {
        return Err(not_joined_alias(alias, &registry));
    }

    match &args.handle {
        FieldChange::Keep => {}
        FieldChange::Set(handle) => match &args.board {
            Some(alias) => {
                if let Some(entry) = registry.boards.get_mut(alias) {
                    entry.handle = Some(handle.clone());
                }
            }
            // Without --board: update machine default handle, ignoring BEAD_BOARD and default.
            None => registry.handle = Some(handle.clone()),
        },
        FieldChange::Clear => match &args.board {
            Some(alias) => {
                if let Some(entry) = registry.boards.get_mut(alias) {
                    entry.handle = None;
                }
            }
            None => registry.handle = None,
        },
    }

    match &args.default {
        FieldChange::Keep => {}
        FieldChange::Set(alias) => {
            if !registry.boards.contains_key(alias) {
                return Err(not_joined_alias(alias, &registry));
            }
            registry.default = Some(alias.clone());
        }
        FieldChange::Clear => registry.default = None,
    }

    // Strict lock order: registry.lock [1] -> bounded transport.lock [2] -> ws.lock [3].
    let updated_binding = if args.ssh_command != SshCommandUpdate::Keep {
        let alias = resolve_alias_in(ctx, &registry, args.board.as_deref())?;
        let Some(entry) = registry.boards.get(&alias) else {
            return Err(not_joined_alias(&alias, &registry));
        };
        let store = BoardStore::open(Arc::clone(&ctx.detached), &entry.dir, &entry.generation)?;
        let store_deadline = Deadline::after(CONFIG_STORE_LOCK_TIMEOUT).min(deadline);
        let binding = apply_ssh_command_on_store(
            &reg_lock,
            mutates_registry.then_some(&registry),
            &store,
            store_deadline,
            cancel,
            &args.ssh_command,
        )
        .map_err(|err| config_failure(err, &alias))?;
        Some((alias, binding))
    } else {
        reg_lock.save(&registry, &ctx.detached.failpoints)?;
        None
    };
    Ok((registry, updated_binding))
}

pub(crate) fn config(ctx: &BoardContext, args: ConfigArgs) -> Result<BoardCommandOutput, Failure> {
    if args.board.is_none()
        && args.handle != FieldChange::Keep
        && args.ssh_command != SshCommandUpdate::Keep
        && env_board_alias(ctx)?.is_some()
    {
        return Err(Failure::new(
            Code::Usage,
            "BEAD_BOARD selects the SSH setting but the handle would change machine-wide. \
             Pass --board ALIAS to change both on one board, or run two separate commands.",
        ));
    }
    validate_config_inputs(&args)?;
    let (registry, updated_binding) = read_or_update_config(ctx, &args)?;

    let board_view = match updated_binding {
        Some((alias, binding)) => {
            let board_handle = registry.boards.get(&alias).and_then(|e| e.handle.clone());
            Some((alias, board_handle, binding))
        }
        None => resolve_optional_config_board(ctx, &registry, args.board.as_deref())?.map(
            |(alias, binding)| {
                let board_handle = registry.boards.get(&alias).and_then(|e| e.handle.clone());
                (alias, board_handle, binding)
            },
        ),
    };

    let mut fields = Fields::new()
        .with(
            "handle",
            match &registry.handle {
                Some(h) => Value::from(h.as_str()),
                None => Value::Null,
            },
        )
        .with(
            "default",
            match &registry.default {
                Some(d) => Value::from(d.as_str()),
                None => Value::Null,
            },
        );
    let mut lines = vec![
        Line::toned(Tone::Dim, "handle: ")
            .with(Tone::Plain, registry.handle.as_deref().unwrap_or("(unset)")),
        Line::toned(Tone::Dim, "default: ").with(
            Tone::Plain,
            registry.default.as_deref().unwrap_or("(unset)"),
        ),
    ];

    if let Some((alias, board_handle, binding)) = board_view {
        let board_obj = Fields::new()
            .with("alias", alias.as_str())
            .with(
                "handle",
                match &board_handle {
                    Some(h) => Value::from(h.as_str()),
                    None => Value::Null,
                },
            )
            .with(
                "ssh_command",
                match &binding.ssh_command {
                    Some(cmd) => Value::from(cmd.as_str()),
                    None => Value::Null,
                },
            )
            .with("binding_epoch", u64_value(binding.binding_epoch))
            .into_value();
        fields = fields.with("board", board_obj);
        lines.push(
            Line::toned(Tone::Dim, format!("board {alias} handle: "))
                .with(Tone::Plain, board_handle.as_deref().unwrap_or("(unset)")),
        );
        lines.push(
            Line::toned(Tone::Dim, format!("board {alias} ssh_command: ")).with(
                Tone::Plain,
                binding.ssh_command.as_deref().unwrap_or("(default)"),
            ),
        );
    }

    Ok(BoardCommandOutput::ok(Reply::new(
        fields.into_value(),
        lines,
    )))
}

pub(crate) fn list(ctx: &BoardContext, args: ListArgs) -> Result<BoardCommandOutput, Failure> {
    let registry = BoardRegistry::read_and_cleanup(&ctx.detached)?;
    let mut board_values = Vec::with_capacity(registry.boards.len());
    let mut lines = Vec::new();
    let width = registry
        .boards
        .keys()
        .map(String::len)
        .max()
        .unwrap_or_default();

    for (alias, entry) in &registry.boards {
        let mark = DefaultMark::for_alias(alias, registry.default.as_deref());
        let label = format!("{alias:width$}");
        let marker = if mark == DefaultMark::Default {
            "* "
        } else {
            "  "
        };
        match BoardStore::open(Arc::clone(&ctx.detached), &entry.dir, &entry.generation) {
            Ok(store) => {
                let binding = store.initial_binding();
                let last_sync = BoardMeta::read(store.dir())
                    .ok()
                    .and_then(|meta| meta.last_sync);
                let val = binding_fields(alias, binding, mark)
                    .with(
                        "handle",
                        match &entry.handle {
                            Some(h) => Value::from(h.as_str()),
                            None => Value::Null,
                        },
                    )
                    .with(
                        "last_sync",
                        match &last_sync {
                            Some(ts) => Value::from(ts.as_str()),
                            None => Value::Null,
                        },
                    )
                    .into_value();
                board_values.push(val);

                let mut line = Line::toned(Tone::Strong, marker)
                    .with(Tone::Id, label)
                    .with(Tone::Plain, format!("  {}", safe_remote(binding)))
                    .with(
                        Tone::Dim,
                        format!("  ({} · {})", binding.workspace, binding.ref_name),
                    );
                if let Some(handle) = &entry.handle {
                    line = line.with(Tone::Who, format!("  @{handle}"));
                }
                lines.push(line);
            }
            Err(err) => {
                let val = Fields::new()
                    .with("alias", alias.as_str())
                    .with("dir", entry.dir.as_str())
                    .with("default", mark == DefaultMark::Default)
                    .with("error", err.to_string())
                    .into_value();
                board_values.push(val);
                lines.push(
                    Line::toned(Tone::Strong, marker)
                        .with(Tone::Id, label)
                        .with(Tone::Error, format!("  [unreadable: {err}]")),
                );
            }
        }
    }

    if lines.is_empty() && args.scope == ListScope::Active {
        lines.push(Line::toned(
            Tone::Plain,
            "No boards joined. Run `bead board init --remote URL` or `bead board join REMOTE`.",
        ));
    }

    let mut fields = Fields::new()
        .with(
            "default",
            match &registry.default {
                Some(d) => Value::from(d.as_str()),
                None => Value::Null,
            },
        )
        .with(
            "handle",
            match &registry.handle {
                Some(h) => Value::from(h.as_str()),
                None => Value::Null,
            },
        )
        .with("boards", board_values);

    if args.scope == ListScope::All {
        let retained_values = append_retained_stores(ctx, &mut lines)?;
        fields = fields.with("retained", retained_values);
    }

    Ok(BoardCommandOutput::ok(Reply::new(
        fields.into_value(),
        lines,
    )))
}

fn append_retained_stores(
    ctx: &BoardContext,
    lines: &mut Vec<Line>,
) -> Result<Vec<Value>, Failure> {
    let mut retained = list_retained_stores(&ctx.detached)?;
    retained.sort_by(|a, b| a.dir.cmp(&b.dir));
    let mut retained_values = Vec::with_capacity(retained.len());
    if !retained.is_empty() {
        if !lines.is_empty() {
            lines.push(Line::new());
        }
        lines.push(Line::toned(Tone::Heading, "Retained stores"));
    }
    for store in retained {
        match store.binding {
            Ok(binding) => {
                retained_values.push(
                    Fields::new()
                        .with("dir", store.dir.as_str())
                        .with("store_id", binding.store_id.as_str())
                        .with("workspace", binding.workspace.as_str())
                        .with("ref_name", binding.ref_name.as_str())
                        .with("remote", safe_remote(&binding))
                        .into_value(),
                );
                lines.push(
                    Line::toned(Tone::Plain, "  ")
                        .with(Tone::Id, &store.dir)
                        .with(Tone::Plain, format!("  {}", safe_remote(&binding)))
                        .with(
                            Tone::Dim,
                            format!("  ({} · {})", binding.workspace, binding.ref_name),
                        ),
                );
            }
            Err(err) => {
                retained_values.push(
                    Fields::new()
                        .with("dir", store.dir.as_str())
                        .with("error", err.to_string())
                        .into_value(),
                );
                lines.push(
                    Line::toned(Tone::Plain, "  ")
                        .with(Tone::Id, &store.dir)
                        .with(Tone::Error, format!("  [unreadable: {err}]")),
                );
            }
        }
    }
    if lines.is_empty() {
        lines.push(Line::from("No joined or retained boards."));
    }
    Ok(retained_values)
}
