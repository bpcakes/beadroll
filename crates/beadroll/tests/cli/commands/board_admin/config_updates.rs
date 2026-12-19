use beadroll_store::{LockedFile, OwnerLock, layout};
use beadroll_test_support::{Gate, Machine, Sandbox, path_text};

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
}
