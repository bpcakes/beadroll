//! Expected handling of paths: command-line paths normalised in both output modes, file names
//! that are not UTF-8, and an unavailable TMPDIR. Fixed outputs substitute `{key}` for the issue
//! created by the test.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_test_support::{Machine, json_id};

use super::inputs::{Case, answer, ask, said};
use super::json;

/// Paths named in errors. Test `bad\xff.jsonl` separately because some systems cannot create it.
const PATHS: [Case; 3] = [
    (
        &[b"create", b"t", b"--description-file", b"missing//x/."],
        (1, "", "Error: No such file or directory: missing/x"),
        (
            1,
            "",
            r#"{"error": {"code": "IO", "message": "No such file or directory: missing/x"}}"#,
        ),
    ),
    (
        &[b"import", b"./bad.jsonl/"],
        (
            1,
            "",
            "Error: ./bad.jsonl/:1 is not valid JSONL: key must be a string at line 1 column 2",
        ),
        (
            1,
            "",
            r#"{"error": {"code": "VALIDATION", "message": "./bad.jsonl/:1 is not valid JSONL: key must be a string at line 1 column 2"}}"#,
        ),
    ),
    (
        &[b"comments", b"add", b"{key}", b"-f", b"no//such/"],
        (1, "", "Error: No such file or directory: no/such"),
        (
            1,
            "",
            r#"{"error": {"code": "IO", "message": "No such file or directory: no/such"}}"#,
        ),
    ),
];

/// Command-line paths are normalised (`dump.jsonl/.` becomes `dump.jsonl`). Errors use the
/// normalised path or original argument according to the operation, in both output modes.
#[test]
fn paths_are_normalized_consistently_for_reads_and_writes() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "paths");
    json(&m, &["init", "--prefix", "ex"]);
    let key = json_id(&json(&m, &["create", "seed"]));
    let dir = m.checkout();
    std::fs::write(dir.join("note.txt"), "from a file\n").unwrap();
    std::fs::write(dir.join("bad.jsonl"), "{not json\n").unwrap();
    // a name that is not UTF-8: Linux takes it; macOS refuses it, and the import fails to open it
    let odd = dir.join(OsStr::from_bytes(b"bad\xff.jsonl"));
    let made = std::fs::write(&odd, "{not json\n").is_ok();
    for target in ["dump.jsonl/", "dump.jsonl/.", "./sub//..//dump.jsonl"] {
        let _ = std::fs::remove_file(dir.join("dump.jsonl"));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let exported = answer(&m, None, &key, &[b"export", b"-o", target.as_bytes()]);
        let said = said(0, &format!("Exported 1 issues to {target}"), "", &key);
        assert_eq!(exported, said, "{target}");
        assert!(dir.join("dump.jsonl").is_file(), "{target}");
    }
    for case in &PATHS {
        ask(&m, None, &key, case);
    }
    let imported = answer(&m, None, &key, &[b"import", b"bad\xff.jsonl", b"--json"]);
    if made {
        // On systems accepting this filename, the file must be readable.
        assert_eq!(imported.0, 1, "{imported:?}");
        assert!(imported.2.contains("is not valid JSONL"), "{imported:?}");
    } else {
        let error =
            r#"{"error": {"code": "IO", "message": "No such file or directory: bad\ufffd.jsonl"}}"#;
        assert_eq!(imported, said(1, "", error, &key));
    }
    let read = answer(
        &m,
        None,
        &key,
        &[b"comments", b"add", b"{key}", b"-f", b"note.txt/"],
    );
    assert_eq!(read, said(0, "Comment added to {key}", "", &key));
    let comments = json(&m, &["comments", &key]);
    assert_eq!(comments.as_array().unwrap().len(), 1, "{comments:?}");
}

/// An unavailable TMPDIR falls back to `/tmp` for git's captured output.
#[test]
fn init_succeeds_when_tmpdir_does_not_exist() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "tmp");
    let missing = sandbox.root().join("no-such-tmp");
    let init = m
        .cmd(["init", "--prefix", "ex", "--json"])
        .env("TMPDIR", &missing)
        .run();
    assert_eq!(init.returncode(), 0, "{}", init.stderr);
}

/// `init --import` of a file whose name is not UTF-8 names it in a message about one of its
/// records, as `import` does: the prefix it reads them for read them under no name at all, so that
/// the message began `:1:`. Only where the file system takes such a name (Linux; macOS refuses it).
#[test]
fn init_import_names_a_file_whose_name_is_not_utf8() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "odd-init");
    let odd = sandbox.root().join(OsStr::from_bytes(b"odd\xff.jsonl"));
    if std::fs::write(&odd, "{\"title\": \"no id\"}\n").is_err() {
        return;
    }
    let run = m
        .cmd([OsStr::new("init"), OsStr::new("--import"), odd.as_os_str()])
        .run();
    assert_eq!(run.returncode(), 1, "{}", run.stderr);
    assert!(
        run.stderr.contains("jsonl:1:"),
        "the file is not named: {}",
        run.stderr
    );
}
