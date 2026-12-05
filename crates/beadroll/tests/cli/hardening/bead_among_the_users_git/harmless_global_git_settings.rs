use beadroll_test_support::{Machine, code};

use super::scratch_git_config;

const SIGNING_AND_PUSH: [&str; 5] = [
    "[commit]\n\tgpgSign = true\n[gpg]\n\tformat = ssh\n[user]\n\tsigningKey = /nonexistent\n",
    "[push]\n\tgpgSign = if-asked\n",
    "[push]\n\tdefault = nothing\n",
    "[transfer]\n\tfsckObjects = true\n[receive]\n\tfsckObjects = true\n",
    "[fetch]\n\tprune = true\n\tpruneTags = true\n",
];

const PROTOCOL_AND_REPOSITORY: [&str; 4] = [
    "[protocol]\n\tversion = 0\n",
    "[protocol]\n\tversion = 1\n",
    "[safe]\n\tbareRepository = explicit\n",
    "[core]\n\tfsmonitor = true\n",
];

const FORMAT_AND_HOUSEKEEPING: [&str; 4] = [
    "[init]\n\tdefaultRefFormat = reftable\n",
    "[gc]\n\tauto = 1\n\tautoDetach = false\n",
    "[core]\n\tautocrlf = true\n\tsafecrlf = true\n",
    "[color]\n\tui = always\n",
];

fn round(text: &str) {
    let sandbox = crate::sandbox();
    let genv = scratch_git_config(&sandbox, text);
    let mut a = Machine::new(&sandbox, "a");
    let mut b = Machine::new(&sandbox, "b");
    for machine in [&mut a, &mut b] {
        machine.extra.extend(genv.clone());
    }
    a.bead(["init"]);
    let created = a.bead(["create", "one"]).expect("the created issue");
    let issue = created["id"].as_str().expect("an id").to_owned();
    a.bead(["sync"]);
    b.bead(["sync"]);
    b.bead(["claim", &issue]);
    let competing = a.run(["claim", &issue, "--json"]);
    assert_eq!(code(&competing), "ALREADY_CLAIMED", "{text}");
    b.bead(["close", &issue, "-r", "done"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    assert_eq!(a.export(), b.export(), "{text}");
    assert_eq!(a.bead(["show", &issue]), b.bead(["show", &issue]), "{text}");
    let shown = a.bead(["show", &issue]).expect("show prints a list");
    assert_eq!(shown[0]["status"].as_str(), Some("closed"), "{text}");
}

#[test]
fn signing_push_and_fetch_settings_are_harmless() {
    for text in SIGNING_AND_PUSH {
        round(text);
    }
}

#[test]
fn protocol_and_repository_settings_are_harmless() {
    for text in PROTOCOL_AND_REPOSITORY {
        round(text);
    }
}

#[test]
fn format_and_housekeeping_settings_are_harmless() {
    for text in FORMAT_AND_HOUSEKEEPING {
        round(text);
    }
}
