use std::path::PathBuf;
use std::time::{Duration, Instant};

use beadroll_test_support::{Gate, Json, Machine, ProcessGroup, Run, beside, code, parse_json};

fn message(run: &Run) -> String {
    let document = parse_json(&run.stderr)
        .unwrap_or_else(|error| panic!("bead's error is not JSON ({error}): {}", run.stderr));
    let message = document.get("error").and_then(|e| e.get("message"));
    let message = message.and_then(Json::as_str);
    message
        .unwrap_or_else(|| panic!("no error message in {}", run.stderr))
        .to_owned()
}

#[test]
fn concurrent_syncs_and_claims_on_one_machine_do_not_fail_on_the_shared_remote_ref() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let keys: Vec<_> = (0..6).map(|n| a.create(&format!("issue {n}"))).collect();
    a.bead(["sync"]);
    b.bead(["sync"]);
    let mut failures = Vec::new();
    for round_no in 0..3 {
        b.bead(["create", &format!("round {round_no}")]);
        b.bead(["sync"]);
        let mut argvs: Vec<Vec<&str>> = vec![vec!["sync"]; 5];
        argvs.push(vec!["claim", &keys[2 * round_no]]);
        argvs.push(vec!["claim", &keys[2 * round_no + 1]]);
        let procs: Vec<_> = argvs
            .iter()
            .enumerate()
            .map(|(i, argv)| {
                let args = argv.iter().copied().chain(["--json"]);
                a.cmd(args)
                    .thread(format!("worker-{i}"))
                    .spawn(ProcessGroup::Inherited)
            })
            .collect();
        for (argv, proc) in argvs.iter().zip(procs) {
            let run = proc
                .finish_by(Instant::now() + Duration::from_secs(60))
                .expect("bead finishes within 60 seconds");
            if run.returncode() != 0 {
                failures.push(format!("{}: {}", argv[0], message(&run)));
            }
        }
    }
    assert_eq!(
        failures,
        Vec::<String>::new(),
        "{} of 21 concurrent commands on one machine failed",
        failures.len()
    );
    let exported = a.export();
    b.bead(["sync"]);
    assert_eq!(exported, b.export());
}

fn broken_fetch_ref(machine: &Machine) -> PathBuf {
    let path = machine.store().join("sync.git/refs/beads/fetch/1-0badc0de");
    std::fs::create_dir_all(path.parent().expect("a directory")).expect("the fetch refs");
    std::fs::write(&path, format!("{}\n", "deadbeef".repeat(5))).expect("a broken ref");
    path
}

#[test]
fn a_fetch_that_loses_to_another_fetch_tries_again() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "again").initialized("ex");
    let other = broken_fetch_ref(&a);
    let gate = Gate::new(&sandbox, "fetch-again");
    let failpoints = format!("fetch.retry={}", gate.action());
    let (synced, met) = beside(
        || {
            let sync = a.cmd(["sync", "--json"]);
            sync.env("BEAD_FAILPOINTS", &failpoints).run()
        },
        |finished| gate.meet(finished, || std::fs::remove_file(&other)),
    );
    let met = met.unwrap_or_else(|| panic!("no second attempt: {}", synced.stderr));
    met.expect("the other fetch's ref went");
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
}

#[test]
fn a_fetch_that_keeps_losing_gives_up_after_five_attempts() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "gives-up").initialized("ex");
    broken_fetch_ref(&a);
    let waited = |nth: u32| {
        let failpoints = format!("fetch.retry@nth({nth})=exit(7)");
        a.cmd(["sync", "--json"])
            .env("BEAD_FAILPOINTS", failpoints)
            .run()
    };
    let fourth = waited(4);
    assert_eq!(fourth.returncode(), 7, "no fourth wait: {}", fourth.stderr);
    let given_up = waited(5);
    assert_eq!(code(&given_up), "REMOTE_UNREACHABLE", "{}", given_up.stderr);
    let said = message(&given_up);
    assert!(
        said.contains("bad object refs/beads/fetch/1-0badc0de"),
        "{said}"
    );
}
