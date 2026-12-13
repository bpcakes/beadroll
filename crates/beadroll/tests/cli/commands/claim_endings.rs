use std::path::PathBuf;

use beadroll_test_support::{Machine, code, json};

use crate::fixtures::{confirmed_attempts, exchange, pending_attempts};

#[test]
fn tombstone_update_cannot_leave_a_releasable_claim() {
    let (sandbox, a) = crate::tracker("q05-tombstone");
    let key = a.create("delete me");
    a.bead(["sync"]);
    let result = a.run(["update", &key, "--claim", "--status", "tombstone", "--json"]);
    assert_eq!(result.returncode(), 1, "{}", result.stdout);
    assert_eq!(code(&result), "VALIDATION");
    let shown = a.show(&key);
    assert_eq!(shown["status"], json!("open"));
    assert!(shown.get("claim").is_none(), "{shown:?}");
    assert_eq!(pending_attempts(&a), Vec::<PathBuf>::new());
    assert_eq!(confirmed_attempts(&a), Vec::<PathBuf>::new());
    let peer = Machine::new(&sandbox, "q05-rejected-peer").synced();
    assert_eq!(peer.show(&key)["status"], json!("open"));
    assert!(peer.show(&key).get("claim").is_none());
}

#[test]
fn offline_close_ends_a_provisional_claim() {
    let (sandbox, a) = crate::tracker("q11-provisional");
    let key = a.create("offline work");
    a.bead(["sync"]);
    let concurrent = Machine::new(&sandbox, "q11-concurrent").synced();

    concurrent.bead(["claim", &key, "--offline"]);
    a.bead(["claim", &key, "--offline"]);
    a.bead(["close", &key, "--offline"]);
    exchange(&a, &concurrent);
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
