use super::{last_own_segment, setup_with, two_with};
use crate::fixtures::replace_foreign_key;

#[test]
fn a_sync_that_puts_back_a_foreign_journal_reports_the_key_it_changed() {
    let sandbox = crate::sandbox();
    let (a, key) = setup_with(&sandbox, crate::rust_only);
    let b = two_with(&sandbox, &a, crate::rust_only);
    let replacement = replace_foreign_key(&a, &b, &last_own_segment(&a), &key);
    assert_eq!(
        b.show(&replacement.forged)["title"],
        a.show(&key)["title"],
        "b reads the rewritten key"
    );
    let result = b.run(["sync", "--json"]);
    let report = result.assert_json();
    replacement.assert_renamed(&report);
}
