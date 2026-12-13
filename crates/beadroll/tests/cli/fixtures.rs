pub(crate) mod tree;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use beadroll_core::json::{Format, write};
use beadroll_test_support::events::{Event, id_at};
use beadroll_test_support::{
    Gate, Invocation, Json, Machine, ProcessGroup, PublishedPair, Run, Sandbox, Spawned, code,
    files_ending, git, git_on_path, json, json_member, parse_json, segments_in, shell_quoted,
};
pub(crate) use beadroll_test_support::{append_bytes, published_issue};

pub(crate) const COMPACT_ASCII: Format = Format {
    ascii: true,
    ..Format::COMPACT
};

pub(crate) fn words<const N: usize>(parts: [&str; N]) -> Vec<String> {
    Vec::from(parts.map(str::to_owned))
}

pub(crate) fn comment_texts(issue: &Json) -> Vec<&str> {
    let comments = issue["comments"].as_array().expect("the issue's comments");
    comments
        .iter()
        .map(|comment| comment["text"].as_str().expect("a comment's text"))
        .collect()
}

#[track_caller]
pub(crate) fn titles(machine: &Machine) -> Vec<String> {
    let listed = machine
        .bead(["list", "--all", "--limit", "0"])
        .expect("a list of issues");
    let issues = listed["issues"].as_array().expect("the listed issues");
    assert_eq!(
        listed["total"].as_i64(),
        Some(i64::try_from(issues.len()).unwrap())
    );
    let mut titles: Vec<String> = issues
        .iter()
        .map(|issue| issue["title"].as_str().expect("a title").to_owned())
        .collect();
    titles.sort();
    titles
}

pub(crate) fn own_segments(machine: &Machine) -> Vec<PathBuf> {
    segments_in(&machine.store().join("events").join(machine.id()))
}

pub(crate) fn first_own_segment(machine: &Machine) -> PathBuf {
    own_segments(machine)
        .into_iter()
        .next()
        .expect("a segment of the machine's own journal")
}

pub(crate) fn last_own_segment(machine: &Machine) -> PathBuf {
    own_segments(machine)
        .pop()
        .expect("a segment of the machine's own journal")
}

#[track_caller]
pub(crate) fn side_files(path: &Path, mark: &str) -> Vec<PathBuf> {
    let dir = path.parent().expect("a journal folder");
    std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        .map(|entry| entry.expect("a directory entry"))
        .filter(|entry| entry.file_name().to_string_lossy().contains(mark))
        .map(|entry| entry.path())
        .collect()
}

pub(crate) fn metas(machine: &Machine) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(machine.home()) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.expect("a directory entry").path().join("meta.json"))
        .filter(|path| path.exists())
        .collect()
}

pub(crate) fn meta_path(machine: &Machine) -> PathBuf {
    metas(machine)
        .into_iter()
        .next()
        .expect("a store's meta.json")
}

#[track_caller]
pub(crate) fn read_json(path: &Path) -> Json {
    let read =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    parse_json(&read).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

pub(crate) fn events(path: &Path) -> Vec<Json> {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    text.lines()
        .map(|line| parse_json(line).expect("an event"))
        .collect()
}

pub(crate) fn journal_events(machine: &Machine) -> Vec<Json> {
    beadroll_test_support::segments(&machine.store())
        .iter()
        .flat_map(|path| events(path))
        .collect()
}

pub(crate) fn plant_ascii_journal(machine: &Machine, replica: &str, rows: &[Json]) {
    let dir = machine.store().join("events").join(replica);
    std::fs::create_dir(&dir).expect("a new replica");
    std::fs::write(
        dir.join("000001.jsonl"),
        beadroll_test_support::json_lines(rows),
    )
    .expect("the replica's journal");
}

pub(crate) fn last_event(machine: &Machine) -> Json {
    events(&last_own_segment(machine)).pop().expect("a record")
}

pub(crate) fn plant_foreign_comments(
    machine: &Machine,
    issue: &str,
    rows: &[(&str, &[&str], &str)],
) {
    let foreign = "0000000f";
    let lines = rows.iter().map(|&(id, deps, text)| {
        Event::new(id, "comment")
            .replica(foreign)
            .actor(json!({"agent": "test", "thread": "f"}))
            .deps(deps)
            .issue(issue)
            .data(json!({"text": text}))
            .json()
    });
    let folder = machine.store().join("events").join(foreign);
    beadroll_store::private_dir(&folder, &beadroll_store::Failpoints::none())
        .expect("the foreign journal's folder");
    let text = beadroll_store::encode_events(lines).expect("journal lines");
    std::fs::write(folder.join("000001.jsonl"), text).expect("the foreign journal");
}

pub(crate) fn plant_comment_cycle(machine: &Machine, issue: &str, after: &str) {
    let one = id_at(1_790_000_000_001, 1);
    let two = id_at(1_790_000_000_002, 2);
    plant_foreign_comments(
        machine,
        issue,
        &[(&one, &[after, &two], "one"), (&two, &[&one], "two")],
    );
}

pub(crate) fn retitle(row: &mut Json, title: &str) {
    let fields = match row {
        Json::Object(row) => match row.get_mut("data") {
            Some(Json::Object(data)) => data.get_mut("fields"),
            _ => None,
        },
        _ => None,
    };
    let Some(Json::Object(fields)) = fields else {
        panic!("no data.fields in the last row");
    };
    fields.insert("title".into(), Json::from(title));
}

pub(crate) fn rewrite_segment(path: &Path, change: impl FnOnce(&mut [Json])) {
    let mut rows = events(path);
    change(&mut rows);
    let rewritten: String = rows
        .iter()
        .map(|row| write(row, COMPACT_ASCII).unwrap() + "\n")
        .collect();
    std::fs::write(path, rewritten).unwrap();
}

pub(crate) struct Replacement {
    pub(crate) path: String,
    pub(crate) forged: String,
    key: String,
}

impl Replacement {
    #[track_caller]
    pub(crate) fn check(&self, body: &Json) {
        assert_eq!(
            body["forked_journals"],
            Json::Array(vec![Json::from(self.path.as_str())]),
            "{body:?}"
        );
        self.assert_renamed(body);
    }

    #[track_caller]
    pub(crate) fn assert_renamed(&self, body: &Json) {
        assert!(
            body["renamed"].as_array().unwrap().iter().any(|r| {
                r["from"].as_str() == Some(&self.forged) && r["to"].as_str() == Some(&self.key)
            }),
            "{} -> {} missing from {body:?}",
            self.forged,
            self.key
        );
    }
}

pub(crate) fn replace_foreign_key(
    a: &Machine,
    b: &Machine,
    segment: &Path,
    key: &str,
) -> Replacement {
    let path = segment
        .strip_prefix(a.store())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let forged = format!("{key}-forged");
    rewrite_segment(&b.store().join(&path), |rows| {
        let row = rows
            .iter_mut()
            .find(|r| r["op"].as_str() == Some("create") && r["data"]["key"].as_str() == Some(key))
            .expect("the issue's create");
        let Json::Object(row) = row else {
            panic!("a create event")
        };
        let Some(Json::Object(data)) = row.get_mut("data") else {
            panic!("create data")
        };
        data.insert("key".into(), Json::from(forged.as_str()));
    });
    Replacement {
        path,
        forged,
        key: key.to_owned(),
    }
}

pub(crate) fn exchange(a: &Machine, b: &Machine) {
    for machine in [a, b, a] {
        machine.bead(["sync"]).unwrap();
    }
}

pub(crate) fn synced_pair() -> PublishedPair {
    PublishedPair::new(crate::sandbox(), ["a", "b"], "x")
}

#[track_caller]
pub(crate) fn error_document(run: &Run, expected: &str) -> Json {
    assert_eq!(
        run.returncode(),
        1,
        "stdout={:?} stderr={:?}",
        run.stdout,
        run.stderr
    );
    let document =
        parse_json(&run.stderr).unwrap_or_else(|error| panic!("{error}: {}", run.stderr));
    let error = json_member(&document, "error");
    assert_eq!(error["code"].as_str(), Some(expected), "{}", run.stderr);
    document
}

#[track_caller]
pub(crate) fn error_message(run: &Run, expected: &str) -> String {
    error_document(run, expected)["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_owned()
}

pub(crate) fn worktree(checkout: &Path, path: &Path, branch: &str) {
    let path = path.to_str().unwrap();
    git(
        ["worktree", "add", "-q", "-b", branch, path],
        Some(checkout),
    );
}

pub(crate) fn refuse_kept_reader(sandbox: &Sandbox, name: &str, log: &Path) -> std::ffi::OsString {
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = cat-file ] && [ \"$2\" = --batch-command ]; then\n\
         echo 'refused cat-file --batch-command' >> {log}\nexit 1\nfi\n\
         if [ \"$1\" = cat-file ] && [ \"$2\" = tree ]; then\n\
         printf 'cat-file tree %s\\n' \"$3\" >> {log}\nfi\nexec {git} \"$@\"\n",
        log = shell_quoted(log),
        git = shell_quoted(git_on_path()),
    );
    sandbox.git_shim(&format!("refusing-reader-{name}"), script)
}

pub(crate) fn assert_fallback_ran(log: &Path, label: &str) -> String {
    let reads = std::fs::read_to_string(log).expect("the shim log");
    assert!(
        reads
            .lines()
            .any(|line| line == "refused cat-file --batch-command"),
        "{label}: {reads}"
    );
    reads
}

pub(crate) fn coordination_refs(remote: &Path) -> String {
    git(
        ["for-each-ref", "--format=%(refname)", "refs/beads"],
        Some(remote),
    )
}

pub(crate) fn commit_tracked_file(machine: &Machine, message: &str) {
    machine.git(&["add", ".beadroll.json"]);
    machine.git(&["commit", "-q", "-m", message]);
    machine.git(&["push", "-q", "origin", "HEAD:main"]);
}

pub(crate) fn remote_kinds(sandbox: &Sandbox) -> Vec<String> {
    let subjects = sandbox.origin_git(["log", "--reverse", "--format=%s", "refs/beads/journal"]);
    subjects
        .split_whitespace()
        .filter(|word| ["claim", "fence", "sync"].contains(word))
        .map(str::to_owned)
        .collect()
}

#[track_caller]
pub(crate) fn assert_claim_recovered(a: &Machine, b: &Machine, key: &str, recovered: &Json) {
    use crate::commands::fixtures::{count, ops};

    assert_eq!(recovered["generation"].as_i64(), Some(1));
    assert_eq!(count(&ops(a, key), "claim"), 1);
    assert_eq!(json_member(&a.show(key), "claim"), recovered);
    b.bead(["sync"]);
    assert_eq!(json_member(&b.show(key), "claim"), recovered);
}

#[track_caller]
pub(crate) fn crash_before_push(command: Invocation<'_>) {
    let run = command.env("BEAD_TEST_CRASH_BEFORE_PUSH", "1").run();
    assert_eq!(run.returncode(), 98, "{}", run.stderr);
}

#[track_caller]
pub(crate) fn crash_after_confirm(command: Invocation<'_>) {
    let run = command.failpoints("ownership.after-confirm=exit(97)").run();
    assert_eq!(run.returncode(), 97, "{}", run.stderr);
}

pub(crate) fn in_locale<'m>(command: Invocation<'m>, locale: &str) -> Invocation<'m> {
    command.env("LC_ALL", locale).env("LANG", locale)
}

pub(crate) fn crashing_after_push<'m>(machine: &'m Machine, args: &[&str]) -> Invocation<'m> {
    machine.cmd(args).env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
}

#[track_caller]
pub(crate) fn crash_after_push(machine: &Machine, args: &[&str]) {
    let run = crashing_after_push(machine, args).run();
    assert_eq!(run.returncode(), 99, "{args:?}: {}", run.stderr);
}

pub(crate) fn pause_at(command: Invocation<'_>, gate: &Gate, point: &str) -> Spawned {
    let mut child = command.failpoints(&gate.at(point)).spawn(ProcessGroup::Own);
    child.wait_for(&gate.ready(), Duration::from_secs(10));
    child
}

pub(crate) fn reject_claim(
    mut claimer: Spawned,
    publish: &Gate,
    winner: &Machine,
    key: &str,
) -> Json {
    let claimed = winner.bead(["claim", key]).expect("the claimed issue");
    publish.open();
    let rejected = claimer.communicate(Duration::from_secs(15));
    assert_eq!(rejected.returncode(), 1, "{}", rejected.stderr);
    assert_eq!(code(&rejected), "ALREADY_CLAIMED", "{}", rejected.stderr);
    json_member(&claimed[0], "claim").clone()
}

pub(crate) fn resume_json(mut reader: Spawned, read: &Gate) -> Json {
    read.open();
    reader.communicate(Duration::from_secs(10)).assert_json()
}

fn ending_in(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    match files_ending(dir, suffix) {
        Ok(paths) => paths,
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("{}: {error}", dir.display()),
    }
}

pub(crate) fn pending_receipts(machine: &Machine) -> Vec<PathBuf> {
    ending_in(&machine.store().join("pending"), ".command")
}

pub(crate) fn confirmed_attempts(machine: &Machine) -> Vec<PathBuf> {
    ending_in(&machine.store().join("events"), "")
        .into_iter()
        .flat_map(|replica| ending_in(&replica.join("claims"), ".json"))
        .collect()
}

pub(crate) fn pending_attempts(machine: &Machine) -> Vec<PathBuf> {
    ending_in(&machine.store().join("pending"), ".json")
}

pub(crate) fn pending_ids(machine: &Machine) -> Vec<String> {
    let mut ids = Vec::new();
    for path in pending_attempts(machine) {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let event = parse_json(line)
                .unwrap_or_else(|error| panic!("{}: {error}: {line}", path.display()));
            ids.push(event["id"].as_str().expect("an event id").to_owned());
        }
    }
    ids
}

pub(crate) fn beads_record_of(key: &str, title: &str, kind: &str, deps: &[(&str, &str)]) -> Json {
    let mut record = json!({
        "id": key,
        "title": title,
        "status": "open",
        "priority": 2,
        "issue_type": kind,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "created_by": "seed",
    });
    if let (false, Json::Object(members)) = (deps.is_empty(), &mut record) {
        let dependencies: Vec<Json> = deps
            .iter()
            .map(|&(target, dep_kind)| {
                json!({"issue_id": key, "depends_on_id": target, "type": dep_kind})
            })
            .collect();
        members.insert("dependencies".into(), Json::Array(dependencies));
    }
    record
}

pub(crate) fn beads_record(key: &str, title: &str, deps: &[(&str, &str)]) -> Json {
    beads_record_of(key, title, "task", deps)
}

pub(crate) fn blocking_record(key: &str, depends_on: &[&str]) -> Json {
    let deps: Vec<(&str, &str)> = depends_on
        .iter()
        .map(|&target| (target, "blocks"))
        .collect();
    beads_record(key, &key.to_uppercase(), &deps)
}

pub(crate) fn edges(machine: &Machine, key: &str) -> Vec<(String, String)> {
    let shown = machine.show(key);
    let text = |dependency: &Json, name: &str| {
        dependency
            .get(name)
            .and_then(Json::as_str)
            .unwrap_or_else(|| panic!("no {name} in {dependency:?}"))
            .to_owned()
    };
    let mut edges: Vec<(String, String)> =
        shown.get("dependencies").map_or_else(Vec::new, |deps| {
            let deps = deps
                .as_array()
                .unwrap_or_else(|| panic!("dependencies that are not a list: {shown:?}"));
            deps.iter()
                .map(|d| (text(d, "id"), text(d, "dependency_type")))
                .collect()
        });
    edges.sort();
    edges
}

pub(crate) fn info_in(machine: &Machine, cwd: Option<&Path>) -> Json {
    let mut invocation = machine.cmd(["info", "--json"]);
    if let Some(cwd) = cwd {
        invocation = invocation.cwd(cwd);
    }
    invocation.run().assert_json()
}
