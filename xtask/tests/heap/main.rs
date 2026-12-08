#![cfg(test)]

use beadroll_test_support::{Machine, Run, Sandbox};

const XTASK: &str = env!("CARGO_BIN_EXE_xtask");

const ISSUES: usize = 1500;

const LEFT: u64 = 64 * 1024;

const SLACK: f64 = 1.05;

#[derive(Clone, Copy, Debug)]
struct Heap {
    peak: u64,
    held: u64,
}

fn counted(said: &str, label: &str) -> u64 {
    said.lines()
        .find_map(|line| line.strip_prefix(label)?.trim().parse().ok())
        .unwrap_or_else(|| panic!("xtask said no `{label}`: {said}"))
}

fn export(count: usize) -> String {
    let description = "Some words about the issue, for its text to weigh something. ".repeat(6);
    (1..=count)
        .map(|n| {
            format!(
                "{{\"id\":\"ex-{n}\",\"title\":\"Issue {n}\",\"description\":\"{description}\",\
                 \"status\":\"open\",\"priority\":{},\"issue_type\":\"task\",\
                 \"created_at\":\"2026-01-01T00:00:00Z\",\"updated_at\":\"2026-01-02T00:00:00Z\"}}\n",
                n % 5
            )
        })
        .collect()
}

struct Tracker {
    _sandbox: Sandbox,
    machine: Machine,
    import: Heap,
}

fn tracker() -> Tracker {
    let sandbox = Sandbox::new(XTASK);
    let machine = Machine::new(&sandbox, "a").with_bead(XTASK);
    let file = sandbox.root().join("issues.jsonl");
    std::fs::write(&file, export(ISSUES)).expect("an export");
    let file = file.to_string_lossy().into_owned();
    let (_, import) = bead(&machine, &["init", "--prefix", "ex", "--import", &file]);
    Tracker {
        _sandbox: sandbox,
        machine,
        import,
    }
}

fn bead(machine: &Machine, args: &[&str]) -> (Run, Heap) {
    let (run, heap) = attempt(machine, args);
    assert!(run.status.success(), "bead {args:?} failed: {}", run.stderr);
    (run, heap)
}

fn attempt(machine: &Machine, args: &[&str]) -> (Run, Heap) {
    let run = machine.run([&["bead"][..], args].concat());
    let heap = Heap {
        peak: counted(&run.stderr, "heap peak:"),
        held: counted(&run.stderr, "heap held:"),
    };
    (run, heap)
}

fn settled(machine: &Machine) {
    let _ = bead(machine, &["list"]);
}

fn measured(machine: &Machine, args: &[&str]) -> Heap {
    settled(machine);
    bead(machine, args).1
}

#[test]
fn bead_returns_holding_nothing_of_what_it_made() {
    let Tracker {
        _sandbox,
        machine,
        import,
    } = tracker();
    assert!(import.held < LEFT, "the import: {import:?}");
    let commands: [(&str, &[&str]); 12] = [
        ("a read", &["list"]),
        (
            "a write, not published",
            &["comments", "add", "ex-1", "one", "--offline"],
        ),
        ("a write, published", &["comments", "add", "ex-1", "two"]),
        ("a claim", &["claim", "ex-2"]),
        ("a close that ends it", &["close", "ex-2"]),
        ("a claim, not published", &["claim", "ex-4", "--offline"]),
        ("a close of another", &["close", "ex-3"]),
        ("a reopen", &["reopen", "ex-3", "--offline"]),
        (
            "a child, published",
            &["create", "child", "--parent", "ex-1"],
        ),
        (
            "a child, not published",
            &["create", "child", "--parent", "ex-1", "--offline"],
        ),
        ("a claim again", &["claim", "ex-5"]),
        (
            "a close that ends it, not published",
            &["close", "ex-5", "--offline"],
        ),
    ];
    for (what, args) in commands {
        let heap = measured(&machine, args);
        assert!(heap.held < LEFT, "{what} held on: {heap:?}");
    }
    for (what, args) in [
        (
            "a write to no issue",
            &["comments", "add", "ex-nothing", "said"][..],
        ),
        ("a claim of no issue", &["claim", "ex-nothing"][..]),
    ] {
        settled(&machine);
        let (run, heap) = attempt(&machine, args);
        assert!(!run.status.success(), "{what} went through: {}", run.stdout);
        assert!(heap.held < LEFT, "{what} held on: {heap:?}");
    }
}

#[test]
fn no_command_holds_its_transaction_beside_the_state_it_goes_on_to_read() {
    let Tracker {
        _sandbox, machine, ..
    } = tracker();
    let not_published = measured(&machine, &["comments", "add", "ex-1", "one", "--offline"]);
    let published = measured(&machine, &["comments", "add", "ex-1", "two"]);
    assert!(
        within(published.peak, not_published.peak),
        "a write published at once: {published:?}, not published: {not_published:?}"
    );
    let child = ["create", "child", "--parent", "ex-1"];
    let published = measured(&machine, &child);
    let claim = measured(&machine, &["claim", "ex-6"]);
    assert!(
        within(published.peak, claim.peak),
        "a child published at once: {published:?}, a claim: {claim:?}"
    );
    let not_published = measured(&machine, &[&child[..], &["--offline"]].concat());
    let alone = measured(&machine, &["create", "alone", "--offline"]);
    assert!(
        within(not_published.peak, alone.peak),
        "a child not published: {not_published:?}, an issue not published: {alone:?}"
    );
    for (op, key) in [("close", "ex-2"), ("delete", "ex-3")] {
        let claim = measured(&machine, &["claim", key]);
        let ending = measured(&machine, &[op, key]);
        assert!(
            within(ending.peak, claim.peak),
            "a {op} that ends a claim: {ending:?}, the claim: {claim:?}"
        );
    }
}

fn within(peak: u64, other: u64) -> bool {
    peak as f64 <= other as f64 * SLACK
}
