//! The names local journal files are published under.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::code::Code;

use super::store_names;

fn path(bytes: &[u8]) -> PathBuf {
    Path::new(OsStr::from_bytes(bytes)).to_path_buf()
}

/// A local journal file whose path in the store is not UTF-8 is refused with `VALIDATION`, naming
/// it as its bytes are, rather than published under a name read as text. Names in UTF-8, one
/// holding a newline included, are the store paths they were, however the store itself is spelled.
#[test]
fn a_journal_name_that_is_not_utf8_is_refused_and_others_are_kept() {
    let store = path(b"/home/st\xffre");
    let odd = [
        path(b"/home/st\xffre/events/0000ab99/000001.jsonl"),
        path(b"/home/st\xffre/events/n\xff\n/000001.jsonl"),
    ];
    let files: Vec<&PathBuf> = odd.iter().collect();
    let error = store_names(&store, &files).unwrap_err();
    assert_eq!(error.code(), Code::Validation, "{error}");
    let said = error.to_string();
    assert!(said.contains(r#""events/n\xFF\n/000001.jsonl""#), "{said}");

    let kept = [
        path(b"/home/st\xffre/events/n\n/000001.jsonl"),
        path(b"/home/st\xffre/events/0000ab99/claims/x.json"),
    ];
    let files: Vec<&PathBuf> = kept.iter().collect();
    let names = store_names(&store, &files).unwrap();
    assert_eq!(
        names,
        ["events/n\n/000001.jsonl", "events/0000ab99/claims/x.json"]
    );
}
