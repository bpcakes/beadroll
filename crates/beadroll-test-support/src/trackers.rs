use crate::{Json, Machine, Sandbox, converge, printed_id};

pub fn published_issue(
    sandbox: &Sandbox,
    make: fn(&Sandbox, &str) -> Machine,
    name: &str,
    prefix: &str,
    title: &str,
) -> (Machine, String) {
    let a = make(sandbox, name).initialized(prefix);
    let key = printed_id(a.bead(["create", title]));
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
        let (a, key) = published_issue(&sandbox, Machine::new, names[0], "ex", title);
        let b = Machine::new(&sandbox, names[1]).synced();
        Self { sandbox, a, b, key }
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
        self.sandbox.remote_journal().expect("a remote journal")
    }
}
