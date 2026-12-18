mod boards;

use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::query::EpicProgress;
use beadroll_core::state::Rename;
use beadroll_core::text::repr_bytes;
use beadroll_core::view::Brief;
use beadroll_store::{Actor, Settings, Workspace, replica_id, tracked_config_warning};

use super::help;
use super::layout::{self, lay_out, lay_out_lines, paragraph, paragraph_lines};
use super::parse::Namespace;
use super::spec::{COMMANDS, FreeCommand, TokenLookup, resolve_command_tokens_in};
use super::standing::{
    Anomalies, BranchMatch, ElsewhereClaim, MergedIssue, PeerClaim, Reader, ReadyPreview, Standing,
    standing,
};
use super::texts::{ONBOARD, OVERVIEW, PRIME_TITLE, prime_lines, prime_text};
use crate::cli::paint::Color;
use crate::commands::{ExcludePolicy, Failure, Line, ReadSync, Reply, Tone, sync_for_read};
use boards::{BoardSummaryEntry, summarize_joined_boards};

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
    prefix: Option<String>,
    current_branch: Option<String>,
    branch_matches: Vec<BranchMatch>,
    held_by_me: Vec<Brief>,
    provisional_by_me: Vec<Brief>,
    held_by_other_threads: Vec<ElsewhereClaim>,
    active_peers: Vec<PeerClaim>,
    merged_not_closed: Vec<MergedIssue>,
    ready_count: usize,
    ready_excluded_count: Option<usize>,
    ready_exclude_labels: Option<Vec<String>>,
    unpublished: Option<Int>,
    unpublished_error: Option<String>,
    last_sync: Value,
    cursor: Option<String>,
    anomalies: Anomalies,
    epics: Vec<EpicProgress>,
    top_ready: Vec<ReadyPreview>,
    sync_note: Option<String>,
    renamed: Vec<Rename>,
    forked_journals: Vec<String>,
    boards: Vec<BoardSummaryEntry>,
}

impl From<PrimeResult> for Value {
    fn from(result: PrimeResult) -> Value {
        Fields::new()
            .with("prime", result.prime)
            .with("actor", result.actor)
            .with_some("prefix", result.prefix)
            .with_some("current_branch", result.current_branch)
            .with("branch_matches", result.branch_matches)
            .with("held_by_me", result.held_by_me)
            .with("provisional_by_me", result.provisional_by_me)
            .with("held_by_other_threads", result.held_by_other_threads)
            .with("active_peers", result.active_peers)
            .with("merged_not_closed", result.merged_not_closed)
            .with("ready_count", result.ready_count as i64)
            .with_some(
                "ready_excluded_count",
                result.ready_excluded_count.map(|n| n as i64),
            )
            .with_some("ready_exclude_labels", result.ready_exclude_labels)
            .with(
                "unpublished",
                result.unpublished.map_or(Value::Null, Value::Int),
            )
            .with_some("unpublished_error", result.unpublished_error)
            .with("last_sync", result.last_sync)
            .with_some("cursor", result.cursor)
            .with("anomalies", result.anomalies)
            .with("epics", result.epics)
            .with("top_ready", result.top_ready)
            .with_some("sync_note", result.sync_note)
            .with_non_empty("renamed", result.renamed)
            .with_non_empty("forked_journals", result.forked_journals)
            .with_non_empty("boards", result.boards)
            .into_value()
    }
}

pub(crate) fn run(
    command: FreeCommand,
    ns: &Namespace,
    ws: Option<&Workspace>,
    actor: &Actor,
    actor_flag: Option<&OsStr>,
    settings: &Settings,
    color_mode: Color,
) -> Result<Reply, Failure> {
    match command {
        FreeCommand::Help => help_page(ns.texts("command_name"), settings, color_mode),
        FreeCommand::Prime => prime(ns, ws, actor, actor_flag, settings),
        FreeCommand::Onboard => Ok(text_outcome("onboard", ONBOARD)),
    }
}

fn text_outcome(name: &'static str, text: &str) -> Reply {
    let lines = text
        .trim_end_matches('\n')
        .split('\n')
        .map(Line::from)
        .collect();
    outcome_of(name, text.to_owned(), lines)
}

fn outcome_of(key: &'static str, text: String, shown: Vec<Line>) -> Reply {
    Reply::new(TextResult { key, text }, shown)
}

fn help_page(
    tokens: &[OsString],
    settings: &Settings,
    color_mode: Color,
) -> Result<Reply, Failure> {
    let path = match resolve_command_tokens_in(&COMMANDS, tokens) {
        TokenLookup::Empty => {
            let width = layout::width(settings.var("COLUMNS"));
            return Ok(outcome_of(
                "help",
                lay_out(OVERVIEW, None),
                lay_out_lines(OVERVIEW, width),
            ));
        }
        TokenLookup::Found(path) => path,
        TokenLookup::Unknown(raw) => {
            return Err(Failure::new(
                Code::Usage,
                format!("unknown command {}; try `bead help`", repr_bytes(&raw)),
            ));
        }
    };
    let width = layout::width(settings.var("COLUMNS"));
    let shown = help::page_path(&path, width, color_mode);
    let shown = Line::toned(Tone::Verbatim, shown.trim_end_matches('\n'));
    Ok(outcome_of(
        "help",
        help::page_path(&path, None, Color::Plain),
        vec![shown],
    ))
}

fn prime(
    ns: &Namespace,
    ws: Option<&Workspace>,
    actor: &Actor,
    actor_flag: Option<&OsStr>,
    settings: &Settings,
) -> Result<Reply, Failure> {
    let mut sync = ws
        .filter(|_| ns.flag("sync"))
        .map(|ws| sync_for_read(ws, ns.text("remote")))
        .transpose()?;
    if let Some(synced) = &mut sync {
        synced.note.push('.');
    }
    let active_ws = sync.as_ref().and_then(|s| s.adopted.as_ref()).or(ws);
    let replica = replica_id(settings)?;
    let me = actor.label(replica);
    let mut context = vec![format!("You are {} (machine, agent, thread).", me.shown())];
    if let Some(synced) = &sync {
        context.push(synced.note.clone());
        for detail in synced.details() {
            context.push(detail.trim_start().to_owned());
        }
    }
    let mut stands = None;
    let reader = Reader {
        actor,
        me: &me,
        replica,
        now: super::real_seconds(&settings.clock),
    };
    let exclude_policy = if ns.flag("include_excluded") {
        ExcludePolicy::IncludeAll
    } else {
        ExcludePolicy::ApplyConfig
    };
    match active_ws {
        Some(ws) => match standing(ws, &reader, exclude_policy) {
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
    let warning = active_ws.and_then(|ws| tracked_config_warning(ws).ok().flatten());
    if let Some(warning) = warning {
        context.insert(0, format!("Warning: {warning}."));
    }
    let joined_boards = summarize_joined_boards(settings, actor_flag);
    let board_entries = match joined_boards {
        Some(summary) => {
            context.push(summary.line);
            context.push(summary.sandbox_note);
            summary.entries
        }
        None => Vec::new(),
    };
    let compact = ns.flag("compact");
    let head: Vec<String> = std::iter::once(PRIME_TITLE)
        .chain(context.iter().map(String::as_str))
        .map(|line| paragraph(line, None))
        .collect();
    let text = if compact {
        head.join("\n")
    } else {
        format!("{}\n\n{}", head.join("\n"), prime_text())
    };
    let width = layout::width(settings.var("COLUMNS"));
    let mut shown = vec![Line::toned(Tone::Strong, PRIME_TITLE)];
    for line in &context {
        shown.extend(paragraph_lines(line, width));
    }
    if !compact {
        shown.push(Line::new());
        shown.extend(prime_lines(width));
    }
    let (result, state) = prime_result(text, me.shown(), stands, sync, board_entries);
    let outcome = Reply::new(result, shown);
    Ok(match state {
        Some(state) => outcome.answered_from(state),
        None => outcome,
    })
}

fn prime_result(
    prime: String,
    actor: String,
    stands: Option<Standing>,
    sync: Option<ReadSync>,
    boards: Vec<BoardSummaryEntry>,
) -> (PrimeResult, Option<beadroll_core::state::State>) {
    let (sync_note, renamed, forked_journals) = match sync {
        Some(s) => (Some(s.note), s.side.renamed, s.side.forked_journals),
        None => (None, Vec::new(), Vec::new()),
    };
    match stands {
        Some(found) => (
            PrimeResult {
                prime,
                actor,
                prefix: found.prefix,
                current_branch: found.current_branch,
                branch_matches: found.branch_matches,
                held_by_me: found.held_by_me,
                provisional_by_me: found.provisional_by_me,
                held_by_other_threads: found.elsewhere,
                active_peers: found.active_peers,
                merged_not_closed: found.merged,
                ready_count: found.ready_count,
                ready_excluded_count: found.ready_excluded_count,
                ready_exclude_labels: found.ready_exclude_labels,
                unpublished: found.unpublished,
                unpublished_error: found.unpublished_error,
                last_sync: found.last_sync,
                cursor: Some(found.cursor),
                anomalies: found.anomalies,
                epics: found.epics,
                top_ready: found.top_ready,
                sync_note,
                renamed,
                forked_journals,
                boards,
            },
            Some(found.state),
        ),
        None => (
            PrimeResult {
                prime,
                actor,
                prefix: None,
                current_branch: None,
                branch_matches: Vec::new(),
                held_by_me: Vec::new(),
                provisional_by_me: Vec::new(),
                held_by_other_threads: Vec::new(),
                active_peers: Vec::new(),
                merged_not_closed: Vec::new(),
                ready_count: 0,
                ready_excluded_count: None,
                ready_exclude_labels: None,
                unpublished: None,
                unpublished_error: None,
                last_sync: Value::Null,
                cursor: None,
                anomalies: Anomalies::default(),
                epics: Vec::new(),
                top_ready: Vec::new(),
                sync_note,
                renamed,
                forked_journals,
                boards,
            },
            None,
        ),
    }
}
