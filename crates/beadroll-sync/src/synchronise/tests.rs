use super::round::{AfterError, Remedies};
use super::{ROUNDS, Rebuild, RenameBaseline, SyncReport, longest_pause};
use crate::Error;

fn damage() -> Error {
    Error::SyncRepoDamaged("corrupt".to_owned())
}

fn mismatch() -> Error {
    Error::WorkspaceMismatch {
        message: "other".to_owned(),
        found: beadroll_core::json::Value::from("b"),
        adopt_eligible: true,
    }
}

#[test]
fn pause_bound_doubles_then_stays_capped() {
    for (attempt, expected_ms) in [(1, 100), (2, 200), (3, 400), (4, 800), (5, 1600)] {
        let bound = std::time::Duration::from_secs_f64(longest_pause(attempt));
        assert_eq!(bound, std::time::Duration::from_millis(expected_ms));
    }
    for attempt in 6..=ROUNDS {
        assert_eq!(longest_pause(attempt), 2.0, "attempt {attempt}");
    }
}

#[test]
fn pause_bound_handles_zero_and_extreme_attempts() {
    assert_eq!(longest_pause(0), longest_pause(1));
    for attempt in [24, 32, 33, u32::MAX] {
        assert_eq!(longest_pause(attempt), 2.0, "attempt {attempt}");
    }
}

#[test]
fn rebuild_allowance_is_spent_once_for_damage() {
    let mut rebuild = Rebuild::Available;
    assert!(!rebuild.consume_for_damage(&mismatch()));
    assert_eq!(rebuild, Rebuild::Available);
    assert!(rebuild.consume_for_damage(&damage()));
    assert_eq!(rebuild, Rebuild::Used);
    assert!(!rebuild.consume_for_damage(&damage()));

    let mut remedies = Remedies::untried();
    assert_eq!(remedies.after_error(&damage()), AfterError::Rebuild);
    assert_ne!(remedies.after_error(&damage()), AfterError::Rebuild);
}

#[test]
fn a_round_spent_rebuilding_leaves_adoption_to_the_next_error() {
    let mut remedies = Remedies::untried();
    assert_eq!(remedies.after_error(&damage()), AfterError::Rebuild);
    assert_eq!(
        remedies.after_error(&mismatch()),
        AfterError::ConsiderAdoption
    );
}

#[test]
fn an_error_after_a_round_that_exchanged_stops_without_adoption() {
    let mut remedies = Remedies::untried();
    remedies.after_exchange();
    assert_eq!(remedies.after_error(&mismatch()), AfterError::Stop);

    let mut rebuilt_later = Remedies::untried();
    rebuilt_later.after_exchange();
    assert_eq!(rebuilt_later.after_error(&damage()), AfterError::Rebuild);
    assert_eq!(rebuilt_later.after_error(&mismatch()), AfterError::Stop);
}

#[test]
fn adoption_is_considered_at_most_once() {
    let mut remedies = Remedies::untried();
    assert_eq!(
        remedies.after_error(&mismatch()),
        AfterError::ConsiderAdoption
    );
    assert_eq!(remedies.after_error(&mismatch()), AfterError::Stop);
    assert_eq!(remedies.after_error(&damage()), AfterError::Rebuild);
    assert_eq!(remedies.after_error(&mismatch()), AfterError::Stop);
}

#[test]
fn rename_baseline_starts_according_to_sync_report() {
    let skip = RenameBaseline::for_report(SyncReport::Skip);
    assert!(!skip.needs_initial_projection());
    assert!(!skip.is_captured());

    let collect = RenameBaseline::for_report(SyncReport::Collect);
    assert!(collect.needs_initial_projection());
    assert!(!collect.is_captured());
}

fn publish_manifest_ref(remote_env: &beadroll_git::Env, manifest: Vec<u8>, msg: &str) -> String {
    let blob = remote_env
        .git(["hash-object", "-w", "--stdin"])
        .input(manifest)
        .check()
        .unwrap()
        .stdout_text();
    let tree = remote_env
        .git(["mktree"])
        .input(format!("100644 blob {blob}\tmanifest.json\n").into_bytes())
        .check()
        .unwrap()
        .stdout_text();
    let commit = remote_env
        .git(["commit-tree", &tree, "-m", msg])
        .check()
        .unwrap()
        .stdout_text();
    remote_env
        .git(["update-ref", "refs/beads/journal", &commit])
        .check()
        .unwrap();
    commit
}

fn test_git_vars(
    root: &std::path::Path,
) -> std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> {
    use std::ffi::OsString;
    std::collections::BTreeMap::from([
        (
            OsString::from("PATH"),
            std::env::var_os("PATH").unwrap_or_default(),
        ),
        (OsString::from("HOME"), root.as_os_str().to_owned()),
        (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
        (
            OsString::from("GIT_CONFIG_GLOBAL"),
            OsString::from("/dev/null"),
        ),
        (OsString::from("GIT_AUTHOR_NAME"), OsString::from("test")),
        (
            OsString::from("GIT_AUTHOR_EMAIL"),
            OsString::from("test@example.com"),
        ),
        (OsString::from("GIT_COMMITTER_NAME"), OsString::from("test")),
        (
            OsString::from("GIT_COMMITTER_EMAIL"),
            OsString::from("test@example.com"),
        ),
    ])
}

#[test]
fn tracker_synchronise_refuses_format_two_board_ref_without_adopting() {
    use std::ffi::OsString;
    use std::sync::Arc;

    use beadroll_core::board::BoardManifest;
    use beadroll_core::configuration::Configuration;
    use beadroll_git::Env;
    use beadroll_store::{Endpoint, NonEmptyUrl, Settings, Workspace, layout};
    use beadroll_test_support::Sandbox;

    use super::synchronise_into;

    let sandbox = Sandbox::selecting("/bin/sh", None);
    let root = sandbox.root();
    let (home, remote, checkout) = (
        root.join("home"),
        root.join("remote.git"),
        root.join("checkout"),
    );
    for dir in [&home, &remote, &checkout] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let base_vars = test_git_vars(root);
    let mut remote_vars = base_vars.clone();
    remote_vars.insert(OsString::from("GIT_DIR"), remote.as_os_str().to_owned());
    let remote_env = Env::new(remote_vars, Some(remote.clone()), root.to_path_buf()).unwrap();
    remote_env.git(["init", "-q", "--bare"]).check().unwrap();

    let checkout_env = Env::new(
        base_vars.clone(),
        Some(checkout.clone()),
        root.to_path_buf(),
    )
    .unwrap();
    checkout_env.git(["init", "-q"]).check().unwrap();
    checkout_env
        .git(["remote", "add", "origin", remote.to_str().unwrap()])
        .check()
        .unwrap();

    let f2_manifest = BoardManifest::new("board-0195a3f1abcd".to_owned(), "msg".to_owned())
        .unwrap()
        .encode()
        .unwrap();
    let commit = publish_manifest_ref(&remote_env, f2_manifest, "board init");

    let mut proc_vars = base_vars;
    proc_vars.insert(OsString::from("BEAD_HOME"), home.as_os_str().to_owned());
    let settings = Arc::new(
        Settings::from_process(
            proc_vars,
            Some(checkout),
            root.as_os_str().to_owned(),
            root.to_path_buf(),
            &|_| None,
        )
        .unwrap(),
    );
    let mut ws = Workspace::new(
        Arc::clone(&settings),
        "derived-tracker-ws",
        Some(OsString::from("checkout")),
        Some(remote.as_os_str().to_owned()),
        Configuration::default(),
    )
    .unwrap();
    ws.derived = Some("derived-tracker-ws".to_owned());
    let endpoint = Endpoint {
        url: NonEmptyUrl::new(remote.as_os_str()).unwrap(),
        own_push_url: false,
        name: Some(OsString::from("origin")),
    };

    let attempt = synchronise_into(&ws, &endpoint);
    assert!(attempt.adopted.is_none());
    assert!(matches!(
        attempt.outcome,
        Err(Error::WorkspaceMismatch { adopt_eligible: false, ref found, .. })
            if *found == beadroll_core::json::Value::from("board-0195a3f1abcd")
    ));
    assert!(!home.join(layout::MOVED).exists());
    assert!(!home.join(layout::ALIASES).exists());
    assert!(beadroll_store::segment_files(&ws).unwrap().is_empty());
    let remote_after = remote_env
        .git(["rev-parse", "refs/beads/journal"])
        .check()
        .unwrap()
        .stdout_text();
    assert_eq!(remote_after, commit);

    // Contrast: a Format 1 manifest with a different workspace ID remains adopt-eligible.
    let f1_manifest = b"{\"format\": 1, \"workspace\": \"moved-tracker-ws\"}\n".to_vec();
    publish_manifest_ref(&remote_env, f1_manifest, "tracker init");
    let adopted = synchronise_into(&ws, &endpoint);
    assert!(adopted.outcome.is_ok(), "{:?}", adopted.outcome);
    assert_eq!(
        adopted.adopted.as_ref().map(|w| w.id.as_str()),
        Some("moved-tracker-ws")
    );
    assert!(home.join(layout::MOVED).exists());
}
