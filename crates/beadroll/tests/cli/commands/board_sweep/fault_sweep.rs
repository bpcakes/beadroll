use std::path::{Path, PathBuf};

use beadroll_git::ObjectFormat;
use beadroll_store::layout;
use beadroll_test_support::{Machine, Run, parse_json, path_text};

use super::{make_bare_remote, read_all_threads_canonical, remote_ref_oid};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteOp {
    Post,
    Reply,
    Sync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultKind {
    FetchUnreachable,
    PublishUnreachable,
    PublishIo,
    PushBeforeCrash,
    PushReplyFail,
    PushAfterOkCrash,
}

impl FaultKind {
    const ALL: [Self; 6] = [
        Self::FetchUnreachable,
        Self::PublishUnreachable,
        Self::PublishIo,
        Self::PushBeforeCrash,
        Self::PushReplyFail,
        Self::PushAfterOkCrash,
    ];

    const fn spec(self) -> &'static str {
        match self {
            Self::FetchUnreachable => "fetch.result=error(REMOTE_UNREACHABLE)",
            Self::PublishUnreachable => "publish.result=error(REMOTE_UNREACHABLE)",
            Self::PublishIo => "publish.result=error(IO)",
            Self::PushBeforeCrash => "push.before=exit(98)",
            Self::PushReplyFail => "push.reply=fail-reply",
            Self::PushAfterOkCrash => "push.after-ok=exit(99)",
        }
    }

    const fn tag(self) -> &'static str {
        match self {
            Self::FetchUnreachable => "fetch-unreachable",
            Self::PublishUnreachable => "publish-unreachable",
            Self::PublishIo => "publish-io",
            Self::PushBeforeCrash => "push-before",
            Self::PushReplyFail => "push-reply",
            Self::PushAfterOkCrash => "push-after-ok",
        }
    }

    const fn advances_remote_before_recovery(self) -> bool {
        matches!(self, Self::PushReplyFail | Self::PushAfterOkCrash)
    }

    const fn retains_uncertain_push(self) -> bool {
        matches!(
            self,
            Self::PublishUnreachable
                | Self::PushBeforeCrash
                | Self::PushReplyFail
                | Self::PushAfterOkCrash
        )
    }
}

struct SweepEnv {
    a: Machine,
    b: Machine,
    cwd: PathBuf,
    remote: PathBuf,
    store_dir_a: PathBuf,
    seed_tid: String,
    expected_markers: Vec<String>,
}

impl SweepEnv {
    fn new(sandbox: &beadroll_test_support::Sandbox, name: &str) -> Self {
        let root = sandbox.root().join(name);
        let cwd = root.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let remote = make_bare_remote(&root, "sweep-board.git", ObjectFormat::Sha1);
        let remote_str = path_text(&remote);

        let a = crate::this_build(sandbox, &format!("{name}-a"));
        let b = crate::this_build(sandbox, &format!("{name}-b"));

        let init = a
            .cmd([
                "board", "init", "--remote", remote_str, "--alias", "ops", "--handle", "alice",
            ])
            .cwd(&cwd)
            .expect_json();
        let dir_a = init["dir"].as_str().unwrap().to_owned();
        b.cmd([
            "board", "join", remote_str, "--alias", "ops", "--handle", "bob",
        ])
        .cwd(&cwd)
        .expect_json();

        let seed = a
            .cmd([
                "board",
                "post",
                "alpha/sweep",
                "seed thread for fault sweep",
                "--as",
                "alice",
            ])
            .cwd(&cwd)
            .expect_json();
        let seed_tid = seed["id"].as_str().unwrap().to_owned();
        b.cmd(["board", "sync"]).cwd(&cwd).expect_json();

        Self {
            store_dir_a: a.home().join(layout::BOARDS).join(dir_a),
            a,
            b,
            cwd,
            remote,
            seed_tid,
            expected_markers: vec!["seed thread for fault sweep".to_owned()],
        }
    }

    fn invoke_fault_op(&self, op: WriteOp, fault: FaultKind, marker: &str) -> Run {
        match op {
            WriteOp::Post => self
                .a
                .cmd(["board", "post", "alpha/sweep", marker, "--as", "alice"])
                .cwd(&self.cwd)
                .failpoints(fault.spec())
                .run_json(),
            WriteOp::Reply => self
                .a
                .cmd([
                    "board",
                    "reply",
                    self.seed_tid.as_str(),
                    marker,
                    "--as",
                    "alice",
                ])
                .cwd(&self.cwd)
                .failpoints(fault.spec())
                .run_json(),
            WriteOp::Sync => self
                .a
                .cmd(["board", "sync", "--board", "ops"])
                .cwd(&self.cwd)
                .failpoints(fault.spec())
                .run_json(),
        }
    }

    fn run_case(&mut self, op: WriteOp, fault: FaultKind) {
        let op_name = match op {
            WriteOp::Post => "post",
            WriteOp::Reply => "reply",
            WriteOp::Sync => "sync",
        };
        let marker = format!("sweep-marker-{op_name}-{}", fault.tag());
        self.expected_markers.push(marker.clone());

        if op == WriteOp::Sync {
            let off = self
                .a
                .cmd([
                    "board",
                    "reply",
                    self.seed_tid.as_str(),
                    marker.as_str(),
                    "--offline",
                    "--as",
                    "alice",
                ])
                .cwd(&self.cwd)
                .expect_json();
            assert_eq!(off["publication"].as_str(), Some("unconfirmed"));
        }

        let tip_before = remote_ref_oid(&self.remote);
        let run = self.invoke_fault_op(op, fault, &marker);
        assert_fault_outcome(&run, op, fault);
        self.verify_post_fault_and_recover(op_name, fault, &marker, &tip_before);
    }

    fn verify_post_fault_and_recover(
        &self,
        op_name: &str,
        fault: FaultKind,
        marker: &str,
        tip_before: &str,
    ) {
        let tip_after_fault = remote_ref_oid(&self.remote);
        if fault.advances_remote_before_recovery() {
            assert_ne!(
                tip_after_fault,
                tip_before,
                "{op_name}/{} must have pushed to remote before fault",
                fault.tag()
            );
        } else {
            assert_eq!(
                tip_after_fault,
                tip_before,
                "{op_name}/{} must not advance remote before recovery",
                fault.tag()
            );
        }

        let uncertain_path = self.store_dir_a.join(layout::BOARD_UNCERTAIN_PUSH);
        assert_eq!(
            uncertain_path.exists(),
            fault.retains_uncertain_push(),
            "{op_name}/{} uncertain-push.json mismatch",
            fault.tag()
        );
        assert_body_present(&self.a, &self.cwd, marker);

        let recovered = self
            .a
            .cmd(["board", "sync", "--board", "ops"])
            .cwd(&self.cwd)
            .expect_json();
        assert_eq!(
            recovered["publication"].as_str(),
            Some("confirmed"),
            "{op_name}/{} recovery: {recovered:?}",
            fault.tag()
        );
        assert!(
            !uncertain_path.exists(),
            "{op_name}/{} must clear uncertain-push.json on recovery",
            fault.tag()
        );
        if fault.advances_remote_before_recovery() {
            assert_eq!(
                recovered["pushed"].as_i64(),
                Some(0),
                "{op_name}/{} should reconcile without duplicate push",
                fault.tag()
            );
            assert_eq!(remote_ref_oid(&self.remote), tip_after_fault);
        } else {
            assert!(
                recovered["pushed"].as_i64().unwrap_or(0) >= 1,
                "{op_name}/{} recovery must publish deferred event: {recovered:?}",
                fault.tag()
            );
            assert_ne!(remote_ref_oid(&self.remote), tip_before);
        }

        let peer_sync = self
            .b
            .cmd(["board", "sync", "--board", "ops"])
            .cwd(&self.cwd)
            .expect_json();
        assert_eq!(peer_sync["publication"].as_str(), Some("confirmed"));
        assert_body_present(&self.b, &self.cwd, marker);
    }

    fn assert_full_convergence(&self) {
        let state_a = read_all_threads_canonical(&self.a, &self.cwd);
        let state_b = read_all_threads_canonical(&self.b, &self.cwd);
        assert_eq!(
            state_a, state_b,
            "machines must converge identically after sweep"
        );
        let all_bodies = collect_bodies(&state_a);
        for marker in &self.expected_markers {
            let count = all_bodies.iter().filter(|b| *b == marker).count();
            assert_eq!(
                count, 1,
                "marker {marker:?} appeared {count} times across converged state"
            );
        }
    }
}

fn assert_fault_outcome(run: &Run, op: WriteOp, fault: FaultKind) {
    let expected_pub = match fault {
        FaultKind::PushBeforeCrash => {
            run.assert_exit(98);
            return;
        }
        FaultKind::PushAfterOkCrash => {
            run.assert_exit(99);
            return;
        }
        FaultKind::FetchUnreachable | FaultKind::PublishIo => "unconfirmed",
        FaultKind::PublishUnreachable | FaultKind::PushReplyFail => "unknown",
    };

    match op {
        WriteOp::Post | WriteOp::Reply => {
            run.assert_ok();
            let doc = parse_json(&run.stdout).unwrap();
            assert_eq!(
                doc["publication"].as_str(),
                Some(expected_pub),
                "{op:?}/{fault:?}: {doc:?}"
            );
            let warn = parse_json(&run.stderr).unwrap();
            let msg = warn["warning"]["message"].as_str().unwrap();
            assert!(
                msg.contains("bead board sync --board ops"),
                "{op:?}/{fault:?}: warning missing sync hint: {warn:?}"
            );
        }
        WriteOp::Sync => {
            run.assert_exit(1);
            let err = parse_json(&run.stderr).unwrap();
            assert_eq!(
                err["error"]["details"]["publication"].as_str(),
                Some(expected_pub),
                "{op:?}/{fault:?}: {err:?}"
            );
        }
    }
}

fn collect_bodies(threads: &[(String, beadroll_test_support::Json)]) -> Vec<String> {
    let mut bodies = Vec::new();
    for (_, thread) in threads {
        for msg in thread["messages"].as_array().unwrap() {
            if let Some(body) = msg["body"].as_str() {
                bodies.push(body.to_owned());
            }
        }
    }
    bodies
}

fn assert_body_present(machine: &Machine, cwd: &Path, marker: &str) {
    let threads = read_all_threads_canonical(machine, cwd);
    let bodies = collect_bodies(&threads);
    assert!(
        bodies.iter().any(|body| body == marker),
        "expected {marker:?} on {}, found {bodies:?}",
        machine.name()
    );
}

fn run_fault_sweep_for(op: WriteOp, name: &str) {
    let sandbox = crate::sandbox();
    let mut env = SweepEnv::new(&sandbox, name);
    for fault in FaultKind::ALL {
        env.run_case(op, fault);
    }
    env.assert_full_convergence();
}

#[test]
fn board_fault_sweep_recovers_all_injected_failures_on_post() {
    run_fault_sweep_for(WriteOp::Post, "board-fault-sweep-post");
}

#[test]
fn board_fault_sweep_recovers_all_injected_failures_on_reply() {
    run_fault_sweep_for(WriteOp::Reply, "board-fault-sweep-reply");
}

#[test]
fn board_fault_sweep_recovers_all_injected_failures_on_sync() {
    run_fault_sweep_for(WriteOp::Sync, "board-fault-sweep-sync");
}
