use std::io::Write as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use beadroll_git::{Ended, PushOutcome, push_outcome};
use beadroll_test_support::{
    Machine, Sandbox, executable, json_member, parse_json, printed_id, shell_quoted,
};

use super::{Env, Setting, WINNER_IDENTITY, applied, git_is_translated, locales};
use crate::hardening::contains_bytes;

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn space(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == 0x0b
}

fn names_the_lost_race(stderr: &[u8]) -> bool {
    const HEAD: &[u8] = b" ! [rejected]";
    const TAIL: &[u8] = b" -> refs/beads/journal (non-fast-forward)";
    (0..stderr.len()).any(|start| {
        let Some(rest) = stderr[start..].strip_prefix(HEAD) else {
            return false;
        };
        let spaces = rest.iter().take_while(|byte| **byte == b' ').count();
        let rest = &rest[spaces..];
        let word = rest.iter().take_while(|byte| !space(**byte)).count();
        spaces > 0 && word > 0 && rest[word..].starts_with(TAIL)
    })
}

fn git_in(env: &Env, git_dir: &Path, args: &[&str], data: Option<&[u8]>) -> Output {
    let mut command = Command::new("git");
    command
        .args(args)
        .env_clear()
        .envs(env)
        .env("GIT_DIR", git_dir)
        .current_dir(git_dir)
        .stdin(if data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(data) = data {
        let mut input = child.stdin.take().expect("git's standard input");
        input.write_all(data).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn printed(output: &Output) -> String {
    String::from_utf8(output.stdout.clone())
        .unwrap()
        .trim()
        .to_owned()
}

struct Tokens {
    base: Env,
    remote: PathBuf,
    client: PathBuf,
    c1: String,
    c2: String,
    c3: String,
}

impl Tokens {
    fn new(sandbox: &Sandbox) -> Tokens {
        let empty = sandbox.root().join("empty.gitconfig");
        std::fs::write(&empty, "").unwrap();
        let remote = sandbox.bare("tokens-remote.git");
        let client = sandbox.bare("tokens-client.git");
        let mut base: Env = std::env::vars_os()
            .filter(|(key, _)| {
                let key = key.as_encoded_bytes();
                !["GIT_", "LC_", "LANG"]
                    .iter()
                    .any(|prefix| key.starts_with(prefix.as_bytes()))
            })
            .collect();
        base.insert("GIT_CONFIG_GLOBAL".into(), empty.into());
        for (key, value) in [
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@example.invalid"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@example.invalid"),
        ] {
            base.insert(key.into(), value.into());
        }
        let made =
            |args: &[&str], data: Option<&[u8]>| printed(&git_in(&base, &client, args, data));
        let blob = made(&["hash-object", "-w", "--stdin"], Some(b"x\n"));
        let entry = format!("100644 blob {blob}\tf\n");
        let tree = made(&["mktree"], Some(entry.as_bytes()));
        let c1 = made(&["commit-tree", &tree, "-m", "one"], None);
        let c2 = made(&["commit-tree", &tree, "-m", "two"], None);
        let c3 = made(&["commit-tree", &tree, "-p", &c1, "-m", "three"], None);
        let tokens = Tokens {
            base,
            remote,
            client,
            c1,
            c2,
            c3,
        };
        let first = tokens.push(&tokens.base, "-q", &tokens.c1);
        assert!(first.status.success(), "{}", lossy(&first.stderr));
        tokens
    }

    fn push(&self, env: &Env, how: &str, commit: &str) -> Output {
        let to = self.remote.to_str().expect("a UTF-8 path");
        let refspec = format!("{commit}:refs/beads/journal");
        git_in(env, &self.client, &["push", how, to, &refspec], None)
    }

    fn outcome(&self, pushed: &Output, commit: &str) -> PushOutcome {
        let refspec = format!("{commit}:refs/beads/journal");
        let ended = match pushed.status.code() {
            Some(code) => Ended::Exit(code),
            None => Ended::Signal(pushed.status.signal().unwrap_or_default()),
        };
        push_outcome(ended, &pushed.stdout, &pushed.stderr, &refspec).0
    }

    fn reset(&self) {
        let args = ["update-ref", "refs/beads/journal", &self.c1];
        git_in(&self.base, &self.remote, &args, None);
    }

    fn lost_race(&self, name: &str, env: &Env) {
        let lost = self.push(env, "--quiet", &self.c2);
        let said = lossy(&lost.stderr);
        assert!(!lost.status.success(), "{name}: {said}");
        assert!(names_the_lost_race(&lost.stderr), "{name}: {said}");
        let porcelain = self.push(env, "--porcelain", &self.c2);
        let line = format!(
            "!\t{}:refs/beads/journal\t[rejected] (non-fast-forward)",
            self.c2
        );
        assert!(
            contains_bytes(&porcelain.stdout, line.as_bytes()),
            "{name}: {}",
            lossy(&porcelain.stdout)
        );
        assert_eq!(
            self.outcome(&porcelain, &self.c2),
            PushOutcome::Rejected,
            "{name}"
        );
        if name == "C" {
            let english = contains_bytes(&lost.stderr, b"error: failed to push some refs");
            assert!(english, "{name}: {said}");
        } else {
            let english = contains_bytes(&lost.stderr, b"failed to push some refs");
            assert!(!english, "{name}: {said}");
        }
    }

    fn refusal(&self, name: &str, env: &Env) {
        let refused = self.push(env, "--porcelain", &self.c3);
        let said = format!("{}\n{}", lossy(&refused.stdout), lossy(&refused.stderr));
        assert!(!refused.status.success(), "{name}: {said}");
        let rejected = contains_bytes(&refused.stdout, b"[remote rejected]");
        assert!(rejected, "{name}: {said}");
        let declined = contains_bytes(&refused.stdout, b"(pre-receive hook declined)");
        assert!(declined, "{name}: {said}");
        assert_eq!(
            self.outcome(&refused, &self.c3),
            PushOutcome::Refused,
            "{name}"
        );
    }

    fn server_race(&self, name: &str, env: &Env) {
        let raced = self.push(env, "--porcelain", &self.c3);
        let said = format!("{}\n{}", lossy(&raced.stdout), lossy(&raced.stderr));
        assert!(!raced.status.success(), "{name}: {said}");
        let locked = b"remote: error: cannot lock ref 'refs/beads/journal'";
        assert!(contains_bytes(&raced.stderr, locked), "{name}: {said}");
        let line = format!("!\t{}:refs/beads/journal\t[remote rejected]", self.c3);
        let rejected = contains_bytes(&raced.stdout, line.as_bytes());
        assert!(rejected, "{name}: {said}");
        let stale = contains_bytes(&raced.stdout, b"(incorrect old value provided)")
            || contains_bytes(&raced.stdout, b"(failed to update ref)");
        assert!(stale, "{name}: {said}");
        assert_eq!(
            self.outcome(&raced, &self.c3),
            PushOutcome::Rejected,
            "{name}"
        );
    }
}

fn rejection_tokens(settings: &[(&'static str, Setting)]) {
    let sandbox = crate::sandbox();
    let tokens = Tokens::new(&sandbox);
    let hook = tokens.remote.join("hooks").join("pre-receive");
    let refuse = "#!/bin/sh\ncat >/dev/null\necho 'policy: refs/beads/* are read-only here' \
                  >&2\nexit 1\n";
    let race = format!(
        "#!/bin/sh\ncat >/dev/null\nunset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY \
         GIT_ALTERNATE_OBJECT_DIRECTORIES\n{WINNER_IDENTITY}W=$(GIT_DIR={r} git rev-parse \
         refs/beads/journal)\nN=$(GIT_DIR={r} git commit-tree $W^{{tree}} -p $W -m winner)\n\
         GIT_DIR={r} git update-ref refs/beads/journal $N $W\nexit 0\n",
        r = shell_quoted(&tokens.remote)
    );
    for (name, setting) in settings {
        let env = applied(&tokens.base, setting);
        assert!(
            *name == "C" || git_is_translated(&env, sandbox.root()),
            "git has no translation for {name} on this machine"
        );
        if let Err(error) = std::fs::remove_file(&hook) {
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
        }
        tokens.reset();
        tokens.lost_race(name, &env);
        executable(&hook, refuse);
        tokens.refusal(name, &env);
        std::fs::write(&hook, &race).unwrap();
        tokens.server_race(name, &env);
    }
}

#[test]
fn git_words_the_rejections_bead_reads_in_the_c_locale() {
    let control: Vec<_> = locales()
        .into_iter()
        .filter(|(name, _)| *name == "C")
        .collect();
    assert_eq!(control.len(), 1, "locales() lists the C control");
    rejection_tokens(&control);
}

#[test]
#[ignore = "needs locales and git's translations: nextest's locales profile runs it"]
fn git_keeps_the_rejection_tokens_bead_reads_untranslated() {
    let translated: Vec<_> = locales()
        .into_iter()
        .filter(|(name, _)| *name != "C")
        .collect();
    assert_eq!(
        translated.len(),
        5,
        "the five translated settings the review ran"
    );
    rejection_tokens(&translated);
}

#[test]
#[ignore = "needs locales and git's translations: nextest's locales profile runs it"]
fn lost_races_are_recognised_and_retried_under_translated_git() {
    let measured = [
        "LANG=de_DE.UTF-8",
        "LANG=fr_FR.UTF-8",
        "LANGUAGE=de LANG=en_US.UTF-8",
    ];
    let chosen: Vec<_> = (locales().into_iter())
        .filter(|(name, _)| measured.contains(name))
        .collect();
    assert_eq!(
        chosen.len(),
        measured.len(),
        "locales() lists every one measured"
    );
    for (name, setting) in chosen {
        let sandbox = crate::sandbox();
        let mut m = Machine::new(&sandbox, "x");
        for (key, value) in &setting {
            m.extra.insert(key.into(), value.into());
        }
        assert!(
            git_is_translated(&m.env(None, "codex"), sandbox.root()),
            "git has no translation for {name} on this machine"
        );
        m.bead(["init", "--prefix", "ex"]);
        let key = printed_id(m.bead(["create", "one"]));
        let first = m.cmd(["sync", "--json"]).env("LC_ALL", "C").run();
        assert_eq!(first.returncode(), 0, "{name}: {}", first.stderr);
        let gate = sandbox.root().join("raced");
        let hook = sandbox.origin().join("hooks").join("pre-receive");
        let script = format!(
            "#!/bin/sh\ncat >/dev/null\nunset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY \
             GIT_ALTERNATE_OBJECT_DIRECTORIES\n{WINNER_IDENTITY}if mkdir {gate} 2>/dev/null; \
             then\n  W=$(GIT_DIR={origin} git rev-parse refs/beads/journal)\n  \
             N=$(GIT_DIR={origin} git commit-tree $W^{{tree}} -p $W -m winner)\n  \
             GIT_DIR={origin} git update-ref refs/beads/journal $N $W\nfi\nexit 0\n",
            gate = shell_quoted(&gate),
            origin = shell_quoted(sandbox.origin()),
        );
        executable(&hook, &script);
        m.bead(["comments", "add", &key, "racing", "--offline"]);
        let synced = m.run(["sync", "--json"]);
        assert_eq!(synced.returncode(), 0, "{name}: {}", synced.stderr);
        assert!(gate.exists(), "{name}");
        let result = parse_json(&synced.stdout).unwrap();
        assert_eq!(
            json_member(&result, "attempts").as_i64(),
            Some(2),
            "{name}: {result:?}"
        );
    }
}
