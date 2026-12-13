use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use beadroll_test_support::{
    GIT_IDENTITY, Json, Machine, Run, Sandbox, git, git_command, json_member, path_text, run_within,
};

fn origin_workspaces<const N: usize>(urls: [&str; N]) -> [[String; 4]; N] {
    let sandbox = crate::sandbox();
    let [one, two] = sandbox.machines(["one", "two"]);
    let worktree = sandbox.root().join("one-wt");
    git(
        ["worktree", "add", "-q", path_text(&worktree)],
        Some(one.checkout()),
    );
    let sub = one.checkout().join("sub");
    std::fs::create_dir(&sub).unwrap();

    urls.map(|url| {
        one.set_origin(url);
        two.set_origin(url);
        [
            ("clone", &one, None),
            ("worktree", &one, Some(worktree.as_path())),
            ("subdirectory", &one, Some(sub.as_path())),
            ("second clone", &two, None),
        ]
        .map(|(place, machine, cwd)| {
            let data = crate::fixtures::info_in(machine, cwd);
            assert_eq!(
                json_member(&data, "remote").as_str(),
                Some(url),
                "{url} in the {place}"
            );
            json_member(&data, "workspace")
                .as_str()
                .expect("an id")
                .to_owned()
        })
    })
}

#[track_caller]
fn assert_validation(run: &Run, what: &str) {
    assert!(!run.crashed(), "{what} crashed: {}", run.stderr);
    crate::fixtures::error_document(run, "VALIDATION");
}

fn assert_rejected_import(sandbox: &Sandbox, machine: &Machine, name: &str, records: &[Json]) {
    let path = sandbox.records(&format!("{}.jsonl", name.replace(' ', "-")), records);
    assert_validation(&machine.run(["import", path_text(&path), "--json"]), name);
}

fn assert_invalid_fields(
    sandbox: &Sandbox,
    machine: &Machine,
    cases: impl IntoIterator<Item = (&'static str, Json)>,
) {
    for (name, fields) in cases {
        let record = crate::commands::fixtures::record(&format!("ex-{name}"), name, fields);
        assert_rejected_import(sandbox, machine, name, &[record]);
    }
}

fn dangling_pair(sandbox: &Sandbox) -> (Machine, Machine) {
    let a = Machine::new(sandbox, "m1").initialized("ex");
    let source = crate::fixtures::blocking_record("ex-a", &["ex-b"]);
    a.bead(["import", path_text(&sandbox.records("a.jsonl", &[source]))]);
    a.bead(["sync"]);
    let b = Machine::new(sandbox, "m2").synced();
    assert_eq!(crate::fixtures::edges(&b, "ex-a"), []);
    (a, b)
}

fn import_target(sandbox: &Sandbox, machine: &Machine, deps: &[&str]) {
    let target = crate::fixtures::blocking_record("ex-b", deps);
    machine.bead(["import", path_text(&sandbox.records("b.jsonl", &[target]))]);
}

type Env = BTreeMap<OsString, OsString>;

fn config_env(path: &Path) -> Env {
    Env::from([
        ("GIT_CONFIG_GLOBAL".into(), path.into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
    ])
}

fn write_git_config(path: &Path, settings: &[(&str, &str)]) {
    std::fs::write(path, "").expect("the scratch config");
    for &(name, value) in settings {
        git(
            ["config", "--file", path_text(path), "--add", name, value],
            None,
        );
    }
}

fn scratch_git_config(sandbox: &Sandbox, settings: &[(&str, &str)]) -> Env {
    let path = sandbox.root().join("global.gitconfig");
    write_git_config(&path, settings);
    config_env(&path)
}

#[test]
fn scratch_git_settings_keep_literal_paths_and_repeated_values() {
    let sandbox = crate::sandbox();
    let name = r#"it's a "quoted" path #1; with \slashes"#;
    let path = sandbox.root().join(name);
    let settings = [
        ("core.hooksPath", path_text(&path)),
        ("test.many", name),
        ("test.many", "two"),
    ];
    let env = scratch_git_config(&sandbox, &settings);
    let read = |key| git_with_env(&["config", "--global", "--get-all", key], None, &env);
    assert_eq!(read("core.hooksPath"), path_text(&path));
    assert_eq!(read("test.many"), format!("{name}\ntwo"));
}

fn run_git<S: AsRef<OsStr>>(
    mut command: Command,
    args: &[S],
    cwd: Option<&Path>,
    env: &Env,
) -> String {
    command.args(GIT_IDENTITY).args(args).envs(env);
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let run = run_within(command, Duration::from_secs(30));
    assert!(
        run.status.success(),
        "git {}: {}",
        args.iter()
            .map(|arg| arg.as_ref().to_string_lossy())
            .collect::<Vec<_>>()
            .join(" "),
        run.stderr
    );
    run.stdout.trim().to_owned()
}

fn git_with_env(args: &[&str], cwd: Option<&Path>, env: &Env) -> String {
    run_git(git_command(), args, cwd, env)
}

fn git_with_exact_env<S: AsRef<OsStr>>(args: &[S], cwd: Option<&Path>, env: &Env) -> String {
    let mut command = Command::new("git");
    command.env_clear();
    run_git(command, args, cwd, env)
}

pub(crate) fn reclone(machine: &Machine, origin: &Path) {
    std::fs::remove_dir_all(machine.checkout()).expect("the machine's first clone");
    git(
        [
            "clone",
            "-q",
            path_text(origin),
            path_text(machine.checkout()),
        ],
        None,
    );
}

pub(crate) fn status_and_owner(machine: &Machine, key: &str) -> (String, Option<String>) {
    let issue = machine.show(key);
    let status = issue["status"].as_str().expect("a status").to_owned();
    let owner = issue["claim"]["owner"].as_str().map(str::to_owned);
    (status, owner)
}

pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

mod arabic_letter_mark_escaped;
mod at_sign_after_the_authority;
mod bead_among_the_users_git;
mod changed_origin_url_is_followed;
mod client_hooks_on_private_pushes;
mod closed_stdin_is_a_structured_error;
mod concurrent_processes_share_no_fetch_destination;
mod damaged_meta_never_moves_coordination;
mod damaged_remote_is_not_an_unreachable_one;
mod dangling_orders_that_hold;
mod deep_json_is_bounded_and_scoped;
mod definite_refusal_is_neither_a_race_nor_no_answer;
mod dubious_ownership;
mod duplicate_ids_in_one_import_fail_whole;
mod export_with_unicode_line_separators_imports_again;
mod failed_atomic_write_leaves_nothing_behind;
mod failure_after_acceptance_is_not_nothing_half_done;
mod file_modes_and_side_files;
mod finished_push_is_not_an_unanswered_one;
mod fixture_environment;
pub(crate) mod help_is_plain_text;
mod https_token_in_the_user_position;
mod hung_up_terminal_and_closed_descriptors;
mod import_comments_of_the_wrong_shape_are_validation;
mod integer_fields_stay_beads_readable;
mod json_says_when_the_end_of_a_claim_was_not_published;
mod key_retraction_survives_a_concurrent_target;
mod local_state_of_the_wrong_shape_is_an_error;
mod lone_surrogate_in_a_journal_is_scoped;
mod lost_race_keeps_the_in_flight_receipt;
mod machines_name_keeps_aliases_it_could_not_read;
mod materialised_dependency_exports_its_meta;
mod merged_check_sees_origin_main;
mod new_key_never_takes_an_awaited_key;
mod non_utf8_git_and_ps_output_does_not_crash;
mod object_format;
mod only_the_lock_holder_sweeps_pending;
mod origin_is_where_git_pushes;
mod origins_git_reads_as_remotes;
mod origins_with_a_user_or_scheme_are_one_workspace;
mod password_in_a_transport_url;
mod receipt_survives_later_local_writes;
mod receipt_that_is_not_an_object_blocks_nothing;
mod receipts_across_actors;
mod recognised_retry_reports_a_claim_that_moved_on;
mod refusals_of_the_system;
mod remote_resolved_against_the_cwd;
mod renamed_record_exports_under_its_own_id;
mod renamed_repository_keeps_its_tracker;
mod retraction_survives_a_twin_of_the_imported_key;
mod retried_end_of_claim_is_published;
mod self_dependent_import_fails_whole;
mod server_hook_text_does_not_decide_the_push_outcome;
mod settle_keeps_line_level_integrity_reports;
mod stale_receipts_dropped_before_the_command_goes_through;
mod stale_twin_cleanup_keeps_the_receipt;
mod stalled_and_translated_pushes;
mod store_is_private_by_its_own_modes;
mod store_never_lands_in_the_checkout;
mod superseded_owner_close_says_so;
mod terminal;
mod terminals_and_git_maintenance;
mod tracked_config_cannot_adopt_another_repositorys_store;
mod tracked_config_is_utf8_whatever_the_locale;
mod tracked_config_read_from_working_tree_only;
mod tracked_init_keeps_hand_set_config;
mod tracked_remote_is_never_a_git_option;
mod translated_git;
mod transport_settings;
mod unexpected_input;
mod unfinished_sync_git_is_rebuilt;
mod unreadable_identity_is_io;
mod unreadable_store_is_io;
mod unresolved_imported_dependency_is_shown;
mod unusable_tracked_config_is_an_error;
mod writes_on_a_broken_own_chain;
