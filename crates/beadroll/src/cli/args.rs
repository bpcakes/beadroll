use std::ffi::{OsStr, OsString};

use beadroll_core::json::Int;
use beadroll_sync::NetworkMode;

use super::parse::Namespace;
use crate::commands;

pub(super) fn list_args(ns: &Namespace) -> commands::ListArgs {
    commands::ListArgs {
        status: ns.texts("status").to_vec(),
        all: ns.flag("all"),
        deferred: ns.flag("deferred"),
        title_contains: owned(ns, "title_contains"),
        id: ns.texts("id").to_vec(),
        parent: owned(ns, "parent"),
        filters: filters(ns),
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
        network: network(ns),
        lookup: lookup(ns),
    }
}

pub(super) fn transition_args(ns: &Namespace) -> commands::TransitionArgs {
    commands::TransitionArgs {
        ids: ns.texts("ids").to_vec(),
        reason: owned(ns, "reason"),
        recursive: ns.flag("recursive"),
        force: ns.flag("force"),
        network: network(ns),
        remote: remote(ns),
        lookup: lookup(ns),
    }
}

pub(super) fn update_args(ns: &Namespace) -> commands::UpdateArgs {
    commands::UpdateArgs {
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
        asked: ns.asked(),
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

pub(super) fn ownership_args(ns: &Namespace) -> commands::OwnershipArgs {
    commands::OwnershipArgs {
        ids: ns.texts("ids").to_vec(),
        reason: owned(ns, "reason"),
        network: network(ns),
        remote: remote(ns),
        asked: ns.asked(),
        lookup: lookup(ns),
    }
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
    commands::FilterArgs {
        issue_type: ns.texts("type").to_vec(),
        label: ns.texts("label").to_vec(),
        priority: owned(ns, "priority"),
        assignee: owned(ns, "assignee"),
        limit: ns.int("limit").cloned().unwrap_or_else(|| Int::from(0)),
        fields: ns.texts("fields").to_vec(),
    }
}

pub(super) fn sync_expected(ns: &Namespace) -> commands::Expected<'_> {
    commands::Expected {
        remote: ns.text("expect_remote"),
        ref_name: ns.text("expect_ref"),
    }
}
