use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use beadroll_test_support::{Json, parse_json};

use super::{OBS, Remote, Run, lock, shown};

impl Run {
    pub(super) fn observe(&self, after: &str) -> Remote {
        let x = self.keys.of('X');
        let label = format!("view after {after}");
        let views = self.machines().map(|(machine, thread)| {
            let step = self.call(machine, &["show", x], thread, None, &label);
            (machine.name(), step.first())
        });
        let remote = self.remote();
        if self.schedule.op == "reclaim"
            && let Some(issue) = remote.get(&'X')
        {
            self.check_reclaim(after, issue);
        }
        let accepted = self.accepted_ids();
        for (name, view) in views {
            let claim = &view["claim"];
            if claim.truthy() {
                let id = claim["id"].as_str().expect("a claim's id");
                if !accepted.contains(id) {
                    let text = format!(
                        "after {after}: {name} counts claim {id} the remote never accepted"
                    );
                    self.violation(text);
                }
                let generation = claim["generation"].as_i64().expect("a claim's generation");
                let mut generations = lock(&self.generations);
                let history = generations.entry(name.to_owned()).or_default();
                if let Some(last) = history.last().copied()
                    && generation < last
                {
                    let text = format!(
                        "after {after}: {name} generation went back {last} -> {generation}"
                    );
                    self.violation(text);
                }
                history.push(generation);
            }
            if view["lost_claims"].truthy() {
                let lost = shown(&view["lost_claims"]);
                self.violation(format!("after {after}: {name} shows lost_claims {lost}"));
            }
        }
        remote
    }

    fn check_reclaim(&self, after: &str, issue: &Json) {
        let original = self.label("m2", super::B1);
        let operator = self.label("m1", super::A1);
        let successor = self.label("m1", super::A2);
        let held = issue["claim"]["owner"].as_str();
        let history = issue["claim_history"].as_array().unwrap_or_default();
        let open = held.is_none() && issue["status"].as_str() == Some("open");
        let pair = |takeover: &Json, release: &Json, owner: &str| {
            takeover["how"].as_str() == Some("takeover")
                && takeover["owner"].as_str() == Some(owner)
                && release["how"].as_str() == Some("release")
                && release["owner"].as_str() == Some(&operator)
        };
        let complete = match history {
            [] => held == Some(&original),
            [takeover, release] => {
                pair(takeover, release, &original) && (held == Some(&successor) || open)
            }
            [first, released, next, ended] => {
                open && pair(first, released, &original)
                    && pair(next, ended, &successor)
                    && self.reclaimed_successor(issue)
            }
            _ => false,
        };
        if !complete {
            self.violation(format!(
                "after {after}: invalid reclaim history {}",
                shown(issue)
            ));
        }
    }

    // After a delivered answer, repeating the unguarded command is a new request.
    pub(in crate::sweep) fn reclaimed_successor(&self, issue: &Json) -> bool {
        if self.schedule.op != "reclaim" {
            return false;
        }
        let [first, _, next, _] = issue["claim_history"].as_array().unwrap_or_default() else {
            return false;
        };
        let steps = lock(&self.steps);
        let answer = |label: &str| {
            steps
                .iter()
                .find(|step| step.step == label && step.rc.is(0))
                .and_then(|step| step.out.as_ref())
        };
        let (Some(original), Some(other), Some(repeated)) =
            (answer("op"), answer("O"), answer("R"))
        else {
            return false;
        };
        next["id"].as_str().is_some()
            && original["issues"][0]["owner"] == first["owner"]
            && other[0]["claim"]["id"] == next["id"]
            && repeated["issues"][0]["owner"] == next["owner"]
    }

    fn remote(&self) -> Remote {
        let step = self.call(&self.obs, &["sync"], OBS, None, "observer sync");
        if !step.rc.is(0) {
            let text = format!("observer could not read the remote: {}", step.err);
            self.violation(text);
            return Remote::new();
        }
        let keys = ['X', 'Y', 'Z'].map(|letter| self.keys.of(letter));
        let argv = [&["show"][..], &keys[..]].concat();
        let shown = self.call(&self.obs, &argv, OBS, None, "observer show");
        let items = shown
            .out
            .as_ref()
            .and_then(Json::as_array)
            .unwrap_or_default();
        ['X', 'Y', 'Z']
            .into_iter()
            .zip(items.iter().cloned())
            .collect()
    }

    fn accepted_ids(&self) -> BTreeSet<String> {
        let mut ids = BTreeSet::new();
        let events = self.obs.store().join("events");
        for journal in entries(&events) {
            for file in entries(&journal.join("claims")) {
                if !file.to_string_lossy().ends_with(".json") {
                    continue;
                }
                let text = std::fs::read_to_string(&file).expect("an accepted attempt");
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    let event = parse_json(line).expect("an accepted attempt's event");
                    ids.insert(event["id"].as_str().expect("an event id").to_owned());
                }
            }
        }
        ids
    }
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(listing) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    listing
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect()
}
