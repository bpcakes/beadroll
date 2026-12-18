mod args;
mod board;
#[cfg(test)]
mod ending;
mod env;
mod free;
mod help;
mod layout;
mod output;
mod paint;
mod parse;
mod recap;
mod report;
mod schema;
mod spec;
mod standing;
mod tempdir;
mod texts;

use std::ffi::{OsStr, OsString};
use std::process::ExitCode;
use std::sync::Arc;

use args::{
    blocked_args, claim_args, comment_args, context_args, create_args, diff_args, import_mode,
    init_args, list_args, log_args, lookup, network, ownership_args, ready_args, reclaim_args,
    remote, resolve_args, search_args, set_state_args, show_args, stats_args, sync_expected,
    transition_args, tree_args, update_args,
};
use beadroll_core::code::Code;
use beadroll_core::query::Edges;
use beadroll_store::{Actor, Clock, Settings, detect_actor, find_workspace, nearest_harness};
use beadroll_sync::{NetworkMode, publish_soon_at};
use env::{colors_for, run_ps, settings};
use output::{Stream, Unwritten, emit};
pub(crate) use output::{visible, visible_multiline};
use paint::Colors;
use parse::{Globals, Namespace, Page, Parsed};
use report::{report, warn};
use spec::{BoardCommand, CommandId, FreeCommand, WorkspaceCommand};

use crate::commands::{
    self, Context, Delivered, Failure, Held, Line, Outcome, OutputMode, Publication, Reply, Tone,
    Transition,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AfterCommand {
    Return,
    Publish,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunLifetime {
    Embedded,
    Process,
}

impl RunLifetime {
    pub(crate) fn signals(
        self,
        git: &beadroll_git::Env,
    ) -> Result<Option<crate::sys::SignalGuard>, Failure> {
        match (self, git.cancellation()) {
            (Self::Process, Some(cancel)) => crate::sys::cancel_on_signal(cancel)
                .map(Some)
                .map_err(|error| beadroll_git::IoError::bare(&error).into()),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests;

pub(crate) fn main() -> ExitCode {
    ExitCode::from(run(
        std::env::args_os().skip(1).collect(),
        RunLifetime::Process,
    ))
}

pub(crate) fn main_with(argv: Vec<OsString>) -> ExitCode {
    ExitCode::from(run(argv, RunLifetime::Embedded))
}

fn run(argv: Vec<OsString>, run_lifetime: RunLifetime) -> u8 {
    if board::is_hook_invocation(&argv) {
        return match parse::parse(&argv) {
            Parsed::Help(page, globals) => run_parsed(Parsed::Help(page, globals), run_lifetime),
            Parsed::Command(ns, globals)
                if ns.spec.id == CommandId::BoardSub(BoardCommand::Hook) =>
            {
                board::run_hook(&ns, globals, run_lifetime);
                0
            }
            _ => 0,
        };
    }
    run_parsed(parse::parse(&argv), run_lifetime)
}

fn run_parsed(parsed: Parsed, run_lifetime: RunLifetime) -> u8 {
    let globals = parsed.globals();
    let output = globals.output;
    let colors = colors_for(output, globals.color);
    match execute(parsed, colors, run_lifetime) {
        Ok(None) => 0,
        Ok(Some(printed)) => match emit(&printed.text, Stream::Stdout) {
            Ok(()) => match printed.delivered.map_or(Ok(()), Delivered::done) {
                Ok(()) => {
                    if let Some(warning) = &printed.stderr_warning {
                        let _ = emit(warning, Stream::Stderr);
                    }
                    0
                }
                Err(failure) => report(&failure, output, colors.stderr),
            },
            Err(Unwritten::Gone) => 0,
            Err(Unwritten::Failed(error)) => report(
                &Failure::new(Code::Io, beadroll_git::IoError::bare(&error).to_string()),
                output,
                colors.stderr,
            ),
        },
        Err(failure) => report(&failure, output, colors.stderr),
    }
}

struct Dispatched {
    outcome: Outcome,
    network: NetworkMode,
    remote: Option<OsString>,
}

struct Printed {
    text: String,
    stderr_warning: Option<String>,
    delivered: Option<Delivered>,
}

impl From<String> for Printed {
    fn from(text: String) -> Printed {
        Printed {
            text,
            stderr_warning: None,
            delivered: None,
        }
    }
}

fn execute(
    parsed: Parsed,
    colors: Colors,
    run_lifetime: RunLifetime,
) -> Result<Option<Printed>, Failure> {
    let settings = settings()?;
    match parsed {
        Parsed::Command(ns, globals) => run_command(&ns, globals, settings, colors, run_lifetime),
        Parsed::Version(globals) => Ok(Some(Printed::from(help::version(globals.output)?))),
        Parsed::Help(Page::Top, globals) => Ok(Some(Printed::from(help::overview(
            globals.output,
            &settings,
            colors,
        )?))),
        Parsed::Help(Page::Command(path), globals) => {
            if globals.output == OutputMode::Json {
                return Ok(Some(Printed::from(help::page_path_json(&path)?)));
            }
            let page =
                help::page_path(&path, layout::width(settings.var("COLUMNS")), colors.stdout);
            match output::emit_raw(page.as_bytes()) {
                Ok(()) | Err(Unwritten::Gone) => Ok(None),
                Err(Unwritten::Failed(error)) => Err(beadroll_git::IoError::bare(&error).into()),
            }
        }
        Parsed::Usage(usage, _) => Err(Failure::usage(usage.message, usage.usage)),
    }
}

fn run_command(
    ns: &Namespace,
    globals: Globals,
    settings: Settings,
    colors: Colors,
    run_lifetime: RunLifetime,
) -> Result<Option<Printed>, Failure> {
    let output_mode = globals.output;
    if ns
        .path
        .first()
        .is_some_and(|root| root.id == CommandId::Board)
    {
        return board::run(ns, globals, settings, colors, run_lifetime);
    }
    let _signals = run_lifetime.signals(&settings.git)?;
    let (ws, dispatched) = match ns.spec.id {
        CommandId::Board | CommandId::BoardSub(_) => {
            return Err(Failure::new(
                Code::Usage,
                "board command dispatched outside board root",
            ));
        }
        #[cfg(test)]
        CommandId::Test(name) => {
            return Err(Failure::new(
                Code::Usage,
                format!("synthetic test command {name:?} is not runnable"),
            ));
        }
        CommandId::Schema => {
            let reply = schema::run(ns.texts("command_name"))?;
            return rendered(reply, output_mode, colors).map(Some);
        }
        CommandId::Recap => {
            let args = recap::args(ns, output_mode, &settings.clock)?;
            let reply = commands::recap(&Arc::new(settings), &args)?;
            return rendered(reply, output_mode, colors).map(Some);
        }
        CommandId::Workspace(command) => {
            let (ws, dispatched) =
                run_workspace_command(command, ns, &globals, settings, output_mode)?;
            (Some(ws), dispatched)
        }
        CommandId::Free(command) => {
            let settings = with_tempdir(settings)?;
            let require_workspace = command == FreeCommand::Prime && ns.flag("sync");
            let ws = match find_workspace(&settings) {
                Ok(ws) => Some(ws),
                Err(error)
                    if error.code() != Code::Io
                        && (!require_workspace || error.code() == Code::NoWorkspace) =>
                {
                    None
                }
                Err(error) => return Err(error.into()),
            };
            let actor = actor(&settings, globals.actor.as_deref(), ns.spec.id)?;
            let reply = free::run(
                command,
                ns,
                ws.as_ref(),
                &actor,
                globals.actor.as_deref(),
                &settings,
                colors.stdout,
            )?;
            (
                None,
                Dispatched {
                    outcome: reply.into(),
                    network: NetworkMode::Online,
                    remote: None,
                },
            )
        }
    };
    let finished = finish(
        dispatched,
        ws.as_ref(),
        run_lifetime,
        output_mode,
        colors.stderr,
        |warning| warn(&warning, output_mode, colors.stderr),
    )?;
    finished
        .map(|reply| rendered(reply, output_mode, colors))
        .transpose()
}

fn run_workspace_command(
    command: WorkspaceCommand,
    ns: &Namespace,
    globals: &Globals,
    settings: Settings,
    output_mode: OutputMode,
) -> Result<(beadroll_store::Workspace, Dispatched), Failure> {
    if command == WorkspaceCommand::Export
        && output_mode == OutputMode::Json
        && ns.text("output").is_none_or(OsStr::is_empty)
    {
        return Err(Failure::new(
            Code::Usage,
            "export writes Beads JSONL, one document an issue, to standard output; with --json, \
             give -o FILE, and the answer is what was written there",
        ));
    }
    let settings = if command == WorkspaceCommand::Landed {
        settings.without_lazy_fetch()?
    } else {
        settings
    };
    let settings = with_tempdir(settings)?;
    let mut ws = find_workspace(&settings)?;
    // Skipping an unreadable attempt could hide a departed owner, foreign claim, or external_ref.
    if matches!(
        command,
        WorkspaceCommand::Reclaim
            | WorkspaceCommand::Duplicate
            | WorkspaceCommand::Supersede
            | WorkspaceCommand::Lint
    ) || (command == WorkspaceCommand::Create && ns.flag("if_absent"))
        || ns.text("expect_owner").is_some()
    {
        ws.require_readable_attempts();
    }
    let actor = actor(&settings, globals.actor.as_deref(), ns.spec.id)?;
    let dispatched = dispatch(command, &Context::new(&ws, &actor, output_mode), ns)?;
    Ok((ws, dispatched))
}

fn with_tempdir(mut settings: Settings) -> Result<Arc<Settings>, Failure> {
    let tmp = tempdir::temporary_directory(settings.git.vars(), Some(settings.cwd.as_path()))?;
    settings.git = settings.git.with_tmp(tmp);
    Ok(Arc::new(settings))
}

fn actor(settings: &Settings, name: Option<&OsStr>, id: CommandId) -> Result<Actor, Failure> {
    if name.is_some_and(OsStr::is_empty) {
        return Err(Failure::new(Code::Validation, "--actor needs a name"));
    }
    let actor = detect_actor(settings, name, &|| {
        nearest_harness(std::os::unix::process::parent_id(), &run_ps)
    });
    if let Some(problem) = actor.problem()
        && id != CommandId::Free(FreeCommand::Help)
    {
        return Err(Failure::new(Code::Validation, problem));
    }
    Ok(actor)
}

fn rendered(mut reply: Reply, output: OutputMode, colors: Colors) -> Result<Printed, Failure> {
    let (text, stderr_warning) = match output {
        OutputMode::Json => {
            let text = reply.json.encode()?;
            let warning = reply.json_warning.take().and_then(|warning| {
                beadroll_core::json::write(&warning, beadroll_core::json::Format::ASCII).ok()
            });
            (text, warning)
        }
        OutputMode::Human => {
            if reply.notes == commands::Notes::OnStderr && reply.lines.len() > 1 {
                let said = reply.lines.split_off(1);
                let _ = output::emit(
                    &paint::render_all(&said, colors.stderr),
                    output::Stream::Stderr,
                );
            }
            (paint::render_all(&reply.lines, colors.stdout), None)
        }
    };
    Ok(Printed {
        text,
        stderr_warning,
        delivered: reply.delivered,
    })
}

fn finish(
    dispatched: Dispatched,
    ws: Option<&beadroll_store::Workspace>,
    run_lifetime: RunLifetime,
    output_mode: OutputMode,
    stderr_color: paint::Color,
    mut warning: impl FnMut(Failure),
) -> Result<Option<Reply>, Failure> {
    let Dispatched {
        outcome,
        network: network_mode,
        remote,
    } = dispatched;
    let mut reply = match outcome {
        Outcome::Structured(reply) => reply,
        Outcome::Raw { text, state } => {
            ended_with(Some(state), AfterCommand::Return, run_lifetime);
            match output::emit_raw(text.as_bytes()) {
                Ok(()) => {}
                Err(Unwritten::Gone) => return Ok(None),
                Err(Unwritten::Failed(error)) => {
                    return Err(beadroll_git::IoError::bare(&error).into());
                }
            }
            if let Some(ws) = ws {
                beadroll_sync::unpublished_count(ws)?;
            }
            return Ok(None);
        }
        Outcome::Stream(streamed) => {
            output::run_stream(streamed, output_mode, stderr_color)?;
            return Ok(None);
        }
    };
    let active = reply.active_workspace.take();
    let ws = active
        .as_deref()
        .or(ws)
        .filter(|_| matches!(reply.publication, Publication::Pending));
    let destination = ws
        .filter(|ws| ws.wrote())
        .and_then(|ws| beadroll_sync::destination(ws, network_mode, remote.as_deref()));
    ended_with(
        reply.held.take(),
        if matches!(destination, Some(Ok(_))) {
            AfterCommand::Publish
        } else {
            AfterCommand::Return
        },
        run_lifetime,
    );
    if let Publication::Settled(count_warning) = &mut reply.publication
        && let Some(count_warning) = count_warning.take()
    {
        warning(*count_warning);
    }
    if let Some(ws) = ws {
        if let Some(warning) = publish_soon_at(ws, destination) {
            reply.lines.push(Line::toned(Tone::Warning, warning));
        }
        if let Some(count_warning) = reply.note_unpublished(ws)? {
            warning(count_warning);
        }
    }
    Ok(Some(reply))
}

fn ended_with(held: Option<Box<dyn Held>>, after: AfterCommand, lifetime: RunLifetime) -> bool {
    match (held, after, lifetime) {
        (Some(held), AfterCommand::Return, RunLifetime::Process) => {
            std::mem::forget(held);
            true
        }
        _ => false,
    }
}

fn dispatch(
    command: WorkspaceCommand,
    ctx: &Context<'_>,
    ns: &Namespace,
) -> Result<Dispatched, Failure> {
    ns.validate_bounds()?;
    let network = network(ns);
    let remote = remote(ns);
    let outcome = match command {
        WorkspaceCommand::Init => commands::init(ctx, init_args(ns))?,
        WorkspaceCommand::Import => {
            commands::import(ctx, ns.text("path").unwrap_or_default(), import_mode(ns))?
        }
        WorkspaceCommand::Export => {
            return Ok(Dispatched {
                outcome: commands::export(ctx, ns.text("output"))?,
                network,
                remote,
            });
        }
        WorkspaceCommand::Create => commands::create(ctx, &create_args(ns))?,
        WorkspaceCommand::Update => commands::update(ctx, &update_args(ns)?)?,
        WorkspaceCommand::SetState => commands::set_state(ctx, &set_state_args(ns))?,
        WorkspaceCommand::Close => {
            commands::transition(ctx, Transition::Close, &transition_args(ns, None)?)?
        }
        WorkspaceCommand::Duplicate => commands::transition(
            ctx,
            Transition::Close,
            &transition_args(ns, Some(commands::LinkKind::Duplicate))?,
        )?,
        WorkspaceCommand::Supersede => commands::transition(
            ctx,
            Transition::Close,
            &transition_args(ns, Some(commands::LinkKind::Supersede))?,
        )?,
        WorkspaceCommand::Reopen => {
            commands::transition(ctx, Transition::Reopen, &transition_args(ns, None)?)?
        }
        WorkspaceCommand::Delete => {
            commands::transition(ctx, Transition::Delete, &transition_args(ns, None)?)?
        }
        WorkspaceCommand::Show => commands::show(ctx, &show_args(ns))?,
        WorkspaceCommand::Context => commands::context(ctx, &context_args(ns))?,
        WorkspaceCommand::List => commands::list(ctx, &list_args(ns))?,
        WorkspaceCommand::Count => commands::count(ctx, &list_args(ns), ns.text("by"))?,
        WorkspaceCommand::Stale => {
            commands::stale(ctx, ns.int("days"), ctx.ws.settings.clock.real_ns())?
        }
        WorkspaceCommand::Landed => commands::landed(
            ctx,
            ns.text("since"),
            ns.int("limit"),
            if ns.flag("match_short") {
                commands::KeyMatch::IncludeShort
            } else {
                commands::KeyMatch::FullOnly
            },
        )?,
        WorkspaceCommand::Ready => commands::ready(ctx, &ready_args(ns))?,
        WorkspaceCommand::Blocked => commands::blocked(ctx, &blocked_args(ns))?,
        WorkspaceCommand::Tree => commands::tree(ctx, &tree_args(ns))?,
        WorkspaceCommand::Stats => commands::stats(ctx, &stats_args(ns))?,
        WorkspaceCommand::Search => commands::search(ctx, &search_args(ns))?,
        WorkspaceCommand::Dep => commands::dep(
            ctx,
            ns.texts("words"),
            ns.text("type"),
            if ns.flag("blocking_only") {
                Edges::Blocking
            } else {
                Edges::WaitsFor
            },
            lookup(ns),
        )?,
        WorkspaceCommand::Comments => commands::comments(ctx, &comment_args(ns))?,
        WorkspaceCommand::Conflicts => commands::conflicts(ctx)?,
        WorkspaceCommand::Resolve => commands::resolve_conflict(ctx, &resolve_args(ns))?,
        WorkspaceCommand::Lint => commands::lint(ctx)?,
        WorkspaceCommand::Sync => commands::sync(ctx, remote.as_ref(), &sync_expected(ns))?,
        WorkspaceCommand::Diff => commands::diff(ctx, &diff_args(ns))?,
        WorkspaceCommand::Log => commands::log(ctx, &log_args(ns))?,
        WorkspaceCommand::Info => commands::info(ctx)?,
        WorkspaceCommand::Snapshot => commands::snapshot(ctx)?,
        WorkspaceCommand::Machines => commands::machines(ctx, ns.text("name"))?,
        WorkspaceCommand::Claims => commands::claims(ctx, real_seconds(&ctx.ws.settings.clock))?,
        WorkspaceCommand::Claim if ns.flag("next") => commands::claim_next(ctx, &claim_args(ns)?)?,
        WorkspaceCommand::Claim => commands::claim(ctx, &claim_args(ns)?)?,
        WorkspaceCommand::Takeover => commands::takeover(ctx, &ownership_args(ns)?)?,
        WorkspaceCommand::Reclaim => commands::reclaim(
            ctx,
            &reclaim_args(ns)?,
            real_seconds(&ctx.ws.settings.clock),
        )?,
        WorkspaceCommand::Release => commands::release(ctx, &ownership_args(ns)?)?,
    };
    Ok(Dispatched {
        outcome: outcome.into(),
        network,
        remote,
    })
}

fn real_seconds(clock: &Clock) -> f64 {
    clock.real_ns() as f64 / 1e9
}
