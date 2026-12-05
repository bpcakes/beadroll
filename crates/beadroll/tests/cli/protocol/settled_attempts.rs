use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use beadroll_store::glob_ending;
use beadroll_test_support::{
    Json, Machine, Sandbox, code, executable, git, git_on_path, parse_json, shell_quoted,
    wait_until,
};

const CRASH_AFTER_PUSH: &str = "BEAD_TEST_CRASH_AFTER_PUSH";

struct Reaudit {
    sandbox: Sandbox,
    a: Machine,
    b: Machine,
    key: String,
}

const GIVE_UP: &str = "2";

fn setup() -> Reaudit {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "ownership target"]).unwrap();
    let key = created["id"]
        .as_str()
        .expect("the new issue's id")
        .to_owned();
    a.bead(["sync"]);
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    Reaudit { sandbox, a, b, key }
}

impl Reaudit {
    fn pending_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for path in glob_ending(&self.a.store().join("pending"), ".json") {
            let text = std::fs::read_to_string(&path).unwrap();
            for line in text.lines().filter(|line| !line.trim().is_empty()) {
                let event = parse_json(line).unwrap();
                ids.push(event["id"].as_str().expect("an event id").to_owned());
            }
        }
        ids
    }

    fn settle(&self) -> Json {
        for machine in [&self.a, &self.b, &self.a, &self.b] {
            machine.bead(["sync"]);
        }
        assert_eq!(self.a.export(), self.b.export());
        assert_eq!(self.a.show(&self.key), self.b.show(&self.key));
        self.a.show(&self.key)
    }

    fn remote_tip(&self) -> String {
        let args = [
            OsStr::new("--git-dir"),
            self.sandbox.origin().as_os_str(),
            OsStr::new("rev-parse"),
            OsStr::new("refs/beads/journal"),
        ];
        git(args, None).trim().to_owned()
    }

    fn stalled_claim_stays_pending(&self, started: &Path, finished: &Path) {
        let result = self
            .a
            .cmd(["claim", &self.key, "--json"])
            .env("BEAD_NET_TIMEOUT", GIVE_UP)
            .run();
        assert_eq!(result.returncode(), 1, "{}", result.stderr);
        let answer = code(&result);
        assert!(
            ["REMOTE_UNREACHABLE", "UNRESOLVED"].contains(&answer.as_str()),
            "{answer}"
        );
        assert!(started.exists(), "timed out before receive hook");
        assert!(!finished.exists(), "hook did not remain in flight");
        assert_eq!(
            self.pending_ids().len(),
            1,
            "the unanswered attempt must stay pending"
        );
        assert!(self.a.show(&self.key).get("claim").is_none());
        let stalled = self
            .a
            .cmd(["sync", "--json"])
            .env("BEAD_NET_TIMEOUT", GIVE_UP)
            .run();
        assert_eq!(stalled.returncode(), 1, "{}", stalled.stdout);
        assert_eq!(code(&stalled), "REMOTE_UNREACHABLE");
        assert_eq!(
            self.pending_ids().len(),
            1,
            "an unsettled attempt is never dropped on a guess"
        );
        let note = "work while the attempt is unsettled";
        // the hook holds this push too: left to the default timeout it would outlast the hook
        let commented = self.a.cmd(["comments", "add", &self.key, note]);
        commented.env("BEAD_NET_TIMEOUT", GIVE_UP).json();
    }
}

fn comments(issue: &Json) -> Vec<&str> {
    let comments = issue["comments"].as_array().expect("the issue's comments");
    comments
        .iter()
        .map(|comment| comment["text"].as_str().expect("a comment's text"))
        .collect()
}

struct Touch(PathBuf);

impl Drop for Touch {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, b"");
    }
}

#[test]
fn multievent_update_lost_ack_applies_whole_transaction() {
    let s = setup();
    let crashed =
        s.a.cmd([
            "update",
            &s.key,
            "--claim",
            "--title",
            "accepted title",
            "--add-label",
            "accepted",
        ])
        .env(CRASH_AFTER_PUSH, "1")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);
    let before = s.a.show(&s.key);
    assert_eq!(before["title"].as_str(), Some("ownership target"));
    assert!(before.get("claim").is_none(), "{before:?}");
    let last = s.settle();
    assert_eq!(last["title"].as_str(), Some("accepted title"));
    assert_eq!(last["labels"], Json::from(vec![Json::from("accepted")]));
    assert_eq!(last["claim"]["thread"].as_str(), Some("a-thread-0001"));
    assert_eq!(
        s.a.bead(["info"]).unwrap()["integrity"],
        Json::Array(Vec::new())
    );
}

#[test]
fn delayed_push_after_timeout_and_absent_fetch_must_not_fork() {
    let s = setup();
    let root = s.sandbox.root();
    let started = root.join("hook-started");
    let release = root.join("hook-release");
    let finished = root.join("hook-finished");
    let hook = s.sandbox.origin().join("hooks").join("pre-receive");
    let script = format!(
        "#!/bin/sh\ntouch {}\nn=0\nwhile [ ! -f {} ] && [ \"$n\" -lt 400 ]; do sleep 0.05; \
         n=$((n+1)); done\ntouch {}\nexit 0\n",
        shell_quoted(&started),
        shell_quoted(&release),
        shell_quoted(&finished)
    );
    executable(&hook, &script);
    let previous_tip = s.remote_tip();
    let released = Touch(release);
    s.stalled_claim_stays_pending(&started, &finished);
    drop(released);
    let landed = || s.remote_tip() != previous_tip;
    wait_until("the delayed push to land", Duration::from_secs(30), landed);
    s.sandbox.await_remote_settled();
    let recovered = s.a.run(["sync", "--json"]);
    assert_eq!(
        recovered.returncode(),
        0,
        "late remote acceptance collided with new local tail: {}",
        recovered.stderr
    );
    assert_eq!(
        s.pending_ids(),
        Vec::<String>::new(),
        "the attempt is settled one way or the other"
    );
    let last = s.settle();
    assert_eq!(comments(&last), ["work while the attempt is unsettled"]);
    assert_eq!(
        s.a.bead(["info"]).unwrap()["integrity"],
        Json::Array(Vec::new())
    );
    if last.get("claim").is_some() {
        assert_eq!(last["claim"]["thread"].as_str(), Some("a-thread-0001"));
    } else {
        for machine in [&s.a, &s.b] {
            let claims = machine.bead(["claims"]).unwrap();
            assert_eq!(claims["claims"], Json::Array(Vec::new()));
        }
    }
}

#[test]
fn successful_push_with_nonzero_exit_must_preserve_accepted_claim() {
    let s = setup();
    let wrapper = s.sandbox.root().join("git-wrapper");
    std::fs::create_dir(&wrapper).unwrap();
    let git = shell_quoted(git_on_path());
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = push ]; then\n  {git} \"$@\" || exit $?\n  exit 1\nfi\nexec \
         {git} \"$@\"\n"
    );
    executable(wrapper.join("git"), &script);
    let mut path = wrapper.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").expect("the test's PATH"));
    let result = s.a.cmd(["claim", &s.key, "--json"]).env("PATH", path).run();
    s.b.bead(["sync"]);
    let shown = s.b.show(&s.key);
    let accepted = shown.get("claim").expect("b sees the claim").clone();
    assert_eq!(result.returncode(), 0, "{}", result.stderr);
    s.a.bead(["comments", "add", &s.key, "work after retry"]);
    assert_eq!(s.a.bead(["sync"]).unwrap()["integrity"].as_i64(), Some(0));
    assert_eq!(s.a.show(&s.key)["claim"], accepted);
}
