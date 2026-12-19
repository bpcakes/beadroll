use beadroll_store::{BoardMeta, BoardStore, LockedFile, OwnerLock, layout};
use beadroll_test_support::{Gate, Json, Machine, Sandbox, parse_json, path_text};

fn configured_board() -> (Sandbox, Machine) {
    let (sandbox, machine) = crate::fresh_this_build_machine("config");
    machine
        .cmd([
            "board",
            "init",
            "--remote",
            path_text(sandbox.origin()),
            "--alias",
            "alpha",
        ])
        .expect_json();
    (sandbox, machine)
}

#[test]
fn ssh_only_config_pins_the_alias_during_binding_update_without_rewriting_the_registry() {
    let (sandbox, machine) = configured_board();
    let store = open_store(&machine);
    assert!(BoardMeta::read(store.dir()).unwrap().last_sync.is_some());
    let gate = Gate::new(&sandbox, "binding-ready");
    let lock = machine
        .home()
        .join(layout::BOARDS)
        .join(layout::BOARD_REGISTRY_LOCK);
    let command = machine
        .cmd([
            "board",
            "config",
            "--board",
            "alpha",
            "--ssh-command",
            "ssh -F /dev/null",
            "--json",
        ])
        .failpoints(&format!(
            "{};atomic-flush:registry.json=errno(EIO)",
            gate.at("atomic-flushed:binding.json")
        ));
    let (run, alias_pinned) = gate.run_paused(command, || {
        matches!(
            LockedFile::try_open_existing(&lock).unwrap(),
            OwnerLock::Busy
        )
    });
    let config = run.assert_json();
    assert!(
        alias_pinned,
        "leave could reassign alpha while updating its SSH command"
    );
    assert_eq!(config["board"]["alias"].as_str(), Some("alpha"));
    assert_eq!(config["board"]["binding_epoch"].as_i64(), Some(2));
    let meta = BoardMeta::read(store.dir()).unwrap();
    assert_eq!(meta.last_sync, None);
    assert!(
        meta.published_state
            .unwrap()
            .matches_binding(&store.read_verified_binding().unwrap())
    );
}

const COMBINED_UPDATE: [&str; 8] = [
    "board",
    "config",
    "--board",
    "alpha",
    "--handle",
    "bob",
    "--ssh-command",
    "ssh -F /dev/null",
];

fn fail_combined_update(machine: &Machine, fault: &str) -> Json {
    let run = machine.cmd(COMBINED_UPDATE).failpoints(fault).run_json();
    run.assert_exit(1).assert_error_code("IO");
    parse_json(&run.stderr).unwrap()
}

fn open_store(machine: &Machine) -> BoardStore {
    BoardStore::open_alias(
        super::board_settings(machine.home(), machine.checkout()),
        "alpha",
    )
    .unwrap()
}

#[test]
fn combined_config_prepares_the_registry_before_changing_ssh_or_publication_state() {
    let (_sandbox, machine) = configured_board();
    let store = open_store(&machine);
    let meta = std::fs::read(store.dir().join(layout::META)).unwrap();
    fail_combined_update(&machine, "atomic-flush:registry.json=errno(ENOSPC)");
    assert_eq!(
        &store.read_verified_binding().unwrap(),
        store.initial_binding()
    );
    assert_eq!(std::fs::read(store.dir().join(layout::META)).unwrap(), meta);
    assert_eq!(
        machine.cmd(["board", "config"]).expect_json()["board"]["handle"],
        Json::Null
    );
}

#[test]
fn combined_config_restores_prior_settings_and_publication_when_registry_rename_fails() {
    let (_sandbox, machine) = configured_board();
    machine
        .cmd(["board", "post", "--as", "alice", "general", "published"])
        .expect_json();
    let store = open_store(&machine);
    let path = store.dir().join(layout::META);
    let mut meta = std::fs::read(&path).unwrap();
    meta.extend_from_slice(b"\n");
    std::fs::write(&path, &meta).unwrap();
    let err = fail_combined_update(&machine, "atomic-write:registry.json=errno(EIO)");
    let binding = store.read_verified_binding().unwrap();
    assert_eq!(binding.ssh_command, None);
    assert!(binding.binding_epoch > 2);
    assert_eq!(std::fs::read(store.dir().join(layout::META)).unwrap(), meta);
    assert_eq!(
        machine.cmd(["board", "config"]).expect_json()["board"]["handle"],
        Json::Null
    );
    assert!(err["error"]["hint"].as_str().unwrap().contains("restored"));
    machine
        .cmd(["board", "leave", "alpha", "--forget"])
        .expect_json();
}

#[test]
fn combined_config_preserves_the_original_registry_and_pin_on_store_errors() {
    let (_sandbox, machine) = configured_board();
    let store = open_store(&machine);
    let meta = std::fs::read(store.dir().join(layout::META)).unwrap();
    for fault in [
        "dir-flush:meta.json=errno(EIO)",
        "atomic-write:binding.json=errno(EIO)",
        "dir-flush:binding.json=errno(EIO)",
    ] {
        fail_combined_update(&machine, fault);
        assert_eq!(
            store.read_verified_binding().unwrap().ssh_command,
            None,
            "{fault}"
        );
        assert_eq!(
            std::fs::read(store.dir().join(layout::META)).unwrap(),
            meta,
            "{fault}"
        );
        assert_eq!(
            machine.cmd(["board", "config"]).expect_json()["board"]["handle"],
            Json::Null
        );
    }
}

#[test]
fn combined_config_reports_both_applied_settings_when_registry_directory_flush_fails() {
    let (_sandbox, machine) = configured_board();
    let err = fail_combined_update(&machine, "dir-flush:registry.json=errno(EIO)");
    let shown = machine.cmd(["board", "config"]).expect_json();
    assert_eq!(shown["board"]["handle"].as_str(), Some("bob"));
    assert_eq!(
        shown["board"]["ssh_command"].as_str(),
        Some("ssh -F /dev/null")
    );
    let hint = err["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("applied") && hint.contains("durability"),
        "{err:?}"
    );
    assert!(hint.contains("board config --board alpha"), "{hint}");
}

#[test]
fn plain_config_errors_identify_changed_settings_and_the_board_to_recover() {
    for (fault, outcome) in [
        ("dir-flush:registry.json=errno(EIO)", "durability"),
        (
            "atomic-write:registry.json=errno(EIO);atomic-write:binding.json@nth(2)=errno(ENOSPC)",
            "board sync --board alpha",
        ),
    ] {
        let (sandbox, machine) = configured_board();
        let other = super::make_bare_remote(
            sandbox.root(),
            "other.git",
            beadroll_git::ObjectFormat::Sha1,
        );
        machine
            .cmd([
                "board",
                "init",
                "--remote",
                path_text(&other),
                "--alias",
                "other",
                "--default",
            ])
            .expect_json();
        let run = machine.cmd(COMBINED_UPDATE).failpoints(fault).run();
        run.assert_exit(1);
        for expected in ["SSH", "registry", "board config --board alpha", outcome] {
            assert!(run.stderr.contains(expected), "{}", run.stderr);
        }
    }
}

#[test]
fn combined_config_reports_partial_commit_when_restoring_the_ssh_command_fails() {
    let (_sandbox, machine) = configured_board();
    let err = fail_combined_update(
        &machine,
        "atomic-write:registry.json=errno(EIO);atomic-write:binding.json@nth(2)=errno(ENOSPC)",
    );
    let shown = machine.cmd(["board", "config"]).expect_json();
    assert_eq!(shown["board"]["handle"], Json::Null);
    assert_eq!(
        shown["board"]["ssh_command"].as_str(),
        Some("ssh -F /dev/null")
    );
    let hint = err["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("SSH") && hint.contains("registry") && hint.contains("binding.json"),
        "{err:?}"
    );
}

#[test]
fn unchanged_ssh_setting_preserves_the_pin_and_reports_a_late_registry_flush_failure() {
    let (_sandbox, machine) = configured_board();
    machine
        .cmd(["board", "config", "--ssh-command", "ssh -F /dev/null"])
        .expect_json();
    let store = open_store(&machine);
    let meta = std::fs::read(store.dir().join(layout::META)).unwrap();
    let err = fail_combined_update(&machine, "dir-flush:registry.json=errno(EIO)");
    let shown = machine.cmd(["board", "config"]).expect_json();
    assert_eq!(shown["board"]["handle"].as_str(), Some("bob"));
    assert_eq!(
        &store.read_verified_binding().unwrap(),
        store.initial_binding()
    );
    assert_eq!(std::fs::read(store.dir().join(layout::META)).unwrap(), meta);
    let hint = err["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("applied") && hint.contains("durability"),
        "{err:?}"
    );
}

#[test]
fn config_reports_visible_ssh_and_metadata_when_restore_directory_flush_fails() {
    let (_sandbox, machine) = configured_board();
    let store = open_store(&machine);
    let meta = std::fs::read(store.dir().join(layout::META)).unwrap();
    let err = fail_combined_update(
        &machine,
        "atomic-write:registry.json=errno(EIO);dir-flush:meta.json@nth(2)=errno(EIO)",
    );
    assert_eq!(store.read_verified_binding().unwrap().ssh_command, None);
    assert_eq!(std::fs::read(store.dir().join(layout::META)).unwrap(), meta);
    let hint = err["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("restored") && hint.contains("durability"),
        "{err:?}"
    );
}

#[test]
fn config_keeps_forget_guard_when_the_prior_pin_cannot_be_restored() {
    let (_sandbox, machine) = configured_board();
    machine
        .cmd(["board", "post", "--as", "alice", "general", "published"])
        .expect_json();
    let err = fail_combined_update(
        &machine,
        "atomic-write:registry.json=errno(EIO);atomic-write:meta.json@nth(2)=errno(EIO)",
    );
    assert!(err["error"]["hint"].as_str().unwrap().contains("meta.json"));
    assert_eq!(open_store(&machine).initial_binding().ssh_command, None);
    machine
        .cmd(["board", "leave", "alpha", "--forget", "--json"])
        .run()
        .assert_exit(1)
        .assert_error_code("CONFIG");
    machine.cmd(["board", "sync"]).expect_json();
    machine
        .cmd(["board", "leave", "alpha", "--forget"])
        .expect_json();
}
