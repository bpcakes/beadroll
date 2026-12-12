use std::path::{Path, PathBuf};
use std::time::Duration;

use beadroll_store::{glob_ending, json_text, read_attempt};

use crate::{Machine, Sandbox, append_bytes, backdate};

#[derive(Clone, Copy)]
pub enum Arrival {
    NewSegment,
    AppendedEvent,
    FirstAttempt,
    AdditionalAttempt,
}

pub struct MergeWindow {
    pub sandbox: Sandbox,
    pub a: Machine,
    pub b: Machine,
    pub keys: [String; 3],
    own: String,
}

impl MergeWindow {
    pub fn new(sandbox: Sandbox, make: fn(&Sandbox, &str) -> Machine, titles: [&str; 3]) -> Self {
        let (a, b) = (make(&sandbox, "a"), make(&sandbox, "b"));
        let a = a.initialized("ex");
        let keys = titles.map(|title| a.create(title));
        b.bead(["sync"]);
        let own = a.replica_id();
        assert_eq!(folders(&a), [own.as_str()], "a has written alone");
        Self {
            sandbox,
            a,
            b,
            keys,
            own,
        }
    }

    fn theirs(&self) -> String {
        let mut theirs = folders(&self.b);
        theirs.retain(|name| name != &self.own);
        assert_eq!(theirs.len(), 1, "the folders b wrote alone: {theirs:?}");
        theirs.pop().unwrap()
    }

    fn shared_claim(&self) -> PathBuf {
        self.b.bead(["claim", &self.keys[1]]);
        let folder = self.theirs();
        self.a.bead(["sync"]);
        Path::new(&folder).join("claims")
    }

    pub fn prepare(&self, arrival: Arrival) -> (String, impl FnOnce() + Send + use<>) {
        let local = self.a.store().join("events");
        let peer = self.b.store().join("events");
        let path = match arrival {
            Arrival::NewSegment => {
                self.b.bead([
                    "comments",
                    "add",
                    &self.keys[1],
                    "written meanwhile",
                    "--offline",
                ]);
                Path::new(&self.theirs()).join("000001.jsonl")
            }
            Arrival::AppendedEvent => {
                self.b.bead(["comments", "add", &self.keys[1], "published"]);
                let folder = self.theirs();
                self.a.bead(["sync"]);
                self.b
                    .bead(["comments", "add", &self.keys[1], "kept back", "--offline"]);
                Path::new(&folder).join("000001.jsonl")
            }
            Arrival::FirstAttempt => {
                self.b.bead(["claim", &self.keys[1], "--offline"]);
                let claims = Path::new(&self.theirs()).join("claims");
                only_attempt(&claims, &peer, &[])
            }
            Arrival::AdditionalAttempt => {
                let claims = self.shared_claim();
                self.b.bead(["claim", &self.keys[2], "--offline"]);
                let known = glob_ending(&local.join(&claims), ".json");
                only_attempt(&claims, &peer, &known)
            }
        };
        let from = peer.join(&path);
        let to = local.join(&path);
        let written = last_id(&from);
        (written, move || match arrival {
            Arrival::AppendedEvent => {
                let theirs = std::fs::read(from).unwrap();
                let ours = std::fs::read(&to).unwrap();
                let rest = theirs.strip_prefix(ours.as_slice()).expect("a longer copy");
                append_bytes(&to, rest);
            }
            _ => {
                let folder = to.parent().expect("a folder");
                std::fs::create_dir_all(folder).expect("a folder");
                std::fs::copy(from, &to).expect("a copy");
                backdate(folder, Duration::from_secs(60));
            }
        })
    }

    pub fn replace_attempt(&self) -> impl FnOnce() + Send + use<> {
        let claims = self.shared_claim();
        let local = self.a.store().join("events");
        let target = local.join(only_attempt(&claims, &local, &[]));
        move || {
            let new = target.with_extension("json.window");
            std::fs::copy(&target, &new).expect("a copy");
            std::fs::rename(&new, &target).expect("a rename");
            backdate(target.parent().expect("a folder"), Duration::from_secs(60));
        }
    }

    pub fn causes(&self) -> Vec<String> {
        let claims = self.a.store().join("events").join(&self.own).join("claims");
        let files = glob_ending(&claims, ".json");
        assert_eq!(files.len(), 1, "the claims accepted: {files:?}");
        let events = read_attempt(&files[0], None);
        assert_eq!(events.len(), 1, "{events:?}");
        let deps = events[0]["deps"].as_array().expect("causes");
        deps.iter()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect()
    }

    #[track_caller]
    pub fn assert_cause(&self, written: &str) {
        let causes = self.causes();
        assert!(
            causes.iter().any(|id| id == written),
            "{written} among {causes:?}"
        );
    }
}

fn folders(machine: &Machine) -> Vec<String> {
    let entries = std::fs::read_dir(machine.store().join("events")).expect("a store");
    entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn only_attempt(folder: &Path, root: &Path, known: &[PathBuf]) -> PathBuf {
    let mut files = glob_ending(&root.join(folder), ".json");
    files.retain(|file| {
        !known
            .iter()
            .any(|prior| prior.file_name() == file.file_name())
    });
    assert_eq!(files.len(), 1, "{files:?}");
    folder.join(files[0].file_name().expect("a name"))
}

fn last_id(file: &Path) -> String {
    let data = std::fs::read(file).expect("a journal file");
    let last = data.split(|b| *b == b'\n').rfind(|line| !line.is_empty());
    let event = json_text(last.expect("an event")).expect("an event");
    event["id"].as_str().expect("an id").to_owned()
}
