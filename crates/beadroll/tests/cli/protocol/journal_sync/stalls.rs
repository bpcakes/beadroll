use super::{git_wrapper, setup_with, two};
use crate::protocol::journal_sync::HookPosition;
use beadroll_test_support::{Gate, ProcessGroup, REMOTE_SETTLES};

#[test]
fn slow_push_holds_lock_then_local_writer_completes_without_loss() {
    let sandbox = crate::sandbox();
    let (a, _) = setup_with(&sandbox, crate::this_build);
    two(&sandbox, &a);
    a.bead(["create", "before slow push", "--offline"]);
    let wrapper = git_wrapper(&sandbox, "push", HookPosition::After);
    let mut sync = a
        .cmd(["sync", "--json"])
        .env("PATH", &wrapper.path)
        .spawn(ProcessGroup::Own);
    sync.wait_for(&wrapper.marker, REMOTE_SETTLES);
    let gate = Gate::new(&sandbox, "lock-wait");
    let writing = a.cmd(["create", "during push", "--offline", "--json"]);
    let writing = writing.env("BEAD_FAILPOINTS", gate.at("lock.wait"));
    let mut writer = writing.spawn(ProcessGroup::Inherited);
    // a writer that took the lock without waiting ends first, and fails wait_for
    writer.wait_for(&gate.ready(), REMOTE_SETTLES);
    gate.open();
    sync.kill().expect("the sync's process group");
    let _ = sync.communicate(REMOTE_SETTLES);
    let written = writer.communicate(REMOTE_SETTLES);
    written.assert_ok();
    a.sync();
    assert_eq!(a.list(&[])["total"].as_i64(), Some(3));
    assert_eq!(a.info()["waiting_events"].as_i64(), Some(0));
}

#[test]
fn killed_slow_fetch_does_not_block_local_writer() {
    let sandbox = crate::sandbox();
    let (a, _) = setup_with(&sandbox, crate::this_build);
    two(&sandbox, &a);
    let wrapper = git_wrapper(&sandbox, "fetch", HookPosition::Before);
    let mut worker = a
        .cmd(["sync", "--json"])
        .env("PATH", &wrapper.path)
        .spawn(ProcessGroup::Own);
    worker.wait_for(&wrapper.marker, REMOTE_SETTLES);
    let writing = a.cmd(["create", "during stalled fetch", "--json"]);
    let writing = writing.env("BEAD_FAILPOINTS", "lock.wait=exit(97)");
    let result = writing
        .spawn(ProcessGroup::Inherited)
        .communicate(REMOTE_SETTLES);
    result.assert_ok();
    worker.kill().expect("the sync's process group");
    let _ = worker.communicate(REMOTE_SETTLES);
    a.sync();
    assert_eq!(a.list(&[])["total"].as_i64(), Some(2));
}
