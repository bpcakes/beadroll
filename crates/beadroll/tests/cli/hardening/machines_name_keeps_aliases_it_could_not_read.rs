use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::json::{Format, write};
use beadroll_test_support::{Json, Machine, Run, Sandbox, json, parse_json, skipped_as_root};

fn others() -> Json {
    json!({"abcd0001": "desktop", "abcd0002": "ci"})
}

fn well_formed() -> String {
    write(&others(), Format::INDENTED).expect("the names") + "\n"
}

fn setup(sandbox: &Sandbox) -> (Machine, PathBuf) {
    let machine = Machine::new(sandbox, "aliases");
    machine.bead(["init", "--prefix", "ex"]);
    let aliases = machine.home().join("aliases.json");
    (machine, aliases)
}

fn name_over(machine: &Machine, aliases: &Path, text: &str, mode: u32) -> (Run, String) {
    let own = format!("{}=new", machine.id());
    std::fs::write(aliases, text).unwrap();
    std::fs::set_permissions(aliases, Permissions::from_mode(mode)).unwrap();
    let named = machine.run(["machines", "--name", own.as_str(), "--json"]);
    std::fs::set_permissions(aliases, Permissions::from_mode(0o600)).unwrap();
    let after = std::fs::read_to_string(aliases).unwrap();
    (named, after)
}

fn check_kept(machine: &Machine, aliases: &Path, label: &str, text: &str, mode: u32) {
    let (named, after) = name_over(machine, aliases, text, mode);
    assert!(!named.crashed(), "{label}: {}", named.stderr);
    if named.returncode() != 0 {
        let answer = parse_json(&named.stderr)
            .unwrap_or_else(|error| panic!("{label}: {error}: {}", named.stderr));
        let has_error = answer
            .as_object()
            .is_some_and(|members| members.contains_key("error"));
        assert!(has_error, "{label}: {}", named.stderr);
        assert_eq!(
            after, text,
            "{label}: refused, but aliases.json was rewritten anyway"
        );
    } else {
        let others = others();
        let names = others.as_object().expect("the names");
        for (ident, alias) in names {
            let alias = alias.as_str().expect("a name");
            assert!(
                after.contains(&format!("\"{alias}\"")),
                "{label}: {ident}={alias} lost; aliases.json is now {after:?}"
            );
        }
    }
}

#[test]
fn a_hand_edited_file_with_a_trailing_comma_keeps_every_name() {
    let sandbox = crate::sandbox();
    let (machine, aliases) = setup(&sandbox);
    let (named, after) = name_over(&machine, &aliases, &well_formed(), 0o600);
    assert_eq!(named.returncode(), 0, "{}", named.stderr);
    let merged = parse_json(&after).unwrap_or_else(|error| panic!("{error}: {after}"));
    let mut expected = beadroll_core::json::Object::new();
    expected.insert("abcd0001".into(), json!("desktop"));
    expected.insert("abcd0002".into(), json!("ci"));
    expected.insert(machine.id(), json!("new"));
    let expected = Json::from(expected);
    assert_eq!(merged, expected);
    let cases = [
        (
            "trailing comma",
            "{\n \"abcd0001\": \"desktop\",\n \"abcd0002\": \"ci\",\n}\n".to_owned(),
        ),
        ("byte order mark", format!("\u{feff}{}", well_formed())),
    ];
    for (label, text) in cases {
        check_kept(&machine, &aliases, label, &text, 0o600);
    }
}

#[test]
fn a_file_of_the_wrong_shape_keeps_every_name() {
    let sandbox = crate::sandbox();
    let (machine, aliases) = setup(&sandbox);
    let text = "[[\"abcd0001\", \"desktop\"], [\"abcd0002\", \"ci\"]]\n";
    check_kept(&machine, &aliases, "list", text, 0o600);
}

#[test]
fn an_unreadable_file_keeps_every_name() {
    if skipped_as_root("root reads mode-0 files") {
        return;
    }
    let sandbox = crate::sandbox();
    let (machine, aliases) = setup(&sandbox);
    check_kept(&machine, &aliases, "EACCES", &well_formed(), 0);
}
