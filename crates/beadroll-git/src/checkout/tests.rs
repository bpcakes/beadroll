use std::sync::Arc;
use std::time::Duration;

use beadroll_test_support::{alongside, wait_until};
use rustix::process::{Pid, Signal, kill_process};

use super::*;
use crate::{Cancel, Deadline};

#[test]
fn a_cancelled_checkout_skips_cached_answers_fallbacks_and_additional_probes() {
    let home = tempfile::tempdir().unwrap();
    let env = crate::testing::git_script(home.path(), "echo started >> spawns");
    let cancel = Arc::new(Cancel::new().unwrap());
    cancel.cancel();
    let stopped = env.with_deadline(Deadline::Never, cancel);
    for cached in [None, Some(None), Some(Some(vec![b"/cached".to_vec()]))] {
        let probe = Checkout::default();
        if let Some(value) = cached {
            probe.combined.set(value).unwrap();
        }
        assert_eq!(probe.fact(&stopped, Fact::Toplevel), Err(Error::Cancelled));
        let answers = probe.origin_urls(&stopped, Some(env.git(["extra"])));
        assert_eq!(
            answers,
            (Err(Error::Cancelled), Some(Err(Error::Cancelled)))
        );
        assert!(probe.single[0].get().is_none());
        assert!(!home.path().join("spawns").exists());
    }
}

#[test]
fn interrupting_rev_parse_neither_falls_back_nor_poisons_the_cache() {
    let home = tempfile::tempdir().unwrap();
    let env = crate::testing::git_script(
        home.path(),
        r#"
            echo "$*" >> spawns
            if [ ! -f resume ]; then kill -STOP $$; fi
            printf '/top\n/common\nsha1\n'
        "#,
    );
    let cancel = Arc::new(Cancel::new().unwrap());
    let limited = env.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let checkout = Checkout::default();
    let log = home.path().join("spawns");
    let (answer, ()) = alongside(
        || checkout.fact(&limited, Fact::Toplevel),
        |finished| {
            wait_until("rev-parse", Duration::from_secs(10), || {
                finished() || log.metadata().is_ok_and(|meta| meta.len() > 0)
            });
            cancel.cancel();
        },
    );
    assert_eq!(answer, Err(Error::Cancelled));
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    assert!(checkout.combined.get().is_none());
    assert!(checkout.single[0].get().is_none());
    std::fs::write(home.path().join("resume"), b"").unwrap();
    assert_eq!(
        checkout.fact(&env, Fact::Toplevel).unwrap().stdout,
        b"/top\n"
    );
}

#[test]
fn a_slow_unlimited_probe_does_not_block_a_limited_caller_on_the_same_checkout() {
    struct KillOnDrop(Option<Pid>);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if let Some(pid) = self.0.take() {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
    }

    let home = tempfile::tempdir().unwrap();
    let blocked = home.path().join("blocked");
    let slow = crate::testing::git_script(
        home.path(),
        r#"
            echo $$ > blocked
            kill -STOP $$
            printf '/slow\n/common\nsha1\n'
        "#,
    );
    let fast_dir = tempfile::tempdir().unwrap();
    let fast = crate::testing::git_script(fast_dir.path(), "printf '/fast\\n/common\\nsha1\\n'");
    let cancel = Arc::new(Cancel::new().unwrap());
    let limited = fast.with_deadline(Deadline::after(Duration::from_secs(5)), cancel);
    let checkout = Checkout::default();
    let slow_pid = || {
        std::fs::read_to_string(&blocked)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .and_then(Pid::from_raw)
    };
    std::thread::scope(|scope| {
        let slow_thread = scope.spawn(|| checkout.fact(&slow, Fact::Toplevel));
        wait_until("slow probe to block", Duration::from_secs(10), || {
            slow_pid().is_some()
        });
        let pid = slow_pid().unwrap();
        let mut kill_on_panic = KillOnDrop(Some(pid));
        let answer = checkout.fact(&limited, Fact::Toplevel).unwrap();
        assert_eq!(answer.stdout, b"/fast\n");
        wait_until("slow probe to resume", Duration::from_secs(10), || {
            let _ = kill_process(pid, Signal::CONT);
            slow_thread.is_finished()
        });
        kill_on_panic.0 = None;
        assert_eq!(slow_thread.join().unwrap().unwrap().stdout, b"/fast\n");
    });
}

#[test]
fn a_cancelled_additional_probe_does_not_poison_the_combined_cache() {
    let home = tempfile::tempdir().unwrap();
    let env = crate::testing::git_script(home.path(), "printf '/top\\n/common\\nsha1\\n'");
    let cancel = Arc::new(Cancel::new().unwrap());
    cancel.cancel();
    let cancelled = env.with_deadline(Deadline::Never, cancel);
    let checkout = Checkout::default();
    let (origin, also) = checkout.origin_urls(&env, Some(cancelled.git(["extra"])));
    assert_eq!(origin, Err(Error::Cancelled));
    assert_eq!(also, Some(Err(Error::Cancelled)));
    assert!(checkout.combined.get().is_none());
    assert_eq!(
        checkout.fact(&env, Fact::Toplevel).unwrap().stdout,
        b"/top\n"
    );
}

#[test]
fn late_cancellation_of_a_serial_additional_probe_does_not_populate_the_combined_cache() {
    let home = tempfile::tempdir().unwrap();
    let extra_started = home.path().join("extra-started");
    let env = crate::testing::git_script(
        home.path(),
        r#"
            case "$1" in
                rev-parse) printf '/top\n/common\nsha1\n' ;;
                config) printf 'remote.origin.url /origin\n' ;;
                extra) : > extra-started; kill -STOP $$ ;;
            esac
        "#,
    );
    let cancel = Arc::new(Cancel::new().unwrap());
    let limited_also = env.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let checkout = Checkout::default();
    let ((origin, also), ()) = alongside(
        || {
            checkout.origin_urls(
                &env,
                Some(limited_also.git(["extra"]).timeout(Duration::from_secs(30))),
            )
        },
        |finished| {
            wait_until(
                "serial extra probe to start",
                Duration::from_secs(10),
                || finished() || extra_started.exists(),
            );
            cancel.cancel();
        },
    );
    assert!(origin.unwrap().success());
    assert_eq!(also, Some(Err(Error::Cancelled)));
    assert!(checkout.combined.get().is_none());
}

#[test]
fn head_and_branch_does_not_fall_back_on_cancellation_or_deadline() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("spawns");
    let env = crate::testing::git_script(
        home.path(),
        r#"
            echo "$*" >> spawns
            kill -STOP $$
        "#,
    );
    let cancel = Arc::new(Cancel::new().unwrap());
    let limited = env.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let (answer, ()) = alongside(
        || head_and_branch(&limited),
        |finished| {
            wait_until("head_and_branch probe", Duration::from_secs(10), || {
                finished() || log.metadata().is_ok_and(|meta| meta.len() > 0)
            });
            cancel.cancel();
        },
    );
    assert_eq!(answer, Err(Error::Cancelled));
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
}

#[test]
fn detached_checkout_never_spawns_for_facts_and_preserves_also_in_origin_urls() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("spawns");
    let env = crate::testing::git_script(
        home.path(),
        r#"
            echo "$*" >> spawns
            printf 'also-ok\n'
        "#,
    );
    let detached = Checkout::detached();
    for fact in Fact::ALL {
        let out = detached.fact(&env, fact).unwrap();
        assert_eq!(out.ended, Ended::Exit(128), "{fact:?}");
        assert!(out.stdout.is_empty());
    }
    assert!(!log.exists(), "detached fact must not spawn git");

    let (origin, also) = detached.origin_urls(&env, None);
    assert_eq!(origin.unwrap().ended, Ended::Exit(1));
    assert!(also.is_none());
    assert!(
        !log.exists(),
        "detached origin_urls without also must not spawn"
    );

    let (origin, also) = detached.origin_urls(&env, Some(env.git(["extra-probe"])));
    assert_eq!(origin.unwrap().ended, Ended::Exit(1));
    assert_eq!(also.unwrap().unwrap().stdout, b"also-ok\n");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "extra-probe\n");

    let cancel = Arc::new(Cancel::new().unwrap());
    cancel.cancel();
    let cancelled = env.with_deadline(Deadline::Never, cancel);
    assert_eq!(
        detached.fact(&cancelled, Fact::ObjectFormat),
        Err(Error::Cancelled)
    );
    let (origin, also) = detached.origin_urls(&cancelled, Some(env.git(["after-cancel"])));
    assert_eq!(origin, Err(Error::Cancelled));
    assert_eq!(also, Some(Err(Error::Cancelled)));
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "extra-probe\n");

    // Cancelling the caller env mid-flight terminates an unlimited also command.
    let stall_dir = tempfile::tempdir().unwrap();
    let started = stall_dir.path().join("started");
    let stall_env = crate::testing::git_script(stall_dir.path(), ": > started; kill -STOP $$");
    let live_cancel = Arc::new(Cancel::new().unwrap());
    let caller_env = stall_env.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&live_cancel),
    );
    let ((origin, also), ()) = alongside(
        || detached.origin_urls(&caller_env, Some(stall_env.git(["stalled-also"]))),
        |finished| {
            wait_until("detached also to start", Duration::from_secs(10), || {
                finished() || started.exists()
            });
            live_cancel.cancel();
        },
    );
    assert_eq!(origin, Err(Error::Cancelled));
    assert_eq!(also, Some(Err(Error::Cancelled)));
}

fn git(env: &Env, args: &[&str]) {
    env.git(args).check().unwrap();
}

fn checkouts(home: &std::path::Path) -> Vec<(&'static str, Env)> {
    let make = |name: &str| {
        let dir = home.join(name);
        std::fs::create_dir(&dir).unwrap();
        crate::testing::clean_env(Some(&dir), home, &[])
    };
    let identity = crate::testing::IDENTITY;
    let commit = |env: &Env| {
        let args = identity
            .into_iter()
            .chain(["commit", "-q", "--allow-empty", "-m", "m"]);
        env.git(args).check().unwrap();
    };
    let committed = make("committed");
    git(&committed, &["init", "-q", "-b", "main"]);
    commit(&committed);
    let detached = make("detached");
    git(&detached, &["init", "-q", "-b", "main"]);
    commit(&detached);
    git(&detached, &["checkout", "-q", "--detach"]);
    let unborn = make("unborn");
    git(&unborn, &["init", "-q", "-b", "main"]);
    let ambiguous = make("ambiguous");
    git(&ambiguous, &["init", "-q", "-b", "main"]);
    commit(&ambiguous);
    git(&ambiguous, &["update-ref", "refs/heads/HEAD", "main"]);
    let bare = make("bare");
    git(&bare, &["init", "-q", "--bare"]);
    let nowhere = make("nowhere");
    let sha256 = make("sha256");
    git(
        &sha256,
        &["init", "-q", "-b", "main", "--object-format=sha256"],
    );
    commit(&sha256);
    vec![
        ("committed", committed),
        ("detached", detached),
        ("unborn", unborn),
        ("ambiguous", ambiguous),
        ("bare", bare),
        ("nowhere", nowhere),
        ("sha256", sha256),
    ]
}

#[test]
fn every_fact_answers_as_its_own_call_in_every_kind_of_checkout() {
    let root = tempfile::tempdir().unwrap();
    for (name, env) in checkouts(root.path()) {
        let checkout = Checkout::default();
        for fact in Fact::ALL {
            let single = env.git(fact.args()).run().unwrap();
            let found = checkout.fact(&env, fact).unwrap();
            assert_eq!(found, single, "{fact:?} in {name}");
        }
        let answered = matches!(checkout.combined.get(), Some(Some(_)));
        assert_eq!(answered, !matches!(name, "bare" | "nowhere"), "{name}");
    }
}

#[test]
fn head_and_branch_match_separate_git_calls_and_refresh_each_time() {
    let root = tempfile::tempdir().unwrap();
    for (name, env) in checkouts(root.path()) {
        let head = env.git(["rev-parse", "HEAD"]).run().unwrap();
        let branch = head.success().then(|| {
            env.git(["rev-parse", "--abbrev-ref", "HEAD"])
                .run()
                .unwrap()
        });
        let expected = HeadAnswers { head, branch };
        assert_eq!(head_and_branch(&env).unwrap(), expected, "{name}");
        let combined = combined_head(env.git(HEAD_ARGS).run().unwrap()).is_some();
        let certain = matches!(name, "committed" | "detached" | "sha256" | "unborn");
        assert_eq!(combined, certain, "{name}");
    }
    let moved = root.path().join("committed");
    let env = crate::testing::clean_env(Some(&moved), root.path(), &[]);
    git(&env, &["checkout", "-q", "-b", "moved"]);
    let branch = head_and_branch(&env).unwrap().branch.unwrap();
    assert_eq!(branch.stdout, b"moved\n");
    let identity = crate::testing::IDENTITY;
    git(
        &env,
        &identity
            .into_iter()
            .chain(["commit", "-q", "--allow-empty", "-m", "n"])
            .collect::<Vec<_>>(),
    );
    let committed = env.git(["rev-parse", "HEAD"]).run().unwrap();
    assert_eq!(head_and_branch(&env).unwrap().head, committed);
}

#[test]
fn a_signal_or_partial_branch_answer_still_needs_separate_queries() {
    for (ended, stdout) in [
        (Ended::Signal(9), "HEAD\n"),
        (Ended::Exit(128), ""),
        (Ended::Exit(128), "HEAD\n--abbrev-ref\n"),
        (
            Ended::Exit(128),
            "0123456789012345678901234567890123456789\n",
        ),
    ] {
        let mut output = success(stdout.as_bytes().to_vec());
        output.ended = ended;
        assert!(combined_head(output).is_none());
    }
}

#[test]
fn origin_and_transport_settings_match_git_and_refresh_each_time() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let dir = home.join("w");
    std::fs::create_dir(&dir).unwrap();
    let env = crate::testing::clean_env(Some(&dir), home, &[]);
    git(&env, &["init", "-q"]);
    let transport = [
        "config",
        "--null",
        "--get-regexp",
        crate::env::TRANSPORT_KEYS,
    ];
    let checkout = Checkout::default();
    let committed = || {
        env.git(["cat-file", "--batch"])
            .input(&b"HEAD:.beadroll.json\n"[..])
    };
    let (found, also) = checkout.origin_urls(&env, Some(committed()));
    let found = found.unwrap();
    assert_eq!(found, env.git(ORIGIN_ARGS).run().unwrap());
    assert_eq!(also.unwrap().unwrap(), committed().run().unwrap());
    assert_eq!(found.ended, Ended::Exit(1), "nothing set");
    assert!(matches!(checkout.combined.get(), Some(Some(_))));
    let top = env.git(Fact::Toplevel.args()).run().unwrap();
    assert_eq!(checkout.fact(&env, Fact::Toplevel).unwrap(), top);
    let settings = crate::transport_settings(&env).unwrap();
    assert_eq!(settings, env.git(transport).run().unwrap());
    let local = "[remote \"origin\"]\n\turl = ../o.git\n\tpushurl = \"a b\"\n\tpushurl\n\
                 [remote \"Origin\"]\n\turl = /x\n[url \"git@h:\"]\n\tinsteadOf = h:\n";
    let config = dir.join(".git/config");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str(local);
    std::fs::write(&config, text).unwrap();
    let (found, also) = checkout.origin_urls(&env, None);
    assert!(also.is_none());
    let found = found.unwrap();
    assert_eq!(found, env.git(ORIGIN_ARGS).run().unwrap());
    let (again, also) = checkout.origin_urls(&env, Some(committed()));
    assert_eq!(
        (again.unwrap(), also.unwrap().unwrap()),
        (found.clone(), committed().run().unwrap())
    );
    assert_eq!(
        found.stdout,
        b"remote.origin.url ../o.git\nremote.origin.pushurl a b\nremote.origin.pushurl\n"
    );
    let settings = crate::transport_settings(&env).unwrap();
    assert_eq!(settings, env.git(transport).run().unwrap());
    assert_eq!(settings.stdout, b"url.git@h:.insteadof\nh:\0");
}

#[test]
fn each_fact_uses_its_expected_git_arguments() {
    let args: Vec<&[&str]> = Fact::ALL.iter().map(|f| f.args()).collect();
    assert_eq!(
        args,
        [
            &["rev-parse", "--show-toplevel"][..],
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            &["rev-parse", "--show-object-format"],
        ]
    );
    assert!(Fact::ALL.iter().enumerate().all(|(at, f)| f.index() == at));
}
