use std::cell::OnceCell;

use beadroll_core::board::BoardLink;
use beadroll_core::code::Code;
use beadroll_core::configuration::is_workspace_id;
use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::State;
use beadroll_store::{Workspace, find_local_workspace, view_outline};

use super::BoardContext;
use crate::commands::{Failure, need_tracker, resolve};

pub(crate) struct IssueSelection {
    pub(crate) link: BoardLink,
    pub(crate) title: String,
}

pub(crate) fn select_issues(
    ctx: &BoardContext,
    keys: &[String],
) -> Result<Vec<IssueSelection>, Failure> {
    let ws = find_local_workspace(&ctx.original)?;
    let st = view_outline(&ws)?;
    need_tracker(&st)?;
    keys.iter()
        .map(|key| {
            let hint = "Use --issue-ref WORKSPACE/UID from the intended issue.";
            let issue = resolve(&st, key).map_err(|error| error.with_hint(hint))?;
            let expanded = format!("{}-{key}", st.key_prefix());
            if st
                .keys()
                .get(&expanded)
                .is_some_and(|&id| id != issue.uid())
                || st
                    .renames()
                    .iter()
                    .any(|r| (r.from == *key || r.from == expanded) && r.uid != issue.uid())
            {
                return Err(Failure::new(
                    Code::AmbiguousId,
                    format!(
                        "issue key {:?} has been used by multiple issues",
                        issue.key()
                    ),
                )
                .with_hint(hint));
            }
            if issue.status() == status::TOMBSTONE {
                return Err(Failure::new(
                    Code::IssueNotFound,
                    format!("issue {key:?} was deleted"),
                )
                .with_hint(hint));
            }
            let key = issue.key();
            let link = BoardLink::Issue {
                workspace: ws.id.clone(),
                uid: issue.uid(),
                key: is_workspace_id(key).then(|| key.to_owned()),
            };
            Ok(IssueSelection {
                link,
                title: issue.title().to_owned(),
            })
        })
        .collect()
}

pub(super) struct LinkResolver<'a> {
    ctx: &'a BoardContext,
    workspace: OnceCell<Option<Workspace>>,
    state: OnceCell<Option<State>>,
}

impl<'a> LinkResolver<'a> {
    pub(super) fn new(ctx: &'a BoardContext) -> Self {
        Self {
            ctx,
            workspace: OnceCell::new(),
            state: OnceCell::new(),
        }
    }

    fn lookup(&self, workspace: &str, uid: EventId) -> (&'static str, Option<&str>) {
        let Some(ws) = self
            .workspace
            .get_or_init(|| find_local_workspace(&self.ctx.original).ok())
        else {
            return ("unavailable", None);
        };
        if ws.id != workspace {
            return ("different_workspace", None);
        }
        let Some(st) = self
            .state
            .get_or_init(|| view_outline(ws).ok().filter(|st| st.prefix().is_some()))
        else {
            return ("unavailable", None);
        };
        match st.issue(uid) {
            None => ("missing", None),
            Some(issue) if issue.status() == status::TOMBSTONE => ("deleted", None),
            Some(issue) => ("found", Some(issue.key())),
        }
    }
}

pub(super) fn link_value(link: &BoardLink, resolver: Option<&LinkResolver<'_>>) -> Value {
    match link {
        BoardLink::Issue {
            workspace,
            uid,
            key,
        } => {
            let mut fields = Fields::new()
                .with("type", "issue")
                .with("workspace", workspace.as_str())
                .with("uid", *uid)
                .with_some("key_when_posted", key.as_deref());
            if let Some(resolver) = resolver {
                let (state, current_id) = resolver.lookup(workspace, *uid);
                fields = fields
                    .with("resolution", state)
                    .with_some("current_id", current_id);
            }
            fields.into_value()
        }
        BoardLink::PullRequest(url) => Fields::new()
            .with("type", "pr")
            .with("url", url.as_str())
            .into_value(),
    }
}

pub(super) fn link_line(link: &BoardLink, resolver: Option<&LinkResolver<'_>>) -> String {
    let BoardLink::Issue {
        workspace,
        uid,
        key,
    } = link
    else {
        return link.to_string();
    };
    let mut line = format!("issue {workspace}/{uid}");
    if let Some(key) = key {
        line.push_str(&format!(" (posted as {key})"));
    }
    if let Some(resolver) = resolver {
        let (state, current) = resolver.lookup(workspace, *uid);
        let note = match current {
            Some(id) => format!("currently {id}"),
            None => state.replace('_', " "),
        };
        line.push_str(&format!(" ({note})"));
    }
    line
}
