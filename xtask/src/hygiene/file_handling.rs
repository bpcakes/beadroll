use super::product::{is_test_only, product_code};

const PRIVATE_MODES: &str = "crates/beadroll-store/src/fs.rs";
const REPLACED_SYNC_GIT: &str = "crates/beadroll-sync/src/link/replaced.rs";

fn own_file_handling(name: &str, text: &str) -> Vec<String> {
    if is_test_only(name) {
        return Vec::new();
    }
    let store = name.starts_with("crates/beadroll-store/src/");
    let sync = name.starts_with("crates/beadroll-sync/src/");
    let mode = regex!(r"&\s*0o777\)?\s*!=\s*0o[67]00");
    let rename = regex!(r"\bfs::rename\(");
    let step = regex!(r"\b\w*(?:Step|STEP|step)_?[0-9]\w*");
    let rules = [
        (
            mode,
            (store || sync) && name != PRIVATE_MODES,
            "enforce_private_file or enforce_private_dir",
        ),
        (
            rename,
            sync && name != REPLACED_SYNC_GIT,
            "link::replaced for sync.git, prepare_atomic for a file",
        ),
        (step, store || sync, "a name that says what the step does"),
    ];
    let code = product_code(text);
    (rules.into_iter())
        .filter(|(_, checked, _)| *checked)
        .flat_map(|(pattern, _, instead)| {
            pattern.find_iter(&code).map(move |found| {
                let shown = format!("{} (use {instead})", found.as_str());
                super::diagnostic(name, text, found.start(), &shown)
            })
        })
        .collect()
}

#[test]
fn store_files_are_handled_in_one_way_each() {
    super::check_rust_sources("these have one place of their own:", own_file_handling);
}

#[test]
fn a_private_mode_a_rename_and_a_numbered_step_are_found_elsewhere() {
    let text = "fn a() { if (meta.mode() & 0o777) != 0o600 { fchmod(&file); } }\n\
                fn b() { if stat.st_mode & 0o777 != 0o700 {} }\n\
                fn c() { std::fs::rename(&git_dir, &aside); }\n\
                enum Step2Plan {}\nconst STEP4_CLEANUP: u8 = 5;\n\
                // Step 1: append\nfn d() { assert_eq!(meta.mode() & 0o777, 0o600); }\n";
    let lines = |name: &str| -> Vec<String> {
        let mut found: Vec<String> = (own_file_handling(name, text).iter())
            .map(|shown| shown.split(": ").next().expect("a place").to_owned())
            .collect();
        found.sort();
        found
    };
    let sync = "crates/beadroll-sync/src/link/fetch.rs";
    assert_eq!(lines(sync), [1, 2, 3, 4, 5].map(|n| format!("{sync}:{n}")));
    assert_eq!(
        lines(PRIVATE_MODES),
        [4, 5].map(|n| format!("{PRIVATE_MODES}:{n}"))
    );
    assert_eq!(lines(REPLACED_SYNC_GIT).len(), 4);
    assert!(lines("crates/beadroll/src/commands/info.rs").is_empty());
}
