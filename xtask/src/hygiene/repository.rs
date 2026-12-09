use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use regex_lite::Regex;

use crate::workspace;

const SHAPES: [(&str, &str); 3] = [
    (
        "a home directory",
        r"/(?:Users|home)/[A-Za-z][A-Za-z0-9._-]*/",
    ),
    ("a .local hostname", r"\b[a-z0-9][a-z0-9-]*\.local\b"),
    (
        "an ssh target",
        r"\b[a-z][a-z0-9_-]*@[a-z0-9][a-z0-9-]*(?:-[0-9]+)\b",
    ),
];

const ALLOWED: [&str; 1] = ["/home/hostname/"];

fn findings<'n>(
    root: &Path,
    names: impl IntoIterator<Item = &'n str>,
) -> Result<Vec<String>, String> {
    let shapes: Vec<(&str, Regex)> = (SHAPES.iter())
        .map(|&(what, pattern)| (what, Regex::new(pattern).expect("a valid pattern")))
        .collect();
    let mut found = Vec::new();
    for (name, text) in super::read_utf8_files(root, names, &[".png", ".jsonl"])? {
        for (what, shape) in &shapes {
            for shown in shape.find_iter(&text) {
                if ALLOWED.contains(&shown.as_str()) {
                    continue;
                }
                let line = text[..shown.start()].matches('\n').count() + 1;
                found.push(format!("{name}:{line}: {what}: {}", shown.as_str()));
            }
        }
    }
    Ok(found)
}

#[test]
fn tracked_files_name_no_machine_or_user() {
    let names = super::tracked(&[], "README.md");
    let found = findings(&workspace::root(), names.iter().map(String::as_str))
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(found.is_empty(), "\n{}", found.join("\n"));
}

#[test]
fn only_text_that_is_not_utf8_is_passed_over() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let home = format!("/{}/{}/", "Users", "someone");
    let latin1 = [b"caf\xe9 ".as_slice(), home.as_bytes()].concat();
    std::fs::write(dir.path().join("latin1.txt"), latin1).expect("a Latin-1 file");
    let skipped = findings(dir.path(), ["latin1.txt"]);
    assert_eq!(skipped, Ok(Vec::new()));
    let locked = dir.path().join("locked.txt");
    std::fs::write(&locked, &home).expect("a text file");
    std::fs::set_permissions(&locked, Permissions::from_mode(0o000)).expect("its mode");
    if std::fs::read(&locked).is_ok() {
        return;
    }
    let failed = findings(dir.path(), ["locked.txt"]);
    let error = failed.expect_err("an unreadable file fails the scan");
    assert!(error.starts_with("locked.txt: "), "{error}");
}

#[test]
fn each_shape_finds_what_it_names() {
    let finds = |what: &str, text: &str| {
        let (_, pattern) = SHAPES
            .iter()
            .find(|(name, _)| *name == what)
            .expect("a shape");
        let shape = Regex::new(pattern).expect("a valid pattern");
        shape
            .find_iter(text)
            .map(|m| m.as_str().to_owned())
            .collect::<Vec<_>>()
    };
    let home = format!("cd /{}/{}/src", "Users", "someone");
    assert_eq!(
        finds("a home directory", &home),
        [format!("/{}/{}/", "Users", "someone")]
    );
    let host = format!("ping {}.{} now", "box-2", "local");
    assert_eq!(
        finds("a .local hostname", &host),
        [format!("{}.{}", "box-2", "local")]
    );
    let ssh = format!("ssh {}@{}-{}-x", "dev", "linux", "3");
    assert_eq!(
        finds("an ssh target", &ssh),
        [format!("{}@{}-{}", "dev", "linux", "3")]
    );
    assert!(finds("an ssh target", "bead@localhost and git@github.com").is_empty());
    assert!(finds("a .local hostname", "Box.locally").is_empty());
}
