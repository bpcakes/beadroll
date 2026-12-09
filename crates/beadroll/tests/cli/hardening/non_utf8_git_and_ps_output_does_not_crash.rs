use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use beadroll_test_support::{Machine, Run, Sandbox, last_line, parse_json};

fn is_space(byte: &u8) -> bool {
    b" \t\n\r\x0b\x0c".contains(byte)
}

fn strip(data: &[u8]) -> &[u8] {
    let start = data.iter().position(|byte| !is_space(byte));
    let start = start.unwrap_or(data.len());
    let end = data.iter().rposition(|byte| !is_space(byte));
    &data[start..end.map_or(start, |at| at + 1)]
}

fn git_bytes(
    args: &[&[u8]],
    cwd: &Path,
    env: Option<&BTreeMap<OsString, OsString>>,
    data: Option<&[u8]>,
) -> Vec<u8> {
    let mut command = beadroll_test_support::git_command();
    command
        .args(args.iter().map(|arg| OsStr::from_bytes(arg)))
        .current_dir(cwd)
        .stdin(if data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env) = env {
        command.env_clear().envs(env);
    }
    let mut child = command.spawn().expect("git starts");
    if let (Some(mut input), Some(data)) = (child.stdin.take(), data) {
        input.write_all(data).expect("git reads its input");
    }
    let output = child.wait_with_output().expect("git's output");
    assert!(
        output.status.success(),
        "{command:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    strip(&output.stdout).to_vec()
}

fn ref_name(row: &[u8]) -> &[u8] {
    let space = row.iter().position(|byte| *byte == b' ');
    &row[space.expect("a packed ref: an object and a name") + 1..]
}

fn add_packed_ref(checkout: &Path, name: &[u8], sha: &[u8]) {
    let path = checkout.join(".git").join("packed-refs");
    let old = if path.exists() {
        std::fs::read(&path).unwrap()
    } else {
        Vec::new()
    };
    let mut rows: Vec<Vec<u8>> = old
        .split(|byte| *byte == b'\n')
        .filter(|row| !row.is_empty() && !row.starts_with(b"#"))
        .map(<[u8]>::to_vec)
        .collect();
    rows.push([sha, b" ", name].concat());
    rows.sort_by(|a, b| ref_name(a).cmp(ref_name(b)));
    let mut text = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
    text.extend(rows.join(&b'\n'));
    text.push(b'\n');
    std::fs::write(&path, text).unwrap();
}

fn nul_terminated(items: &[&[u8]], last: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    for item in items {
        data.extend_from_slice(item);
        data.push(0);
    }
    data.extend_from_slice(last);
    data
}

fn finished(output: Output) -> Run {
    Run {
        status: output.status,
        stdout: String::from_utf8(output.stdout).expect("bead's output is UTF-8"),
        stderr: String::from_utf8(output.stderr).expect("bead's errors are UTF-8"),
    }
}

fn assert_did_not_crash(proc: &Run, what: &str) {
    assert!(
        !proc.crashed(),
        "{what} crashed: {}",
        last_line(&proc.stderr)
    );
}

#[test]
fn create_on_a_branch_whose_name_is_not_utf8() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "latin1-branch");
    m.bead(["init", "--prefix", "ex"]);
    let sha = git_bytes(&[b"rev-parse", b"HEAD"], m.checkout(), None, None);
    add_packed_ref(m.checkout(), b"refs/heads/caf\xe9", &sha);
    let head: &[&[u8]] = &[b"symbolic-ref", b"HEAD", b"refs/heads/caf\xe9"];
    git_bytes(head, m.checkout(), None, None);
    let abbrev: &[&[u8]] = &[b"rev-parse", b"--abbrev-ref", b"HEAD"];
    assert_eq!(git_bytes(abbrev, m.checkout(), None, None), b"caf\xe9");
    let proc = m.run(["create", "on a latin-1 branch", "--json"]);
    assert_did_not_crash(&proc, "create on branch caf\\xe9");
    assert_eq!(proc.returncode(), 0, "{}", proc.stderr);
    let created = parse_json(&proc.stdout).unwrap();
    let shown = m.show(created["id"].as_str().expect("the new issue's id"));
    let issue = shown.as_object().expect("an issue");
    assert!(!issue.contains_key("branch"), "{shown:?}");
}

#[test]
fn every_command_with_an_origin_url_that_is_not_utf8() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "latin1-origin");
    let url: &[&[u8]] = &[
        b"config",
        b"remote.origin.url",
        b"https://example.invalid/caf\xe9.git",
    ];
    git_bytes(url, m.checkout(), None, None);
    let commands: [&[&str]; 5] = [
        &["help"],
        &["prime"],
        &["init", "--prefix", "ex"],
        &["create", "x"],
        &["info"],
    ];
    for args in commands {
        let proc = m.run(args.iter().chain(&["--json"]));
        assert_did_not_crash(&proc, &format!("bead {}", args[0]));
        assert_eq!(proc.returncode(), 0, "bead {}: {}", args[0], proc.stderr);
    }
    let info = m.bead(["info"]).unwrap();
    assert_eq!(
        (info["workspace_source"].as_str(), info["name"].as_str()),
        (Some("origin url"), Some("caf\u{fffd}")),
        "{info:?}"
    );
}

#[test]
fn show_closed_issue_when_origin_head_names_a_latin1_branch() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "latin1-head");
    m.bead(["init", "--prefix", "ex"]);
    let created = m.bead(["create", "x"]).unwrap();
    let key = created["id"].as_str().expect("the new issue's id");
    m.bead(["close", key]);
    let head: &[&[u8]] = &[
        b"symbolic-ref",
        b"refs/remotes/origin/HEAD",
        b"refs/remotes/origin/caf\xe9",
    ];
    git_bytes(head, m.checkout(), None, None);
    let proc = m.run(["show", key, "--json"]);
    assert_did_not_crash(&proc, "show of a closed issue");
    assert_eq!(proc.returncode(), 0, "{}", proc.stderr);
}

fn plant_foreign_folder(sandbox: &Sandbox) {
    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os()
        .filter(|(key, _)| !key.as_encoded_bytes().starts_with(b"GIT_"))
        .collect();
    env.insert("GIT_DIR".into(), sandbox.origin().into());
    for (key, value) in [
        ("GIT_AUTHOR_NAME", "x"),
        ("GIT_AUTHOR_EMAIL", "x@example.invalid"),
        ("GIT_COMMITTER_NAME", "x"),
        ("GIT_COMMITTER_EMAIL", "x@example.invalid"),
    ] {
        env.insert(key.into(), value.into());
    }
    let root = sandbox.root();
    let git = |args: &[&[u8]], data: Option<&[u8]>| git_bytes(args, root, Some(&env), data);
    let tip = git(&[b"rev-parse", b"refs/beads/journal"], None);
    let tip_tree = [tip.as_slice(), b"^{tree}"].concat();
    let top = git(&[b"ls-tree", b"-z", &tip_tree], None);
    let top: Vec<&[u8]> = top.split(|byte| *byte == 0).collect();
    let events_row = top.iter().find(|row| row.ends_with(b"\tevents"));
    let events_row = events_row.expect("the journal's events folder");
    let head = events_row.split(|byte| *byte == b'\t').next().unwrap();
    let mut words = head.split(is_space).filter(|word| !word.is_empty());
    let events_sha = words.nth(2).expect("the events folder's tree");
    let blob = git(&[b"hash-object", b"-w", b"--stdin"], Some(b""));
    let sub_entry: [&[u8]; 3] = [b"100644 blob ", &blob, b"\t1.jsonl\0"];
    let sub = git(&[b"mktree", b"-z"], Some(&sub_entry.concat()));
    let old = git(&[b"ls-tree", b"-z", events_sha], None);
    let old: Vec<&[u8]> = old
        .split(|byte| *byte == 0)
        .filter(|row| !row.is_empty())
        .collect();
    let folder: [&[u8]; 3] = [b"040000 tree ", &sub, b"\tcaf\xe9\0"];
    let listing = nul_terminated(&old, &folder.concat());
    let events = git(&[b"mktree", b"-z"], Some(&listing));
    let rows: Vec<&[u8]> = top
        .iter()
        .copied()
        .filter(|row| !row.is_empty() && !row.ends_with(b"\tevents"))
        .collect();
    let folder: [&[u8]; 3] = [b"040000 tree ", &events, b"\tevents\0"];
    let listing = nul_terminated(&rows, &folder.concat());
    let tree = git(&[b"mktree", b"-z"], Some(&listing));
    let commit: [&[u8]; 6] = [b"commit-tree", &tree, b"-p", &tip, b"-m", b"foreign"];
    let commit = git(&commit, None);
    let update: [&[u8]; 4] = [b"update-ref", b"refs/beads/journal", &commit, &tip];
    git(&update, None);
}

#[test]
fn sync_with_a_foreign_folder_named_in_latin1_and_quotepath_false() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "foreign-folder");
    m.bead(["init", "--prefix", "ex"]);
    m.bead(["create", "x"]);
    m.bead(["sync"]);
    plant_foreign_folder(&sandbox);
    let quote = sandbox.root().join("quote.gitconfig");
    std::fs::write(&quote, "[core]\n\tquotePath = false\n").unwrap();
    let empty = sandbox.root().join("empty.gitconfig");
    std::fs::write(&empty, "").unwrap();
    let proc = m
        .cmd(["sync", "--json"])
        .env("GIT_CONFIG_GLOBAL", &quote)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .run();
    assert_did_not_crash(&proc, "sync with core.quotePath=false");
    assert_eq!(proc.returncode(), 0, "{}", proc.stderr);
    let control = m
        .cmd(["sync", "--json"])
        .env("GIT_CONFIG_GLOBAL", &empty)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .run();
    assert_did_not_crash(&control, "sync with the default quotePath");
    assert_eq!(control.returncode(), 0, "{}", control.stderr);
}

#[test]
fn nested_harness_whose_parent_argv_is_not_utf8() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "parent-argv");
    m.bead(["init", "--prefix", "ex"]);
    let mut env = m.env(None, "codex");
    for name in ["BEAD_AGENT", "BEAD_THREAD"] {
        assert!(env.remove(OsStr::new(name)).is_some(), "{name} is set");
    }
    env.insert(
        "CLAUDE_CODE_SESSION_ID".into(),
        "claude-session-0001".into(),
    );
    env.insert("CODEX_THREAD_ID".into(), "codex-thread-0001".into());
    let script = r#""$0" "$1" --json; exit $?"#;
    for argument in [b"resume.txt".as_slice(), b"r\xe9sum\xe9.txt"] {
        let output = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg(m.executable())
            .arg("help")
            .arg(OsStr::from_bytes(argument))
            .current_dir(m.checkout())
            .env_clear()
            .envs(&env)
            .output()
            .expect("sh starts");
        let proc = finished(output);
        let what = format!(
            "help under a parent whose argv holds {}",
            argument.escape_ascii()
        );
        assert_did_not_crash(&proc, &what);
        assert_eq!(proc.returncode(), 0, "{what}: {}", proc.stderr);
    }
}
