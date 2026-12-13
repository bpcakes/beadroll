mod trees;

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use beadroll_core::id::ReplicaId;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_git::Oid;
use beadroll_store::{Workspace, claim_files, memo_path, relative, replica_id, segment_files};
use beadroll_sync::{Error, Link, PublishMode, PushOutcome, locked, writing};
use beadroll_test_support::{Machine, Sandbox, git, loose_object};

use crate::support::{actor, claim_command, open_link, sandbox, workspace};

const MINUTE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug)]
pub(crate) enum MemoChange {
    Remove,
    Corrupt,
    CorruptAttempt,
    Older(Duration),
    Newer(Duration),
}

impl MemoChange {
    pub(crate) fn apply(self, ws: &Workspace) {
        let memo = memo_path(ws);
        let set_time = |time| {
            OpenOptions::new()
                .write(true)
                .open(&memo)
                .expect("a memo")
                .set_modified(time)
                .expect("the memo's time");
        };
        match self {
            Self::Remove => std::fs::remove_file(&memo).expect("a memo"),
            Self::Older(age) => set_time(SystemTime::now() - age),
            Self::Newer(ahead) => set_time(SystemTime::now() + ahead),
            Self::Corrupt => {
                std::fs::write(&memo, b"bead journal memo 1\nnot a record").expect("a memo")
            }
            Self::CorruptAttempt => {
                let mut text = std::fs::read_to_string(&memo).expect("a memo");
                let at = text.find("/claims/").expect("an attempt file in the memo");
                let field = text[at..].find('\0').expect("a record") + 1;
                text.insert(at + field, 'x');
                std::fs::write(&memo, text).expect("a memo");
            }
        }
    }
}

struct Round {
    hashed: Vec<String>,
    forks: Vec<String>,
    tree: String,
    reused_trees: Vec<String>,
}

fn merge_then<T>(
    ws: &Workspace,
    link: &mut Link<'_>,
    after: impl FnOnce(&mut Link<'_>, Option<&Oid>) -> Result<T, Error>,
) -> T {
    let tip = link.fetch().expect("a fetch");
    locked(ws, || {
        link.merge(tip.as_ref())?;
        after(link, tip.as_ref())
    })
    .expect("a round")
}

fn publish_sync(link: &mut Link<'_>, tip: Option<&Oid>) -> Result<(), Error> {
    let outcome = link.publish(tip, "sync", None, PublishMode::IfChanged)?;
    assert_eq!(outcome, PushOutcome::Ok);
    Ok(())
}

fn round(ws: &Workspace, origin: &Path) -> Round {
    let mut link = open_link(ws, origin);
    merge_then(ws, &mut link, publish_sync);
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

fn settled_round(ws: &Workspace, origin: &Path) -> Round {
    MemoChange::Newer(MINUTE).apply(ws);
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
        let issue = tx.state()?.resolve(key).map(|issue| issue.uid());
        let mut data = Object::new();
        data.insert("text".into(), Value::from(text));
        tx.emit(OpName::Comment, issue, data, None)?;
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
    let a = Machine::new(sandbox, "a").initialized("ex");
    let key = a.create("x");
    let b = Machine::new(sandbox, "b").synced();
    b.bead(["create", "from b"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    round(&ws, sandbox.origin());
    Setup { a, ws, key, b }
}

fn claimed(sandbox: &Sandbox) -> Setup {
    let setup = set_up(sandbox);
    claim_command(&setup.ws, &actor(&setup.a), &setup.key).expect("a claim");
    setup
}

fn own_segment(ws: &Workspace, n: u32) -> String {
    let me = own_machine(ws);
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

    MemoChange::Remove.apply(&ws);
    let missing = round(&ws, origin);
    assert_eq!(
        (missing.hashed, missing.tree),
        (all.clone(), quiet.tree.clone())
    );

    MemoChange::Corrupt.apply(&ws);
    assert_eq!(round(&ws, origin).hashed, all, "an unreadable memo");
    assert_eq!(
        settled_round(&ws, origin).hashed,
        Vec::<String>::new(),
        "written again"
    );

    MemoChange::Remove.apply(&ws);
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
    check_repair(&ws, origin, &foreign, &quiet);
}

#[test]
fn an_attempt_the_merge_replaces_is_known_by_its_new_identity() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { ws, .. } = claimed(&sandbox);
    let attempt = relative(&ws, &claim_files(&ws).expect("the attempt files")[0]);
    let quiet = settled_round(&ws, origin);
    assert_eq!(quiet.hashed, [attempt.as_str()]);

    check_repair(&ws, origin, &attempt, &quiet);
    assert_eq!(settled_round(&ws, origin).hashed, Vec::<String>::new());
}

fn check_repair(ws: &Workspace, origin: &Path, path: &str, quiet: &Round) {
    let file = ws.dir.join(path);
    let mut bytes = std::fs::read(&file).expect("a journal file");
    let at = bytes.iter().position(|b| *b == b'{').expect("a record");
    bytes[at] = b'[';
    std::fs::write(&file, &bytes).expect("damage");
    let damaged = settled_round(ws, origin);
    assert_eq!(damaged.forks, [path]);
    assert_eq!(damaged.hashed, [path], "the damaged copy, once");
    assert_eq!(damaged.tree, quiet.tree, "the published copy is back");
}

#[test]
fn a_memo_written_before_a_file_says_nothing_of_it() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { ws, .. } = set_up(&sandbox);
    let all = journal_files(&ws);
    let quiet = settled_round(&ws, origin);
    assert_eq!(quiet.hashed, Vec::<String>::new(), "every file settled");

    MemoChange::Older(MINUTE).apply(&ws);
    let racy = round(&ws, origin);
    assert_eq!(racy.hashed, all, "a memo older than the files it names");
    assert_eq!(racy.tree, quiet.tree, "the tree hashing every file makes");
    assert_eq!(
        settled_round(&ws, origin).hashed,
        Vec::<String>::new(),
        "written again, after them"
    );
}

fn own_machine(ws: &Workspace) -> ReplicaId {
    replica_id(&ws.settings)
        .expect("an identity")
        .expect("this machine's identity")
}

fn blob_id(ws: &Workspace, path: &str) -> String {
    git(
        ["hash-object", ws.dir.join(path).to_str().expect("UTF-8")],
        None,
    )
    .trim()
    .to_owned()
}

#[test]
fn a_remembered_blob_sync_git_lost_is_hashed_again() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { a, ws, key, .. } = set_up(&sandbox);
    comment(&ws, &a, &key, "unpublished");
    let first = own_segment(&ws, 1);
    MemoChange::Newer(MINUTE).apply(&ws);
    let mut link = open_link(&ws, origin);
    let tip = link.fetch().expect("a fetch");
    locked(&ws, || link.merge(tip.as_ref())).expect("a merge");
    assert_eq!(link.hashed, [first.as_str()]);
    drop(link);
    let sync_git = ws.dir.join("sync.git");
    let blob = blob_id(&ws, &first);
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
    assert!(has(&blob), "the merge wrote it");
    let sync_dir = sync_git.to_str().expect("UTF-8");
    git(
        ["--git-dir", sync_dir, "gc", "--prune=now", "--quiet"],
        None,
    );
    assert!(!has(&blob), "the gc dropped it");
    let after = settled_round(&ws, origin);
    assert_eq!(after.hashed, [first.as_str()]);
    assert!(has(&blob));
}

#[test]
fn a_published_blob_sync_git_lost_is_made_again() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { ws, .. } = set_up(&sandbox);
    let quiet = round(&ws, origin);
    let first = own_segment(&ws, 1);
    let blob = blob_id(&ws, &first);
    let loose = loose_object(&ws.dir.join("sync.git"), &blob);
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
