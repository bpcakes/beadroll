mod call;
mod judge;
mod run;

use std::collections::BTreeMap;

use beadroll_test_support::LaterPushes;

use crate::fixtures::words;
use call::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FaultProgress {
    Continued,
    Stalled,
}

#[allow(
    clippy::module_inception,
    reason = "Keep sweep::sweep::sweep stable for test filters and findings references"
)]
mod sweep;
mod sweep_failure_reporting;

const A1: &str = "m1-a1";
const A2: &str = "m1-a2";
const B1: &str = "m2-b1";
const C1: &str = "m3-c1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pre {
    Free,
    A1Holds,
    B1Holds,
    Sync,
}

struct Op {
    name: &'static str,
    pre: Pre,
    argv: fn(&Keys) -> Vec<String>,
}

const OPS: [Op; 10] = [
    Op {
        name: "claim",
        pre: Pre::Free,
        argv: |k| words(["claim", k.of('X')]),
    },
    Op {
        name: "release",
        pre: Pre::A1Holds,
        argv: |k| words(["release", k.of('X')]),
    },
    Op {
        name: "takeover",
        pre: Pre::B1Holds,
        argv: |k| words(["takeover", k.of('X'), "--reason", "sweep"]),
    },
    Op {
        name: "reclaim",
        pre: Pre::B1Holds,
        argv: |k| words(["reclaim", k.of('X'), "--reason", "abandoned"]),
    },
    Op {
        name: "close",
        pre: Pre::A1Holds,
        argv: |k| words(["close", k.of('X'), "--reason", "done"]),
    },
    Op {
        name: "delete",
        pre: Pre::A1Holds,
        argv: |k| words(["delete", k.of('X'), "--reason", "gone"]),
    },
    Op {
        name: "update-edits",
        pre: Pre::Free,
        argv: |k| {
            let x = k.of('X');
            words([
                "update",
                x,
                "--claim",
                "--title",
                "edited",
                "--add-label",
                "swept",
            ])
        },
    },
    Op {
        name: "update-parent",
        pre: Pre::Free,
        argv: |k| words(["update", k.of('X'), "--claim", "--parent", k.of('P')]),
    },
    Op {
        name: "update-closed",
        pre: Pre::Free,
        argv: |k| words(["update", k.of('X'), "--claim", "--status", "closed"]),
    },
    Op {
        name: "sync",
        pre: Pre::Sync,
        argv: |_| words(["sync"]),
    },
];

const COORDINATED: [&str; 7] = [
    "claim",
    "release",
    "takeover",
    "reclaim",
    "update-edits",
    "update-parent",
    "update-closed",
];

const FAULTS: [&str; 7] = [
    "crash-before-push",
    "crash-after-push",
    "timeout-fenced",
    "timeout-landed",
    "kill-confirm",
    "kill-write-pending",
    "kill-write-confirm",
];

const PAIRS: [&str; 12] = [
    "RD", "RO", "RS", "DR", "DO", "DS", "OR", "OD", "OS", "SR", "SD", "SO",
];

fn applicable(op: &str, fault: &str) -> bool {
    match fault {
        "kill-confirm" | "kill-write-pending" => COORDINATED.contains(&op),
        "kill-write-confirm" => COORDINATED.contains(&op) || op == "sync",
        _ => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Schedule {
    op: &'static str,
    fault: &'static str,
    pair: &'static str,
}

impl Schedule {
    fn later_pushes(self) -> Option<LaterPushes> {
        match self.fault {
            "timeout-fenced" => Some(LaterPushes::Proceed),
            "timeout-landed" => Some(LaterPushes::WaitForUpdate),
            _ => None,
        }
    }
}

fn schedules() -> Vec<Schedule> {
    let mut all = Vec::new();
    for op in &OPS {
        for fault in FAULTS
            .into_iter()
            .filter(|fault| applicable(op.name, fault))
        {
            all.extend(PAIRS.map(|pair| Schedule {
                op: op.name,
                fault,
                pair,
            }));
        }
    }
    all
}

const fn schedule(op: &'static str, fault: &'static str, pair: &'static str) -> Schedule {
    Schedule { op, fault, pair }
}

const SLICE: [Schedule; 16] = [
    schedule("claim", "crash-after-push", "RO"),
    schedule("release", "crash-after-push", "OR"),
    schedule("takeover", "timeout-landed", "SR"),
    schedule("reclaim", "crash-after-push", "OR"),
    schedule("reclaim", "crash-before-push", "DR"),
    schedule("reclaim", "timeout-fenced", "OR"),
    schedule("close", "crash-before-push", "DR"),
    schedule("delete", "crash-after-push", "SO"),
    schedule("update-edits", "kill-confirm", "RO"),
    schedule("update-parent", "kill-write-pending", "DR"),
    schedule("update-closed", "timeout-fenced", "OR"),
    schedule("sync", "kill-write-confirm", "SR"),
    schedule("claim", "timeout-landed", "OS"),
    schedule("close", "crash-before-push", "RS"),
    schedule("delete", "crash-before-push", "OR"),
    schedule("sync", "crash-after-push", "RS"),
];

#[derive(Clone, Copy, Debug)]
struct Variant {
    gc: bool,
    concurrent: bool,
}

#[derive(Debug, Default)]
struct Keys(BTreeMap<char, String>);

impl Keys {
    fn of(&self, letter: char) -> &str {
        self.0
            .get(&letter)
            .unwrap_or_else(|| panic!("no issue {letter} in the tracker"))
    }
}

fn fault_env(op: &str, fault: &str) -> (&'static str, &'static str) {
    let coordinated = COORDINATED.contains(&op);
    let spec = match (fault, coordinated) {
        ("crash-before-push", true) => "ownership.before-publish=exit(98)",
        ("crash-before-push", false) => "push.before=exit(98)",
        ("crash-after-push", true) => "ownership.after-publish-ok=exit(99)",
        ("crash-after-push", false) => "push.after-ok=exit(99)",
        ("kill-confirm", _) => "ownership.after-confirm=sigkill",
        ("kill-write-pending", _) => "atomic-write:pending/@nth(2)=sigkill",
        ("kill-write-confirm", _) => "atomic-write:claims/=sigkill",
        _ => return ("BEAD_NET_TIMEOUT", NET_TIMEOUT),
    };
    ("BEAD_FAILPOINTS", spec)
}

fn fault_fired(fault: &str, rc: Rc, stalled: FaultProgress) -> bool {
    match fault {
        "crash-before-push" => rc.is(98),
        "crash-after-push" => rc.is(99),
        "kill-confirm" | "kill-write-pending" | "kill-write-confirm" => rc.is(-9),
        _ => stalled == FaultProgress::Stalled,
    }
}

const NET_TIMEOUT: &str = "1.0";

const UNCERTAIN: [&str; 3] = ["UNRESOLVED", "REMOTE_UNREACHABLE", "SYNC_CONFLICT"];
