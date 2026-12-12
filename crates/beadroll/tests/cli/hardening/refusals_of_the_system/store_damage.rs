use std::path::Path;

use beadroll_test_support::{Machine, RestoreMode, failure_code, skipped_as_root};

type Repair = Box<dyn FnOnce()>;

fn as_dir(path: &Path) -> Repair {
    let mut name = path.file_name().expect("a name").to_owned();
    name.push(".saved");
    let saved = path.with_file_name(name);
    std::fs::rename(path, &saved).unwrap();
    std::fs::create_dir(path).unwrap();
    let path = path.to_owned();
    Box::new(move || {
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&saved, &path).unwrap();
    })
}

fn chmod(path: &Path, mode: u32) -> Repair {
    let restore = RestoreMode::set(path, mode);
    Box::new(move || drop(restore))
}

fn pending_file(store: &Path) -> Repair {
    let pending = store.join("pending");
    if let Err(error) = std::fs::create_dir(&pending) {
        assert!(pending.is_dir(), "{error}");
    }
    std::fs::remove_dir(&pending).unwrap();
    std::fs::write(&pending, "x").unwrap();
    Box::new(move || std::fs::remove_file(&pending).unwrap())
}

#[test]
fn store_damage_is_answered_with_a_structured_code() {
    if skipped_as_root("chmod 0 does not deny access, so EACCES cannot be produced") {
        return;
    }
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let key = a.create("x");
    a.bead(["sync"]);
    let store = a.store();
    let journal = store.join("events").join(a.replica_id());
    let seg = journal.join("000001.jsonl");
    let claims = journal.join("claims");
    if let Err(error) = std::fs::create_dir(&claims) {
        assert!(claims.is_dir(), "{error}");
    }
    let damage = |name: &str| -> Repair {
        match name {
            "lock dir" => as_dir(&store.join("lock")),
            "lock 000" => chmod(&store.join("lock"), 0o000),
            "segment 000" => chmod(&seg, 0o000),
            "segment dir" => as_dir(&seg),
            "pending file" => pending_file(&store),
            "claims 0500" => chmod(&claims, 0o500),
            other => panic!("no damage {other:?}"),
        }
    };
    let damages = [
        "lock dir",
        "lock 000",
        "segment 000",
        "segment dir",
        "pending file",
        "claims 0500",
    ];
    for name in damages {
        let commands: [&[&str]; 5] = [
            &["show", &key],
            &["create", "n"],
            &["claim", &key],
            &["sync"],
            &["comments", "add", &key, "c"],
        ];
        for argv in commands {
            let repair = damage(name);
            let proc = a.run(argv.iter().chain(&["--json"]));
            repair();
            let _ = a.run(["release", &key]);
            assert!(!proc.crashed(), "{name} {}: {}", argv[0], proc.stderr);
            let writers = ["create", "claim", "sync", "comments"];
            let refused: &[&str] = match name {
                "lock dir" | "lock 000" => &writers,
                "segment 000" | "segment dir" => &["show", "create", "claim", "sync", "comments"],
                _ => &["claim"],
            };
            if refused.contains(&argv[0]) {
                assert_eq!(
                    (proc.returncode(), failure_code(&proc).as_deref()),
                    (1, Some("IO")),
                    "{name} {}: {}",
                    argv[0],
                    proc.stderr
                );
            }
            if proc.returncode() != 0 {
                let code = failure_code(&proc);
                assert!(
                    matches!(
                        code.as_deref(),
                        Some("IO" | "GIT_ERROR" | "REMOTE_UNREACHABLE")
                    ),
                    "{name} {}: {code:?}: {}",
                    argv[0],
                    proc.stderr
                );
            }
        }
    }
}
