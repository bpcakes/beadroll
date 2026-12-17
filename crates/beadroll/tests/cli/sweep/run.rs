mod observe;
mod settle;

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use beadroll_core::json::{Format, write};
use beadroll_test_support::{HeldPush, Json, Machine, REMOTE_SETTLES, Sandbox, executable, within};

use super::call::{Step, exec, tail};
use super::{A1, A2, B1, C1, Keys, OPS, Op, Pre, Schedule, Variant, fault_env, fault_fired};
use crate::sweep::FaultProgress;

pub(super) const OBS: &str = "obs-thread";

pub(super) type Remote = BTreeMap<char, Json>;

pub(super) struct Earlier {
    pub(super) remote: Remote,
    pub(super) export: String,
}

pub(super) struct Run {
    pub(super) schedule: Schedule,
    pub(super) variant: Variant,
    sandbox: Sandbox,
    m1: Machine,
    m2: Machine,
    m3: Machine,
    pub(super) obs: Machine,
    pub(super) keys: Keys,
    replica: BTreeMap<String, String>,
    steps: Mutex<Vec<Step>>,
    violations: Mutex<Vec<String>>,
    generations: Mutex<BTreeMap<String, Vec<i64>>>,
    forks: Mutex<Vec<(String, Json)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn shown(value: &Json) -> String {
    write(value, Format::SPACED).unwrap_or_else(|_| format!("{value:?}"))
}

impl Run {
    pub(super) fn new(schedule: Schedule, variant: Variant) -> Run {
        let sandbox = crate::sandbox();
        if variant.gc {
            let script = "#!/bin/sh\ngit gc --prune=now --quiet >/dev/null 2>&1\nexit 0\n";
            executable(sandbox.origin().join("hooks/post-receive"), script);
        }
        let [m1, m2, m3, obs] =
            ["m1", "m2", "m3", "obs"].map(|name| crate::this_build(&sandbox, name));
        let generations = ["m1", "m2", "m3"].map(|name| (name.to_owned(), Vec::new()));
        Run {
            schedule,
            variant,
            sandbox,
            m1,
            m2,
            m3,
            obs,
            keys: Keys::default(),
            replica: BTreeMap::new(),
            steps: Mutex::new(Vec::new()),
            violations: Mutex::new(Vec::new()),
            generations: Mutex::new(BTreeMap::from(generations)),
            forks: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn call<S: AsRef<str>>(
        &self,
        machine: &Machine,
        argv: &[S],
        thread: &str,
        env: Option<(&str, &str)>,
        label: &str,
    ) -> Step {
        let argv: Vec<String> = argv.iter().map(|word| word.as_ref().to_owned()).collect();
        let mut invocation = machine
            .cmd(argv.iter().map(String::as_str).chain(["--json"]))
            .thread(thread);
        if let Some((key, value)) = env {
            invocation = invocation.env(key, value);
        }
        let ran = exec(invocation);
        let out = ran.document();
        let step = Step {
            step: label.to_owned(),
            machine: machine.name().to_owned(),
            thread: thread.to_owned(),
            argv,
            rc: ran.rc,
            code: ran.code,
            ms: ran.ms,
            out,
            err: tail(&ran.stderr, 400).to_owned(),
        };
        if ran.crashed {
            let said = tail(&ran.stderr, 300);
            self.violation(format!("{}: {} {said}", step.step, step.rc));
        }
        if step.argv[0] == "sync" {
            let forked = step.out.as_ref().map(|out| &out["forked_journals"]);
            if let Some(forked) = forked.filter(|forked| forked.truthy()) {
                lock(&self.forks).push((step.step.clone(), forked.clone()));
            }
        }
        lock(&self.steps).push(step.clone());
        step
    }

    fn ok(&self, machine: &Machine, argv: &[&str], thread: &str) -> Option<Json> {
        let step = self.call(machine, argv, thread, None, "setup");
        assert!(step.rc.is(0), "setup {argv:?} failed: {}", step.err);
        step.out
    }

    fn created(&self, argv: &[&str]) -> String {
        let out = self
            .ok(&self.m1, argv, A1)
            .expect("create prints the issue");
        out["id"].as_str().expect("the new issue's id").to_owned()
    }

    pub(super) fn export(machine: &Machine, thread: &str) -> String {
        let ran = exec(machine.cmd(["export"]).thread(thread));
        assert!(
            ran.rc.is(0),
            "bead export on {} exited {}: {}",
            machine.name(),
            ran.rc,
            ran.stderr
        );
        ran.stdout
    }

    pub(super) fn violation(&self, text: String) {
        lock(&self.violations).push(text);
    }

    pub(super) fn machine(&self, name: &str) -> &Machine {
        match name {
            "m1" => &self.m1,
            "m2" => &self.m2,
            "m3" => &self.m3,
            _ => panic!("no machine {name}"),
        }
    }

    fn machines(&self) -> [(&Machine, &'static str); 3] {
        [(&self.m1, A1), (&self.m2, B1), (&self.m3, C1)]
    }

    fn prepare(&mut self) {
        let (m1, m2, m3) = (&self.m1, &self.m2, &self.m3);
        self.ok(m1, &["init", "--prefix", "sw"], A1);
        let q = self.created(&["create", "old parent q"]);
        let x = self.created(&["create", "target x", "--parent", &q]);
        let mut keys = BTreeMap::from([('Q', q), ('X', x)]);
        for name in ['Y', 'Z', 'P'] {
            let title = format!("issue {}", name.to_ascii_lowercase());
            keys.insert(name, self.created(&["create", &title]));
        }
        for (machine, thread) in self.machines() {
            self.ok(machine, &["sync"], thread);
        }
        let keys = Keys(keys);
        let (x, y) = (keys.of('X'), keys.of('Y'));
        match self.op().pre {
            Pre::Free => {}
            Pre::A1Holds => {
                self.ok(m1, &["claim", x], A1);
                self.ok(m2, &["sync"], B1);
                self.ok(m3, &["sync"], C1);
            }
            Pre::B1Holds => {
                self.ok(m2, &["claim", x], B1);
                self.ok(m1, &["sync"], A1);
                self.ok(m3, &["sync"], C1);
            }
            Pre::Sync => {
                self.ok(m1, &["comments", "add", x, "local work", "--offline"], A1);
                self.ok(m2, &["claim", y], B1);
            }
        }
        // A machine gets its replica ID on its first write.
        let replica = [m1, m2, m3].map(|machine| {
            let info = self
                .ok(machine, &["info"], A1)
                .expect("info prints a record");
            let id = info["machine"].as_str().unwrap_or("None");
            (machine.name().to_owned(), id.to_owned())
        });
        self.keys = keys;
        self.replica = BTreeMap::from(replica);
    }

    fn op(&self) -> &'static Op {
        OPS.iter()
            .find(|op| op.name == self.schedule.op)
            .unwrap_or_else(|| panic!("no operation {}", self.schedule.op))
    }

    pub(super) fn label(&self, machine: &str, thread: &str) -> String {
        format!("codex:{thread}@{}", self.replica[machine])
    }

    fn stall(&self) -> Option<HeldPush> {
        self.schedule
            .later_pushes()
            .map(|later| self.sandbox.hold_pushes(later, REMOTE_SETTLES))
    }

    fn fired(&self, op: &Step, held: FaultProgress) {
        if !fault_fired(self.schedule.fault, op.rc, held) {
            let code = op.code.as_deref().unwrap_or("-");
            self.violation(format!(
                "op: {} never fired: bead {} -> rc {} {code} ({} ms)",
                self.schedule.fault,
                op.argv.join(" "),
                op.rc,
                op.ms
            ));
        }
    }

    fn quiesce(&self, held: Option<HeldPush>) -> FaultProgress {
        let Some(held) = held else {
            return FaultProgress::Continued;
        };
        let progress = if held.stalled() {
            FaultProgress::Stalled
        } else {
            FaultProgress::Continued
        };
        held.release();
        if !within(REMOTE_SETTLES, || {
            !held.stalled() && !self.sandbox.receive_pack_running()
        }) {
            self.violation(
                "the remote did not settle within 20 s of releasing the stalled push".to_owned(),
            );
        }
        held.uninstall();
        progress
    }

    fn follow(&self, letter: char, op_argv: &[String]) -> (Step, (&'static str, &'static str)) {
        let (x, z) = (self.keys.of('X'), self.keys.of('Z'));
        match letter {
            'R' => (self.call(&self.m1, op_argv, A1, None, "R"), ("m1", A1)),
            'D' => (
                self.call(&self.m1, &["claim", z], A1, None, "D"),
                ("m1", A1),
            ),
            'O' => (
                self.call(&self.m1, &["claim", x], A2, None, "O"),
                ("m1", A2),
            ),
            _ => (self.call(&self.m2, &["sync"], B1, None, "S"), ("m2", B1)),
        }
    }

    pub(super) fn execute(&mut self) {
        self.prepare();
        let run: &Run = self;
        let op_argv = (run.op().argv)(&run.keys);
        let held = run.stall();
        let env = fault_env(run.schedule.op, run.schedule.fault);
        let first = run.call(&run.m1, &op_argv, A1, Some(env), "op");
        run.fired(&first, run.quiesce(held));
        let before = run.observe("op");
        run.judge(&first, &before, ("m1", A1), None);
        let pair = run.schedule.pair;
        if run.variant.concurrent {
            let earlier = Earlier {
                remote: before,
                export: Self::export(&run.obs, OBS),
            };
            let op_argv = &op_argv;
            let done = std::thread::scope(|scope| {
                let followers: Vec<_> = pair
                    .chars()
                    .map(|letter| scope.spawn(move || run.follow(letter, op_argv)))
                    .collect();
                let joined = followers.into_iter().map(|follower| follower.join());
                let done: Vec<_> = joined
                    .map(|done| done.unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
                    .collect();
                done
            });
            let letters: Vec<String> = pair.chars().map(String::from).collect();
            let remote = run.observe(&letters.join("+"));
            for (step, who) in done {
                run.judge(&step, &remote, who, Some(&earlier));
            }
        } else {
            for letter in pair.chars() {
                let (step, who) = run.follow(letter, &op_argv);
                let remote = run.observe(&letter.to_string());
                run.judge(&step, &remote, who, None);
            }
        }
        run.settle();
    }

    pub(super) fn report(&self) -> (Vec<String>, Vec<Step>) {
        let steps = lock(&self.steps)
            .iter()
            .filter(|step| {
                let looked = step.step.starts_with("view") || step.step.starts_with("observer");
                step.step != "setup" && !looked
            })
            .cloned()
            .collect();
        (lock(&self.violations).clone(), steps)
    }
}

#[test]
fn a_second_reclaim_requires_a_delivered_first_answer_and_the_successors_claim_id() {
    let variant = Variant {
        gc: false,
        concurrent: false,
    };
    let mut run = Run::new(super::schedule("reclaim", "timeout-fenced", "OR"), variant);
    run.prepare();
    let argv = (run.op().argv)(&run.keys);
    assert!(run.call(&run.m1, &argv, A1, None, "op").rc.is(0));
    assert!(run.follow('O', &argv).0.rc.is(0));
    assert!(run.follow('R', &argv).0.rc.is(0));
    let remote = run.observe("R");
    let issue = &remote[&'X'];
    assert!(run.report().0.is_empty());
    assert!(run.reclaimed_successor(issue));
    let history = &issue["claim_history"];
    let different = beadroll_test_support::json!({"claim_history": [
        (history[0].clone()), (history[1].clone()),
        {"owner": (history[2]["owner"].clone()), "id": "different"}, (history[3].clone())
    ]});
    assert!(!run.reclaimed_successor(&different));

    let mut steps = lock(&run.steps);
    let first = steps.iter_mut().find(|step| step.step == "op").unwrap();
    first.rc = super::call::Rc::Exit(99);
    first.out = None;
    drop(steps);
    assert!(!run.reclaimed_successor(issue));
}

#[test]
fn a_successful_sync_is_checked_against_the_observers_actual_export() {
    let variant = Variant {
        gc: false,
        concurrent: false,
    };
    let mut run = Run::new(super::schedule("claim", "crash-before-push", "RO"), variant);
    run.prepare();
    let synced = run.call(&run.m1, &["sync"], A1, None, "sync");
    assert!(synced.rc.is(0), "{}", synced.err);
    let remote = run.observe("sync");
    let judge = || run.judge(&synced, &remote, ("m1", A1), None);
    judge();
    assert!(run.report().0.is_empty());
    run.created(&["create", "only on one machine", "--offline"]);
    judge();
    let (violations, _) = run.report();
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].contains("export differs"), "{violations:?}");
}
