use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Value};
use beadroll_core::text::repr_bytes;
use beadroll_store::{Actor, Settings, Workspace, replica_id, tracked_config_warning};

use super::help;
use super::layout::{self, lay_out, lay_out_lines, paragraph, paragraph_lines};
use super::parse::Namespace;
use super::spec::find;
use super::standing::{ElsewhereClaim, MergedIssue, Reader, Standing, standing};
use super::texts::{ONBOARD, OVERVIEW, PRIME_TITLE, prime_lines, prime_text};
use crate::cli::paint::Color;
use crate::commands::{Failure, Line, Outcome, Tone};

struct TextResult {
    key: &'static str,
    text: String,
}

impl From<TextResult> for Value {
    fn from(result: TextResult) -> Value {
        Fields::new().with(result.key, result.text).into_value()
    }
}

struct PrimeResult {
    prime: String,
    actor: String,
    held_by_other_threads: Vec<ElsewhereClaim>,
    merged_not_closed: Vec<MergedIssue>,
}

impl From<PrimeResult> for Value {
    fn from(result: PrimeResult) -> Value {
        Fields::new()
            .with("prime", result.prime)
            .with("actor", result.actor)
            .with("held_by_other_threads", result.held_by_other_threads)
            .with("merged_not_closed", result.merged_not_closed)
            .into_value()
    }
}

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

fn text_outcome(name: &'static str, text: &str) -> Outcome {
    let lines = text
        .trim_end_matches('\n')
        .split('\n')
        .map(Line::from)
        .collect();
    outcome_of(name, text.to_owned(), lines)
}

fn outcome_of(key: &'static str, text: String, shown: Vec<Line>) -> Outcome {
    Outcome::new(TextResult { key, text }, shown)
}

fn help_page(
    name: Option<&OsStr>,
    settings: &Settings,
    color_mode: Color,
) -> Result<Outcome, Failure> {
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        let width = layout::width(settings.var("COLUMNS"));
        return Ok(outcome_of(
            "help",
            lay_out(OVERVIEW, None),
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
    let shown = help::page(spec, width, color_mode);
    let shown = Line::toned(Tone::Verbatim, shown.trim_end_matches('\n'));
    Ok(outcome_of(
        "help",
        help::page(spec, None, Color::Plain),
        vec![shown],
    ))
}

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
    let warning = ws.and_then(|ws| tracked_config_warning(ws).ok().flatten());
    if let Some(warning) = warning {
        context.insert(0, format!("Warning: {warning}."));
    }
    let head: Vec<String> = std::iter::once(PRIME_TITLE)
        .chain(context.iter().map(String::as_str))
        .map(|line| paragraph(line, None))
        .collect();
    let text = format!("{}\n\n{}", head.join("\n"), prime_text());
    let width = layout::width(settings.var("COLUMNS"));
    let mut shown = vec![Line::toned(Tone::Strong, PRIME_TITLE)];
    for line in &context {
        shown.extend(paragraph_lines(line, width));
    }
    shown.push(Line::new());
    shown.extend(prime_lines(width));
    let (result, state) = match stands {
        Some(Standing {
            elsewhere,
            merged,
            state,
            ..
        }) => (
            PrimeResult {
                prime: text,
                actor: me.shown(),
                held_by_other_threads: elsewhere,
                merged_not_closed: merged,
            },
            Some(state),
        ),
        None => (
            PrimeResult {
                prime: text,
                actor: me.shown(),
                held_by_other_threads: Vec::new(),
                merged_not_closed: Vec::new(),
            },
            None,
        ),
    };
    let outcome = Outcome::new(result, shown);
    Ok(match state {
        Some(state) => outcome.answered_from(state),
        None => outcome,
    })
}
