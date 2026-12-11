mod merged;

use beadroll_test_support::{Json, Machine, Run, Sandbox, git, json_id};

const HELD: &str = "Held by other threads of codex on this machine: ";

const MERGED: &str = "Merged into the default branch, not closed: ";

fn machine(sandbox: &Sandbox, name: &str) -> Machine {
    let machine = Machine::new(sandbox, name);
    machine.bead(["init", "--prefix", "ex"]);
    machine
}

fn g(machine: &Machine, args: &[&str]) -> String {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let args = identity.iter().chain(args);
    git(args, Some(machine.checkout())).trim().to_owned()
}

fn on(machine: &Machine, thread: &str, args: &[&str]) -> Option<Json> {
    machine.cmd(args).thread(thread).json()
}

fn issue(machine: &Machine, title: &str) -> String {
    json_id(&machine.bead(["create", title]).unwrap())
}

fn work(machine: &Machine, thread: &str, key: &str, branch: &str) -> String {
    g(machine, &["checkout", "-q", "-b", branch, "main"]);
    on(machine, thread, &["claim", key]);
    g(machine, &["commit", "-q", "--allow-empty", "-m", branch]);
    on(machine, thread, &["comments", "add", key, "progress"]);
    let commit = g(machine, &["rev-parse", "HEAD"]);
    g(machine, &["checkout", "-q", "main"]);
    commit
}

fn release(machine: &Machine, thread: &str, key: &str, branch: &str) {
    g(machine, &["checkout", "-q", branch]);
    on(machine, thread, &["release", key]);
    g(machine, &["checkout", "-q", "main"]);
}

fn merge(machine: &Machine, branch: &str) {
    g(machine, &["merge", "-q", "--no-ff", "-m", "merge", branch]);
}

fn prime(machine: &Machine, thread: &str) -> Run {
    let primed = machine.cmd(["prime"]).thread(thread).run();
    assert_eq!(primed.returncode(), 0, "{}", primed.stderr);
    primed
}

fn line<'t>(text: &'t str, start: &str) -> Option<&'t str> {
    text.lines().find_map(|line| line.strip_prefix(start))
}

fn ids(document: &Json, list: &str) -> Vec<String> {
    let rows = document[list].as_array().unwrap();
    let mut ids: Vec<String> = rows.iter().map(json_id).collect();
    ids.sort();
    ids
}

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
    let own = prime(&a, "old");
    assert!(own.stdout.contains(&format!("1 held by you ({key})")));
    assert_eq!(line(&own.stdout, HELD), None, "{}", own.stdout);
    on(
        &a,
        "new",
        &["takeover", &key, "-r", "same task, new session"],
    );
    let primed = prime(&a, "new");
    assert!(primed.stdout.contains(&format!("1 held by you ({key})")));
    assert_eq!(line(&primed.stdout, HELD), None, "{}", primed.stdout);
}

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
    assert_eq!(ids(&document, "held_by_other_threads"), [mine.as_str()]);
    let claims = a.bead(["claims"]).unwrap();
    let rows = claims["claims"].as_array().unwrap();
    let held = rows
        .iter()
        .find(|row| row["id"].as_str() == Some(&mine))
        .unwrap();
    assert_eq!(held["last_activity"], held["since"], "{held:?}");
    let row = &document["held_by_other_threads"][0];
    assert_eq!(row["last_activity"], held["since"], "{row:?}");
}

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
    let held = prime(&a, "new");
    let held = line(&held.stdout, HELD).expect("a line for other threads");
    assert!(
        held.contains(&threaded) && held.contains(&threadless),
        "{held}"
    );
}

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
        "prefix",
        "current_branch",
        "branch_matches",
        "held_by_me",
        "provisional_by_me",
        "held_by_other_threads",
        "active_peers",
        "merged_not_closed",
        "ready_count",
        "unpublished",
        "last_sync",
        "cursor",
        "anomalies",
        "epics",
        "top_ready",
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

#[test]
fn prime_json_lists_both_empty_without_a_tracker() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let outside = a.cmd(["prime"]).cwd(sandbox.root()).json();
    for document in [a.bead(["prime"]), outside] {
        let document = document.unwrap();
        assert!(document["actor"].as_str().is_some(), "{document:?}");
        for list in ["held_by_other_threads", "merged_not_closed"] {
            let rows = document[list].as_array();
            assert!(rows.is_some_and(<[_]>::is_empty), "{list}: {document:?}");
        }
    }
}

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

#[test]
fn prime_shows_branch_matches_on_main_when_origin_head_is_another_branch() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let head = git(["rev-parse", "HEAD"], Some(a.checkout()));
    let head = head.trim();
    git(["branch", "develop", head], Some(a.checkout()));
    git(
        ["update-ref", "refs/remotes/origin/develop", head],
        Some(a.checkout()),
    );
    git(
        [
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/develop",
        ],
        Some(a.checkout()),
    );
    git(["checkout", "-q", "-B", "main"], Some(a.checkout()));

    let key = issue(&a, "Claimed on non-default main");
    a.bead(["claim", &key]);

    let on_main = a.bead(["prime"]).unwrap();
    assert_eq!(on_main["current_branch"].as_str(), Some("main"));
    let matched: Vec<&str> = on_main["branch_matches"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(
        matched,
        [key.as_str()],
        "main must not be suppressed when origin/HEAD points to develop: {on_main:?}"
    );

    git(["checkout", "-q", "develop"], Some(a.checkout()));
    let on_develop = a.bead(["prime"]).unwrap();
    assert_eq!(on_develop["current_branch"].as_str(), Some("develop"));
    assert!(
        on_develop["branch_matches"].as_array().unwrap().is_empty(),
        "discovered default branch develop must suppress branch_matches: {on_develop:?}"
    );
}

#[test]
fn prime_warm_cache_emits_cursor_without_reading_projection_index() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = issue(&a, "Warm cache issue");
    for n in 0..5 {
        a.bead(["comments", "add", &key, &format!("note {n}")]);
    }
    let first = a.bead(["prime"]).unwrap();
    let expected_cursor = first["cursor"].as_str().unwrap().to_owned();

    let warm = a
        .cmd(["prime", "--compact", "--json"])
        .failpoints("projection.read-index=exit(97)")
        .run();
    warm.assert_ok();
    let body = beadroll_test_support::parse_json(&warm.stdout).unwrap();
    assert_eq!(body["cursor"].as_str(), Some(expected_cursor.as_str()));
}

#[test]
fn prime_branch_overflow_hint_names_runnable_command() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    git(["checkout", "-q", "-b", "feat/many"], Some(a.checkout()));
    for n in 0..6 {
        let key = issue(&a, &format!("Branch issue {n}"));
        a.bead(["claim", &key]);
    }
    let out = a.run(["prime", "--compact"]);
    out.assert_ok();
    assert!(
        out.stdout.contains("and 1 more (bead prime --json)"),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains("(bead show)"), "{}", out.stdout);
}

#[test]
fn prime_counts_active_epic_child_dependency_cycles() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let epic = a.bead(["create", "Cycle epic", "-t", "epic"]).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let child = issue(&a, "Cycle task");
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead(["update", &child, "--parent", &epic, "--offline"]);
    b.bead(["dep", "add", &child, &epic, "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let stats = a.bead(["stats"]).unwrap();
    assert_eq!(stats["cycles"].as_i64(), Some(1), "{stats:?}");
    let primed = a.bead(["prime"]).unwrap();
    assert_eq!(
        primed["anomalies"]["cycles"].as_i64(),
        Some(1),
        "prime must count active epic/child WaitsFor cycles like stats: {primed:?}"
    );
}

#[test]
fn prime_reports_unpublished_error_and_unknown_last_sync_on_corrupt_meta() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    issue(&a, "Synced item");
    a.bead(["sync"]);
    std::fs::write(a.store().join("meta.json"), "{not valid json").unwrap();

    let primed = a.bead(["prime"]).unwrap();
    assert_eq!(
        primed["unpublished"],
        beadroll_test_support::Json::Null,
        "{primed:?}"
    );
    assert_eq!(
        primed["last_sync"],
        beadroll_test_support::Json::Null,
        "{primed:?}"
    );
    assert!(
        primed["unpublished_error"].as_str().is_some(),
        "corrupt meta.json must populate unpublished_error: {primed:?}"
    );
    let human = a.run(["prime", "--compact"]);
    human.assert_ok();
    assert!(
        human.stdout.contains("Last sync: unknown."),
        "corrupt meta.json must not claim Last sync: never: {}",
        human.stdout
    );
}
