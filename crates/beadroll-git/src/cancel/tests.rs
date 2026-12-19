use std::sync::{Arc, Barrier};

use rustix::fs::{OFlags, fcntl_getfl};
use rustix::io::{FdFlags, fcntl_getfd};

use super::*;
use crate::{Hasher, Objects, Refs, SessionError, Trees, sync_env, with_settings};

#[test]
fn both_pipe_ends_are_nonblocking_and_close_on_exec() {
    let cancel = Cancel::new().unwrap();
    for fd in [&cancel.reader, &cancel.writer] {
        assert!(fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC));
        assert!(fcntl_getfl(fd).unwrap().contains(OFlags::NONBLOCK));
    }
}

#[test]
fn long_polls_are_sliced_at_the_signed_millisecond_limit() {
    let max = Duration::from_millis(i32::MAX as u64);
    let weeks = Duration::from_secs(8 * 7 * 86400);
    for duration in [
        Duration::from_nanos(1),
        max,
        max + Duration::from_nanos(1),
        weeks,
    ] {
        assert_eq!(
            Duration::try_from(poll_slice(duration)).unwrap(),
            duration.min(max)
        );
    }
    let cancel = Cancel::new().unwrap();
    cancel.cancel();
    assert_eq!(
        cancel.sleep_until(Deadline::after(weeks)),
        Err(Error::Cancelled)
    );
}

#[test]
fn a_single_cancellation_wakes_all_waiters_and_stays_set() {
    let cancel = Cancel::new().unwrap();
    let wake = Deadline::after(Duration::from_millis(1));
    assert_eq!(cancel.sleep_until(wake), Ok(()));
    assert!(wake.expired());
    let barrier = Barrier::new(4);
    std::thread::scope(|scope| {
        let callers = [(); 3].map(|_| {
            scope.spawn(|| {
                barrier.wait();
                cancel.sleep_until(Deadline::after(Duration::from_secs(10)))
            })
        });
        barrier.wait();
        cancel.cancel();
        for caller in callers {
            assert_eq!(caller.join().unwrap(), Err(Error::Cancelled));
        }
    });
    cancel.cancel();
    assert_eq!(cancel.check(), Err(Error::Cancelled));
    assert_eq!(cancel.sleep_until(wake), Err(Error::Cancelled));
}

#[test]
fn every_environment_derivation_preserves_the_original_limit_and_cancel_pipe() {
    let (home, env) = crate::testing::scratch();
    let cancel = Arc::new(Cancel::new().unwrap());
    let deadline = Deadline::after(Duration::from_secs(60));
    let base = env.with_deadline(deadline, Arc::clone(&cancel));
    let changed = base.with_vars(base.vars().clone()).unwrap();
    let sync = sync_env(&changed, home.path(), &[]).unwrap();
    let configured = with_settings(&sync, &[("user.name".into(), "test".into())]).unwrap();
    let derived = configured
        .with_tmp(home.path().to_owned())
        .with_dir(home.path().to_owned());
    cancel.cancel();
    for env in [&base, &changed, &sync, &configured, &derived] {
        assert_eq!(env.deadline(), deadline);
        assert!(Arc::ptr_eq(env.cancellation().unwrap(), &cancel));
        assert_eq!(
            env.sleep_for(Duration::from_secs(10)),
            Err(Error::Cancelled)
        );
        assert_eq!(env.git(["--version"]).run(), Err(Error::Cancelled));
    }
    assert_eq!(env.check(), Ok(()));
}

#[test]
fn cancellation_and_expiry_prevent_spawns_even_before_temporary_files_are_opened() {
    let (home, env) = crate::testing::scratch();
    let env = env.with_tmp(home.path().join("missing"));
    let cancel = Arc::new(Cancel::new().unwrap());
    let expired = env.with_deadline(Deadline::At(Instant::now()), Arc::clone(&cancel));
    let expired = expired.with_vars(expired.vars().clone()).unwrap();
    let mut started = 0;
    assert_eq!(
        expired.git(["fetch"]).run_on_start(|| started += 1),
        Err(Error::DeadlineExceeded)
    );
    assert_eq!(Objects::new(&expired).start(), Err(SessionError::Timeout));
    assert_eq!(
        expired.sleep_for(Duration::from_secs(10)),
        Err(Error::DeadlineExceeded)
    );
    cancel.cancel();
    let stopped = env.with_deadline(Deadline::Never, cancel);
    assert_eq!(
        stopped.git(["push"]).run_on_start(|| started += 1),
        Err(Error::Cancelled)
    );
    assert_eq!(started, 0);
    for result in [
        Objects::new(&stopped).start(),
        Hasher::new(&stopped).start(),
        Trees::new(&stopped).start(),
        Refs::new(&stopped).start(),
    ] {
        assert_eq!(result, Err(SessionError::Cancelled));
    }
}

#[test]
fn ready_descriptor_wins_over_expired_deadline_unless_cancelled() {
    let (reader, writer) = pipe().unwrap();
    let cancel = Cancel::new().unwrap();
    let expired = Deadline::At(Instant::now());
    assert_eq!(
        expired.wait(&[&cancel], &reader, PollFlags::IN),
        Err(Error::DeadlineExceeded)
    );
    retry_on_intr(|| write(&writer, &[1])).unwrap();
    assert_eq!(expired.wait(&[], &reader, PollFlags::IN), Ok(PollFlags::IN));
    assert_eq!(
        expired.wait(&[&cancel], &reader, PollFlags::IN),
        Ok(PollFlags::IN)
    );
    cancel.cancel();
    assert_eq!(
        expired.wait(&[&cancel], &reader, PollFlags::IN),
        Err(Error::Cancelled)
    );
}

#[test]
fn sleep_for_wakes_at_a_shorter_shared_deadline() {
    let (_home, env) = crate::testing::scratch();
    let cancel = Arc::new(Cancel::new().unwrap());
    let limited = env.with_deadline(Deadline::after(Duration::from_millis(50)), cancel);
    let started = Instant::now();
    assert_eq!(
        limited.sleep_for(Duration::from_secs(30)),
        Err(Error::DeadlineExceeded)
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn readiness_distinguishes_hangup_from_readable_and_honors_each_cancel() {
    let (_home, mut env) = crate::testing::scratch();
    let (reader, writer) = pipe().unwrap();
    let deadline = Deadline::after(Duration::from_secs(3));
    let cancels = [(); 3].map(|_| Arc::new(Cancel::new().unwrap()));
    retry_on_intr(|| write(&writer, b"1")).unwrap();
    for cancel in &cancels {
        env = env.tighten_limits(deadline, Some(cancel));
        assert_eq!(
            env.wait_fd_events(&reader, PollFlags::IN),
            Ok(PollFlags::IN)
        );
    }
    rustix::io::read(&reader, &mut [0]).unwrap();
    drop(writer);
    assert!(
        env.wait_fd_events(&reader, PollFlags::IN)
            .unwrap()
            .contains(PollFlags::HUP)
    );
    assert_eq!(env.wait_fd(&reader, PollFlags::IN), Ok(()));
    cancels[2].cancel();
    assert_eq!(
        env.wait_fd_events(&reader, PollFlags::IN),
        Err(Error::Cancelled)
    );
}
