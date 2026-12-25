use beadroll_store::{pending_dir, receipt_files};
use beadroll_test_support::{Sandbox, built_bead};

use super::super::{
    Acceptance, Judged, Settlement, SignatureMatch, Step, judge, remove_each, retire_together,
};
use super::{CLAIMED, RELEASED, Unanswered, made, recognize};

/// What the receipts of a release and of the claim after it say to a repeated release, given
/// which of them are left, and which are blank.
fn repeated_release(left: [Option<SignatureMatch>; 2]) -> Judged<&'static str> {
    use Acceptance::{Accepted, Outdated};
    let [release, claim] = left;
    let older = if claim.is_some() { Outdated } else { Accepted };
    let release = release.map(|matched| ("release", matched, older));
    let claim = claim.map(|matched| ("claim", matched, Accepted));
    judge(release.into_iter().chain(claim).collect())
}

#[test]
fn receipts_that_go_together_leave_none_to_answer_for_a_later_one_wherever_that_stops() {
    use SignatureMatch::{Matches, Other};
    for names in [["release", "claim"], ["claim", "release"]] {
        let mut left = [Some(Matches), Some(Other)];
        let steps = retire_together(names.to_vec());
        for step in &steps {
            match step {
                Step::Blank("release") => left[0] = Some(Other),
                Step::Remove("release") => left[0] = None,
                Step::Remove(_) => left[1] = None,
                Step::Blank(_) => {}
            }
            let judged = repeated_release(left);
            assert!(matches!(judged, Judged::New { .. }), "{names:?}: {step:?}");
        }
        assert!(left == [None, None], "{names:?}");
    }
    assert_eq!(retire_together(vec!["claim"]), remove_each(vec!["claim"]));
}

#[test]
fn a_release_is_not_known_again_once_a_later_command_began_to_retire_its_receipt() {
    let sandbox = Sandbox::new(built_bead());
    let store = Unanswered::new(&sandbox, "receipt-half-retired", "");
    std::fs::write(&store.claim.0, made(CLAIMED, "claim", &[RELEASED])).unwrap();
    std::fs::write(&store.release.0, made(RELEASED, "release", &[])).unwrap();
    let superseded = |signature: &str| match store.repeat(signature) {
        Ok(Settlement::New { superseded, .. }) => superseded,
        _ => panic!("{signature} repeats nothing"),
    };

    // The receipt of the later command cannot be removed, so neither goes.
    let blocked = superseded("another command");
    std::fs::remove_file(&store.claim.1).unwrap();
    std::fs::create_dir(&store.claim.1).unwrap();
    blocked.retire(&store.ws, &store.actor).unwrap_err();
    std::fs::remove_dir(&store.claim.1).unwrap();
    std::fs::write(&store.claim.1, &store.claim.2).unwrap();
    assert_eq!(store.receipts(), (true, true));

    let blank = "{\"actor\": {\"agent\": \"codex\", \"thread\": \"receipt-half-retired\"}, \
                 \"args\": null, \"request\": null}";
    assert_eq!(std::fs::read_to_string(&store.release.1).unwrap(), blank);
    let repeated = superseded(&store.release.2);
    recognize(&store.ws, &store.actor, &store.claim.2);
    repeated.retire(&store.ws, &store.actor).unwrap();
    assert!(receipt_files(&store.ws).unwrap().is_empty());
    let left = std::fs::read_dir(pending_dir(&store.ws)).unwrap();
    assert_eq!(left.count(), 0);
}
