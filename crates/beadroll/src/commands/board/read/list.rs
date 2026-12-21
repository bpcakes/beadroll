use beadroll_core::board::{BoardThread, ThreadStatus};
use beadroll_core::json::{Fields, Value};
use beadroll_core::time::event_time;

use super::{RequestViewer, limit_notice, thread_latest_at_ms};
use crate::commands::board::details::MessageView;
use crate::commands::board::preview::kind_tone;
use crate::commands::board::{ListScope, ReadSnapshot, display_thread_id};
use crate::commands::{Line, Reply, Tone, counted};

const DEFAULT_READ_LIST_LIMIT: usize = 20;

pub(super) struct ThreadListQuery<'a> {
    pub(super) channel: Option<&'a str>,
    pub(super) resolver: Option<&'a super::LinkResolver<'a>>,
    pub(super) viewer: Option<&'a RequestViewer>,
    pub(super) kinds: &'a [String],
    pub(super) scope: ListScope,
    pub(super) limit: Option<usize>,
}

pub(super) fn render_thread_list(
    alias: &str,
    snap: &ReadSnapshot,
    query: ThreadListQuery<'_>,
) -> Reply {
    let projection = &snap.projection;
    let mut matched: Vec<(&BoardThread, u64)> = Vec::new();
    for (&uid, thread) in projection.threads() {
        if let Some(ch) = query.channel
            && thread.channel != ch
        {
            continue;
        }
        let root_retracted = projection.root_retracted(uid);
        if query.scope == ListScope::Active
            && (root_retracted || thread.status() != ThreadStatus::Open)
        {
            continue;
        }
        if !query.kinds.is_empty() {
            let thread_kind = thread.kind().to_ascii_lowercase();
            if !query.kinds.contains(&thread_kind) {
                continue;
            }
        }
        matched.push((thread, thread_latest_at_ms(projection, thread)));
    }
    matched.sort_unstable_by(|(a, a_ts), (b, b_ts)| b_ts.cmp(a_ts).then_with(|| b.uid.cmp(&a.uid)));

    let total = matched.len();
    let effective_limit = query.limit.unwrap_or(DEFAULT_READ_LIST_LIMIT);
    let shown: &[(&BoardThread, u64)] = if effective_limit > 0 && effective_limit < total {
        &matched[..effective_limit]
    } else {
        &matched
    };
    let has_more = shown.len() < total;

    let mut thread_values = Vec::with_capacity(shown.len());
    let mut lines = Vec::new();
    for &(thread, latest_at_ms) in shown {
        thread_values.push(push_thread_summary(
            snap,
            thread,
            latest_at_ms,
            &query,
            &mut lines,
        ));
    }

    if lines.is_empty() {
        let msg = match query.channel {
            Some(ch) => format!("No matching threads in channel {ch}."),
            None => "No matching threads on this board.".to_owned(),
        };
        lines.push(Line::from(msg));
    } else if has_more {
        lines.push(limit_notice(
            total - shown.len(),
            "more thread",
            "more threads",
        ));
    }

    let result = Fields::new()
        .with("board", alias)
        .with("mode", "list")
        .with("threads", thread_values)
        .with("total", total as i64)
        .with("has_more", has_more)
        .with("stale", snap.freshness.is_stale())
        .with_some("channel", query.channel);
    Reply::new(result.into_value(), lines)
}

fn push_thread_summary(
    snap: &ReadSnapshot,
    thread: &BoardThread,
    latest_at_ms: u64,
    query: &ThreadListQuery<'_>,
    lines: &mut Vec<Line>,
) -> Value {
    let viewer = query.viewer;
    let projection = &snap.projection;
    let prefix = snap.binding.prefix.as_str();
    let short_id = display_thread_id(projection, prefix, thread.uid);
    let root_retracted = projection.root_retracted(thread.uid);
    let root = projection.message(thread.uid);
    let replies = thread.message_order.len().saturating_sub(1);
    let latest_at = event_time(latest_at_ms);
    let awaiting = if root_retracted {
        Vec::new()
    } else {
        thread.awaiting.actionable_handles()
    };

    let mut row = Fields::new()
        .with("id", short_id.as_str())
        .with("uid", thread.uid.to_string())
        .with("channel", thread.channel.as_str())
        .with("status", thread.status().as_str())
        .with("kind", thread.kind())
        .with("root_retracted", root_retracted)
        .with("replies", replies as i64)
        .with("awaiting", awaiting.clone())
        .with("latest_at_ms", latest_at_ms as i64)
        .with("latest_at", latest_at.as_str());
    if let Some(root_msg) = root {
        let body = root_msg.visible_body();
        row = row
            .with("author", root_msg.actor.name.as_str())
            .with("body", body);
    }

    let mut line = Line::toned(Tone::Id, &short_id)
        .with(kind_tone(thread.kind()), format!("  [{}]", thread.kind()))
        .with(Tone::Strong, format!("  {}", thread.channel))
        .with(
            Tone::Dim,
            format!("  ({})  {latest_at}", thread.status().as_str()),
        );
    if let Some(root_msg) = root {
        line = line.with(Tone::Who, format!("  {}", root_msg.actor.name));
    }
    let replies = counted(replies, "reply", "replies");
    line = line.with(Tone::Dim, format!("  {replies}"));
    if !awaiting.is_empty() {
        line = line.with(Tone::Who, format!("  awaiting: {}", awaiting.join(", ")));
    }
    row = row.with_some(
        "awaiting_you",
        super::mark_viewer(&mut line, &awaiting, viewer),
    );
    row = row.with_some(
        "requests",
        viewer.map(|viewer| viewer.read_requests(snap, thread, None)),
    );
    lines.push(line);

    if root_retracted {
        lines.push(Line::from("    [retracted]"));
    } else if let Some(root_msg) = root {
        let view = MessageView::full(&root_msg.body).checking(query.resolver);
        lines.push(view.preview("    "));
        if query.resolver.is_some() {
            view.push_links("    ", lines);
        }
        row = view.with_fields(row);
    }
    row.into_value()
}
