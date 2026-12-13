use beadroll_test_support::code;

use super::scratch_git_config;

type Settings = &'static [(&'static str, &'static str)];

const SIGNING_AND_PUSH: [Settings; 5] = [
    &[
        ("commit.gpgSign", "true"),
        ("gpg.format", "ssh"),
        ("user.signingKey", "/nonexistent"),
    ],
    &[("push.gpgSign", "if-asked")],
    &[("push.default", "nothing")],
    &[
        ("transfer.fsckObjects", "true"),
        ("receive.fsckObjects", "true"),
    ],
    &[("fetch.prune", "true"), ("fetch.pruneTags", "true")],
];

const PROTOCOL_AND_REPOSITORY: [Settings; 4] = [
    &[("protocol.version", "0")],
    &[("protocol.version", "1")],
    &[("safe.bareRepository", "explicit")],
    &[("core.fsmonitor", "true")],
];

const FORMAT_AND_HOUSEKEEPING: [Settings; 4] = [
    &[("init.defaultRefFormat", "reftable")],
    &[("gc.auto", "1"), ("gc.autoDetach", "false")],
    &[("core.autocrlf", "true"), ("core.safecrlf", "true")],
    &[("color.ui", "always")],
];

fn round(settings: Settings) {
    let sandbox = crate::sandbox();
    let genv = scratch_git_config(&sandbox, settings);
    let [mut a, mut b] = sandbox.machines(["a", "b"]);
    for machine in [&mut a, &mut b] {
        machine.extra.extend(genv.clone());
    }
    let issue = super::publish_one(&a);
    b.bead(["sync"]);
    b.bead(["claim", &issue]);
    let competing = a.run(["claim", &issue, "--json"]);
    assert_eq!(code(&competing), "ALREADY_CLAIMED", "{settings:?}");
    b.bead(["close", &issue, "-r", "done"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    assert_eq!(a.export(), b.export(), "{settings:?}");
    assert_eq!(
        a.bead(["show", &issue]),
        b.bead(["show", &issue]),
        "{settings:?}"
    );
    let shown = a.bead(["show", &issue]).expect("show prints a list");
    assert_eq!(shown[0]["status"].as_str(), Some("closed"), "{settings:?}");
}

#[test]
fn signing_push_and_fetch_settings_are_harmless() {
    for settings in SIGNING_AND_PUSH {
        round(settings);
    }
}

#[test]
fn protocol_and_repository_settings_are_harmless() {
    for settings in PROTOCOL_AND_REPOSITORY {
        round(settings);
    }
}

#[test]
fn format_and_housekeeping_settings_are_harmless() {
    for settings in FORMAT_AND_HOUSEKEEPING {
        round(settings);
    }
}
