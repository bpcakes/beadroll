//! Commands that work anywhere, with or without a repository: help, prime and onboard.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::json::{Object, Value};
use beadroll_core::text::repr_bytes;
use beadroll_store::{Actor, Settings, Workspace, replica_id, tracked_config_warning};

use super::help;
use super::layout::{self, lay_out, lay_out_lines, paragraph, paragraph_lines};
use super::parse::Namespace;
use super::spec::find;
use super::standing::{Reader, Standing, standing};
use super::texts::{ONBOARD, OVERVIEW, PRIME, PRIME_TITLE};
use crate::cli::paint::Color;
use crate::commands::{Failure, Line, Outcome, Tone};

/// Runs `help`, `prime` or `onboard`; `ws` is the workspace when there is one. A help page is
/// coloured as `color_mode` says.
pub(crate) fn run(
    ns: &Namespace,
    ws: Option<&Workspace>,
    actor: &Actor,
    settings: &Settings,
    color_mode: Color,
) -> Result<Outcome, Failure> {
    match ns.spec.name {
        "help" => help_page(ns.text("command_name"), settings, color_mode),
        "prime" => prime(ws, actor, settings),
        _ => Ok(text_outcome("onboard", ONBOARD)),
    }
}

/// The text as `{name: text}`, and as its lines.
fn text_outcome(name: &str, text: &str) -> Outcome {
    let lines = text
        .trim_end_matches('\n')
        .split('\n')
        .map(Line::from)
        .collect();
    outcome_of(name, text, lines)
}

/// The outcome `{name: text}`, with `shown` as its lines. Help and prime pass `text` laid out for
/// no width, so that the reader wraps it, and `shown` laid out for this terminal.
fn outcome_of(name: &str, text: &str, shown: Vec<Line>) -> Outcome {
    let mut result = Object::new();
    result.insert(name.into(), Value::from(text));
    Outcome::new(result, shown)
}

/// The overview, or one command's help page.
fn help_page(
    name: Option<&OsStr>,
    settings: &Settings,
    color_mode: Color,
) -> Result<Outcome, Failure> {
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        let width = layout::width(settings.var("COLUMNS"));
        return Ok(outcome_of(
            "help",
            &lay_out(OVERVIEW, None),
            lay_out_lines(OVERVIEW, width),
        ));
    };
    let Some(spec) = name.to_str().and_then(find) else {
        return Err(Failure::new(
            Code::Usage,
            format!(
                "unknown command {}; try `bead help`",
                repr_bytes(name.as_bytes())
            ),
        ));
    };
    let width = layout::width(settings.var("COLUMNS"));
    // clap's page, painted already
    let shown = help::page(spec, width, color_mode);
    let shown = Line::toned(Tone::Verbatim, shown.trim_end_matches('\n'));
    Ok(outcome_of(
        "help",
        &help::page(spec, None, Color::Plain),
        vec![shown],
    ))
}

/// The workflow, with where this agent stands: who it is, and in a repository with a tracker how
/// many issues are ready, which it holds, when this machine last synced, what other threads of its
/// agent hold here and which open issues have their work in the default branch already
/// ([`standing`]). `--json` lists those last two in full, as `held_by_other_threads` and
/// `merged_not_closed`, wherever there is a tracker.
fn prime(ws: Option<&Workspace>, actor: &Actor, settings: &Settings) -> Result<Outcome, Failure> {
    let replica = replica_id(settings)?;
    let me = actor.label(replica.as_deref().unwrap_or("?"));
    let mut context = vec![format!("You are {} (machine, agent, thread).", me.shown())];
    let mut stands = None;
    let reader = Reader {
        actor,
        me: &me,
        replica: replica.as_deref(),
        now: super::real_seconds(&settings.clock),
    };
    match ws {
        Some(ws) => match standing(ws, &reader) {
            Ok(mut found) => {
                context.append(&mut found.lines);
                stands = Some(found);
            }
            // the system's errors are not an answer here; bead's are
            Err(failure) if failure.code == Code::Io => return Err(failure),
            Err(failure) => context.push(format!(
                "No tracker here yet ({}): run `bead sync` to fetch this repository's tracker, or \
                 `bead init` to start one if it has none.",
                failure.code.as_str()
            )),
        },
        None => context.push(
            "Not inside a git repository: the commands below work in any checkout of a tracked \
             repo."
                .to_owned(),
        ),
    }
    // a tracked configuration the other checkouts do not see splits the tracker: said first
    let warning = ws.and_then(|ws| tracked_config_warning(ws).ok().flatten());
    if let Some(warning) = warning {
        context.insert(0, format!("Warning: {warning}."));
    }
    let head: Vec<String> = std::iter::once(PRIME_TITLE)
        .chain(context.iter().map(String::as_str))
        .map(|line| paragraph(line, None))
        .collect();
    let text = format!("{}\n\n{}", head.join("\n"), lay_out(PRIME, None));
    let width = layout::width(settings.var("COLUMNS"));
    let mut shown = vec![Line::toned(Tone::Strong, PRIME_TITLE)];
    for line in &context {
        shown.extend(paragraph_lines(line, width));
    }
    shown.push(Line::new());
    shown.extend(lay_out_lines(PRIME, width));
    let mut outcome = outcome_of("prime", &text, shown);
    let Some(Value::Object(result)) = &mut outcome.result else {
        return Ok(outcome);
    };
    result.insert("actor".into(), Value::from(me.shown()));
    // without a tracker here nothing is held or merged: the lists are there, empty
    let (elsewhere, merged, state) = match stands {
        Some(Standing {
            elsewhere,
            merged,
            state,
            ..
        }) => (elsewhere, merged, Some(state)),
        None => (Vec::new(), Vec::new(), None),
    };
    result.insert("held_by_other_threads".into(), Value::from(elsewhere));
    result.insert("merged_not_closed".into(), Value::from(merged));
    Ok(match state {
        Some(state) => outcome.answered_from(state),
        None => outcome,
    })
}
