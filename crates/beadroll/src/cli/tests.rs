use super::*;

#[test]
fn ordinary_commands_and_embedded_callers_do_not_install_signal_handlers() {
    let env = beadroll_git::Env::new([], None, std::env::temp_dir()).unwrap();
    assert!(RunLifetime::Process.signals(&env).unwrap().is_none());
    let env = env.with_deadline(
        beadroll_git::Deadline::Never,
        Arc::new(beadroll_git::Cancel::new().unwrap()),
    );
    assert!(RunLifetime::Embedded.signals(&env).unwrap().is_none());
}

fn state() -> Option<Box<dyn Held>> {
    let journal = beadroll_core::journal::Journal::new();
    let state = beadroll_core::replay::replay(journal).expect("an empty journal replays");
    Some(Box::new(state))
}

#[test]
fn the_state_a_command_answered_from_is_kept_only_by_a_process_that_ends_with_it() {
    assert!(ended_with(
        state(),
        AfterCommand::Return,
        RunLifetime::Process
    ));
    assert!(!ended_with(
        state(),
        AfterCommand::Publish,
        RunLifetime::Process
    ));
    assert!(!ended_with(
        state(),
        AfterCommand::Return,
        RunLifetime::Embedded
    ));
    assert!(!ended_with(
        state(),
        AfterCommand::Publish,
        RunLifetime::Embedded
    ));
    assert!(!ended_with(
        None,
        AfterCommand::Return,
        RunLifetime::Process
    ));
}

#[test]
fn another_users_home_comes_from_the_password_database() {
    let root = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(0))
        .unwrap()
        .unwrap();
    assert_eq!(
        env::home_of(std::ffi::OsStr::new(&root.name)),
        Some(root.dir.into_os_string())
    );
    assert_eq!(
        env::home_of(std::ffi::OsStr::new("no-such-user-bead-test")),
        None
    );
}

#[test]
fn os_login_prefers_logname_then_user_then_uid_lookup() {
    use std::collections::BTreeMap;

    let both = BTreeMap::from([
        (OsString::from("LOGNAME"), OsString::from("from-logname")),
        (OsString::from("USER"), OsString::from("from-user")),
    ]);
    assert_eq!(env::os_login(&both).as_deref(), Some("from-logname"));

    let user_only = BTreeMap::from([
        (OsString::from("LOGNAME"), OsString::new()),
        (OsString::from("USER"), OsString::from("from-user")),
    ]);
    assert_eq!(env::os_login(&user_only).as_deref(), Some("from-user"));

    let empty = BTreeMap::new();
    let expected = nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|u| u.name)
        .filter(|n| !n.is_empty());
    assert_eq!(env::os_login(&empty), expected);
}

#[test]
fn with_tempdir_before_detached_resolves_relative_tmpdir_against_caller_cwd() {
    use std::collections::BTreeMap;

    struct RemoveDir(std::path::PathBuf);
    impl Drop for RemoveDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let root = std::env::temp_dir().join(format!(
        "bead-cli-detached-{}-{}",
        std::process::id(),
        beadroll_store::hex_token(8)
    ));
    let _cleanup = RemoveDir(root.clone());
    let rel_tmp = root.join("local-tmp");
    std::fs::create_dir_all(&rel_tmp).unwrap();
    let vars = BTreeMap::from([(OsString::from("TMPDIR"), OsString::from("local-tmp"))]);
    let settings = Settings::from_process(
        vars,
        Some(root.clone()),
        root.as_os_str().to_owned(),
        std::env::temp_dir(),
        &|_| None,
    )
    .unwrap();
    let with_tmp = with_tempdir(settings).unwrap();
    let detached = with_tmp.detached().unwrap();
    assert_eq!(detached.git.tmp(), rel_tmp.as_path());
    assert_eq!(detached.cwd, std::path::Path::new("/"));
    assert_eq!(detached.git.dir(), Some(std::path::Path::new("/")));
}
