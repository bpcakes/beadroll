mod activity;
mod args;
pub(crate) mod board;
mod bundle;
mod claims;
mod comments;
mod conflicts;
mod context;
mod create;
mod delivered;
mod dep;
mod diff;
mod export;
mod failure;
mod fields;
#[cfg(test)]
mod held;
mod history;
mod import;
mod info;
mod init;
mod line;
mod list;
mod next;
mod outcome;
mod ownership;
mod publish;
mod queries;
mod recap;
mod select;
mod set_state;
mod show;
mod snapshot;
mod stamp;
mod stats;
mod statuses;
mod sync;
mod targets;
mod transition;
mod tree;
mod update;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::state::{ClaimEnding, Issue, State, Target, branch_value};
use beadroll_core::text::repr_str;
use beadroll_store::{Label, normalize_path};
use beadroll_sync::Emitter;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchScope {
    Open,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImportMode {
    Apply,
    DryRun,
}

pub(crate) use args::{
    ContentArgs, Payload, TextValidity, arg_text, arg_texts, encodable, field_args, resolve_arg,
    rpartition, split_args, split_comma_operands,
};
pub(crate) use bundle::{ContextArgs, GitContextMode, context};
pub(crate) use claims::{
    ActivityView, ClaimActivity, ReclaimArgs, ReclaimMode, claims, idle_span, reclaim,
};
pub(crate) use comments::{CommentArgs, comments};
pub(crate) use conflicts::{ResolveArgs, conflicts, resolve as resolve_conflict};
pub(crate) use context::{Context, OutputMode};
pub(crate) use create::{CreateArgs, create};
pub(crate) use delivered::Delivered;
pub(crate) use dep::dep;
pub(crate) use diff::{DiffArgs, SyncBefore, diff};
pub(crate) use export::export;
pub(crate) use failure::{
    ExitKind, Failure, Retryability, UnresolvedKind, issue_not_found, issue_not_found_in,
};
pub(crate) use fields::{
    BRIEF_FIELDS, CONTEXT_FIELDS, DETAIL_FIELDS, ProjectTarget, ProjectionSpec, ProjectionVariant,
    READY_FIELDS, SEARCH_FIELDS, TREE_FIELDS, parse_fields, parse_sort, project_value,
};
pub(crate) use history::{LogArgs, LogDetail, log, machines};
pub(crate) use import::import;
pub(crate) use info::info;
pub(crate) use init::{InitArgs, init};
pub(crate) use line::{Line, Tone, counted, say_not_shown};
pub(crate) use list::{
    ClaimScope, ConflictedMode, CountBy, ExcludePolicy, FilterArgs, ListArgs, ReadyArgs,
    UncontestedMode, count, leverage_tag, list, partition_excluded, ready,
};
pub(crate) use next::{ClaimNextArgs, ContextBundle, claim_next};
pub(crate) use outcome::{
    Held, Notes, Outcome, Publication, Reply, StreamSink, StreamWrite, Streamed,
};
pub(crate) use ownership::{OwnershipArgs, claim, release, takeover};
pub(crate) use queries::{
    BlockedArgs, BlockedView, KeyMatch, SearchArgs, SnippetMode, blocked, landed, lint, search,
    stale,
};
pub(crate) use recap::{Layout, RecapArgs, recap};
pub(crate) use select::{Filters, first, row};
pub(crate) use set_state::{SetStateArgs, set_state};
pub(crate) use show::{CommentsView, ShowArgs, show};
pub(crate) use snapshot::snapshot;
pub(crate) use stats::{StatsArgs, stats};
pub(crate) use statuses::StatusOf;
pub(crate) use sync::{Expected, ReadSync, sync, sync_for_read};
pub(crate) use targets::{
    AnswerPolicy, AnswerTargets, IssueRef, Lookup, parse_uid_arg, parse_uid_os,
    recognized_claim_next,
};
pub(crate) use transition::{CloseLink, LinkKind, Transition, TransitionArgs, transition};
pub(crate) use tree::{TreeArgs, TreeScope, tree};
pub(crate) use update::{UpdateArgs, update};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn text(value: &OsStr) -> Result<String, Failure> {
    value
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| Failure::new(Code::Validation, "text is not valid UTF-8"))
}

pub(crate) fn tracker_name(meta: &beadroll_core::metadata::Metadata, st: &State) -> Option<Value> {
    (meta.value("name").filter(|name| name.truthy()))
        .or_else(|| st.name().filter(|name| name.truthy()))
        .cloned()
}

pub(crate) fn holds_nothing(text: impl AsRef<OsStr>) -> bool {
    beadroll_core::text::strip(&text.as_ref().to_string_lossy()).is_empty()
}

pub(crate) fn need_tracker(st: &State) -> Result<(), Failure> {
    if st.prefix().is_none() {
        return Err(Failure::new(
            Code::NotInitialized,
            "no tracker for this repository here yet: run `bead sync` to fetch it from its remote, or \
             `bead init` to start one if it has none",
        ));
    }
    Ok(())
}

pub(crate) fn resolve<'s>(st: &'s State, key: &str) -> Result<&'s Issue, Failure> {
    st.resolve(key).ok_or_else(|| issue_not_found_in(st, key))
}

fn resolve_uid(st: &State, uid: EventId) -> Result<&Issue, Failure> {
    st.issue(uid)
        .ok_or_else(|| issue_not_found(uid.to_string().as_bytes()))
}

pub(crate) fn parse_priority(value: &str) -> Result<i64, Failure> {
    let digits = value.strip_prefix(['P', 'p']).unwrap_or(value);
    match digits.as_bytes() {
        [d @ b'0'..=b'4'] => Ok(i64::from(d - b'0')),
        _ => Err(priority_out_of_range(&repr_str(value))),
    }
}

pub(crate) fn priority_out_of_range(shown: &str) -> Failure {
    Failure::new(
        Code::Validation,
        format!("priority must be 0-4, got {shown}"),
    )
}

pub(crate) fn read_utf8(path: &OsStr, what: &OsStr) -> Result<String, Failure> {
    if path == "-" && crate::sys::stdin_closed() {
        return Err(Failure::new(
            Code::Io,
            "standard input is closed, so - cannot be read",
        ));
    }
    let raw = if path == "-" {
        let mut raw = Vec::new();
        std::io::stdin()
            .read_to_end(&mut raw)
            .map_err(|e| Failure::from(beadroll_git::IoError::bare(&e)))?;
        raw
    } else {
        let path = normalize_path(path);
        std::fs::read(&path).map_err(|e| Failure::from(beadroll_git::IoError::at(&e, &path)))?
    };
    String::from_utf8(raw).map_err(|_| {
        Failure::bytes(
            Code::Validation,
            [what.as_bytes(), b" is not valid UTF-8"].concat(),
        )
    })
}

pub(crate) fn machine_name<'a>(aliases: &'a BTreeMap<String, String>, id: &'a str) -> &'a str {
    aliases
        .get(id)
        .filter(|alias| !alias.is_empty())
        .map_or(id, String::as_str)
}

pub(crate) fn foreign_claim_details(issue: &Issue, held: &beadroll_core::state::Claim) -> Fields {
    let branch = held.where_.as_deref().and_then(branch_value).cloned();
    Fields::new()
        .with("issue", issue.key())
        .with("uid", issue.uid().to_string())
        .with("owner", &*held.owner)
        .with("generation", held.generation.clone())
        .with("since", held.since())
        .with_some("branch", branch)
}

pub(crate) fn refuse_deleted(issue: &Issue) -> Result<(), Failure> {
    if issue.status() != status::TOMBSTONE {
        return Ok(());
    }
    let key = issue.key();
    Err(Failure::new(
        Code::Validation,
        format!("{key} is deleted: bring it back with `bead reopen {key}` first"),
    ))
}

pub(crate) fn refuse_foreign_claim(issue: &Issue, me: &Label) -> Result<(), Failure> {
    match issue.claim() {
        Some(held) if !me.is(&held.owner) => {
            let details = foreign_claim_details(issue, held).into_value();
            Err(Failure::new(
                Code::ClaimedByOther,
                format!(
                    "{} is claimed by {}: use `bead takeover` first, or --force",
                    issue.key(),
                    held.owner
                ),
            )
            .with_details(details)
            .with_retryable(Retryability::NotRetryable)
            .with_hint(
                "inspect with `bead claims`, then take over the issue named in `details` (`bead \
                 takeover` with `-r`) or pass `--force`",
            ))
        }
        _ => Ok(()),
    }
}

pub(crate) fn ended_by(issue: &Issue, me: &Label) -> bool {
    (issue.last_ended()).is_some_and(|last| {
        me.is(&last.by) && matches!(last.how, ClaimEnding::Close | ClaimEnding::Delete)
    })
}

fn issue_identity(issue: &Issue) -> Fields {
    Fields::new()
        .with("id", issue.key())
        .with("uid", issue.uid().to_string())
        .with("title", issue.title())
}

fn issue_summary(issue: &Issue) -> Fields {
    issue_identity(issue).with("status", issue.status())
}

fn issue_with_priority_and_type(issue: &Issue) -> Fields {
    issue_summary(issue)
        .with("priority", issue.priority().number())
        .with("issue_type", issue.issue_type())
}

fn count_object(map: BTreeMap<String, usize>) -> Object {
    map.into_iter()
        .map(|(k, v)| (k, Value::from(v as i64)))
        .collect()
}

pub(crate) fn issue_line(verb: &str, id: &str, title: &str) -> String {
    format!("{verb} {id}: {title}")
}

pub(crate) fn edge_data(to: EventId, kind: &str) -> Object {
    Fields::new()
        .with("to", to)
        .with("type", kind)
        .into_object()
}

pub(crate) fn remove_edge(
    tx: &mut Emitter<'_>,
    st: &State,
    issue: &Issue,
    to: &Target,
    kind: Option<&str>,
) -> Result<(), Failure> {
    let uid = issue.uid();
    let imported = issue.deps().tag_ids().any(|(edge, tags)| {
        edge.to() == to && kind.is_none_or(|kind| kind == edge.kind()) && tags.contains(&uid)
    });
    let kind = kind.map_or(Value::Null, Value::from);
    let data = Fields::new()
        .with("to", to.to_string())
        .with("type", kind.clone())
        .into_object();
    tx.emit(OpName::DepRemove, Some(uid), data, None)?;
    if imported {
        let data = Fields::new()
            .with("key", &*st.target_key(to))
            .with("type", kind)
            .into_object();
        tx.emit(OpName::DepRemove, Some(uid), data, None)?;
    }
    Ok(())
}
