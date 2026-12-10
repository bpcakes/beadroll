use std::path::Path;

mod catch_alls;
mod deferred;
mod file_lengths;
mod finding_names;
mod import_lines;
mod lint_exemptions;
mod markdown;
mod modes_read_as_flags;
mod pathless_errors;
mod raw_bead_commands;
mod repository;
pub(crate) mod scan;

pub(crate) fn tracked(pathspecs: &[&str], expected: &str) -> Vec<String> {
    let listed = std::process::Command::new("git")
        .args(["ls-files", "-z", "--"])
        .args(pathspecs)
        .current_dir(crate::workspace::root())
        .output()
        .expect("git runs");
    assert!(listed.status.success(), "git ls-files failed");
    let names = String::from_utf8(listed.stdout).expect("UTF-8 file names");
    let names: Vec<String> = (names.split('\0'))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    assert!(
        names.iter().any(|name| name == expected),
        "{expected} not listed"
    );
    names
}

pub(crate) fn sources(pathspecs: &[&str], expected: &str) -> Vec<(String, String)> {
    let root = crate::workspace::root();
    (tracked(pathspecs, expected).into_iter())
        .map(|name| {
            let text = std::fs::read_to_string(root.join(&name))
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            (name, text)
        })
        .collect()
}

pub(crate) fn rust_sources() -> Vec<(String, String)> {
    sources(&["*.rs"], "xtask/src/hygiene.rs")
}

pub(crate) fn read_utf8_files<'n>(
    root: &Path,
    names: impl IntoIterator<Item = &'n str>,
    skip_suffixes: &[&str],
) -> Result<Vec<(&'n str, String)>, String> {
    let mut loaded = Vec::new();
    for name in names {
        let skipped = skip_suffixes.iter().any(|suffix| name.ends_with(suffix));
        let path = root.join(name);
        if !path.is_file() || skipped {
            continue;
        }
        let bytes = std::fs::read(&path).map_err(|error| format!("{name}: {error}"))?;
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        loaded.push((name, text));
    }
    Ok(loaded)
}
