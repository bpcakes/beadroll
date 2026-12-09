use std::process::{Command, Stdio};

use beadroll_test_support::{Invocation, Machine, Sandbox, code, parse_json};

const REF: &str = "refs/beads/équipe";

fn codeset(name: &str) -> Option<String> {
    let (_, codeset) = name.split_once('.')?;
    let kept = codeset.chars().filter(char::is_ascii_alphanumeric);
    Some(kept.map(|c| c.to_ascii_lowercase()).collect())
}

fn installed(wanted: &str) -> String {
    let language = |name: &str| name.split('.').next().map(str::to_owned);
    let listed = Command::new("locale")
        .arg("-a")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    let found = listed
        .lines()
        .find(|name| language(name) == language(wanted) && codeset(name) == codeset(wanted));
    let found = found.unwrap_or_else(|| panic!("locale -a lists no {wanted} locale here"));
    found.to_owned()
}

fn under<'m>(invocation: Invocation<'m>, locale: &str) -> Invocation<'m> {
    invocation.env("LC_ALL", locale).env("LANG", locale)
}

fn coordination_refs(sandbox: &Sandbox) -> Vec<String> {
    let listed = beadroll_test_support::git_command()
        .args(["for-each-ref", "--format=%(refname)", "refs/beads"])
        .current_dir(sandbox.origin())
        .stdin(Stdio::null())
        .output()
        .expect("git starts");
    let said = String::from_utf8_lossy(&listed.stderr);
    assert!(listed.status.success(), "git for-each-ref: {said}");
    let refs = String::from_utf8_lossy(&listed.stdout);
    refs.split_whitespace().map(str::to_owned).collect()
}

struct Setup {
    a: Machine,
    b: Machine,
    key: String,
}

fn set_up(sandbox: &Sandbox) -> Setup {
    let config = format!(r#"{{"workspace": "ws-locale-0001", "ref": "{REF}"}}"#);
    let (a, b) = (Machine::new(sandbox, "a"), Machine::new(sandbox, "b"));
    for machine in [&a, &b] {
        std::fs::write(machine.checkout().join(".beadroll.json"), &config).unwrap();
    }
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "shared work"]).expect("the new issue");
    let key = created["id"].as_str().expect("an id").to_owned();
    a.bead(["sync"]);
    b.bead(["sync"]);
    Setup { a, b, key }
}

fn reads_a_valid_utf8_config(wanted: &str) {
    let locale = installed(wanted);
    let sandbox = crate::sandbox();
    let Setup { b, .. } = set_up(&sandbox);
    let info = under(b.cmd(["info", "--json"]), &locale).run();
    assert_eq!(
        info.returncode(),
        0,
        "a valid UTF-8 config was refused under {locale}: {}",
        info.stderr
    );
    let info = parse_json(&info.stdout).unwrap();
    assert_eq!(info["ref"].as_str(), Some(REF), "{info:?}");
}

#[test]
#[ignore = "needs locales and git's translations: nextest's locales profile runs it"]
fn latin1_session_resolves_the_committed_ref() {
    let latin1 = installed("en_US.ISO8859-1");
    let sandbox = crate::sandbox();
    let Setup { b, .. } = set_up(&sandbox);
    let info = under(b.cmd(["info", "--json"]), &latin1).run();
    assert_eq!(info.returncode(), 0, "{}", info.stderr);
    let info = parse_json(&info.stdout).unwrap();
    assert_eq!(
        info["ref"].as_str(),
        Some(REF),
        "the committed ref was decoded in the locale's encoding"
    );
}

#[test]
#[ignore = "needs locales and git's translations: nextest's locales profile runs it"]
fn latin1_claim_excludes_a_utf8_claim() {
    let latin1 = installed("en_US.ISO8859-1");
    let sandbox = crate::sandbox();
    let Setup { a, b, key } = set_up(&sandbox);
    let claim = b.cmd(["claim", &key, "--json"]).thread("b-agent");
    let first = under(claim, &latin1).run();
    assert_eq!(first.returncode(), 0, "{}", first.stderr);
    let second = a.cmd(["claim", &key, "--json"]).thread("a-agent").run();
    let refs = coordination_refs(&sandbox);
    assert_eq!(
        code(&second),
        "ALREADY_CLAIMED",
        "two agents both hold a confirmed claim on {key}; the remote has refs {refs:?}"
    );
    assert_eq!(refs, [REF], "one tracker, one coordination ref");
}

#[test]
#[ignore = "needs locales and git's translations: nextest's locales profile runs it"]
fn ascii_locale_reads_a_valid_utf8_config() {
    reads_a_valid_utf8_config("en_US.US-ASCII");
}

#[test]
fn c_locale_reads_a_valid_utf8_config() {
    reads_a_valid_utf8_config("C");
}
