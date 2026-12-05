use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use beadroll_test_support::{Machine, json, parse_json};

mod hangup_of_the_controlling_terminal;
mod prune_after_a_fetch;
mod prune_on_the_private_sync_repo;
mod pty_output_matches_pipe_output;
mod recovery_from_a_pruned_remote;
mod remote_maintenance;
mod sync_under_a_controlling_terminal_cannot_prompt;

type Claims = Vec<(String, String, String)>;

fn claims_of(machine: &Machine) -> Claims {
    let listed = machine
        .bead(["claims"])
        .expect("bead claims prints a record");
    let rows = listed["claims"].as_array().expect("a list of claims");
    let text = |value: &beadroll_test_support::Json| value.as_str().expect("a string").to_owned();
    let mut claims: Claims = rows
        .iter()
        .map(|c| (text(&c["id"]), text(&c["owner"]), text(&c["state"])))
        .collect();
    claims.sort();
    claims
}

fn converge_and_compare(machines: &[&Machine], remote: &Path) -> BTreeMap<String, Claims> {
    for _ in 0..2 {
        for machine in machines {
            machine.bead(["sync"]);
        }
    }
    let exports: BTreeSet<String> = machines.iter().map(|m| m.export()).collect();
    let claims: BTreeMap<String, Claims> = machines
        .iter()
        .map(|m| (m.name().to_owned(), claims_of(m)))
        .collect();
    assert_eq!(exports.len(), 1, "exports differ between machines");
    let first = machines[0].name();
    for (name, seen) in &claims {
        assert_eq!(seen, &claims[first], "claims on {name} differ from {first}");
    }
    for machine in machines {
        let info = machine.bead(["info"]).expect("info");
        assert_eq!(info["integrity"], json!([]), "{}", machine.name());
        assert_eq!(
            info["waiting_events"].as_i64(),
            Some(0),
            "{}",
            machine.name()
        );
        assert_eq!(info["pending_ownership"], json!([]), "{}", machine.name());
    }
    let fsck = beadroll_test_support::git_command()
        .arg("--git-dir")
        .arg(remote)
        .args(["fsck", "--full", "--strict"])
        .output()
        .expect("git starts");
    assert!(
        fsck.status.success(),
        "{}",
        String::from_utf8_lossy(&fsck.stderr)
    );
    claims
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let index = (self.next() * items.len() as f64) as usize;
        &items[index.min(items.len() - 1)]
    }
}

fn tail(text: &str, count: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars[chars.len().saturating_sub(count)..].iter().collect()
}

type Outcome = (
    BTreeMap<String, String>,
    Vec<(usize, String, Vec<String>, String)>,
);

fn mixed_ops(
    machines: &[&Machine],
    keys: &[String],
    steps: usize,
    seed: u64,
    mut after_remote_op: Option<&mut dyn FnMut()>,
) -> Outcome {
    let mut rng = Rng(seed);
    let (mut owner, mut unexpected) = (BTreeMap::new(), Vec::new());
    for step in 0..steps {
        let machine = *rng.pick(machines);
        let key = rng.pick(keys).clone();
        let roll = rng.next();
        let (op, args) = if roll < 0.3 {
            ("sync", vec!["sync".to_owned()])
        } else if roll < 0.55 {
            ("claim", vec!["claim".to_owned(), key.clone()])
        } else if roll < 0.75 {
            ("release", vec!["release".to_owned(), key.clone()])
        } else {
            let notes = format!("step {step}");
            let words = ["update", &key, "--notes", &notes];
            ("update", words.map(str::to_owned).to_vec())
        };
        let run = machine.run(args.iter().map(String::as_str).chain(["--json"]));
        if run.returncode() == 0 {
            match op {
                "claim" => {
                    owner.insert(key, machine.name().to_owned());
                }
                "release" => {
                    owner.remove(&key);
                }
                _ => {}
            }
        } else {
            let code = parse_json(&run.stderr)
                .ok()
                .and_then(|error| error["error"]["code"].as_str().map(str::to_owned))
                .unwrap_or_else(|| tail(&run.stderr, 300));
            if !["ALREADY_CLAIMED", "NOT_OWNER", "ISSUE_NOT_FOUND"].contains(&code.as_str()) {
                unexpected.push((step, machine.name().to_owned(), args, code));
            }
        }
        if op != "update"
            && let Some(after) = after_remote_op.as_mut()
        {
            after();
        }
    }
    (owner, unexpected)
}

fn script(line: &str, env: &BTreeMap<OsString, OsString>) -> Command {
    let mut command = Command::new("script");
    command.env_clear().envs(env);
    if cfg!(target_os = "linux") {
        command
            .args(["-qec", line, "/dev/null"])
            .env("SHELL", "/bin/sh");
    } else {
        command.args(["-q", "/dev/null", "/bin/sh", "-c", line]);
    }
    command
}
