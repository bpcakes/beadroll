use super::super::{World, str_of};
use crate::json::{Object, Value};

pub(super) fn act(world: &mut World, m: usize) {
    let (issues, _) = world.issues(m);
    let roll = world.rng.below(100);
    let issue = world.rng.pick(&issues).cloned();
    let Some(issue) = issue.filter(|_| roll >= 10) else {
        let mut fields = Object::new();
        fields.insert("title".into(), Value::from(format!("t{roll}")));
        fields.insert("status".into(), Value::from("open"));
        let mut data = Object::new();
        let key = ["a1", "b2", "c3", "d4", "e5", "f6"][world.rng.below(6)];
        data.insert("key".into(), Value::from(format!("pr-{key}")));
        data.insert("fields".into(), Value::from(fields));
        world.write(m, "create", None, data);
        return;
    };
    let mut data = Object::new();
    match roll {
        10..=15 => {
            data.insert("text".into(), Value::from(format!("c{roll}")));
            world.write(m, "comment", Some(issue), data);
        }
        16..=19 => {
            let mut fields = Object::new();
            fields.insert("description".into(), Value::from(format!("d{roll}")));
            data.insert("fields".into(), Value::from(fields));
            world.write(m, "set", Some(issue), data);
        }
        _ => world.own(m, issue),
    }
}

struct Known {
    id: String,
    machine: usize,
    thread: String,
}

impl World {
    fn claims_on(&self, m: usize, issue: &str) -> Vec<Known> {
        (self.machines[m].known.iter())
            .filter_map(|at| {
                let written = &self.events[*at];
                let value = &written.value;
                let claim = value.get("op").and_then(Value::as_str) == Some("claim");
                (claim && str_of(value.get("issue")) == issue).then(|| Known {
                    id: self.id_of(*at),
                    machine: written.machine,
                    thread: str_of(value.get("actor").and_then(|actor| actor.get("thread"))),
                })
            })
            .collect()
    }

    pub(in super::super) fn own(&mut self, m: usize, issue: String) {
        let known = self.claims_on(m, &issue);
        let mine: Vec<&Known> = known.iter().filter(|known| known.machine == m).collect();
        let roll = self.rng.below(100);
        let ended = self
            .rng
            .pick(&mine)
            .map(|own| (own.id.clone(), own.thread.clone()));
        let taken = self.rng.pick(&known).map(|other| other.id.clone());
        let mut data = Object::new();
        let (op, thread) = match roll {
            0..=21 => {
                data.insert("mode".into(), Value::from("online"));
                ("claim", None)
            }
            22..=33 => {
                data.insert("mode".into(), Value::from("offline"));
                ("claim", None)
            }
            34..=43 => {
                data.insert("mode".into(), Value::from("online"));
                if let Some(taken) = taken {
                    data.insert("takeover".into(), Value::from(taken));
                    let reason = ["gone", "stale", "handed over"][roll % 3];
                    data.insert("reason".into(), Value::from(reason));
                }
                ("claim", None)
            }
            44..=85 => {
                let op = match roll {
                    44..=61 => "release",
                    62..=79 => "close",
                    _ => "delete",
                };
                if op != "release" {
                    data.insert("reason".into(), Value::from("done"));
                } else if roll.is_multiple_of(2) {
                    data.insert("reason".into(), Value::from("for now"));
                }
                match ended.filter(|_| op == "release" || !roll.is_multiple_of(3)) {
                    Some((claim, thread)) => {
                        data.insert("claim".into(), Value::from(claim));
                        (op, Some(thread))
                    }
                    None => (op, None),
                }
            }
            _ => ("reopen", None),
        };
        self.write_as(m, thread.as_deref(), op, Some(issue), data);
    }

    pub(in super::super) fn race(&mut self) {
        let (one, _) = self.issues(1);
        let (two, _) = self.issues(2);
        let both: Vec<String> = one
            .into_iter()
            .filter(|issue| two.contains(issue))
            .collect();
        let Some(issue) = self.rng.pick(&both).cloned() else {
            return;
        };
        for m in [1, 2] {
            let mut data = Object::new();
            data.insert("mode".into(), Value::from("online"));
            self.write(m, "claim", Some(issue.clone()), data);
        }
        self.sync(1);
        self.sync(2);
    }
}
