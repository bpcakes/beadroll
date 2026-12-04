//! What `prime` says of the tracker beyond its own line: the issues other threads of the reader's
//! agent hold on this machine, and the issues nobody closed whose work a merge commit has brought
//! into the default branch.

use beadroll_test_support::{Json, Machine, Run, Sandbox, git, json_id};

/// How the line that names what other threads hold begins.
const HELD: &str = "Held by other threads of codex on this machine: ";

/// How the line that names merged work begins.
const MERGED: &str = "Merged into the default branch, not closed: ";

/// A machine with a tracker (prefix `ex`), its checkout on `main`.
fn machine(sandbox: &Sandbox, name: &str) -> Machine {
    let machine = Machine::new(sandbox, name);
    machine.bead(["init", "--prefix", "ex"]);
    machine
}

/// `git ARGS` in the machine's checkout, with a committer.
fn g(machine: &Machine, args: &[&str]) -> String {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let args = identity.iter().chain(args);
    git(args, Some(machine.checkout())).trim().to_owned()
}

/// `bead ARGS --json` on `thread`, which must succeed.
fn on(machine: &Machine, thread: &str, args: &[&str]) -> Option<Json> {
    machine.cmd(args).thread(thread).json()
}

/// A new issue's key.
fn issue(machine: &Machine, title: &str) -> String {
    json_id(&machine.bead(["create", title]).unwrap())
}

/// `thread` works on `key` on a new branch off `main`: claims it there, commits, and comments;
/// the checkout is back on `main` afterwards. The commit it made.
fn work(machine: &Machine, thread: &str, key: &str, branch: &str) -> String {
    g(machine, &["checkout", "-q", "-b", branch, "main"]);
    on(machine, thread, &["claim", key]);
    g(machine, &["commit", "-q", "--allow-empty", "-m", branch]);
    on(machine, thread, &["comments", "add", key, "progress"]);
    let commit = g(machine, &["rev-parse", "HEAD"]);
    g(machine, &["checkout", "-q", "main"]);
    commit
}

/// `thread` hands `key` back from `branch`, where it worked on it: an event made on `main` would
/// make `main` the place the issue was last worked on.
fn release(machine: &Machine, thread: &str, key: &str, branch: &str) {
    g(machine, &["checkout", "-q", branch]);
    on(machine, thread, &["release", key]);
    g(machine, &["checkout", "-q", "main"]);
}

/// Merges `branch` into `main` with a merge commit, as a pull request merged that way is.
fn merge(machine: &Machine, branch: &str) {
    g(machine, &["merge", "-q", "--no-ff", "-m", "merge", branch]);
}

/// `bead prime` as `thread` reads it, which must succeed.
fn prime(machine: &Machine, thread: &str) -> Run {
    let primed = machine.cmd(["prime"]).thread(thread).run();
    assert_eq!(primed.returncode(), 0, "{}", primed.stderr);
    primed
}

/// The line of `text` that begins with `start`, without it; `None` when there is none.
fn line<'t>(text: &'t str, start: &str) -> Option<&'t str> {
    text.lines().find_map(|line| line.strip_prefix(start))
}

/// The ids a list of `prime --json` names, sorted.
fn ids(document: &Json, list: &str) -> Vec<String> {
    let rows = document[list].as_array().unwrap();
    let mut ids: Vec<String> = rows.iter().map(json_id).collect();
    ids.sort();
    ids
}

/// A session that starts while an earlier thread of its agent still holds an issue here is told
/// which, on which branch, how long that thread has been idle, and how to continue it.
#[test]
fn prime_names_what_other_threads_of_the_agent_hold_on_this_machine() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = issue(&a, "held by an earlier session");
    work(&a, "old", &key, "feat/earlier");
    let primed = prime(&a, "new");
    assert!(
        primed.stdout.contains("0 held by you."),
        "{}",
        primed.stdout
    );
    let held = line(&primed.stdout, HELD).expect("a line for other threads");
    assert!(
        held.starts_with(&format!("{key} (feat/earlier, idle ")),
        "{held}"
    );
    let takeover = "continue it: bead takeover ID -r \"same task, new session\".";
    assert!(held.ends_with(takeover), "{held}");
    assert_eq!(line(&primed.stdout, MERGED), None, "{}", primed.stdout);
    let document = on(&a, "new", &["prime"]).unwrap();
    let row = &document["held_by_other_threads"][0];
    assert_eq!(row["id"].as_str(), Some(key.as_str()));
    assert_eq!(row["state"].as_str(), Some("confirmed"));
    assert_eq!(row["branch"].as_str(), Some("feat/earlier"));
    assert_eq!(row["merged"].as_bool(), Some(false));
    let owner = row["owner"].as_str().unwrap();
    assert!(owner.starts_with("codex:old@"), "{owner}");
    assert!(document["prime"].as_str().unwrap().contains(HELD));
    // the earlier thread reads its own claim as held by it, and no other thread's
    let own = prime(&a, "old");
    assert!(own.stdout.contains(&format!("1 held by you ({key})")));
    assert_eq!(line(&own.stdout, HELD), None, "{}", own.stdout);
    // once taken over as the line says, it is the reader's
    on(
        &a,
        "new",
        &["takeover", &key, "-r", "same task, new session"],
    );
    let primed = prime(&a, "new");
    assert!(primed.stdout.contains(&format!("1 held by you ({key})")));
    assert_eq!(line(&primed.stdout, HELD), None, "{}", primed.stdout);
}

/// What another agent holds on this machine, or the same agent and thread name on another
/// machine, is someone else's: `claims` lists it, and `prime` does not offer it for takeover.
#[test]
fn prime_does_not_name_what_another_agent_or_another_machine_holds() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let (mine, theirs, elsewhere) = (issue(&a, "one"), issue(&a, "two"), issue(&a, "three"));
    on(&a, "old", &["claim", &mine]);
    let other_agent = a.cmd(["claim", &theirs]).agent("claude").thread("old");
    other_agent.json();
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    on(&b, "old", &["claim", &elsewhere]);
    a.bead(["sync"]);
    let primed = prime(&a, "new");
    let held = line(&primed.stdout, HELD).expect("a line for other threads");
    assert!(held.starts_with(&format!("{mine} (main, idle ")), "{held}");
    assert!(
        !held.contains(&theirs) && !held.contains(&elsewhere),
        "{held}"
    );
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "held_by_other_threads"), [mine]);
}

/// A reader named by `BEAD_ACTOR` is that name on every thread, and is offered no thread's work;
/// a reader without a thread is offered what its agent's threads hold, and holds itself what
/// another threadless session claimed.
#[test]
fn a_named_reader_has_no_other_threads_and_a_threadless_one_has_its_agents() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let (threaded, threadless) = (issue(&a, "one"), issue(&a, "two"));
    on(&a, "old", &["claim", &threaded]);
    on(&a, "", &["claim", &threadless]);
    let named = a
        .cmd(["prime"])
        .thread("new")
        .env("BEAD_ACTOR", "ada")
        .run();
    assert_eq!(named.returncode(), 0, "{}", named.stderr);
    assert!(named.stdout.contains("0 held by you."), "{}", named.stdout);
    assert_eq!(line(&named.stdout, HELD), None, "{}", named.stdout);
    let bare = prime(&a, "");
    let own = format!("1 held by you ({threadless})");
    assert!(bare.stdout.contains(&own), "{}", bare.stdout);
    let held = line(&bare.stdout, HELD).expect("a line for other threads");
    assert!(
        held.starts_with(&format!("{threaded} (main, idle ")),
        "{held}"
    );
    assert!(!held.contains(&threadless), "{held}");
    // and a thread is offered what the threadless session holds
    let held = prime(&a, "new");
    let held = line(&held.stdout, HELD).expect("a line for other threads");
    assert!(
        held.contains(&threaded) && held.contains(&threadless),
        "{held}"
    );
}

/// An offline claim of another thread, on an issue nobody holds, is named as provisional.
#[test]
fn an_offline_claim_of_another_thread_is_named_provisional() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = issue(&a, "claimed offline");
    on(&a, "old", &["claim", &key, "--offline"]);
    let primed = prime(&a, "new");
    let held = line(&primed.stdout, HELD).expect("a line for other threads");
    let wanted = format!("{key} (provisional, main, idle ");
    assert!(held.starts_with(&wanted), "{held}");
    let document = on(&a, "new", &["prime"]).unwrap();
    let state = &document["held_by_other_threads"][0]["state"];
    assert_eq!(state.as_str(), Some("provisional"));
}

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

/// A branch with no commit of its own records commits made elsewhere, and its issue is never
/// called merged: a branch just created, one that only followed the default branch, and one
/// created from another branch that was then merged, whose own issue is named.
#[test]
fn a_branch_with_no_commit_of_its_own_is_never_called_merged() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let (fresh, following, stacked, base) = (
        issue(&a, "fresh"),
        issue(&a, "following"),
        issue(&a, "stacked"),
        issue(&a, "base"),
    );
    for (key, branch) in [(&fresh, "fresh"), (&following, "following")] {
        g(&a, &["checkout", "-q", "-b", branch, "main"]);
        on(&a, "new", &["claim", key]);
        on(&a, "new", &["comments", "add", key, "starting"]);
    }
    // the default branch moves on, and the second branch follows it before anything is committed
    g(&a, &["checkout", "-q", "main"]);
    g(&a, &["commit", "-q", "--allow-empty", "-m", "on main"]);
    g(&a, &["checkout", "-q", "following"]);
    g(&a, &["merge", "-q", "--ff-only", "main"]);
    on(&a, "new", &["comments", "add", &following, "caught up"]);
    g(&a, &["checkout", "-q", "main"]);
    // a branch with a commit, and one made from it with none: the first is merged
    work(&a, "new", &base, "base");
    g(&a, &["checkout", "-q", "-b", "stacked", "base"]);
    on(&a, "new", &["claim", &stacked]);
    on(&a, "new", &["comments", "add", &stacked, "starting"]);
    g(&a, &["checkout", "-q", "main"]);
    merge(&a, "base");
    let primed = prime(&a, "new");
    let merged = line(&primed.stdout, MERGED).expect("a line for merged work");
    assert!(merged.starts_with(&format!("{base} (base). ")), "{merged}");
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(ids(&document, "merged_not_closed"), [base]);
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

/// Each line names five issues and counts the rest with the command that lists them, and
/// `--json` keeps its members and lists every issue of both.
#[test]
fn each_list_names_five_and_counts_the_rest() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let mut worked = Vec::new();
    for at in 0..7 {
        let key = issue(&a, &format!("work {at}"));
        let branch = format!("feat/{at}");
        work(&a, "old", &key, &branch);
        merge(&a, &branch);
        worked.push((key, branch));
    }
    let mut keys: Vec<String> = worked.iter().map(|(key, _)| key.clone()).collect();
    keys.sort();
    let named = |said: &str| keys.iter().filter(|key| said.contains(*key)).count();
    let primed = prime(&a, "new");
    let held = line(&primed.stdout, HELD).expect("a line for other threads");
    assert_eq!(named(held), 5, "{held}");
    assert!(
        held.contains(", and 2 more (bead claims). If one is"),
        "{held}"
    );
    assert_eq!(line(&primed.stdout, MERGED), None, "{}", primed.stdout);
    let document = on(&a, "new", &["prime"]).unwrap();
    let members: Vec<&String> = document.as_object().unwrap().keys().collect();
    let wanted = [
        "prime",
        "actor",
        "held_by_other_threads",
        "merged_not_closed",
    ];
    assert_eq!(members, wanted);
    assert_eq!(ids(&document, "held_by_other_threads"), keys);
    assert_eq!(ids(&document, "merged_not_closed"), keys);
    for (key, branch) in &worked {
        release(&a, "old", key, branch);
    }
    let primed = prime(&a, "new");
    assert_eq!(line(&primed.stdout, HELD), None, "{}", primed.stdout);
    let merged = line(&primed.stdout, MERGED).expect("a line for merged work");
    assert_eq!(named(merged), 5, "{merged}");
    let rest = ", and 2 more (bead prime --json). Verify and close: ";
    assert!(merged.contains(rest), "{merged}");
    let document = on(&a, "new", &["prime"]).unwrap();
    assert_eq!(
        ids(&document, "held_by_other_threads"),
        Vec::<String>::new()
    );
    assert_eq!(ids(&document, "merged_not_closed"), keys);
}

/// `prime` answers from this machine's store and repository: with the remote gone and every
/// fetch, publish and push set to end the run, it names both lists, and no git it starts talks
/// to a remote.
#[test]
fn prime_reads_local_state_and_contacts_no_remote() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let (held, merged) = (issue(&a, "held"), issue(&a, "merged"));
    work(&a, "old", &held, "feat/held");
    work(&a, "old", &merged, "feat/merged");
    release(&a, "old", &merged, "feat/merged");
    merge(&a, "feat/merged");
    std::fs::rename(sandbox.origin(), sandbox.root().join("gone.git")).unwrap();
    let trace = sandbox.root().join("git-trace");
    let primed = (a.cmd(["prime"]).thread("new"))
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result=exit(91);publish.before=exit(92);push.before=exit(93)",
        )
        .env("GIT_TRACE", &trace)
        .run();
    assert_eq!(primed.returncode(), 0, "{}", primed.stderr);
    assert!(line(&primed.stdout, HELD).is_some_and(|said| said.contains(&held)));
    assert!(line(&primed.stdout, MERGED).is_some_and(|said| said.contains(&merged)));
    let trace = std::fs::read_to_string(trace).unwrap();
    assert!(trace.contains(" git rev-list "), "{trace}");
    for remote in [
        " git fetch",
        " git push",
        " git ls-remote",
        " git remote",
        "-pack",
    ] {
        assert!(!trace.contains(remote), "prime ran{remote}: {trace}");
    }
}

/// Outside a checkout, with `BEAD_WORKSPACE` naming the tracker, there is no repository to ask
/// what is merged: `prime` says what the store knows and does not fail.
#[test]
fn prime_outside_a_checkout_says_what_the_store_knows() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = issue(&a, "held and merged");
    work(&a, "old", &key, "feat/merged");
    merge(&a, "feat/merged");
    let workspace = a.store().file_name().unwrap().to_owned();
    let outside = (a.cmd(["prime"]).thread("new"))
        .cwd(sandbox.root())
        .env("BEAD_WORKSPACE", &workspace)
        .run();
    assert_eq!(outside.returncode(), 0, "{}", outside.stderr);
    assert!(
        outside.stdout.contains("Tracker 'ex': "),
        "{}",
        outside.stdout
    );
    let held = line(&outside.stdout, HELD).expect("a line for other threads");
    assert!(
        held.starts_with(&format!("{key} (feat/merged, idle ")),
        "{held}"
    );
    assert_eq!(line(&outside.stdout, MERGED), None, "{}", outside.stdout);
}

/// A branch's name comes from a journal any machine wrote: what a terminal would act on is
/// printed escaped, as every other text from a journal is.
#[test]
fn a_branch_name_is_printed_escaped() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = issue(&a, "on a branch named to mislead");
    work(&a, "old", &key, "feat/\u{202e}txt.evil");
    let primed = prime(&a, "new");
    let held = line(&primed.stdout, HELD).expect("a line for other threads");
    assert!(held.contains("(feat/\\u202etxt.evil, idle "), "{held}");
    assert!(!primed.stdout.contains('\u{202e}'), "{}", primed.stdout);
}
