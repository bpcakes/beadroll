use beadroll_test_support::{Machine, Sandbox, executable, json_member, shell_quoted};

use crate::commands::fixtures::{count, ops};
use crate::fixtures::{pending_receipts, remote_kinds};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushOrder {
    Later,
    First,
}

fn offline(machine: Machine) -> Machine {
    machine.bead(["init", "--prefix", "ex", "--offline"]);
    machine
}

fn pending(machine: &Machine) -> Vec<String> {
    let folder = machine.store().join("pending");
    if !folder.is_dir() {
        return Vec::new();
    }
    let entries = std::fs::read_dir(&folder).unwrap();
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn releases(machine: &Machine, key: &str) -> usize {
    count(&ops(machine, key), "release")
}

mod receipts_are_per_actor {
    use super::*;

    #[test]
    fn other_actor_on_the_same_machine_never_drops_a_receipt() {
        let sandbox = crate::sandbox();
        let a = offline(Machine::new(&sandbox, "actors"));
        let x = a.create("X");
        let y = a.create("Y");
        let z = a.create("Z");
        a.bead(["claim", &x]);
        a.bead(["sync"]);
        crate::fixtures::crash_after_push(&a, &["release", &x, "--json"]);
        crate::fixtures::crash_before_push(a.cmd(["claim", &z, "--json"]).thread("other"));
        let landed = a.cmd(["claim", &y, "--json"]).thread("other").run();
        assert_eq!(landed.returncode(), 0, "{}", landed.stderr);
        let receipts = pending_receipts(&a);
        assert_eq!(receipts.len(), 1, "{:?}", pending(&a));
        let retry = a.run(["release", &x, "--json"]);
        assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
        assert_eq!(a.show(&x)["status"].as_str(), Some("open"));
        let shown = a.show(&x);
        assert!(shown.get("claim").is_none(), "{shown:?}");
        assert_eq!(releases(&a, &x), 1);
        let claimed = a.show(&y);
        assert_eq!(
            json_member(json_member(&claimed, "claim"), "thread").as_str(),
            Some("other")
        );
    }
}

mod in_flight_attempt_across_actors {

    use std::path::Path;

    use beadroll_test_support::{REMOTE_SETTLES, wait_until};

    use super::*;
    use beadroll_test_support::{Gate, beside};

    fn hook(sandbox: &Sandbox, script: &str) {
        let hook = sandbox.origin().join("hooks").join("pre-receive");
        executable(&hook, format!("#!/bin/sh\n{script}"));
    }

    fn settled(sandbox: &Sandbox, done: &Path) {
        wait_until("the stalled push's hook to finish", REMOTE_SETTLES, || {
            done.exists()
        });
        sandbox.await_remote_settled();
    }

    fn in_flight(lands_first: PushOrder) -> Vec<String> {
        let sandbox = crate::sandbox();
        let n = u8::from(lands_first == PushOrder::First);
        let m = offline(crate::rust_only(&sandbox, &format!("flight-{n}")));
        let x = m.create_with("X", &["--offline"]);
        let y = m.create_with("Y", &["--offline"]);
        m.cmd(["claim", &x]).thread("actor-a").json();
        m.bead(["sync"]);
        let root = sandbox.root();
        let (gate, started, done) = (root.join("gate"), root.join("started"), root.join("done"));
        std::fs::create_dir(&gate).unwrap();
        let (g, s, d) = (
            shell_quoted(&gate),
            shell_quoted(&started),
            shell_quoted(&done),
        );
        hook(
            &sandbox,
            &format!(
                "if mkdir {s} 2>/dev/null; then\n  while [ -d {g} ]; do sleep 0.05; done\n  \
                 touch {d}; exit 0\nfi\nexit 0\n"
            ),
        );
        let between = Gate::new(&sandbox, "between-rounds");
        let failpoints = format!("backoff@always={}", between.action());
        let (released, seen) = beside(
            || {
                let release = m.cmd(["release", &x, "--json"]).thread("actor-a");
                let release = release.env("BEAD_NET_TIMEOUT", crate::GIVE_UP_ON_A_HELD_PUSH);
                release.env("BEAD_FAILPOINTS", &failpoints).run()
            },
            |finished| {
                between.meet(finished, || {
                    if lands_first == PushOrder::First {
                        std::fs::remove_dir(&gate).unwrap();
                        settled(&sandbox, &done);
                    }
                    let claimed = m.cmd(["claim", &y, "--json"]).thread("actor-b").run();
                    (claimed.returncode(), pending(&m))
                })
            },
        );
        if gate.exists() {
            std::fs::remove_dir(&gate).unwrap();
        }
        settled(&sandbox, &done);
        let (seen, pending_after_b): (Vec<i32>, Vec<String>) =
            seen.map_or_else(Default::default, |(rc, names)| (vec![rc], names));
        assert_eq!(
            (released.returncode(), seen),
            (0, vec![0]),
            "{}",
            released.stderr
        );
        assert_eq!(pending(&m), Vec::<String>::new());
        m.bead(["sync"]);
        let peer = crate::rust_only(&sandbox, &format!("flight-peer-{n}")).synced();
        for machine in [&m, &peer] {
            assert_eq!(machine.show(&x)["status"].as_str(), Some("open"));
            let shown = machine.show(&x);
            assert!(shown.get("claim").is_none(), "{shown:?}");
            assert_eq!(releases(machine, &x), 1);
            let claimed = machine.show(&y);
            assert_eq!(
                json_member(json_member(&claimed, "claim"), "thread").as_str(),
                Some("actor-b")
            );
        }
        let expected: &[&str] = if lands_first == PushOrder::First {
            &["claim", "claim", "claim"]
        } else {
            &["claim", "fence", "claim", "claim"]
        };
        assert_eq!(remote_kinds(&sandbox), expected);
        pending_after_b
    }

    #[test]
    fn another_actor_fences_an_in_flight_release_during_the_unlocked_sleep() {
        assert_eq!(in_flight(PushOrder::Later), Vec::<String>::new());
    }

    #[test]
    fn in_flight_release_lands_before_another_actors_command() {
        let pending_after_b = in_flight(PushOrder::First);
        assert_eq!(pending_after_b.len(), 1, "{pending_after_b:?}");
        assert!(
            pending_after_b[0].ends_with(".command"),
            "{pending_after_b:?}"
        );
    }
}

mod confirmed_twin_keeps_the_retry_recognised {
    use super::*;

    #[test]
    fn identical_pending_twin_confirms_and_the_retry_is_recognised() {
        let sandbox = crate::sandbox();
        let a = offline(crate::rust_only(&sandbox, "twin"));
        let x = a.create("X");
        a.bead(["claim", &x]);
        crate::fixtures::crash_after_confirm(a.cmd(["release", &x]));
        let left = pending(&a);
        let mut kinds: Vec<&str> = left
            .iter()
            .map(|name| name.rsplit_once('.').map_or("", |(_, kind)| kind))
            .collect();
        kinds.sort_unstable();
        assert_eq!(kinds, ["command", "json"], "{left:?}");
        let name = left.iter().find(|name| name.ends_with(".json")).unwrap();
        let twin = a.store().join("pending").join(name);
        let replicas = std::fs::read_dir(a.store().join("events")).unwrap();
        let confirmed = replicas
            .map(|replica| replica.unwrap().path().join("claims").join(name))
            .find(|path| path.exists())
            .expect("the confirmed attempt");
        assert_eq!(
            std::fs::read(&twin).unwrap(),
            std::fs::read(&confirmed).unwrap()
        );
        let retry = a.run(["release", &x, "--json"]);
        assert_eq!(retry.returncode(), 0, "{}", retry.stderr);
        assert_eq!(pending(&a), Vec::<String>::new());
        assert_eq!(a.show(&x)["status"].as_str(), Some("open"));
        assert_eq!(releases(&a, &x), 1);
    }
}
