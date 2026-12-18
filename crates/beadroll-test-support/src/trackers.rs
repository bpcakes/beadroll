use crate::{Invocation, Json, Machine, Sandbox, converge};

// Both crash points are portable across releases tested via BEAD_UNDER_TEST.
#[track_caller]
pub fn crash_before_push(command: Invocation<'_>) {
    let run = command
        .append_failpoint("ownership.before-publish=exit(98)")
        .run();
    run.assert_exit(98);
}

pub fn crashing_after_push<'m>(machine: &'m Machine, args: &[&str]) -> Invocation<'m> {
    machine
        .cmd(args)
        .append_failpoint("ownership.after-publish-ok=exit(99)")
}

#[track_caller]
pub fn crash_after_push(machine: &Machine, args: &[&str]) {
    let run = crashing_after_push(machine, args).run();
    assert_eq!(run.returncode(), 99, "{args:?}: {}", run.stderr);
}

pub fn published_issue(
    sandbox: &Sandbox,
    make: fn(&Sandbox, &str) -> Machine,
    name: &str,
    prefix: &str,
    title: &str,
) -> (Machine, String) {
    let a = make(sandbox, name);
    a.bead(["init", "--prefix", prefix, "--offline"]);
    let key = a.create_with(title, &["--offline"]);
    (a.synced(), key)
}

pub struct PublishedPair {
    pub sandbox: Sandbox,
    pub a: Machine,
    pub b: Machine,
    pub key: String,
}

impl PublishedPair {
    pub fn new(sandbox: Sandbox, names: [&str; 2], title: &str) -> Self {
        Self::with_machines(sandbox, names, title, Machine::new)
    }

    pub fn with_machines(
        sandbox: Sandbox,
        names: [&str; 2],
        title: &str,
        make: fn(&Sandbox, &str) -> Machine,
    ) -> Self {
        let (a, key) = published_issue(&sandbox, make, names[0], "ex", title);
        let b = make(&sandbox, names[1]).synced();
        Self { sandbox, a, b, key }
    }

    pub fn for_claim_update(sandbox: Sandbox, make: fn(&Sandbox, &str) -> Machine) -> Self {
        Self::with_machines(sandbox, ["fences-a", "fences-b"], "before", make)
    }

    #[track_caller]
    pub fn assert_atomic_update(issue: &Json) {
        let claimed = issue.get("claim").is_some();
        let title = issue["title"].as_str().expect("a title");
        let labels = issue
            .get("labels")
            .map(|list| list.as_array().expect("a list of labels"))
            .unwrap_or_default();
        match (claimed, title, labels) {
            (false, "before", []) => {}
            (true, "after", [label]) if label.as_str() == Some("accepted") => {}
            _ => panic!("a partial claim, title and label update was visible: {issue:?}"),
        }
    }

    pub fn ownership(sandbox: Sandbox) -> Self {
        Self::new(sandbox, ["a", "b"], "ownership target")
    }

    pub fn settle(&self) -> Json {
        converge(&[&self.a, &self.b]);
        let issue = self.a.show(&self.key);
        assert_eq!(issue, self.b.show(&self.key));
        issue
    }

    pub fn remote_tip(&self) -> String {
        self.sandbox.journal_tip()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_helpers_preserve_existing_failpoints() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let mut machine = Machine::new(&sandbox, "fp");
        machine
            .extra
            .insert("BEAD_FAILPOINTS".into(), "backoff@always=skip".into());
        let after =
            crashing_after_push(&machine, &["-c", "printf '%s' \"$BEAD_FAILPOINTS\""]).run();
        assert_eq!(
            after.assert_ok().stdout,
            "backoff@always=skip;ownership.after-publish-ok=exit(99)"
        );
        let before = machine
            .cmd(["-c", "printf '%s' \"$BEAD_FAILPOINTS\""])
            .env("BEAD_FAILPOINTS", "fetch.retry@always=skip")
            .append_failpoint("ownership.before-publish=exit(98)")
            .run();
        assert_eq!(
            before.assert_ok().stdout,
            "fetch.retry@always=skip;ownership.before-publish=exit(98)"
        );
    }
}
