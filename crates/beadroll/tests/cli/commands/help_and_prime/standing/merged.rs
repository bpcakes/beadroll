//! Which open issues `prime` calls merged into the default branch, and which it leaves unsaid.

use super::{HELD, MERGED, g, ids, issue, line, machine, merge, on, prime, release, work};

/// An issue worked on a branch that a merge commit then brought into the default branch, and
/// that nobody closed, is named with its branch and what to do, to whoever may close it: nobody
/// holds it, or the reader does. Closing it ends the reminder.
#[test]
fn prime_names_work_a_merge_commit_brought_into_the_default_branch() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = issue(&a, "merged and left open");
    let commit = work(&a, "old", &key, "chore/merged");
    release(&a, "old", &key, "chore/merged");
    let before = prime(&a, "new");
    assert_eq!(line(&before.stdout, MERGED), None, "{}", before.stdout);
    merge(&a, "chore/merged");
    let primed = prime(&a, "new");
    let merged = line(&primed.stdout, MERGED).expect("a line for merged work");
    let wanted =
        format!("{key} (chore/merged). Verify and close: bead close ID -r \"what was done\".");
    assert_eq!(merged, wanted);
    let document = on(&a, "new", &["prime"]).unwrap();
    let row = &document["merged_not_closed"][0];
    assert_eq!(row["id"].as_str(), Some(key.as_str()));
    assert_eq!(row["branch"].as_str(), Some("chore/merged"));
    assert_eq!(row["commit"].as_str(), Some(commit.as_str()));
    // claimed where the work was made, it is the reader's, and still to verify and close
    g(&a, &["checkout", "-q", "chore/merged"]);
    on(&a, "new", &["claim", &key]);
    g(&a, &["checkout", "-q", "main"]);
    let holding = prime(&a, "new");
    assert!(holding.stdout.contains(&format!("1 held by you ({key})")));
    assert!(line(&holding.stdout, MERGED).is_some_and(|said| said.contains(&key)));
    on(&a, "new", &["close", &key, "-r", "merged"]);
    let closed = prime(&a, "new");
    assert_eq!(line(&closed.stdout, MERGED), None, "{}", closed.stdout);
}

/// An issue another thread of the agent holds whose work is merged is said once: among what the
/// other threads hold, marked merged, with what to do about it.
#[test]
fn an_issue_held_by_another_thread_and_merged_is_named_once() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = issue(&a, "held and merged");
    work(&a, "old", &key, "fix/merged");
    merge(&a, "fix/merged");
    let primed = prime(&a, "new");
    let held = line(&primed.stdout, HELD).expect("a line for other threads");
    assert!(
        held.starts_with(&format!("{key} (fix/merged, merged, idle ")),
        "{held}"
    );
    assert!(held.ends_with("take it over, verify, close."), "{held}");
    assert_eq!(line(&primed.stdout, MERGED), None, "{}", primed.stdout);
    let document = on(&a, "new", &["prime"]).unwrap();
    let row = &document["held_by_other_threads"][0];
    assert_eq!(row["merged"].as_bool(), Some(true));
    assert_eq!(ids(&document, "merged_not_closed"), [key]);
}

/// Work on one branch, then a single note and a release from the branch it went out on: that
/// branch is recorded at one commit only, and once a merge commit brings that commit in the issue
/// is named, as one left open after its pull request merged is.
#[test]
fn work_noted_once_from_the_branch_that_was_merged_is_named() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    g(&a, &["checkout", "-q", "-b", "worktree/first", "main"]);
    let key = issue(&a, "worked in a worktree, sent out from another branch");
    on(&a, "old", &["claim", &key]);
    g(&a, &["checkout", "-q", "-b", "chore/sent-out", "main"]);
    g(&a, &["commit", "-q", "--allow-empty", "-m", "the work"]);
    let commit = g(&a, &["rev-parse", "HEAD"]);
    on(
        &a,
        "old",
        &["comments", "add", &key, "Opened the pull request"],
    );
    on(&a, "old", &["release", &key]);
    g(&a, &["checkout", "-q", "main"]);
    let before = prime(&a, "new");
    assert_eq!(line(&before.stdout, MERGED), None, "{}", before.stdout);
    merge(&a, "chore/sent-out");
    let primed = prime(&a, "new");
    let merged = line(&primed.stdout, MERGED).expect("a line for merged work");
    assert!(
        merged.starts_with(&format!("{key} (chore/sent-out). ")),
        "{merged}"
    );
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), [key]);
    let row = &document["merged_not_closed"][0];
    assert_eq!(row["commit"].as_str(), Some(commit.as_str()));
}

/// Claimed where the branch began, committed to, and released from the new commit without a word:
/// the branch moved while its holder was on it, and once a merge commit brings that commit in the
/// issue is named.
#[test]
fn work_claimed_where_its_branch_began_and_released_after_a_commit_is_named() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = issue(&a, "claimed, committed to, released");
    g(&a, &["checkout", "-q", "-b", "fix/quiet", "main"]);
    on(&a, "old", &["claim", &key]);
    g(&a, &["commit", "-q", "--allow-empty", "-m", "the work"]);
    let commit = g(&a, &["rev-parse", "HEAD"]);
    release(&a, "old", &key, "fix/quiet");
    let before = prime(&a, "new");
    assert_eq!(line(&before.stdout, MERGED), None, "{}", before.stdout);
    merge(&a, "fix/quiet");
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), [key]);
    let row = &document["merged_not_closed"][0];
    assert_eq!(row["commit"].as_str(), Some(commit.as_str()));
}

/// The same with an offline claim: once released it is no one's, and its work merged is named.
#[test]
fn work_claimed_offline_and_released_after_a_commit_is_named() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = issue(&a, "claimed offline, committed to, released");
    g(&a, &["checkout", "-q", "-b", "fix/offline", "main"]);
    on(&a, "old", &["claim", &key, "--offline"]);
    g(&a, &["commit", "-q", "--allow-empty", "-m", "the work"]);
    release(&a, "old", &key, "fix/offline");
    merge(&a, "fix/offline");
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), [key]);
}

/// A branch just created off the default branch records the default branch's own commit, which
/// stays the default branch's own however other branches are merged afterwards: an issue claimed
/// or commented on from such a branch is never called merged, nor is one whose branch only
/// followed the default branch.
#[test]
fn a_branch_just_created_off_the_default_branch_is_never_called_merged() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let (claimed, noted, following, other) = (
        issue(&a, "claimed"),
        issue(&a, "claimed and commented on"),
        issue(&a, "following"),
        issue(&a, "other"),
    );
    g(&a, &["checkout", "-q", "-b", "claimed", "main"]);
    on(&a, "new", &["claim", &claimed]);
    for (key, branch) in [(&noted, "noted"), (&following, "following")] {
        g(&a, &["checkout", "-q", "-b", branch, "main"]);
        on(&a, "new", &["claim", key]);
        on(&a, "new", &["comments", "add", key, "starting"]);
    }
    // the default branch moves on, and the last branch follows it before anything is committed
    g(&a, &["checkout", "-q", "main"]);
    g(&a, &["commit", "-q", "--allow-empty", "-m", "on main"]);
    g(&a, &["checkout", "-q", "following"]);
    g(&a, &["merge", "-q", "--ff-only", "main"]);
    on(&a, "new", &["comments", "add", &following, "caught up"]);
    g(&a, &["checkout", "-q", "main"]);
    // another branch is worked on and merged with a merge commit: it alone is named
    work(&a, "new", &other, "other");
    merge(&a, "other");
    g(&a, &["push", "-q", "origin", "main"]);
    let primed = prime(&a, "new");
    let merged = line(&primed.stdout, MERGED).expect("a line for merged work");
    assert!(
        merged.starts_with(&format!("{other} (other). ")),
        "{merged}"
    );
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), [other]);
}

/// What anyone did to an issue from a branch that works on something else is not the issue's
/// work: one commented on or given a priority there by someone who never held it, one whose
/// holder was never there, and one filed there are not called merged when that branch is.
#[test]
fn an_issue_only_touched_from_a_branch_by_someone_who_never_held_it_is_not_called_merged() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let (worked, noted, triaged, held) = (
        issue(&a, "worked on the branch"),
        issue(&a, "commented on from the branch"),
        issue(&a, "given a priority from the branch"),
        issue(&a, "held by someone who was never on the branch"),
    );
    on(&a, "new", &["claim", &held]);
    g(&a, &["checkout", "-q", "-b", "feat/work", "main"]);
    on(&a, "old", &["claim", &worked]);
    g(&a, &["commit", "-q", "--allow-empty", "-m", "the work"]);
    on(&a, "old", &["comments", "add", &worked, "progress"]);
    on(&a, "old", &["comments", "add", &noted, "seen while here"]);
    on(&a, "old", &["update", &triaged, "--priority", "1"]);
    on(&a, "old", &["comments", "add", &held, "related"]);
    let filed = issue(&a, "filed from the branch");
    g(&a, &["checkout", "-q", "main"]);
    merge(&a, "feat/work");
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), [worked.as_str()]);
    for key in [&noted, &triaged, &held, &filed] {
        let shown = on(&a, "new", &["show", key]).unwrap();
        let place = &shown[0]["where"]["branch"];
        assert_eq!(place.as_str(), Some("feat/work"), "{key}");
    }
}

/// A known imprecision, pinned so that changing it is a decision: a branch created from another
/// branch, not from the default one, records that branch's commit, and an issue claimed there
/// before the branch has a commit of its own is named once the other branch is merged. The line
/// says to verify, and the first event made after a commit on the branch ends it.
#[test]
fn an_issue_claimed_on_a_branch_stacked_on_a_merged_one_is_named_until_its_branch_moves() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let (base, stacked) = (issue(&a, "base"), issue(&a, "stacked"));
    work(&a, "new", &base, "base");
    g(&a, &["checkout", "-q", "-b", "stacked", "base"]);
    on(&a, "new", &["claim", &stacked]);
    g(&a, &["checkout", "-q", "main"]);
    merge(&a, "base");
    let mut both = vec![base.clone(), stacked.clone()];
    both.sort();
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), both);
    g(&a, &["checkout", "-q", "stacked"]);
    g(&a, &["commit", "-q", "--allow-empty", "-m", "its own work"]);
    on(&a, "new", &["comments", "add", &stacked, "started"]);
    g(&a, &["checkout", "-q", "main"]);
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), [base]);
}

/// A known imprecision, pinned so that changing it is a decision: a merge made the other way
/// round, with the default branch's old tip as its second parent, takes that commit off the
/// first-parent history, and an issue claimed on a branch just created from it is then named.
#[test]
fn an_issue_claimed_at_a_default_branch_tip_a_merge_made_a_second_parent_is_named() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = issue(&a, "claimed on a branch just created");
    g(&a, &["commit", "-q", "--allow-empty", "-m", "on main"]);
    g(&a, &["checkout", "-q", "-b", "fresh", "main"]);
    on(&a, "new", &["claim", &key]);
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), Vec::<String>::new());
    g(&a, &["checkout", "-q", "-b", "other", "origin/main"]);
    g(&a, &["commit", "-q", "--allow-empty", "-m", "elsewhere"]);
    g(&a, &["merge", "-q", "--no-ff", "-m", "merge", "main"]);
    g(&a, &["branch", "-f", "main", "other"]);
    g(&a, &["push", "-q", "origin", "main"]);
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), [key]);
}

/// An issue last worked on the default branch is not called merged into it, even where history
/// was rewritten so that its commit came in through a merge; the same commit recorded on another
/// branch is, until an event made on the default branch becomes the last place it was worked on.
#[test]
fn an_issue_last_worked_on_the_default_branch_is_not_called_merged() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let (on_main, on_twin) = (issue(&a, "on main"), issue(&a, "on twin"));
    on(&a, "new", &["claim", &on_main]);
    g(&a, &["checkout", "-q", "-b", "twin"]);
    on(&a, "new", &["claim", &on_twin]);
    g(&a, &["checkout", "-q", "main"]);
    g(&a, &["commit", "-q", "--allow-empty", "-m", "made on main"]);
    on(&a, "new", &["comments", "add", &on_main, "committed"]);
    g(&a, &["checkout", "-q", "twin"]);
    g(&a, &["merge", "-q", "--ff-only", "main"]);
    on(&a, "new", &["comments", "add", &on_twin, "the same commit"]);
    // another line of history takes main's commit in as a merge's second parent, and becomes main
    g(&a, &["checkout", "-q", "-b", "other", "origin/main"]);
    g(
        &a,
        &["commit", "-q", "--allow-empty", "-m", "made elsewhere"],
    );
    g(&a, &["merge", "-q", "--no-ff", "-m", "merge", "main"]);
    g(&a, &["branch", "-f", "main", "other"]);
    g(&a, &["push", "-q", "origin", "main"]);
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), [on_twin.as_str()]);
    g(&a, &["checkout", "-q", "main"]);
    on(&a, "new", &["comments", "add", &on_twin, "not done yet"]);
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), Vec::<String>::new());
}

/// Work that reached the default branch without a merge commit is left unsaid rather than
/// guessed at: fast-forwarded, its commits cannot be told from the default branch's own, and
/// squashed, its commits are not there at all.
#[test]
fn work_fast_forwarded_or_squashed_is_left_unsaid() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let (forwarded, squashed) = (issue(&a, "forwarded"), issue(&a, "squashed"));
    work(&a, "new", &squashed, "squashed");
    g(&a, &["merge", "-q", "--squash", "squashed"]);
    g(&a, &["commit", "-q", "--allow-empty", "-m", "squashed"]);
    work(&a, "new", &forwarded, "forwarded");
    g(&a, &["merge", "-q", "--ff-only", "forwarded"]);
    let primed = prime(&a, "new");
    assert_eq!(line(&primed.stdout, MERGED), None, "{}", primed.stdout);
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), Vec::<String>::new());
}
