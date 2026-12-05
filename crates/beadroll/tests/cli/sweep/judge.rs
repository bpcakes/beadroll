//! Checks that each command's answer matches the remote state immediately afterward, refusals
//! included. Refusal may also reflect the acting machine's unpublished writes; a concurrent
//! follow-up may use the remote state before either operation.

use beadroll_test_support::Json;

use super::UNCERTAIN;
use super::call::{Rc, Step};
use super::run::{Earlier, OBS, Remote, Run};

/// The refusals a command may answer with, when the remote agrees.
const REFUSALS: [&str; 4] = [
    "NOT_OWNER",
    "ALREADY_CLAIMED",
    "CLAIMED_BY_OTHER",
    "VALIDATION",
];

/// What the judge knows of a step: the owner label of whoever ran it, the issue it named, that
/// issue on the remote and as the acting machine sees it.
struct Facts<'a> {
    step: &'a Step,
    me: String,
    /// `X` or `Z`, when the command names one of them.
    key: Option<char>,
    /// The issue as the remote holds it.
    issue: Option<&'a Json>,
    /// The remote's confirmed claim of it.
    held: Option<&'a Json>,
    /// The remote's status of it.
    status: Option<&'a str>,
    /// The issue as the acting machine sees it, including the remote state before a concurrent
    /// follow-up.
    seen: Json,
}

impl Facts<'_> {
    /// Whether the command line holds `word`.
    fn has(&self, word: &str) -> bool {
        self.step.argv.iter().any(|arg| arg == word)
    }

    /// The owner of the remote claim, or its empty-state representation.
    fn holder(&self) -> String {
        self.held
            .map_or_else(|| "None".to_owned(), |held| text(&held["owner"]))
    }

    /// Whether the remote's claim is held by someone other than the one who ran the step.
    fn held_by_other(&self) -> bool {
        self.held
            .is_some_and(|held| held["owner"].as_str() != Some(&self.me))
    }

    /// Whether the acting machine shows a claim of someone other than the one who ran the step.
    fn seen_held_by_other(&self) -> bool {
        let local = &self.seen["claim"];
        local.truthy() && local["owner"].as_str() != Some(&self.me)
    }
}

/// A member rendered as text, using `None` for an absent value.
fn text(value: &Json) -> String {
    match value {
        Json::Null => "None".to_owned(),
        Json::Str(text) => text.clone(),
        other => super::run::shown(other),
    }
}

/// Whether a status says the issue is done: closed, or deleted.
fn done(status: Option<&str>) -> bool {
    matches!(status, Some("closed" | "tombstone"))
}

impl Run {
    /// Judges `step`, run by `who` (machine, thread), against `remote`, what the observer read
    /// right after it. Exits 98, 99 and -9 (the fault itself) and the uncertain codes are excused,
    /// and nothing is judged when the remote could not be read. `earlier`: the step ran beside
    /// another, and its answer may rest on the remote before both.
    pub(super) fn judge(
        &self,
        step: &Step,
        remote: &Remote,
        who: (&str, &str),
        earlier: Option<&Earlier>,
    ) {
        let uncertain = step
            .code
            .as_deref()
            .is_some_and(|code| UNCERTAIN.contains(&code));
        if matches!(step.rc, Rc::Exit(98 | 99 | -9)) || uncertain || remote.is_empty() {
            return;
        }
        let facts = self.facts(step, remote, who, earlier);
        let verb = step.argv[0].as_str();
        let claims =
            matches!(verb, "claim" | "takeover") || (verb == "update" && facts.has("--claim"));
        let (succeeded, code) = (step.rc.is(0), step.code.as_deref());
        if claims && succeeded {
            self.judge_claimed(&facts);
        } else if claims && code == Some("ALREADY_CLAIMED") {
            let mine = facts.held.is_none() || !facts.held_by_other();
            if mine && !facts.seen_held_by_other() {
                let why = format!(
                    "refused as already claimed but the remote owner is {}",
                    facts.holder()
                );
                self.bad(&facts, &why);
            }
        } else if claims && code == Some("VALIDATION") {
            if !done(facts.status) && !done(facts.seen["status"].as_str()) {
                let status = facts.status.unwrap_or("None");
                self.bad(
                    &facts,
                    &format!("refused as done but the remote status is {status}"),
                );
            }
        } else if verb == "release" && (succeeded || code == Some("NOT_OWNER")) {
            if facts.held.is_some() && !facts.held_by_other() {
                self.bad(&facts, "the remote still has this actor as owner");
            }
        } else if matches!(verb, "close" | "delete") && succeeded {
            self.judge_ended(&facts, verb);
        } else if matches!(verb, "close" | "delete") {
            if let Some(why) = refused_end(&facts) {
                self.bad(&facts, &why);
            }
        } else if verb == "sync" && succeeded {
            self.judge_synced(&facts, earlier);
        } else if !succeeded && !code.is_some_and(|code| REFUSALS.contains(&code)) {
            self.bad(&facts, "unexpected failure");
        }
    }

    /// What the judge knows of `step`.
    fn facts<'a>(
        &self,
        step: &'a Step,
        remote: &'a Remote,
        who: (&str, &str),
        earlier: Option<&Earlier>,
    ) -> Facts<'a> {
        let me = self.label(who.0, who.1);
        let names = |letter| step.argv.iter().any(|arg| arg == self.keys.of(letter));
        let key = ['X', 'Z'].into_iter().find(|letter| names(*letter));
        let mut seen = Json::Object(Default::default());
        if let Some(key) = key {
            let machine = self.machine(&step.machine);
            let shown = ["show", self.keys.of(key)];
            seen = self
                .call(machine, &shown, &step.thread, None, "view of actor")
                .first();
        }
        let issue = key.and_then(|key| remote.get(&key));
        let held = issue
            .map(|issue| &issue["claim"])
            .filter(|claim| claim.truthy());
        let status = issue.and_then(|issue| issue["status"].as_str());
        let mut facts = Facts {
            step,
            me,
            key,
            issue,
            held,
            status,
            seen,
        };
        if let Some(earlier) = earlier {
            facts.seen = before_both(&facts, earlier);
        }
        facts
    }

    /// A claim (or a takeover, or an update with `--claim`) reported done: the remote must hold
    /// this actor's claim, or the issue closed when the update closed it, with everything the
    /// update bundled.
    fn judge_claimed(&self, facts: &Facts<'_>) {
        if facts.has("--status") && facts.has("closed") {
            if facts.status != Some("closed") {
                let status = facts.status.unwrap_or("None");
                self.bad(
                    facts,
                    &format!("reported done but the remote has status {status}"),
                );
            }
        } else if facts.held.is_none() || facts.held_by_other() {
            let why = format!(
                "reported claimed but the remote owner is {}",
                facts.holder()
            );
            self.bad(facts, &why);
        }
        let issue = facts.issue.unwrap_or(&Json::Null);
        if facts.has("--title") && issue["title"].as_str() != Some("edited") {
            self.bad(
                facts,
                "reported done but the remote lacks the bundled title",
            );
        }
        if facts.has("--parent") && issue["parent"].as_str() != Some(self.keys.of('P')) {
            let parent = text(&issue["parent"]);
            self.bad(
                facts,
                &format!("reported done but the remote parent is {parent}"),
            );
        }
    }

    /// A close or a delete reported done, with no warning in its JSON: the remote must have it.
    fn judge_ended(&self, facts: &Facts<'_>, verb: &str) {
        let want = if verb == "close" {
            "closed"
        } else {
            "tombstone"
        };
        if facts.status != Some(want) {
            let step = facts.step;
            let (argv, status) = (step.argv.join(" "), facts.status.unwrap_or("None"));
            let local = text(&facts.seen["status"]);
            self.violation(format!(
                "UNPUBLISHED {} {argv} -> rc 0 (json carries no warning): remote status {status}, \
                 local status {local}",
                step.step
            ));
        }
    }

    /// A sync reported success: this machine's export must be the remote's (or, beside another
    /// command, the remote's before both).
    fn judge_synced(&self, facts: &Facts<'_>, earlier: Option<&Earlier>) {
        let (step, machine) = (facts.step, self.machine(&facts.step.machine));
        let mine = self.call(
            machine,
            &["export"],
            &step.thread,
            None,
            "export after sync",
        );
        let theirs = self.call(&self.obs, &["export"], OBS, None, "observer export");
        let before = earlier.is_some_and(|earlier| mine.raw == earlier.export);
        if mine.raw != theirs.raw && !before {
            let why = "sync reported success but this machine's export differs from the remote's";
            self.bad(facts, why);
        }
    }

    /// Records the step's answer as inconsistent with the remote, and why.
    fn bad(&self, facts: &Facts<'_>, why: &str) {
        let step = facts.step;
        let code = step.code.as_deref().unwrap_or("");
        let argv = step.argv.join(" ");
        self.violation(format!(
            "{} {argv} -> rc {} {code}: {why}",
            step.step, step.rc
        ));
    }
}

/// Why a close or a delete that failed is inconsistent with the remote, if it is: the one refusal
/// either gives, CLAIMED_BY_OTHER, needs another owner's claim on the remote or on the acting
/// machine; any other failure is unexpected.
fn refused_end(facts: &Facts<'_>) -> Option<String> {
    match facts.step.code.as_deref() {
        Some("CLAIMED_BY_OTHER") if facts.held_by_other() || facts.seen_held_by_other() => None,
        Some("CLAIMED_BY_OTHER") => Some(format!(
            "refused as claimed by another but the remote owner is {}",
            facts.holder()
        )),
        _ => Some("unexpected failure".to_owned()),
    }
}

/// The issue as the actor sees it, for a step run beside another: a claim someone else held on the
/// remote before both, which this actor does not hold now, counts as seen; so does an issue that
/// was already closed or deleted.
fn before_both(facts: &Facts<'_>, earlier: &Earlier) -> Json {
    let mut seen = facts.seen.clone();
    let before = facts.key.and_then(|key| earlier.remote.get(&key));
    let Some(before) = before else {
        return seen;
    };
    let Json::Object(members) = &mut seen else {
        return seen;
    };
    let claim = &before["claim"];
    let others = claim.truthy() && claim["owner"].as_str() != Some(&facts.me);
    if others && !facts.held_by_other() {
        let own = members.get("claim").filter(|own| own.truthy()).cloned();
        members.insert("claim".to_owned(), own.unwrap_or_else(|| claim.clone()));
    }
    let status = &before["status"];
    if done(status.as_str()) {
        members.insert("status".to_owned(), status.clone());
    }
    seen
}

/// A close or delete refused as claimed by another is consistent only with another owner's claim,
/// on the remote or on the acting machine; any other failure of either is unexpected.
#[test]
fn a_refused_close_is_checked_against_the_remote() {
    use beadroll_test_support::json;

    let me = "codex:m1-a1@aaaa0001";
    let step = |code: &str| Step {
        step: "R".to_owned(),
        machine: "m1".to_owned(),
        thread: "m1-a1".to_owned(),
        argv: ["close", "sw-x", "--reason", "done"]
            .map(str::to_owned)
            .to_vec(),
        rc: Rc::Exit(1),
        code: Some(code.to_owned()),
        ms: 1,
        out: None,
        raw: String::new(),
        err: String::new(),
    };
    let other = json!({"owner": "codex:m1-a2@aaaa0001"});
    let mine = json!({"owner": (me)});
    let free = json!({});
    let judged = |step: &Step, held: Option<&Json>, seen: &Json| {
        refused_end(&Facts {
            step,
            me: me.to_owned(),
            key: Some('X'),
            issue: None,
            held,
            status: Some("open"),
            seen: json!({"claim": (seen.clone())}),
        })
    };
    let refused = step("CLAIMED_BY_OTHER");
    assert_eq!(judged(&refused, Some(&other), &free), None);
    assert_eq!(judged(&refused, None, &other), None, "the actor's own view");
    let lie = judged(&refused, None, &free).expect("no one else holds it");
    assert!(lie.contains("remote owner is None"), "{lie}");
    let own = judged(&refused, Some(&mine), &mine).expect("the actor holds it");
    assert!(own.contains(me), "{own}");
    for code in ["NOT_OWNER", "ALREADY_CLAIMED", "VALIDATION"] {
        assert_eq!(
            judged(&step(code), Some(&other), &other).as_deref(),
            Some("unexpected failure"),
            "{code}"
        );
    }
}
