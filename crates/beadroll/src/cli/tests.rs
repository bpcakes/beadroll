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
