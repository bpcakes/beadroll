#![allow(clippy::unwrap_used, reason = "a failed fixture is a failed test")]
#![allow(clippy::expect_used, reason = "a failed fixture is a failed test")]
#![allow(clippy::panic, reason = "a failed fixture is a failed test")]
#![allow(clippy::print_stderr, reason = "a failed fixture is a failed test")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

pub mod board;
pub mod events;
mod files;
mod gate;
mod invocation;
mod isolation;
mod machine;
mod output;
mod pool;
pub mod readiness;
mod run;
mod sandbox;
mod shell;
mod spawned;
#[cfg(feature = "store")]
pub mod store;
mod trackers;
pub mod values;
mod wait;

pub use beadroll_core::json::Value as Json;
pub use files::{
    RestoreMode, append_bytes, backdate, copy_tree, descendants, files_ending, make_fifo, segments,
    segments_in, set_modified, temporary_names,
};
pub use gate::{Gate, Open, alongside, beside};
pub use invocation::{Invocation, SandboxInvocation, os_args};
pub use isolation::{assert_git_isolation, local_transport_env};
pub use machine::{
    Machine, UNPROFILED, converge, isolated_git_env, scrubbed_env, sync_in_order, sync_two_rounds,
};
pub use output::{head, tail, uncoloured};
pub use pool::pool_map;
pub use run::{Run, code, failure_code, reported_code};
pub use sandbox::{
    GIT_IDENTITY, Sandbox, UNDER_TEST, built_bead, git, git_command, loose_object, plumbing_in,
    raw_tree_entry_literal, replace_loose_object, unpack_objects,
};
pub use shell::{git_on_path, git_shim, prepend_path, shell_quoted, timed_script, ulimit_block};
pub use spawned::{
    Drained, InputMode, ProcessGroup, Spawned, drain, output_with_input, run_within,
};
pub use trackers::{
    PublishedPair, crash_after_push, crash_before_push, crashing_after_push, published_issue,
};
pub use wait::{
    GIVE_UP_ON_A_HELD_PUSH, HeldPush, LaterPushes, REMOTE_SETTLES, exited_within, wait_until,
    within,
};

pub fn parse_json(text: &str) -> Result<Json, String> {
    beadroll_core::json::from_text(text).map_err(|error| error.to_string())
}

pub fn printed_id(printed: Option<Json>) -> String {
    json_id(&printed.expect("bead printed nothing: the command failed"))
}

pub fn json_id(value: &Json) -> String {
    match value.get("id").and_then(Json::as_str) {
        Some(id) => id.to_owned(),
        None => panic!("no id in what bead printed: {value:?}"),
    }
}

pub fn json_ids(documents: &Json) -> Vec<String> {
    let documents = documents
        .as_array()
        .unwrap_or_else(|| panic!("not a list of documents: {documents:?}"));
    documents.iter().map(json_id).collect()
}

pub fn json_member<'v>(value: &'v Json, key: &str) -> &'v Json {
    value
        .get(key)
        .unwrap_or_else(|| panic!("no {key:?} in {value:?}"))
}

#[track_caller]
pub fn json_find<'a>(items: &'a Json, field: &str, wanted: &str) -> &'a Json {
    items
        .as_array()
        .expect("an array")
        .iter()
        .find(|item| item.get(field).and_then(Json::as_str) == Some(wanted))
        .unwrap_or_else(|| panic!("missing {field}={wanted:?} in {items:?}"))
}

fn written(value: &Json, format: beadroll_core::json::Format) -> String {
    beadroll_core::json::write(value, format)
        .unwrap_or_else(|error| panic!("{value:?} cannot be written: {error}"))
}

/// Returns the ASCII JSON of a value without a line ending.
pub fn json_line(value: &Json) -> String {
    written(value, beadroll_core::json::Format::ASCII)
}

pub fn compact_json(value: &Json) -> String {
    written(value, beadroll_core::json::Format::COMPACT)
}

pub fn path_text(path: &Path) -> &str {
    path.to_str()
        .unwrap_or_else(|| panic!("{} is not UTF-8", path.display()))
}

pub fn last_line(text: &str) -> &str {
    text.lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or_default()
}

/// Returns one ASCII JSON record with its terminating newline.
pub fn json_record(value: &Json) -> String {
    json_line(value) + "\n"
}

pub fn json_lines(rows: &[Json]) -> String {
    rows.iter().map(json_record).collect()
}

pub fn skipped_as_root(why: &str) -> bool {
    let root = rustix::process::geteuid().is_root();
    if root {
        eprintln!("skipped as root: {why}");
    }
    root
}

pub fn executable(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
    let path = path.as_ref();
    std::fs::write(path, contents).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
}

#[cfg(test)]
mod tests {
    use super::{Json, json_line, json_lines, last_line, parse_json, printed_id};

    #[test]
    fn ascii_records_escape_newlines_and_terminate_each_row_once() {
        let row = parse_json(r#"{"note":"é\n"}"#).unwrap();
        assert_eq!(json_line(&row), r#"{"note": "\u00e9\n"}"#);
        assert_eq!(
            json_lines(&[row, Json::Null]),
            "{\"note\": \"\\u00e9\\n\"}\nnull\n"
        );
        assert_eq!(json_lines(&[]), "");
    }

    #[test]
    fn the_last_line_is_the_last_one_with_text() {
        assert_eq!(last_line("one\ntwo\n\n  \n"), "two");
        assert_eq!(last_line("only"), "only");
        assert_eq!(last_line("\n \n"), "");
    }

    #[test]
    fn the_id_bead_printed_is_read_from_its_document() {
        let printed = parse_json(r#"{"id": "ex-1", "title": "t"}"#).ok();
        assert_eq!(printed_id(printed), "ex-1");
    }

    #[test]
    #[should_panic(expected = "bead printed nothing")]
    fn a_command_that_printed_nothing_fails_the_test() {
        printed_id(None);
    }

    #[test]
    #[should_panic(expected = "no id in what bead printed")]
    fn a_document_without_an_id_fails_the_test() {
        printed_id(Some(Json::Null));
    }
}
