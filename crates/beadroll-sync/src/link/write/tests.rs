//! The names local journal files are published under.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::code::Code;

use super::distinct_names;

/// The store name each of `paths` is published under, read as `relative` reads it.
fn read_as_text(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

fn path(bytes: &[u8]) -> PathBuf {
    Path::new(OsStr::from_bytes(bytes)).to_path_buf()
}

/// Two local journal files whose names read as the same text (bytes that are not UTF-8, one with a
/// newline beside them) are refused with `VALIDATION` naming both, rather than one replacing the
/// other in the tree. Names that read differently, odd ones included, are published as before.
#[test]
fn two_journal_files_whose_names_read_alike_are_refused() {
    let alike = [
        path(b"events/n\xff\n/000001.jsonl"),
        path(b"events/n\xfe\n/000001.jsonl"),
    ];
    let files: Vec<&PathBuf> = alike.iter().collect();
    let error = distinct_names(&files, &read_as_text(&alike)).unwrap_err();
    assert_eq!(error.code(), Code::Validation, "{error}");
    let said = error.to_string();
    assert!(
        said.contains(r"n\xFF\n") && said.contains(r"n\xFE\n"),
        "{said}"
    );

    let apart = [
        path(b"events/n\xff\n/000001.jsonl"),
        path(b"events/n\n/000001.jsonl"),
        path(b"events/0000ab99/000001.jsonl"),
    ];
    let files: Vec<&PathBuf> = apart.iter().collect();
    distinct_names(&files, &read_as_text(&apart)).unwrap();
}
