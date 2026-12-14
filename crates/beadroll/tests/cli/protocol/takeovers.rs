use beadroll_test_support::{Machine, sync_in_order};

#[test]
fn takeover_fences_an_owners_concurrent_offline_delete() {
    let (sandbox, owner) = crate::tracker("owner");
    let key = owner.create("terminal race");
    owner.sync();
    let successor = Machine::new(&sandbox, "successor").synced();
    owner.bead(["claim", &key]);

    owner.bead(["delete", &key, "--offline"]);
    successor.bead(["takeover", &key, "--reason", "continue work"]);
    sync_in_order(&[&owner, &successor]);

    let shown = successor.show(&key);
    assert_eq!(shown["status"].as_str(), Some("in_progress"), "{shown:?}");
    let conflicts = shown
        .get("conflicts")
        .map(|c| c.as_object().expect("conflicts by field"));
    assert!(
        !conflicts.is_some_and(|c| c.contains_key("status")),
        "{shown:?}"
    );
    let claimant = shown["claim"]["owner"].as_str().expect("a claim's owner");
    assert!(claimant.contains("successor-thread"), "{claimant}");
}
