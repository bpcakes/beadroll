mod args;
#[cfg(test)]
mod ending;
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

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;
use std::process::ExitCode;
use std::sync::Arc;

use args::{
    blocked_args, claim_args, comment_args, context_args, create_args, diff_args, import_mode,
    init_args, list_args, log_args, lookup, network, ownership_args, ready_args, remote,
    resolve_args, search_args, show_args, stats_args, transition_args, tree_args, update_args,
};
use beadroll_core::code::Code;
use beadroll_core::json::{self, Format, Value};
use beadroll_core::query::Edges;
use beadroll_store::{Clock, Settings, detect_actor, find_workspace, nearest_harness};
use beadroll_sync::{NetworkMode, publish_soon_at};
use output::{Stream, Unwritten, emit};
use paint::{Colors, When};
use parse::{Namespace, Page, Parsed};
use report::{report, warn};
use spec::Scope;

use crate::cli::paint::Color;
use crate::commands::{
    self, Context, Delivered, Failure, Held, Line, Outcome, OutputMode, Tone, Transition, VERSION,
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

struct Request {
    output: OutputMode,
    name: Option<OsString>,
    color: Option<Option<OsString>>,
    args: Vec<OsString>,
}

fn read_request(argv: Vec<OsString>) -> Request {
    let cut = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    let (head, tail) = argv.split_at(cut);
    let output = if head.iter().any(|a| a == "--json") {
        OutputMode::Json
    } else {
        OutputMode::Human
    };
    let mut head: Vec<OsString> = head.iter().filter(|a| *a != "--json").cloned().collect();
    let mut name = None;
    for index in 0..head.len() {
        if head[index] == "--actor" && index + 1 < head.len() {
            name = Some(head[index + 1].clone());
            head.drain(index..index + 2);
            break;
        }
        if let Some(value) = head[index].as_bytes().strip_prefix(b"--actor=") {
            name = Some(OsString::from(std::ffi::OsStr::from_bytes(value)));
            head.remove(index);
            break;
        }
    }
    let mut color = None;
    let mut index = 0;
    while index < head.len() {
        if head[index] == "--color" {
            color = Some(head.get(index + 1).cloned());
            head.drain(index..(index + 2).min(head.len()));
        } else if let Some(value) = head[index].as_bytes().strip_prefix(b"--color=") {
            color = Some(Some(OsString::from(std::ffi::OsStr::from_bytes(value))));
            head.remove(index);
        } else {
            index += 1;
        }
    }
    head.extend(tail.iter().cloned());
    Request {
        output,
        name,
        color,
        args: head,
    }
}

fn colors_for(request: &Request) -> Result<Colors, Failure> {
    let when = match &request.color {
        None => When::Auto,
        Some(given) => given.as_deref().and_then(When::named).ok_or_else(|| {
            let shown = given
                .as_deref()
                .map_or_else(String::new, |g| g.to_string_lossy().into_owned());
            Failure::usage(
                format!(
                    "invalid value '{shown}' for '--color <WHEN>' [possible values: auto, \
                     always, never]"
                ),
                "",
            )
        })?,
    };
    if request.output == OutputMode::Json {
        return Ok(Colors::default());
    }
    Ok(paint::colors(when, &|key| std::env::var_os(key)))
}

fn settings() -> Result<Settings, Failure> {
    let vars: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    let user_home = match vars.get(std::ffi::OsStr::new("HOME")) {
        Some(home) => home.clone(),
        None => std::env::home_dir().map(OsString::from).unwrap_or_default(),
    };
    let cwd = std::env::current_dir().ok();
    let mut settings =
        Settings::from_process(vars, cwd, user_home, std::env::temp_dir(), &home_of)?;
    settings.build = build();
    Ok(settings)
}

fn build() -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
    Some(format!(
        "{} {}:{} {} {}.{:09}",
        VERSION,
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

fn home_of(name: &std::ffi::OsStr) -> Option<OsString> {
    let name = name.to_str()?;
    let user = nix::unistd::User::from_name(name).ok()??;
    Some(user.dir.into_os_string())
}

fn run(argv: Vec<OsString>, run_lifetime: RunLifetime) -> u8 {
    let request = read_request(argv);
    let output = request.output;
    let colors = match colors_for(&request) {
        Ok(colors) => colors,
        Err(failure) => {
            return report(&failure, output, Color::Plain);
        }
    };
    match execute(&request, colors, run_lifetime) {
        Ok(None) => 0,
        Ok(Some(printed)) => match emit(Some(&printed.text), Stream::Stdout) {
            Ok(()) => match printed.delivered.map_or(Ok(()), Delivered::done) {
                Ok(()) => 0,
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

struct Answer {
    result: Option<Value>,
    lines: Option<Vec<Line>>,
}

struct Printed {
    text: String,
    delivered: Option<Delivered>,
}

impl From<String> for Printed {
    fn from(text: String) -> Printed {
        Printed {
            text,
            delivered: None,
        }
    }
}

fn execute(
    request: &Request,
    colors: Colors,
    run_lifetime: RunLifetime,
) -> Result<Option<Printed>, Failure> {
    let output_mode = request.output;
    let mut settings = settings()?;
    let args = &request.args;
    if args.len() == 1 && (args[0] == "--version" || args[0] == "-V") {
        return Ok(Some(Printed::from(help::version(request.output)?)));
    }
    if args.is_empty() || (args.len() == 1 && (args[0] == "-h" || args[0] == "--help")) {
        return Ok(Some(Printed::from(help::overview(
            output_mode,
            &settings,
            colors,
        )?)));
    }
    let ns = match parse::parse(args) {
        Parsed::Command(ns) => ns,
        Parsed::Help(Page::Top) => {
            return Ok(Some(Printed::from(help::overview(
                output_mode,
                &settings,
                colors,
            )?)));
        }
        Parsed::Help(Page::Command(spec)) => {
            let page = help::page(spec, layout::width(settings.var("COLUMNS")), colors.stdout);
            return match output::emit_raw(page.as_bytes()) {
                Ok(()) | Err(Unwritten::Gone) => Ok(None),
                Err(Unwritten::Failed(error)) => Err(beadroll_git::IoError::bare(&error).into()),
            };
        }
        Parsed::Usage(usage) => return Err(Failure::usage(usage.message, usage.usage)),
    };
    if ns.spec.name == "schema" || ns.spec.scope == Scope::Home {
        return run_home_or_schema(&ns, settings, output_mode, colors);
    }
    if ns.spec.name == "export"
        && output_mode == OutputMode::Json
        && ns.text("output").is_none_or(std::ffi::OsStr::is_empty)
    {
        return Err(Failure::new(
            Code::Usage,
            "export writes Beads JSONL, one document an issue, to standard output; with --json, \
             give -o FILE, and the answer is what was written there",
        ));
    }
    let free = ns.spec.scope == Scope::Free;
    let require_workspace = ns.spec.name == "prime" && ns.flag("sync");
    let tmp = tempdir::temporary_directory(settings.git.vars(), Some(settings.cwd.as_path()))?;
    settings.git = settings.git.with_tmp(tmp);
    let settings = Arc::new(settings);
    let ws = match find_workspace(&settings) {
        Ok(ws) => Some(ws),
        Err(error)
            if free
                && error.code() != Code::Io
                && (!require_workspace || error.code() == Code::NoWorkspace) =>
        {
            None
        }
        Err(error) => return Err(error.into()),
    };
    if request.name.as_ref().is_some_and(|name| name.is_empty()) {
        return Err(Failure::new(Code::Validation, "--actor needs a name"));
    }
    let actor = detect_actor(&settings, request.name.as_deref(), &|| {
        nearest_harness(std::os::unix::process::parent_id(), &run_ps)
    });
    if let Some(problem) = actor
        .problem()
        .filter(|_| !matches!(ns.spec.name, "help" | "schema"))
    {
        return Err(Failure::new(Code::Validation, problem));
    }
    let mut dispatched = match &ws {
        Some(ws) if !free => dispatch(&Context::new(ws, &actor, output_mode), &ns)?,
        _ => Dispatched {
            outcome: free::run(&ns, ws.as_ref(), &actor, &settings, colors.stdout)?,
            network: NetworkMode::Online,
            remote: None,
        },
    };
    let notes = dispatched.outcome.notes;
    let delivered = dispatched.outcome.delivered.take();
    let finished = finish(
        dispatched.outcome,
        ws.as_ref().filter(|_| !free),
        dispatched.network,
        &dispatched.remote,
        run_lifetime,
        |warning| warn(&warning, output_mode, colors.stderr),
    )?;
    let Some(mut answer) = finished else {
        return Ok(None);
    };
    said_after_the_answer(notes, output_mode, colors, &mut answer);
    let text = rendered(answer, output_mode, colors)?;
    Ok(text.map(|text| Printed { text, delivered }))
}

fn run_home_or_schema(
    ns: &Namespace,
    settings: Settings,
    output_mode: OutputMode,
    colors: Colors,
) -> Result<Option<Printed>, Failure> {
    if ns.spec.name == "schema" {
        let outcome = schema::run(ns.text("command_name"))?;
        let answer = Answer {
            result: outcome.result,
            lines: outcome.lines,
        };
        return Ok(rendered(answer, output_mode, colors)?.map(Printed::from));
    }
    let args = recap::args(ns, output_mode, &settings.clock)?;
    let recapped = commands::recap(&Arc::new(settings), &args)?;
    let answer = Answer {
        result: recapped.outcome.result,
        lines: recapped.outcome.lines,
    };
    let text = rendered(answer, output_mode, colors)?;
    Ok(text.map(|text| Printed {
        text,
        delivered: recapped.delivered,
    }))
}

fn said_after_the_answer(
    notes: commands::Notes,
    output: OutputMode,
    colors: Colors,
    answer: &mut Answer,
) {
    if notes == commands::Notes::OnStderr
        && output == OutputMode::Human
        && let Some(lines) = &mut answer.lines
        && lines.len() > 1
    {
        let said = lines.split_off(1);
        let _ = output::emit(
            Some(&paint::render_all(&said, colors.stderr)),
            output::Stream::Stderr,
        );
    }
}

fn rendered(answer: Answer, output: OutputMode, colors: Colors) -> Result<Option<String>, Failure> {
    Ok(match (answer.result, answer.lines) {
        (None, None) => None,
        (result, _) if output == OutputMode::Json => {
            Some(json::write(&result.unwrap_or(Value::Null), Format::SPACED)?)
        }
        (_, lines) => Some(paint::render_all(&lines.unwrap_or_default(), colors.stdout)),
    })
}

fn finish(
    outcome: Outcome,
    ws: Option<&beadroll_store::Workspace>,
    network_mode: NetworkMode,
    remote: &Option<OsString>,
    run_lifetime: RunLifetime,
    mut warning: impl FnMut(Failure),
) -> Result<Option<Answer>, Failure> {
    let Outcome {
        mut result,
        mut lines,
        raw,
        fields,
        settled,
        held,
        count_warning,
        notes: _,
        delivered: _,
    } = outcome;
    let ws = ws.filter(|_| !settled);
    let destination = ws
        .filter(|ws| ws.wrote())
        .and_then(|ws| beadroll_sync::destination(ws, network_mode, remote.as_deref()));
    ended_with(
        held,
        if matches!(destination, Some(Ok(_))) {
            AfterCommand::Publish
        } else {
            AfterCommand::Return
        },
        run_lifetime,
    );
    if let Some(count_warning) = count_warning {
        warning(count_warning);
    }
    if let Some(raw) = raw {
        match output::emit_raw(raw.as_bytes()) {
            Ok(()) => {}
            Err(Unwritten::Gone) => return Ok(None),
            Err(Unwritten::Failed(error)) => {
                return Err(beadroll_git::IoError::bare(&error).into());
            }
        }
    }
    if let Some(ws) = ws {
        if let Some(warning) = publish_soon_at(ws, destination)
            && let Some(lines) = &mut lines
        {
            lines.push(Line::toned(Tone::Warning, warning));
        }
        if let Some(count_warning) = commands::note_unpublished(ws, &mut result, &mut lines)? {
            warning(count_warning);
        }
    }
    if let Some(fields) = fields {
        result = result.map(|value| commands::project_value(value, &fields));
    }
    Ok(Some(Answer { result, lines }))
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

fn dispatch(ctx: &Context<'_>, ns: &Namespace) -> Result<Dispatched, Failure> {
    let network = network(ns);
    let remote = remote(ns);
    let outcome = match ns.spec.name {
        "init" => commands::init(ctx, init_args(ns))?,
        "import" => commands::import(ctx, ns.text("path").unwrap_or_default(), import_mode(ns))?,
        "export" => commands::export(ctx, ns.text("output"))?,
        "create" => commands::create(ctx, &create_args(ns))?,
        "update" => commands::update(ctx, &update_args(ns))?,
        "close" => commands::transition(ctx, Transition::Close, &transition_args(ns))?,
        "reopen" => commands::transition(ctx, Transition::Reopen, &transition_args(ns))?,
        "delete" => commands::transition(ctx, Transition::Delete, &transition_args(ns))?,
        "show" => commands::show(ctx, &show_args(ns))?,
        "context" => commands::context(ctx, &context_args(ns))?,
        "list" => commands::list(ctx, &list_args(ns))?,
        "ready" => commands::ready(ctx, &ready_args(ns))?,
        "blocked" => commands::blocked(ctx, &blocked_args(ns))?,
        "tree" => commands::tree(ctx, &tree_args(ns))?,
        "stats" => commands::stats(ctx, &stats_args(ns))?,
        "search" => commands::search(ctx, &search_args(ns))?,
        "dep" => commands::dep(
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
        "comments" => commands::comments(ctx, &comment_args(ns))?,
        "conflicts" => commands::conflicts(ctx)?,
        "resolve" => commands::resolve_conflict(ctx, &resolve_args(ns))?,
        "lint" => commands::lint(ctx)?,
        "sync" => commands::sync(ctx, remote.as_ref())?,
        "diff" => commands::diff(ctx, &diff_args(ns))?,
        "log" => commands::log(ctx, &log_args(ns))?,
        "info" => commands::info(ctx)?,
        "machines" => commands::machines(ctx, ns.text("name"))?,
        "claims" => commands::claims(ctx, real_seconds(&ctx.ws.settings.clock))?,
        "claim" if ns.flag("next") => commands::claim_next(ctx, &claim_args(ns))?,
        "claim" => commands::claim(ctx, &claim_args(ns))?,
        "takeover" => commands::takeover(ctx, &ownership_args(ns))?,
        "release" => commands::release(ctx, &ownership_args(ns))?,
        other => return Err(Failure::new(Code::Usage, format!("no command {other}"))),
    };
    Ok(Dispatched {
        outcome,
        network,
        remote,
    })
}

fn real_seconds(clock: &Clock) -> f64 {
    clock.real_ns() as f64 / 1e9
}

fn run_ps(pid: u32) -> Option<(i32, String)> {
    let output = std::process::Command::new("ps")
        .args(["-o", "ppid=,args=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let status = output.status.code().unwrap_or(-1);
    Some((status, String::from_utf8_lossy(&output.stdout).into_owned()))
}
