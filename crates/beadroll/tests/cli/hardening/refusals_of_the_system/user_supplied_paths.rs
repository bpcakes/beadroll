use std::path::{Path, PathBuf};

use beadroll_test_support::{RestoreMode, Run, json_member, path_text};
use rustix::fs::{Access, access};

fn line_count(text: &str) -> usize {
    let breaks = [
        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
    ];
    let mut count = 0;
    let mut open = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if breaks.contains(&c) {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            count += 1;
            open = false;
        } else {
            open = true;
        }
    }
    count + usize::from(open)
}

fn file_and_directory(root: &Path) {
    std::fs::write(root.join("afile"), "x").unwrap();
    std::fs::create_dir(root.join("adir")).unwrap();
}

#[track_caller]
fn assert_io(run: &Run, what: &str) {
    assert!(!run.crashed(), "{what}: {}", run.stderr);
    crate::fixtures::error_document(run, "IO");
}

#[test]
fn oserror_on_a_user_supplied_input_path_is_io_and_writes_nothing() {
    let Some((sandbox, a, key)) = super::permission_case() else {
        return;
    };
    a.bead(["sync"]);
    let root = sandbox.root();
    file_and_directory(root);
    let noread = root.join("noread");
    std::fs::write(&noread, "x").unwrap();
    let _restore = RestoreMode::set(&noread, 0o000);
    std::os::unix::fs::symlink("loop", root.join("loop")).unwrap();
    let paths: [PathBuf; 6] = [
        root.join("missing"),
        root.join("adir"),
        noread,
        root.join("loop"),
        root.join("n".repeat(300)),
        root.join("afile").join("x"),
    ];
    let info = a.bead(["info"]).expect("bead info prints a record");
    let before = json_member(&info, "events").clone();
    for path in &paths {
        let name = path.file_name().expect("a name").to_string_lossy();
        let label: String = name.chars().take(12).collect();
        let path = path_text(path);
        let commands: [&[&str]; 5] = [
            &["update", &key, "--description-file", path],
            &["create", "t", "--description-file", path],
            &["comments", "add", &key, "-f", path],
            &["import", path],
            &["update", &key, "--claim", "--description-file", path],
        ];
        for argv in commands {
            let proc = a.run(argv.iter().chain(&["--json"]));
            assert_io(&proc, &format!("{label} {}", argv[0]));
        }
    }
    let info = a.bead(["info"]).expect("bead info prints a record");
    assert_eq!(json_member(&info, "events"), &before);
    let shown = a.show(&key);
    assert!(shown.get("claim").is_none(), "{shown:?}");
}

#[test]
fn export_output_path_errors_are_io_and_missing_parents_are_created() {
    let Some((sandbox, a, _)) = super::permission_case() else {
        return;
    };
    let root = sandbox.root();
    file_and_directory(root);
    let locked = root.join("locked");
    std::fs::create_dir(&locked).unwrap();
    let _restore = RestoreMode::set(&locked, 0o500);
    let mut bad: Vec<(&str, PathBuf)> = vec![
        ("EISDIR", root.join("adir")),
        ("EACCES", locked.join("out.jsonl")),
        ("ENAMETOOLONG", root.join("n".repeat(300))),
        ("ENOTDIR", root.join("afile").join("out.jsonl")),
    ];
    if access("/dev", Access::WRITE_OK).is_err() {
        bad.push(("/dev/stdout", PathBuf::from("/dev/stdout")));
    }
    for (name, path) in &bad {
        let proc = a.run(["export", "-o", path_text(path), "--json"]);
        assert_io(&proc, name);
    }
    assert_eq!(std::fs::read_to_string(root.join("afile")).unwrap(), "x");
    let left: Vec<PathBuf> = std::fs::read_dir(root.join("adir"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(left, Vec::<PathBuf>::new());
    let target = root.join("new").join("deeper").join("out.jsonl");
    let proc = a.run(["export", "-o", path_text(&target), "--json"]);
    assert_eq!(proc.returncode(), 0, "{}", proc.stderr);
    assert_eq!(line_count(&std::fs::read_to_string(&target).unwrap()), 1);
}
