use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BTreeMap;

use beadroll_core::board::{BoardLink, BoardMessage, BoardThread, MessageDetails, ThreadStatus};
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;

use super::links::link_value;
use super::preview::{kind_tone, match_excerpt};
use super::{
    BoardCommandOutput, BoardContext, BoardSelect, ListScope, PullFallbackNotice, PullMode,
    ReadSnapshot, display_message_id, display_thread_id, pull_for_read, record_skipped_board,
    select_boards, u64_value,
};
use crate::commands::queries::match_range_in_source;
use crate::commands::{Failure, Line, Tone, counted};

pub(crate) struct SearchArgs {
    pub(crate) text: Option<String>,
    pub(crate) target: Option<BoardLink>,
    pub(crate) select: BoardSelect,
    pub(crate) channel: Option<String>,
    pub(crate) kinds: Vec<String>,
    pub(crate) scope: ListScope,
    pub(crate) limit: usize,
    pub(crate) pull: PullMode,
}

struct Match<'a> {
    text: Cow<'a, str>,
    start: usize,
    end: usize,
}

fn find<'a>(text: Cow<'a, str>, needle: &str) -> Option<Match<'a>> {
    let (start, end, _) = match_range_in_source(&text, needle)?;
    Some(Match { text, start, end })
}

fn find_message<'a>(
    text: &'a str,
    details: &'a MessageDetails,
    target: Option<&BoardLink>,
    needle: Option<&str>,
) -> Option<Match<'a>> {
    if let Some(target) = target
        && !details.links.iter().any(|link| link.same_target(target))
    {
        return None;
    }
    let Some(needle) = needle else {
        return Some(Match {
            text: Cow::Borrowed(text),
            start: 0,
            end: 0,
        });
    };
    if let Some(found) = find(Cow::Borrowed(text), needle) {
        return Some(found);
    }
    for option in &details.options {
        let line = format!("[{}] {}", option.key, option.label);
        if let Some(found) = find(Cow::Owned(line), needle) {
            return Some(found);
        }
    }
    details
        .links
        .iter()
        .find_map(|link| find(Cow::Owned(link.to_string()), needle))
}

type Rank<'a> = (Reverse<u64>, Reverse<EventId>, &'a str);

#[derive(Default)]
struct Matches<'a> {
    total: usize,
    rows: BTreeMap<Rank<'a>, (Value, [Line; 2])>,
}

impl<'a> Matches<'a> {
    fn scan(
        &mut self,
        ctx: &BoardContext,
        args: &SearchArgs,
        alias: &'a str,
        snap: &ReadSnapshot,
        needle: Option<&str>,
    ) -> Result<(), Failure> {
        let projection = &snap.projection;
        for msg in projection.messages().values().rev() {
            ctx.detached.git.check_cancel()?;
            let Some(body) = msg.visible_body() else {
                continue;
            };
            let Some(thread) = projection.thread(msg.thread_uid) else {
                continue;
            };
            if projection.root_retracted(thread.uid)
                || (args.scope == ListScope::Active && thread.status() != ThreadStatus::Open)
                || args
                    .channel
                    .as_ref()
                    .is_some_and(|ch| ch != &thread.channel)
                || (!args.kinds.is_empty()
                    && !args.kinds.contains(&thread.kind().to_ascii_lowercase()))
            {
                continue;
            }
            let (text, details) =
                MessageDetails::parse(body).unwrap_or_else(|| (body, MessageDetails::default()));
            let Some(found) = find_message(text, &details, args.target.as_ref(), needle) else {
                continue;
            };
            self.total += 1;
            let rank = (Reverse(msg.at_ms), Reverse(msg.uid), alias);
            if args.limit > 0 && self.rows.len() == args.limit {
                if self
                    .rows
                    .last_key_value()
                    .is_some_and(|(&last, _)| rank >= last)
                {
                    continue;
                }
                self.rows.pop_last();
            }
            let excerpt = match_excerpt(&found.text, found.start, found.end);
            self.rows
                .insert(rank, render_match(alias, snap, thread, msg, excerpt));
        }
        Ok(())
    }
}

fn render_match(
    alias: &str,
    snap: &ReadSnapshot,
    thread: &BoardThread,
    msg: &BoardMessage,
    excerpt: String,
) -> (Value, [Line; 2]) {
    let prefix = &snap.binding.prefix;
    let thread_id = display_thread_id(&snap.projection, prefix, thread.uid);
    let id = display_message_id(&snap.projection, prefix, msg.uid);
    let at = event_time(msg.at_ms);
    let status = thread.status().as_str();
    let mut header = Line::from(format!("[{alias}] ")).with(Tone::Id, &thread_id);
    if !msg.is_root() {
        header.push(Tone::Id, format!("  {id}"));
    }
    header = header
        .with(Tone::Strong, format!("  {}", thread.channel))
        .with(
            kind_tone(thread.kind()),
            format!("  [{} · {status}]", thread.kind()),
        )
        .with(Tone::Who, format!("  {}", msg.actor.name))
        .with(Tone::Dim, format!("  {at}"));
    let line = Line::from("  ").with(Tone::Verbatim, &excerpt);
    let fields = Fields::new()
        .with("board", alias)
        .with("workspace", snap.binding.workspace.as_str())
        .with("ref_name", snap.binding.ref_name.as_str())
        .with("id", id)
        .with("uid", msg.uid)
        .with("thread_id", thread_id)
        .with("thread_uid", thread.uid)
        .with("is_root", msg.is_root())
        .with("channel", thread.channel.as_str())
        .with("kind", thread.kind())
        .with("status", status)
        .with("author", msg.actor.name.as_str())
        .with("at_ms", u64_value(msg.at_ms))
        .with("at", at)
        .with("excerpt", excerpt)
        .with("stale", snap.freshness.is_stale());
    (fields.into_value(), [header, line])
}

pub(crate) fn search(ctx: &BoardContext, args: SearchArgs) -> Result<BoardCommandOutput, Failure> {
    let selected = select_boards(ctx, &args.select)?;
    let mut skipped = selected.skipped;
    let mut warnings = selected.warnings;
    let mut names = Vec::new();
    let mut first_err = None;
    let mut stale = false;
    let needle = args.text.as_deref().map(str::to_lowercase);
    let mut matches = Matches::default();
    for board in &selected.boards {
        match pull_for_read(board, args.pull, PullFallbackNotice::Detailed) {
            Ok(snap) => {
                matches.scan(ctx, &args, &board.alias, &snap, needle.as_deref())?;
                stale |= snap.freshness.is_stale();
                warnings.extend(snap.warnings);
                names.push(board.alias.clone());
            }
            Err(error) => record_skipped_board(
                &board.alias,
                error,
                selected.scope,
                &mut skipped,
                &mut warnings,
                &mut first_err,
            )?,
        }
    }
    if names.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }

    let count = matches.rows.len();
    let mut lines = Vec::new();
    if let Some(target) = &args.target {
        lines.push(Line::from(format!("Linked {target}")));
    }
    let mut rows = Vec::with_capacity(count);
    for (row, message) in matches.rows.into_values() {
        lines.extend(message);
        rows.push(row);
    }
    if count == 0 {
        lines.push(Line::from("No matching board messages."));
    } else if count < matches.total {
        let hidden = counted(matches.total - count, "more message", "more messages");
        lines.push(Line::from(format!(
            "{hidden} not shown (--limit 0 shows all)"
        )));
    }
    let fields = Fields::new()
        .with_some(
            "reference",
            args.target.as_ref().map(|target| link_value(target, None)),
        )
        .with("matches", rows)
        .with("count", count as i64)
        .with("total", matches.total as i64)
        .with("has_more", count < matches.total)
        .with("stale", stale);
    let reply = selected.scope.reply(fields, lines, names, None, &skipped);
    Ok(BoardCommandOutput::with_warnings(reply, warnings))
}
