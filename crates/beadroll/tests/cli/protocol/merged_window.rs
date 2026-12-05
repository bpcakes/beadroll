use std::path::Path;

use beadroll_store::{glob_ending, json_text, read_attempt};
use beadroll_test_support::{Gate, Json, Machine, Sandbox, beside};

struct Pair {
    sandbox: Sandbox,
    a: Machine,
    b: Machine,
    keys: [String; 3],
    own: String,
}

impl Pair {
    fn new() -> Pair {
        let sandbox = crate::sandbox();
        let (a, b) = (
            crate::rust_only(&sandbox, "a"),
            crate::rust_only(&sandbox, "b"),
        );
        a.bead(["init", "--prefix", "ex"]);
        let issue = |title| {
            let created = a.bead(["create", title]).expect("an issue");
            created["id"].as_str().expect("an id").to_owned()
        };
        let keys = [issue("first"), issue("second"), issue("third")];
        b.bead(["sync"]);
        let mut own = folders(&a);
        assert_eq!(own.len(), 1, "a has written alone: {own:?}");
        let own = own.pop().unwrap_or_default();
        Pair {
            sandbox,
            a,
            b,
            keys,
            own,
        }
    }

    fn theirs(&self) -> String {
        let mut own: Vec<String> = (folders(&self.b).into_iter())
            .filter(|folder| *folder != self.own)
            .collect();
        assert_eq!(own.len(), 1, "the folders b wrote alone: {own:?}");
        own.pop().unwrap_or_default()
    }

    fn causes_of_a_claim_while_copying(&self, path: &str) -> Vec<Json> {
        let from = self.b.store().join("events").join(path);
        let to = self.a.store().join("events").join(path);
        self.causes_of_a_claim_while(move || {
            let folder = to.parent().expect("a folder");
            std::fs::create_dir_all(folder).expect("a folder");
            std::fs::copy(&from, &to).expect("a copy");
            aged(folder);
        })
    }

    fn causes_of_a_claim_while(&self, write: impl FnOnce() + Send) -> Vec<Json> {
        let window = Gate::new(&self.sandbox, "window");
        let failpoints = format!("ownership.before-transaction={}", window.action());
        let (claimed, copied) = beside(
            || {
                let claim = self.a.cmd(["claim", &self.keys[0], "--json"]);
                claim.env("BEAD_FAILPOINTS", &failpoints).run()
            },
            |finished| window.meet(finished, write),
        );
        assert!(copied.is_some(), "the claim never reached the window");
        assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
        assert!(self.a.show(&self.keys[0]).get("claim").is_some());
        let claims = self.a.store().join("events").join(&self.own).join("claims");
        let attempts = glob_ending(&claims, ".json");
        assert_eq!(attempts.len(), 1, "{attempts:?}");
        let events = read_attempt(&attempts[0], None);
        events[0]["deps"].as_array().expect("causes").to_vec()
    }
}

fn aged(dir: &Path) {
    let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let opened = std::fs::File::open(dir).expect("a directory");
    let times = std::fs::FileTimes::new().set_modified(earlier);
    opened.set_times(times).expect("a time");
}

fn folders(machine: &Machine) -> Vec<String> {
    let entries = std::fs::read_dir(machine.store().join("events")).expect("a store");
    let names = entries.map(|entry| entry.expect("an entry").file_name());
    names
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

fn last_id(file: &Path) -> Json {
    let data = std::fs::read(file).expect("a journal file");
    let last = data.split(|b| *b == b'\n').rfind(|line| !line.is_empty());
    let event = json_text(last.expect("an event")).expect("an event");
    Json::from(event["id"].as_str().expect("an id"))
}

#[test]
fn a_claim_builds_on_a_segment_written_between_its_merge_and_its_transaction() {
    let s = Pair::new();
    s.b.bead(["comments", "add", &s.keys[1], "meanwhile", "--offline"]);
    let segment = format!("{}/000001.jsonl", s.theirs());
    let written = last_id(&s.b.store().join("events").join(&segment));
    let causes = s.causes_of_a_claim_while_copying(&segment);
    assert!(causes.contains(&written), "{written:?} among {causes:?}");
}

#[test]
fn a_claim_builds_on_an_event_appended_to_a_segment_it_has() {
    let s = Pair::new();
    s.b.bead(["comments", "add", &s.keys[1], "published"]);
    let segment = format!("{}/000001.jsonl", s.theirs());
    s.a.bead(["sync"]);
    s.b.bead(["comments", "add", &s.keys[1], "kept back", "--offline"]);
    let written = last_id(&s.b.store().join("events").join(&segment));
    let (from, to) = (
        s.b.store().join("events").join(&segment),
        s.a.store().join("events").join(&segment),
    );
    let causes = s.causes_of_a_claim_while(|| {
        let (theirs, ours) = (std::fs::read(&from).unwrap(), std::fs::read(&to).unwrap());
        let rest = theirs.strip_prefix(ours.as_slice()).expect("a longer copy");
        let mut file = std::fs::OpenOptions::new().append(true).open(&to).unwrap();
        std::io::Write::write_all(&mut file, rest).expect("an append");
    });
    assert!(causes.contains(&written), "{written:?} among {causes:?}");
}

#[test]
fn a_claim_builds_on_an_attempt_file_written_between_its_merge_and_its_transaction() {
    let s = Pair::new();
    s.b.bead(["claim", &s.keys[1], "--offline"]);
    let folder = s.theirs();
    let attempts = s.b.store().join("events").join(&folder).join("claims");
    let files = glob_ending(&attempts, ".json");
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().expect("a name").to_string_lossy();
    let written = last_id(&files[0]);
    let causes = s.causes_of_a_claim_while_copying(&format!("{folder}/claims/{name}"));
    assert!(causes.contains(&written), "{written:?} among {causes:?}");
}

#[test]
fn a_claim_builds_on_an_attempt_file_added_to_a_claims_directory_it_has() {
    let s = Pair::new();
    s.b.bead(["claim", &s.keys[1]]);
    let folder = s.theirs();
    s.a.bead(["sync"]);
    s.b.bead(["claim", &s.keys[2], "--offline"]);
    let names = |machine: &Machine| -> Vec<std::path::PathBuf> {
        let claims = machine.store().join("events").join(&folder).join("claims");
        glob_ending(&claims, ".json")
    };
    let known = names(&s.a);
    let new: Vec<_> = (names(&s.b).into_iter())
        .filter(|file| !known.iter().any(|k| k.file_name() == file.file_name()))
        .collect();
    assert_eq!(new.len(), 1, "{new:?}");
    let name = new[0].file_name().expect("a name").to_string_lossy();
    let written = last_id(&new[0]);
    let causes = s.causes_of_a_claim_while_copying(&format!("{folder}/claims/{name}"));
    assert!(causes.contains(&written), "{written:?} among {causes:?}");
}
