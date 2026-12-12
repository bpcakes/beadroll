mod trees;

use std::fs::{FileTimes, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_store::{
    Endpoint, Workspace, claim_files, memo_path, relative, replica_id, segment_files,
};
use beadroll_sync::{Error, Link, PublishMode, PushOutcome, locked, writing};
use beadroll_test_support::{Machine, Sandbox, git};

use crate::support::{actor, claim_command, sandbox, workspace};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimeDirection {
    Earlier,
    Later,
}

struct Round {
    hashed: Vec<String>,
    forks: Vec<String>,
    tree: String,
    reused_trees: Vec<String>,
}

fn round(ws: &Workspace, origin: &Path) -> Round {
    let mut link = Link::new(ws, &Endpoint::at(origin).unwrap()).expect("a link");
    let tip = link.fetch().expect("a fetch");
    let outcome = locked(ws, || -> Result<PushOutcome, Error> {
        link.merge(tip.as_deref())?;
        link.publish(tip.as_deref(), "sync", &[], PublishMode::IfChanged)
    })
    .expect("a round");
    assert_eq!(outcome, PushOutcome::Ok);
    let commit = link.last_commit.clone().expect("the remote's head");
    let origin = origin.to_str().expect("a path in UTF-8");
    let spec = format!("{commit}^{{tree}}");
    let tree = git(["--git-dir", origin, "rev-parse", spec.as_str()], None);
    Round {
        hashed: link.hashed.clone(),
        forks: link.forks.clone(),
        tree: tree.trim().to_owned(),
        reused_trees: link.reused_trees.clone(),
    }
}

fn memo_time(ws: &Workspace, from_now: Duration, later: TimeDirection) {
    let file = OpenOptions::new()
        .write(true)
        .open(memo_path(ws))
        .expect("a memo to set the time of");
    let now = SystemTime::now();
    let moment = if later == TimeDirection::Later {
        now + from_now
    } else {
        now - from_now
    };
    file.set_times(FileTimes::new().set_modified(moment))
        .expect("the memo's time");
}

fn settled_round(ws: &Workspace, origin: &Path) -> Round {
    memo_time(ws, Duration::from_secs(60), TimeDirection::Later);
    round(ws, origin)
}

fn journal_files(ws: &Workspace) -> Vec<String> {
    let mut files = segment_files(ws).expect("the segments");
    files.extend(claim_files(ws).expect("the attempt files").iter().cloned());
    files.iter().map(|file| relative(ws, file)).collect()
}

fn same_tree_without_memo(ws: &Workspace, origin: &Path, with_memo: &Round) {
    std::fs::remove_file(memo_path(ws)).expect("a memo to remove");
    let full = round(ws, origin);
    assert_eq!(full.hashed, journal_files(ws), "every file, once");
    assert_eq!(
        full.tree, with_memo.tree,
        "the tree hashing every file makes"
    );
}

fn comment(ws: &Workspace, machine: &Machine, key: &str, text: &str) {
    writing(ws, &actor(machine), |tx| -> Result<(), Error> {
        let issue = tx
            .state()?
            .resolve(key)
            .map(|issue| issue.uid().to_string());
        let mut data = Object::new();
        data.insert("text".into(), Value::from(text));
        tx.emit(OpName::Comment, issue.as_deref(), data, None)?;
        Ok(())
    })
    .expect("a comment");
}

struct Setup {
    a: Machine,
    ws: Workspace,
    key: String,
    b: Machine,
}

fn set_up(sandbox: &Sandbox) -> Setup {
    let a = Machine::new(sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "x"]).expect("a create");
    let key = created["id"].as_str().expect("a key").to_owned();
    let b = Machine::new(sandbox, "b");
    b.bead(["sync"]);
    b.bead(["create", "from b"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    round(&ws, sandbox.origin());
    Setup { a, ws, key, b }
}

fn own_segment(ws: &Workspace, n: u32) -> String {
    let me = replica_id(&ws.settings)
        .expect("an identity")
        .expect("this machine's identity");
    format!("events/{me}/{n:06}.jsonl")
}

#[test]
fn a_publish_hashes_only_what_changed_across_a_rotation_a_repaired_tail_and_a_claim() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { a, ws, key, b } = set_up(&sandbox);
    let rotating = workspace(&a, origin, &[("BEAD_ROTATE_BYTES", "1")]);
    let (first, second) = (own_segment(&ws, 1), own_segment(&ws, 2));
    assert_eq!(settled_round(&ws, origin).hashed, Vec::<String>::new());

    b.bead(["create", "more from b"]);
    let extended = settled_round(&ws, origin);
    assert_eq!(extended.hashed, Vec::<String>::new(), "b's segment came in");
    same_tree_without_memo(&ws, origin, &extended);

    comment(&ws, &a, &key, "one");
    let appended = settled_round(&ws, origin);
    assert_eq!(appended.hashed, [first.as_str()]);
    same_tree_without_memo(&ws, origin, &appended);

    comment(&rotating, &a, &key, "two");
    assert!(ws.dir.join(&second).exists(), "the journal rotated");
    let rotated = settled_round(&ws, origin);
    assert_eq!(
        rotated.hashed,
        [second.as_str()],
        "the full segment is remembered"
    );
    same_tree_without_memo(&ws, origin, &rotated);
    comment(&ws, &a, &key, "three");
    assert_eq!(settled_round(&ws, origin).hashed, [second.as_str()]);

    let full = ws.dir.join(&first);
    let mut torn = OpenOptions::new()
        .append(true)
        .open(&full)
        .expect("the full segment");
    torn.write_all(b"{\"v\": 1, \"id").expect("a torn line");
    drop(torn);
    let repaired = settled_round(&ws, origin);
    assert_eq!(repaired.hashed, [first.as_str()]);
    same_tree_without_memo(&ws, origin, &repaired);

    claim_command(&ws, &actor(&a), &key).expect("a claim");
    let attempts: Vec<String> = claim_files(&ws)
        .expect("the attempt files")
        .iter()
        .map(|file| relative(&ws, file))
        .collect();
    assert_eq!(attempts.len(), 1, "{attempts:?}");
    let claimed = settled_round(&ws, origin);
    assert_eq!(claimed.hashed, attempts);
    same_tree_without_memo(&ws, origin, &claimed);
    assert_eq!(settled_round(&ws, origin).hashed, Vec::<String>::new());
}

#[test]
fn a_memo_that_is_missing_stale_or_unreadable_is_not_trusted() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { ws, .. } = set_up(&sandbox);
    let quiet = settled_round(&ws, origin);
    assert_eq!(quiet.hashed, Vec::<String>::new());
    let all = journal_files(&ws);
    let memo = memo_path(&ws);

    std::fs::remove_file(&memo).expect("a memo");
    let missing = round(&ws, origin);
    assert_eq!(
        (missing.hashed, missing.tree),
        (all.clone(), quiet.tree.clone())
    );

    std::fs::write(&memo, b"bead journal memo 1\nnot a record").expect("a memo");
    assert_eq!(round(&ws, origin).hashed, all, "an unreadable memo");
    assert_eq!(
        settled_round(&ws, origin).hashed,
        Vec::<String>::new(),
        "written again"
    );

    std::fs::remove_file(&memo).expect("a memo");
    std::fs::create_dir(&memo).expect("a directory where the memo goes");
    for _ in 0..2 {
        let blocked = round(&ws, origin);
        assert_eq!(
            (blocked.hashed, blocked.tree),
            (all.clone(), quiet.tree.clone())
        );
    }
    std::fs::remove_dir(&memo).expect("the directory");
    round(&ws, origin);

    let text = String::from_utf8(std::fs::read(&memo).expect("a memo")).expect("text");
    let blobs: Vec<&str> = text
        .lines()
        .filter_map(|line| line.rsplit(' ').next())
        .filter(|blob| blob.len() == 40)
        .collect();
    let (one, two) = (blobs[0].to_owned(), blobs[1].to_owned());
    assert_ne!(one, two);
    let swapped = text
        .replace(&one, "-swap-")
        .replace(&two, &one)
        .replace("-swap-", &two);
    std::fs::write(&memo, swapped).expect("a memo");
    let exchanged = settled_round(&ws, origin);
    assert_eq!(exchanged.hashed, all[..2].to_vec());
    assert_eq!(exchanged.tree, quiet.tree);

    let foreign = all
        .iter()
        .find(|path| !path.starts_with(&format!("events/{}", own_machine(&ws))))
        .expect("b's segment")
        .clone();
    let file = ws.dir.join(&foreign);
    let mut bytes = std::fs::read(&file).expect("b's segment");
    let at = bytes.iter().position(|b| *b == b'{').expect("a record");
    bytes[at] = b'[';
    std::fs::write(&file, &bytes).expect("damage");
    let damaged = settled_round(&ws, origin);
    assert_eq!(damaged.hashed, [foreign.as_str()]);
    assert_eq!(damaged.forks, [foreign.as_str()]);
    assert_eq!(damaged.tree, quiet.tree, "the published copy is back");
}

#[test]
fn an_attempt_the_merge_replaces_is_known_by_its_new_identity() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { a, ws, key, .. } = set_up(&sandbox);
    claim_command(&ws, &actor(&a), &key).expect("a claim");
    let attempt = relative(&ws, &claim_files(&ws).expect("the attempt files")[0]);
    let quiet = settled_round(&ws, origin);
    assert_eq!(quiet.hashed, [attempt.as_str()]);

    let file = ws.dir.join(&attempt);
    let mut bytes = std::fs::read(&file).expect("the attempt file");
    let at = bytes.iter().position(|b| *b == b'{').expect("a record");
    bytes[at] = b'[';
    std::fs::write(&file, &bytes).expect("damage");
    let damaged = settled_round(&ws, origin);
    assert_eq!(damaged.forks, [attempt.as_str()]);
    assert_eq!(damaged.hashed, [attempt.as_str()], "the damaged copy, once");
    assert_eq!(damaged.tree, quiet.tree, "the published copy is back");
    assert_eq!(settled_round(&ws, origin).hashed, Vec::<String>::new());
}

#[test]
fn a_memo_written_before_a_file_says_nothing_of_it() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { ws, .. } = set_up(&sandbox);
    let all = journal_files(&ws);
    let quiet = settled_round(&ws, origin);
    assert_eq!(quiet.hashed, Vec::<String>::new(), "every file settled");

    memo_time(&ws, Duration::from_secs(60), TimeDirection::Earlier);
    let racy = round(&ws, origin);
    assert_eq!(racy.hashed, all, "a memo older than the files it names");
    assert_eq!(racy.tree, quiet.tree, "the tree hashing every file makes");
    assert_eq!(
        settled_round(&ws, origin).hashed,
        Vec::<String>::new(),
        "written again, after them"
    );
}

fn own_machine(ws: &Workspace) -> String {
    replica_id(&ws.settings)
        .expect("an identity")
        .expect("this machine's identity")
}

#[test]
fn a_remembered_blob_sync_git_lost_is_hashed_again() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { a, ws, key, .. } = set_up(&sandbox);
    comment(&ws, &a, &key, "unpublished");
    let first = own_segment(&ws, 1);
    memo_time(&ws, Duration::from_secs(60), TimeDirection::Later);
    let mut link = Link::new(&ws, &Endpoint::at(origin).unwrap()).expect("a link");
    let tip = link.fetch().expect("a fetch");
    locked(&ws, || link.merge(tip.as_deref())).expect("a merge");
    assert_eq!(link.hashed, [first.as_str()]);
    drop(link);
    let sync_git = ws.dir.join("sync.git");
    let blob = git(
        ["hash-object", ws.dir.join(&first).to_str().expect("UTF-8")],
        None,
    );
    let blob = blob.trim();
    let has = |blob: &str| {
        beadroll_test_support::git_command()
            .arg("--git-dir")
            .arg(&sync_git)
            .args(["cat-file", "-e", blob])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git runs")
            .success()
    };
    assert!(has(blob), "the merge wrote it");
    let sync_dir = sync_git.to_str().expect("UTF-8");
    git(
        ["--git-dir", sync_dir, "gc", "--prune=now", "--quiet"],
        None,
    );
    assert!(!has(blob), "the gc dropped it");
    let after = settled_round(&ws, origin);
    assert_eq!(after.hashed, [first.as_str()]);
    assert!(has(blob));
}

#[test]
fn a_published_blob_sync_git_lost_is_made_again() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { ws, .. } = set_up(&sandbox);
    let quiet = round(&ws, origin);
    let first = own_segment(&ws, 1);
    let blob = git(
        ["hash-object", ws.dir.join(&first).to_str().expect("UTF-8")],
        None,
    );
    let blob = blob.trim();
    let loose = ws
        .dir
        .join("sync.git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    assert!(loose.exists(), "a's own blob is loose in its sync.git");
    std::fs::remove_file(&loose).expect("the loose object");
    let healed = round(&ws, origin);
    assert_eq!(
        healed.hashed,
        journal_files(&ws),
        "every file, hashed again"
    );
    assert_eq!(healed.tree, quiet.tree);
    assert!(loose.exists(), "made again");
    assert_eq!(settled_round(&ws, origin).hashed, Vec::<String>::new());
}
