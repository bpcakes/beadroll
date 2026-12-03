//! Expected handling of arguments and aliases that are not UTF-8, normalised paths and an
//! unavailable TMPDIR. Fixed outputs substitute `{key}` for the issue created by the test.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use beadroll_test_support::{Json, Machine, json_id, json_ids, parse_json};

use super::json;

/// How a run ended: its exit status, standard output and standard error.
type Answer = (i32, String, String);

/// `bead ARGS` on `machine`, each argument the bytes given, run in `dir` or else its checkout,
/// `{key}` replaced by `key`.
fn answer(machine: &Machine, dir: Option<&Path>, key: &str, args: &[&[u8]]) -> Answer {
    let args: Vec<Vec<u8>> = args.iter().map(|a| keyed(a, key)).collect();
    let mut command = machine.cmd(args.iter().map(|a| OsStr::from_bytes(a)));
    if let Some(dir) = dir {
        command = command.cwd(dir);
    }
    let run = command.run();
    (run.returncode(), run.stdout, run.stderr)
}

/// `bytes` with every `{key}` replaced by `key`.
fn keyed(bytes: &[u8], key: &str) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes);
    if !text.contains("{key}") {
        return bytes.to_vec();
    }
    text.replace("{key}", key).into_bytes()
}

/// Expected status, stdout and stderr, with `{key}` substituted.
fn said(status: i32, stdout: &str, stderr: &str, key: &str) -> Answer {
    let line = |text: &str| {
        if text.is_empty() {
            String::new()
        } else {
            format!("{}\n", text.replace("{key}", key))
        }
    };
    (status, line(stdout), line(stderr))
}

/// A command line and its expected human and JSON status, stdout and stderr, with line endings
/// omitted.
type Case = (
    &'static [&'static [u8]],
    (i32, &'static str, &'static str),
    (i32, &'static str, &'static str),
);

/// The invalid-UTF-8 error in both output modes.
const NOT_UTF8: (i32, &str, &str) = (1, "", "Error: text is not valid UTF-8");
const NOT_UTF8_JSON: (i32, &str, &str) = (
    1,
    "",
    r#"{"error": {"code": "VALIDATION", "message": "text is not valid UTF-8"}}"#,
);

/// The arguments that are not UTF-8, once the tracker and `{key}` exist.
const ARGUMENTS: [Case; 17] = [
    (
        &[b"create", b"t", b"x\xff"],
        (
            2,
            "",
            "Error: unexpected argument 'x?' found\n\nUsage: bead create [OPTIONS] [TITLE]\n\n\
             For more information, try '--help'.",
        ),
        (
            2,
            "",
            r#"{"error": {"code": "USAGE", "message": "unexpected argument 'x\ufffd' found"}}"#,
        ),
    ),
    (
        &[b"create", b"--de=\xff"],
        (
            2,
            "",
            "Error: unexpected argument '--de' found; tip: a similar argument exists: '--deps'\n\n\
             Usage: bead create --deps <[TYPE:]ISSUE> [TITLE]\n\n\
             For more information, try '--help'.",
        ),
        (
            2,
            "",
            r#"{"error": {"code": "USAGE", "message": "unexpected argument '--de' found; tip: a similar argument exists: '--deps'"}}"#,
        ),
    ),
    (
        &[b"show", b"ex-\xff"],
        (1, "", "Error: Issue not found: ex-?"),
        (
            1,
            "",
            r#"{"error": {"code": "ISSUE_NOT_FOUND", "message": "Issue not found: ex-\ufffd"}}"#,
        ),
    ),
    (
        &[b"update", b"\xff", b"--title", b"t"],
        (1, "", "Error: Issue not found: ?"),
        (
            1,
            "",
            r#"{"error": {"code": "ISSUE_NOT_FOUND", "message": "Issue not found: \ufffd"}}"#,
        ),
    ),
    (
        &[b"update", b"{key}", b"--title", b"\xff"],
        NOT_UTF8,
        NOT_UTF8_JSON,
    ),
    (
        &[
            b"update",
            b"{key}",
            b"--add-label",
            b"a,\xff",
            b"--status",
            b"bogus",
        ],
        (
            1,
            "",
            "Error: unknown status 'bogus': --status takes open, blocked, deferred or closed, or in_progress to claim the issue",
        ),
        (
            1,
            "",
            r#"{"error": {"code": "VALIDATION", "message": "unknown status 'bogus': --status takes open, blocked, deferred or closed, or in_progress to claim the issue"}}"#,
        ),
    ),
    (
        &[b"comments", b"add", b"{key}", b"\xff"],
        NOT_UTF8,
        NOT_UTF8_JSON,
    ),
    (
        &[b"create", b"t", b"--description-file", b"/nonexistent/\xff"],
        (1, "", "Error: No such file or directory: /nonexistent/?"),
        (
            1,
            "",
            r#"{"error": {"code": "IO", "message": "No such file or directory: /nonexistent/\ufffd"}}"#,
        ),
    ),
    (
        &[b"help", b"\xff"],
        (2, "", r"Error: unknown command '\udcff'; try `bead help`"),
        (
            2,
            "",
            r#"{"error": {"code": "USAGE", "message": "unknown command '\\udcff'; try `bead help`"}}"#,
        ),
    ),
    (
        &[b"list", b"--limit", b"\xff"],
        (
            2,
            "",
            "Error: invalid value '?' for '--limit <N>': not a whole number\n\n\
             Usage: bead list [OPTIONS]\n\nFor more information, try '--help'.",
        ),
        (
            2,
            "",
            r#"{"error": {"code": "USAGE", "message": "invalid value '\ufffd' for '--limit <N>': not a whole number"}}"#,
        ),
    ),
    (
        &[b"dep", b"add", b"{key}", b"ex-\xff"],
        (1, "", "Error: Issue not found: ex-?"),
        (
            1,
            "",
            r#"{"error": {"code": "ISSUE_NOT_FOUND", "message": "Issue not found: ex-\ufffd"}}"#,
        ),
    ),
    (
        &[b"dep", b"--type", b"\xff", b"add", b"{key}", b"{key}"],
        (
            1,
            "",
            "Error: {key} -> {key} would create a dependency cycle",
        ),
        (
            1,
            "",
            r#"{"error": {"code": "CYCLE", "message": "{key} -> {key} would create a dependency cycle"}}"#,
        ),
    ),
    (&[b"search", b"\xff"], (0, "No matches", ""), (0, "[]", "")),
    // a filter value that is not UTF-8 matches nothing, as `search` does, never an error
    (
        &[b"list", b"--status", b"op\xffen"],
        (0, "No issues", ""),
        (
            0,
            r#"{"issues": [], "total": 0, "limit": 50, "offset": 0, "has_more": false}"#,
            "",
        ),
    ),
    (
        &[b"list", b"--label", b"x\xff"],
        (0, "No issues", ""),
        (
            0,
            r#"{"issues": [], "total": 0, "limit": 50, "offset": 0, "has_more": false}"#,
            "",
        ),
    ),
    (
        &[b"ready", b"--parent", b"ex-\xff"],
        (1, "", "Error: Issue not found: ex-?"),
        (
            1,
            "",
            r#"{"error": {"code": "ISSUE_NOT_FOUND", "message": "Issue not found: ex-\ufffd"}}"#,
        ),
    ),
    (
        &[b"close", b"{key}", b"-r", b"\xff"],
        NOT_UTF8,
        NOT_UTF8_JSON,
    ),
];

/// Runs `case` on `machine` in human and JSON modes, in `dir` or the checkout, and compares with
/// the expected results.
fn ask(machine: &Machine, dir: Option<&Path>, key: &str, case: &Case) {
    let (args, human, json) = case;
    for ((status, stdout, stderr), json_mode) in [(human, false), (json, true)] {
        let mut all = args.to_vec();
        if json_mode {
            all.push(b"--json");
        }
        let shown: Vec<_> = all.iter().map(|a| String::from_utf8_lossy(a)).collect();
        assert_eq!(
            answer(machine, dir, key, &all),
            said(*status, stdout, stderr, key),
            "{shown:?}"
        );
    }
}

/// Invalid UTF-8 arguments match no key and fail only when written, after other validation.
/// Errors show `?` for each invalid byte in human output and U+FFFD in JSON. Nothing is
/// written.
#[test]
fn arguments_that_are_not_utf8_keep_established_diagnostics() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "bytes");
    // A missing tracker is reported before an unwritable title, with sync as the first recovery
    // step.
    let uninitialised: Case = (
        &[b"create", b"t\xff"],
        (
            1,
            "",
            "Error: no tracker for this repository here yet: run `bead sync` to fetch it from its remote, or `bead init` to start one if it has none",
        ),
        (
            1,
            "",
            r#"{"error": {"code": "NOT_INITIALIZED", "message": "no tracker for this repository here yet: run `bead sync` to fetch it from its remote, or `bead init` to start one if it has none"}}"#,
        ),
    );
    ask(&m, None, "", &uninitialised);
    json(&m, &["init", "--prefix", "ex"]);
    let key = json_id(&json(&m, &["create", "seed"]));
    let before = m.export();
    for case in &ARGUMENTS {
        ask(&m, None, &key, case);
    }
    assert_eq!(m.export(), before, "nothing was written");
}

/// A filter's values that are UTF-8 still match beside one that is not, which matches nothing: an
/// open issue is listed for `--status open,<bytes>`, and none for `--status <bytes>` alone.
#[test]
fn a_filter_value_that_is_not_utf8_matches_nothing_beside_those_that_are() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "filters");
    json(&m, &["init", "--prefix", "ex"]);
    let open = json_id(&json(&m, &["create", "open"]));
    let listed = |status: &[u8]| {
        let args = [&b"list"[..], b"--status", status, b"--json"];
        let run = m.cmd(args.iter().map(|a| OsStr::from_bytes(a))).run();
        assert_eq!(run.returncode(), 0, "{}", run.stderr);
        let said = parse_json(&run.stdout).expect("JSON");
        json_ids(&said["issues"])
    };
    assert_eq!(listed(b"open,\xff"), [open]);
    assert_eq!(listed(b"\xff"), Vec::<String>::new());
}

/// A reason that is not UTF-8 fails a transition only when an event would carry it, as it does
/// `release`, `update` and `create`. Closing an issue already closed, or reopening one already
/// open, writes nothing, so it answers "unchanged" whatever the reason's bytes. A transition that
/// would write still fails, as `ARGUMENTS` pins.
#[test]
fn a_transition_that_writes_nothing_takes_a_reason_that_is_not_utf8() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "bytes");
    json(&m, &["init", "--prefix", "ex"]);
    let closed = json_id(&json(&m, &["create", "closed"]));
    let open = json_id(&json(&m, &["create", "open"]));
    json(&m, &["close", &closed, "-r", "done"]);
    let before = m.export();
    for (verb, key, unchanged) in [
        ("close", &closed, "already closed"),
        ("reopen", &open, "already open"),
    ] {
        let args = [verb.as_bytes(), key.as_bytes(), b"-r", b"\xff", b"--json"];
        let run = m.cmd(args.iter().map(|a| OsStr::from_bytes(a))).run();
        assert_eq!(run.returncode(), 0, "{verb}: {}", run.stderr);
        let said = parse_json(&run.stdout).expect("JSON");
        assert_eq!(said[0]["unchanged"].as_str(), Some(unchanged), "{verb}");
    }
    assert_eq!(m.export(), before, "nothing was written");
}

/// Expected `aliases.json` after renaming, with `<replica>` for this machine: existing members
/// are preserved, a repeated key keeps its first place and last value, and new names follow.
const ALIASES: &str = r#"{
 "zz": "new",
 "n": {
  "x": [
   1,
   2.5,
   "\u00e9"
  ]
 },
 "dup": "again",
 "<replica>": "host"
}"#;

/// `machines --name` keeps what `aliases.json` already holds and refuses a name that is not
/// UTF-8, as every text bead writes is refused (until roll-lqjj.53 invalid bytes were kept as
/// lone surrogate escapes, which only bead's own parser read); a file that holds one cannot be
/// read, so it is not replaced and names nothing.
#[test]
fn aliases_are_utf8_and_existing_members_survive_a_rename() {
    let seeded = r#"{"zz": "kept", "n": {"x": [1, 2.50, "\u00e9"]}, "dup": 1, "dup": "last"}"#;
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "names");
    json(&m, &["init", "--prefix", "ex"]);
    let file = m.home().join("aliases.json");
    std::fs::write(&file, seeded).unwrap();
    let replica = m.id();
    let refused = m
        .cmd([
            OsStr::new("machines"),
            OsStr::new("--name"),
            OsStr::from_bytes(b"ab\xff=c\xfed"),
            OsStr::new("--json"),
        ])
        .run();
    assert_eq!(refused.returncode(), 1, "{}", refused.stdout);
    assert_eq!(refused.stderr.trim(), NOT_UTF8_JSON.2, "{}", refused.stderr);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), seeded);
    let own = format!("{replica}=host");
    // `zz` and `dup` are named here already, and so can be renamed though no machine has them
    for given in ["zz=new", "dup=again", own.as_str()] {
        let renamed = m.run(["machines", "--name", given]);
        assert_eq!(renamed.returncode(), 0, "{}", renamed.stderr);
    }
    let written = std::fs::read_to_string(&file).unwrap();
    assert_eq!(written.replace(&replica, "<replica>"), ALIASES);
    let listed = json(&m, &["machines"]);
    assert_eq!(listed[0]["alias"], Json::from("host"));
    let human = m.run(["machines"]);
    let line = human.stdout.replace(&replica, "<replica>");
    let shown = line.split("events").next().unwrap();
    assert_eq!(shown, format!("<replica>  {:<14} {:>6} ", "host", 1));
    // a file holding a lone surrogate escape is unreadable: kept, named by the error, naming no one
    std::fs::write(&file, r#"{"zz": "lone \udcfe"}"#).unwrap();
    let kept = m.run(["machines", "--name", "zz=new", "--json"]);
    assert_eq!(kept.returncode(), 1, "{}", kept.stdout);
    let error = parse_json(&kept.stderr).unwrap();
    assert_eq!(error["error"]["code"], Json::from("IO"));
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("aliases.json cannot be read (") && message.contains("surrogate"),
        "{message}"
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        r#"{"zz": "lone \udcfe"}"#
    );
    // this machine's name is its replica.json's, the file naming nobody
    assert_ne!(json(&m, &["machines"])[0]["alias"], Json::from("new"));
}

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
