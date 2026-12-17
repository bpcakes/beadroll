#![cfg(test)]

mod claim_status;
mod commands;
mod compat;
mod hardening;
mod landed;
mod landed_messages;
mod names;
mod replay;
mod settings;
mod storage;
mod workspace;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_store::Settings;

pub(crate) fn scrubbed_env() -> BTreeMap<OsString, OsString> {
    std::env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy();
            !["BEAD_", "CLAUDE", "CODEX", "CURSOR", "ANTIGRAVITY", "GIT_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .collect()
}

pub(crate) fn settings(home: &Path, vars: &[(&str, &str)]) -> Arc<Settings> {
    let mut all = scrubbed_env();
    all.insert("BEAD_HOME".into(), home.as_os_str().to_owned());
    for (name, value) in vars {
        all.insert((*name).into(), (*value).into());
    }
    let user_home = std::env::var_os("HOME").unwrap_or_default();
    let cwd = std::env::current_dir().ok();
    Arc::new(Settings::from_process(all, cwd, user_home, std::env::temp_dir(), &|_| None).unwrap())
}

pub(crate) fn settings_in(home: &Path, cwd: PathBuf) -> Arc<Settings> {
    let mut vars = scrubbed_env();
    let config = home.join("gitconfig");
    std::fs::write(&config, "").unwrap();
    vars.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    vars.insert("GIT_CONFIG_GLOBAL".into(), config.into());
    Arc::new(
        Settings::from_process(
            vars,
            Some(cwd),
            home.as_os_str().to_owned(),
            std::env::temp_dir(),
            &|_| None,
        )
        .unwrap(),
    )
}
