use std::path::PathBuf;

use beadroll_store::glob_ending;
use beadroll_test_support::{Machine, code, json, printed_id};

#[test]
fn tombstone_update_cannot_leave_a_releasable_claim() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "q05-tombstone");
    a.bead(["init", "--prefix", "ex"]);
    let key = printed_id(a.bead(["create", "delete me"]));
    a.bead(["sync"]);
    let result = a.run(["update", &key, "--claim", "--status", "tombstone", "--json"]);
    assert_eq!(result.returncode(), 1, "{}", result.stdout);
    assert_eq!(code(&result), "VALIDATION");
    let shown = a.show(&key);
    assert_eq!(shown["status"], json!("open"));
    assert!(shown.get("claim").is_none(), "{shown:?}");
    assert_eq!(
        glob_ending(&a.store().join("pending"), ".json"),
        Vec::<PathBuf>::new()
    );
    let claims: Vec<PathBuf> = glob_ending(&a.store().join("events"), "")
        .iter()
        .flat_map(|replica| glob_ending(&replica.join("claims"), ".json"))
        .collect();
    assert_eq!(claims, Vec::<PathBuf>::new());
    let peer = Machine::new(&sandbox, "q05-rejected-peer");
    peer.bead(["sync"]);
    assert_eq!(peer.show(&key)["status"], json!("open"));
    assert!(peer.show(&key).get("claim").is_none());
}

#[test]
fn offline_close_ends_a_provisional_claim() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "q11-provisional");
    a.bead(["init", "--prefix", "ex"]);
    let key = printed_id(a.bead(["create", "offline work"]));
    a.bead(["sync"]);
    let concurrent = Machine::new(&sandbox, "q11-concurrent");
    concurrent.bead(["sync"]);

    concurrent.bead(["claim", &key, "--offline"]);
    a.bead(["claim", &key, "--offline"]);
    a.bead(["close", &key, "--offline"]);
    a.bead(["sync"]);
    concurrent.bead(["sync"]);
    a.bead(["sync"]);
    let shown = a.show(&key);
    assert_eq!(shown["status"], json!("closed"));
    let provisional = shown
        .get("provisional_claims")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let provisional = provisional.as_array().unwrap();
    assert_eq!(provisional.len(), 1, "{provisional:?}");
    let owner = provisional[0]["owner"].as_str().unwrap();
    assert!(owner.contains("q11-concurrent-thread"), "{owner}");
    let claims = a.bead(["claims"]).unwrap()["claims"].clone();
    let claims = claims.as_array().unwrap();
    assert_eq!(claims.len(), 1, "{claims:?}");
    let owner = claims[0]["owner"].as_str().unwrap();
    assert!(owner.contains("q11-concurrent-thread"), "{owner}");
}
