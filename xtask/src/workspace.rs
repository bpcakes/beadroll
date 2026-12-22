use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(test)]
use beadroll_test_support::os_args;

#[derive(Debug)]
pub(crate) enum Failure {
    Usage(String),
    Failed(String),
}

impl Failure {
    pub(crate) fn io(what: &str, path: &Path, error: &std::io::Error) -> Failure {
        Failure::Failed(format!("{what} {}: {error}", path.display()))
    }

    pub(crate) fn unreported(error: &std::io::Error) -> Failure {
        Failure::Failed(format!("cannot report: {error}"))
    }

    pub(crate) fn unknown_option(arg: &std::ffi::OsStr) -> Failure {
        Failure::Usage(format!("unknown option {}", arg.to_string_lossy()))
    }
}

pub(crate) fn under_test() -> Option<std::ffi::OsString> {
    std::env::var_os("BEAD_UNDER_TEST").filter(|bead| !bead.is_empty())
}

pub(crate) fn bead() -> Result<PathBuf, Failure> {
    match under_test() {
        Some(bead) => std::path::absolute(&bead)
            .map_err(|error| Failure::io("cannot resolve", Path::new(&bead), &error)),
        None => crate::check::build(&root()),
    }
}

pub(crate) fn root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap_or(manifest).to_path_buf()
}

pub(crate) fn executable() -> Result<PathBuf, Failure> {
    std::env::current_exe()
        .map_err(|error| Failure::Failed(format!("cannot find xtask's own executable: {error}")))
}

pub(crate) fn profile_dir() -> Result<PathBuf, Failure> {
    let exe = executable()?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| Failure::Failed(format!("{} has no directory", exe.display())))
}

pub(crate) fn target_dir() -> Result<PathBuf, Failure> {
    let profile = profile_dir()?;
    Ok(profile.parent().unwrap_or(&profile).to_path_buf())
}

pub(crate) fn output_dir(name: &str) -> Result<PathBuf, Failure> {
    let dir = target_dir()?.join(name);
    std::fs::create_dir_all(&dir).map_err(|error| Failure::io("cannot create", &dir, &error))?;
    Ok(dir)
}

/// A git that answers about this checkout, whatever repository the caller's variables name. It
/// keeps the global configuration, where `safe.directory` may be what admits the checkout.
pub(crate) fn git() -> Command {
    let mut command = Command::new("git");
    command
        .env_clear()
        .envs(beadroll_test_support::scrubbed_env())
        .current_dir(root());
    command
}

pub(crate) fn python() -> OsString {
    OsString::from("python3")
}

pub(crate) fn cargo() -> OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"))
}

pub(crate) fn flags<const N: usize>(
    args: Vec<OsString>,
    names: [&str; N],
) -> Result<[bool; N], Failure> {
    let mut enabled = [false; N];
    for arg in args {
        let Some(index) = names.iter().position(|name| arg == *name) else {
            return Err(Failure::unknown_option(&arg));
        };
        enabled[index] = true;
    }
    Ok(enabled)
}

pub(crate) fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' || c == '\u{7f}' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
#[track_caller]
pub(crate) fn assert_suite_flags(
    extra: &str,
    rejected: &str,
    parse: impl Fn(Vec<OsString>) -> Result<[bool; 2], Failure>,
) {
    for (flags, enabled) in [
        (&[][..], [false, false]),
        (&["--stress"], [true, false]),
        (&[extra], [false, true]),
        (&[extra, "--stress"], [true, true]),
    ] {
        assert_eq!(parse(os_args(flags)).unwrap(), enabled, "{flags:?}");
    }
    assert!(matches!(
        parse(os_args([rejected])),
        Err(Failure::Usage(message)) if message == format!("unknown option {rejected}")
    ));
}

#[cfg(test)]
pub(crate) fn fake_tool(dir: &Path, name: &str, body: &str) -> OsString {
    use std::os::unix::fs::PermissionsExt as _;

    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("the fake tool");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("its mode");
    for _ in 0..400 {
        match std::process::Command::new(&path).output() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => break,
        }
    }
    path.into_os_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_strings_escape_what_json_requires() {
        assert_eq!(json_string("plain"), r#""plain""#);
        assert_eq!(json_string("a\"b\\c"), r#""a\"b\\c""#);
        assert_eq!(
            json_string("\n\t\r\u{1}\u{7f}é"),
            "\"\\n\\t\\r\\u0001\\u007fé\""
        );
    }

    #[test]
    fn flags_allow_repetition_and_preserve_the_first_unknown_argument() {
        let names = ["--stress", "--real"];
        assert_eq!(
            flags(os_args(["--real", "--real"]), names).unwrap(),
            [false, true]
        );
        assert!(matches!(
            flags(os_args(["--stress", "--first", "--second"]), names),
            Err(Failure::Usage(message)) if message == "unknown option --first"
        ));
    }

    #[test]
    fn the_root_holds_the_workspace_and_the_infra_drivers() {
        let root = root();
        assert!(root.join("Cargo.toml").is_file());
        assert!(
            root.join("crates")
                .join("beadroll")
                .join("Cargo.toml")
                .is_file()
        );
        assert!(root.join("infra").join("roundtrip.py").is_file());
    }
}
