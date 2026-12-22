use std::ffi::{OsStr, OsString};

use beadroll_core::json::{Int, WriteError};
use beadroll_sync::NetworkMode;

use super::parse::Namespace;
use crate::commands;

fn int_or_zero(ns: &Namespace, dest: &str) -> Int {
    ns.int(dest).cloned().unwrap_or_else(|| Int::from(0))
}

pub(super) fn list_args(ns: &Namespace) -> commands::ListArgs {
    let claim = if ns.flag("mine") {
        commands::ClaimScope::Mine
    } else if ns.flag("unclaimed") {
        commands::ClaimScope::Unclaimed
    } else {
        commands::ClaimScope::Any
    };
    let conflicted = if ns.flag("conflicted") {
        commands::ConflictedMode::Only
    } else {
        commands::ConflictedMode::Any
    };
    commands::ListArgs {
        status: ns.texts("status").to_vec(),
        all: ns.flag("all"),
        deferred: ns.flag("deferred"),
        title_contains: owned(ns, "title_contains"),
        id: ns.texts("id").to_vec(),
        parent: owned(ns, "parent"),
        subtree: owned(ns, "subtree"),
        claim,
        conflicted,
        offset: int_or_zero(ns, "offset"),
        limit: int_or_zero(ns, "limit"),
        filters: filters(ns),
        lookup: lookup(ns),
    }
}

pub(super) fn show_args(ns: &Namespace) -> commands::ShowArgs {
    let comments = if ns.flag("no_comments") {
        commands::CommentsView::None
    } else {
        commands::CommentsView::All
    };
    commands::ShowArgs {
        ids: ns.texts("ids").to_vec(),
        lookup: lookup(ns),
        last_comments: ns.int("last_comments").cloned(),
        comments,
        fields: ns.texts("fields").to_vec(),
    }
}

pub(super) fn blocked_args(ns: &Namespace) -> commands::BlockedArgs {
    let view = if ns.flag("bottlenecks") {
        commands::BlockedView::Bottlenecks
    } else {
        commands::BlockedView::Issues
    };
    commands::BlockedArgs {
        root: owned(ns, "root"),
        view,
        lookup: lookup(ns),
    }
}

pub(super) fn search_args(ns: &Namespace) -> commands::SearchArgs {
    let scope = if ns.flag("all") {
        commands::SearchScope::All
    } else {
        commands::SearchScope::Open
    };
    let snippets = if ns.flag("snippets") {
        commands::SnippetMode::Show
    } else {
        commands::SnippetMode::Hide
    };
    commands::SearchArgs {
        query: owned(ns, "query").unwrap_or_default(),
        scope,
        status: ns.texts("status").to_vec(),
        limit: int_or_zero(ns, "limit"),
        filters: filters(ns),
        epic: owned(ns, "epic"),
        parent: owned(ns, "parent"),
        snippets,
        lookup: lookup(ns),
    }
}

pub(super) fn log_args(ns: &Namespace) -> commands::LogArgs {
    let detail = if ns.flag("verbose") {
        commands::LogDetail::Verbose
    } else {
        commands::LogDetail::Compact
    };
    commands::LogArgs {
        key: owned(ns, "key"),
        limit: ns.int("limit").cloned(),
        detail,
        since: owned(ns, "since"),
        actor: owned(ns, "by"),
        op: ns.texts("op").to_vec(),
        lookup: lookup(ns),
    }
}

pub(super) fn claim_args(ns: &Namespace) -> Result<commands::ClaimNextArgs, WriteError> {
    let bundle = if ns.flag("context") {
        commands::ContextBundle::WithContext
    } else {
        commands::ContextBundle::IssueOnly
    };
    Ok(commands::ClaimNextArgs {
        ownership: ownership_args(ns)?,
        parent: owned(ns, "parent"),
        filters: filters(ns),
        bundle,
    })
}

pub(super) fn tree_args(ns: &Namespace) -> commands::TreeArgs {
    let scope = if ns.flag("all") {
        commands::TreeScope::All
    } else {
        commands::TreeScope::Open
    };
    commands::TreeArgs {
        root: owned(ns, "root"),
        scope,
        depth: ns.int("depth").cloned(),
        fields: ns.texts("fields").to_vec(),
        lookup: lookup(ns),
    }
}

pub(super) fn stats_args(ns: &Namespace) -> commands::StatsArgs {
    commands::StatsArgs {
        root: owned(ns, "root"),
        lookup: lookup(ns),
    }
}

pub(super) fn resolve_args(ns: &Namespace) -> commands::ResolveArgs {
    commands::ResolveArgs {
        id: owned(ns, "id").unwrap_or_default(),
        field: owned(ns, "field"),
        take: owned(ns, "take"),
        value: owned(ns, "value"),
        reason: owned(ns, "reason"),
        force: ns.flag("force"),
        network: network(ns),
        remote: remote(ns),
        lookup: lookup(ns),
    }
}

pub(super) fn context_args(ns: &Namespace) -> commands::ContextArgs {
    let git = if ns.flag("no_git") {
        commands::GitContextMode::Skip
    } else {
        commands::GitContextMode::Include
    };
    commands::ContextArgs {
        id: owned(ns, "id").unwrap_or_default(),
        git,
        fields: ns.texts("fields").to_vec(),
        lookup: lookup(ns),
    }
}

pub(super) fn diff_args(ns: &Namespace) -> commands::DiffArgs {
    let sync = if ns.flag("sync") {
        commands::SyncBefore::Sync
    } else {
        commands::SyncBefore::Local
    };
    commands::DiffArgs {
        since: owned(ns, "since"),
        epic: owned(ns, "epic"),
        sync,
        remote: remote(ns),
        limit: ns.int("limit").cloned(),
        lookup: lookup(ns),
    }
}

pub(super) fn create_args(ns: &Namespace) -> commands::CreateArgs {
    commands::CreateArgs {
        title_pos: owned(ns, "title_pos"),
        title: owned(ns, "title"),
        fields: content(ns),
        labels: ns.texts("labels").to_vec(),
        deps: ns.texts("deps").to_vec(),
        silent: ns.flag("silent"),
        if_absent: ns.flag("if_absent"),
        network: network(ns),
        lookup: lookup(ns),
    }
}

pub(super) fn transition_args(
    ns: &Namespace,
    link_kind: Option<commands::LinkKind>,
) -> Result<commands::TransitionArgs, WriteError> {
    let (ids, link) = match link_kind {
        Some(kind) => {
            let opt = match kind {
                commands::LinkKind::Duplicate => "of",
                commands::LinkKind::Supersede => "with",
            };
            (
                owned(ns, "id").into_iter().collect(),
                owned(ns, opt).map(|target| commands::CloseLink { kind, target }),
            )
        }
        None => (ns.texts("ids").to_vec(), None),
    };
    Ok(commands::TransitionArgs {
        ids,
        link,
        reason: owned(ns, "reason"),
        expect_owner: owned(ns, "expect_owner"),
        asked: ns.asked()?,
        recursive: ns.flag("recursive"),
        force: ns.flag("force"),
        network: network(ns),
        remote: remote(ns),
        lookup: lookup(ns),
    })
}

pub(super) fn update_args(ns: &Namespace) -> Result<commands::UpdateArgs, WriteError> {
    Ok(commands::UpdateArgs {
        ids: ns.texts("ids").to_vec(),
        title: owned(ns, "title"),
        fields: content(ns),
        claim: ns.flag("claim"),
        force: ns.flag("force"),
        add_label: ns.texts("add_label").to_vec(),
        remove_label: ns.texts("remove_label").to_vec(),
        set_labels: owned(ns, "set_labels"),
        network: network(ns),
        remote: remote(ns),
        asked: ns.asked()?,
        lookup: lookup(ns),
    })
}

pub(super) fn set_state_args(ns: &Namespace) -> commands::SetStateArgs {
    commands::SetStateArgs {
        id: owned(ns, "id").unwrap_or_default(),
        state: owned(ns, "state").unwrap_or_default(),
        reason: owned(ns, "reason"),
        network: network(ns),
        lookup: lookup(ns),
    }
}

pub(super) fn remote(ns: &Namespace) -> Option<OsString> {
    owned(ns, "remote")
}

pub(super) fn import_mode(ns: &Namespace) -> commands::ImportMode {
    if ns.flag("dry_run") {
        commands::ImportMode::DryRun
    } else {
        commands::ImportMode::Apply
    }
}

pub(super) fn init_args(ns: &Namespace) -> commands::InitArgs {
    commands::InitArgs {
        prefix: owned(ns, "prefix"),
        import_path: owned(ns, "import_path"),
        tracked: ns.flag("tracked"),
        remote: remote(ns),
        network: network(ns),
        mode: import_mode(ns),
    }
}

pub(super) fn ready_args(ns: &Namespace) -> commands::ReadyArgs {
    commands::ReadyArgs {
        root: owned(ns, "root"),
        epic: owned(ns, "epic"),
        parent: owned(ns, "parent"),
        limit: ns.int("limit").cloned(),
        filters: filters(ns),
        lookup: lookup(ns),
    }
}

pub(super) fn comment_args(ns: &Namespace) -> commands::CommentArgs {
    commands::CommentArgs {
        words: ns.texts("words").to_vec(),
        message: owned(ns, "message"),
        file: owned(ns, "file"),
        author: owned(ns, "author"),
        lookup: lookup(ns),
    }
}

pub(super) fn ownership_args(ns: &Namespace) -> Result<commands::OwnershipArgs, WriteError> {
    Ok(commands::OwnershipArgs {
        ids: ns.texts("ids").to_vec(),
        reason: owned(ns, "reason"),
        expect_owner: owned(ns, "expect_owner"),
        network: network(ns),
        remote: remote(ns),
        asked: ns.asked()?,
        lookup: lookup(ns),
    })
}

pub(super) fn reclaim_args(ns: &Namespace) -> Result<commands::ReclaimArgs, WriteError> {
    let ownership = ownership_args(ns)?;
    let mode = if ns.flag("dry_run") || (ownership.ids.is_empty() && !ns.flag("apply")) {
        commands::ReclaimMode::Preview
    } else {
        commands::ReclaimMode::Apply
    };
    Ok(commands::ReclaimArgs {
        ownership,
        mode,
        landed: ns.flag("landed"),
        not_local: ns.flag("not_local"),
        idle: owned(ns, "idle"),
    })
}

pub(super) fn lookup(ns: &Namespace) -> commands::Lookup {
    if ns.flag("by_uid") {
        commands::Lookup::Uid
    } else {
        commands::Lookup::Key
    }
}

pub(super) fn network(ns: &Namespace) -> NetworkMode {
    if ns.flag("offline") {
        NetworkMode::Offline
    } else {
        NetworkMode::Online
    }
}

pub(super) fn owned(ns: &Namespace, dest: &str) -> Option<OsString> {
    ns.text(dest).map(OsStr::to_os_string)
}

pub(super) fn content(ns: &Namespace) -> commands::ContentArgs {
    commands::ContentArgs {
        description: owned(ns, "description"),
        description_file: owned(ns, "description_file"),
        acceptance_criteria: owned(ns, "acceptance_criteria"),
        notes: owned(ns, "notes"),
        design: owned(ns, "design"),
        priority: owned(ns, "priority"),
        issue_type: owned(ns, "type"),
        status: owned(ns, "status"),
        assignee: owned(ns, "assignee"),
        estimate: ns.int("estimate").cloned(),
        external_ref: owned(ns, "external_ref"),
        parent: owned(ns, "parent"),
    }
}

pub(super) fn filters(ns: &Namespace) -> commands::FilterArgs {
    let uncontested = if ns.flag("uncontested") {
        commands::UncontestedMode::Uncontested
    } else {
        commands::UncontestedMode::All
    };
    let exclude_policy = if ns.flag("include_excluded") {
        commands::ExcludePolicy::IncludeAll
    } else {
        commands::ExcludePolicy::ApplyConfig
    };
    commands::FilterArgs {
        issue_type: ns.texts("type").to_vec(),
        label: ns.texts("label").to_vec(),
        label_any: ns.texts("label_any").to_vec(),
        exclude_label: ns.texts("exclude_label").to_vec(),
        priority: owned(ns, "priority"),
        max_priority: owned(ns, "max_priority"),
        assignee: owned(ns, "assignee"),
        sort: owned(ns, "sort"),
        uncontested,
        exclude_policy,
        fields: ns.texts("fields").to_vec(),
    }
}

pub(super) fn sync_expected(ns: &Namespace) -> commands::Expected<'_> {
    commands::Expected {
        remote: ns.text("expect_remote"),
        ref_name: ns.text("expect_ref"),
    }
}
