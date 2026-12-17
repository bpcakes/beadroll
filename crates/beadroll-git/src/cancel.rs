use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
#[cfg(target_vendor = "apple")]
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{Errno, retry_on_intr, write};

use crate::{Env, Error};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Deadline {
    At(Instant),
    #[default]
    Never,
}

impl Deadline {
    pub fn after(duration: Duration) -> Self {
        Instant::now()
            .checked_add(duration)
            .map_or(Self::Never, Self::At)
    }

    pub fn remaining(self) -> Option<Duration> {
        match self {
            Self::At(end) => Some(end.saturating_duration_since(Instant::now())),
            Self::Never => None,
        }
    }

    pub fn expired(self) -> bool {
        self.remaining() == Some(Duration::ZERO)
    }

    pub(crate) fn sleep_cancels(self, cancels: &[&Cancel]) -> Result<(), Error> {
        let ready = match cancels {
            [] => {
                if let Some(remaining) = self.remaining()
                    && !remaining.is_zero()
                {
                    std::thread::sleep(remaining);
                }
                return Ok(());
            }
            [first] => self.poll(&mut [first.poll_fd()])?,
            [first, second] => self.poll(&mut [first.poll_fd(), second.poll_fd()])?,
            many => {
                let mut fds: Vec<PollFd<'_>> = many.iter().map(|c| c.poll_fd()).collect();
                self.poll(&mut fds)?
            }
        };
        if ready > 0 {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    fn poll(self, fds: &mut [PollFd<'_>]) -> Result<usize, Error> {
        loop {
            let timeout = self.remaining().map(poll_slice);
            match poll(fds, timeout.as_ref()) {
                Ok(0) if !self.expired() => continue,
                Err(Errno::INTR) => continue,
                Ok(ready) => return Ok(ready),
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub(crate) fn wait(
        self,
        cancels: &[&Cancel],
        fd: &impl AsFd,
        interest: PollFlags,
    ) -> Result<(), Error> {
        let target = PollFd::new(fd, interest);
        let ready = match cancels {
            [] => self.poll(&mut [target])?,
            [first] => {
                let mut fds = [target, first.poll_fd()];
                let ready = self.poll(&mut fds)?;
                if !fds[1].revents().is_empty() {
                    return Err(Error::Cancelled);
                }
                ready
            }
            [first, second] => {
                let mut fds = [target, first.poll_fd(), second.poll_fd()];
                let ready = self.poll(&mut fds)?;
                if !fds[1].revents().is_empty() || !fds[2].revents().is_empty() {
                    return Err(Error::Cancelled);
                }
                ready
            }
            many => {
                let mut fds = Vec::with_capacity(1 + many.len());
                fds.push(target);
                fds.extend(many.iter().map(|cancel| cancel.poll_fd()));
                let ready = self.poll(&mut fds)?;
                if fds[1..].iter().any(|fd| !fd.revents().is_empty()) {
                    return Err(Error::Cancelled);
                }
                ready
            }
        };
        if ready == 0 {
            return Err(Error::DeadlineExceeded);
        }
        Ok(())
    }
}

fn poll_slice(remaining: Duration) -> Timespec {
    let slice = remaining.min(Duration::from_millis(i32::MAX as u64));
    Timespec {
        tv_sec: slice.as_secs() as _,
        tv_nsec: slice.subsec_nanos() as _,
    }
}

// Nobody drains this pipe. One byte wakes every current and future waiter.
#[derive(Debug)]
pub struct Cancel {
    reader: OwnedFd,
    writer: OwnedFd,
}

impl Cancel {
    pub fn new() -> Result<Self, Error> {
        let (reader, writer) = pipe()?;
        Ok(Self { reader, writer })
    }

    pub fn cancel(&self) {
        let _ = retry_on_intr(|| write(&self.writer, &[1]));
    }

    pub fn signal_writer(&self) -> BorrowedFd<'_> {
        self.writer.as_fd()
    }

    fn poll_fd(&self) -> PollFd<'_> {
        PollFd::new(&self.reader, PollFlags::IN)
    }

    pub fn check(&self) -> Result<(), Error> {
        let ready = retry_on_intr(|| poll(&mut [self.poll_fd()], Some(&Timespec::default())))?;
        if ready != 0 {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    pub fn sleep_until(&self, deadline: Deadline) -> Result<(), Error> {
        let mut fds = [self.poll_fd()];
        deadline.poll(&mut fds)?;
        if !fds[0].revents().is_empty() {
            return Err(Error::Cancelled);
        }
        Ok(())
    }
}

impl PartialEq for Cancel {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for Cancel {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) deadline: Deadline,
    pub(crate) cancel: Option<Arc<Cancel>>,
    extra_cancels: Vec<Arc<Cancel>>,
}

impl Limits {
    pub(crate) fn is_unbounded(&self) -> bool {
        self.deadline == Deadline::Never && self.cancel.is_none() && self.extra_cancels.is_empty()
    }

    pub(crate) fn with_deadline(deadline: Deadline, cancel: Arc<Cancel>) -> Self {
        Self {
            deadline,
            cancel: Some(cancel),
            extra_cancels: Vec::new(),
        }
    }

    pub(crate) fn tighten(&mut self, other: &Self) {
        self.deadline = self.deadline.min(other.deadline);
        for candidate in other.cancel.iter().chain(&other.extra_cancels) {
            self.add_cancel(candidate);
        }
    }

    fn add_cancel(&mut self, candidate: &Arc<Cancel>) {
        if self
            .cancel
            .iter()
            .chain(&self.extra_cancels)
            .any(|existing| Arc::ptr_eq(existing, candidate))
        {
            return;
        }
        if self.cancel.is_none() {
            self.cancel = Some(Arc::clone(candidate));
        } else {
            self.extra_cancels.push(Arc::clone(candidate));
        }
    }

    pub(crate) fn check(&self) -> Result<(), Error> {
        for cancel in self.cancel.iter().chain(&self.extra_cancels) {
            cancel.check()?;
        }
        if self.deadline.expired() {
            return Err(Error::DeadlineExceeded);
        }
        Ok(())
    }

    pub(crate) fn check_cancel(&self) -> Result<(), Error> {
        for cancel in self.cancel.iter().chain(&self.extra_cancels) {
            cancel.check()?;
        }
        Ok(())
    }

    pub(crate) fn wait(&self, fd: &impl AsFd, interest: PollFlags) -> Result<(), Error> {
        self.wait_until(self.deadline, fd, interest)
    }

    pub(crate) fn wait_until(
        &self,
        deadline: Deadline,
        fd: &impl AsFd,
        interest: PollFlags,
    ) -> Result<(), Error> {
        match (self.cancel.as_deref(), self.extra_cancels.as_slice()) {
            (None, []) => deadline.wait(&[], fd, interest),
            (Some(first), []) => deadline.wait(&[first], fd, interest),
            (Some(first), [second]) => deadline.wait(&[first, second], fd, interest),
            _ => {
                let cancels: Vec<&Cancel> = self
                    .cancel
                    .iter()
                    .chain(&self.extra_cancels)
                    .map(Arc::as_ref)
                    .collect();
                deadline.wait(&cancels, fd, interest)
            }
        }
    }
    pub(crate) fn sleep_until(&self, deadline: Deadline) -> Result<(), Error> {
        match (self.cancel.as_deref(), self.extra_cancels.as_slice()) {
            (None, []) => deadline.sleep_cancels(&[]),
            (Some(first), []) => deadline.sleep_cancels(&[first]),
            (Some(first), [second]) => deadline.sleep_cancels(&[first, second]),
            _ => {
                let cancels: Vec<&Cancel> = self
                    .cancel
                    .iter()
                    .chain(&self.extra_cancels)
                    .map(Arc::as_ref)
                    .collect();
                deadline.sleep_cancels(&cancels)
            }
        }
    }
}

impl Env {
    pub fn check(&self) -> Result<(), Error> {
        self.limits.check()
    }

    pub fn check_cancel(&self) -> Result<(), Error> {
        self.limits.check_cancel()
    }

    pub fn tighten_limits(&self, deadline: Deadline, cancel: Option<&Arc<Cancel>>) -> Env {
        let mut out = self.clone();
        out.limits.deadline = out.limits.deadline.min(deadline);
        if let Some(cancel) = cancel {
            out.limits.add_cancel(cancel);
        }
        out
    }

    pub fn wait_fd(&self, fd: &impl AsFd, interest: PollFlags) -> Result<(), Error> {
        self.limits.wait(fd, interest)
    }

    pub fn sleep_for(&self, duration: Duration) -> Result<(), Error> {
        self.check()?;
        let wake = self.deadline().min(Deadline::after(duration));
        self.limits.sleep_until(wake)?;
        self.check()
    }
}

// On Apple targets pipe() + fcntl(FD_CLOEXEC) is not atomic, and std::process::Command
// with pre_exec also creates an internal exec-status pipe via non-atomic pipe() + fcntl.
// Serialize explicit pipe creation and Git spawns under one mutex so no child inherits an
// unrelated pipe descriptor across fork/exec.
#[cfg(target_vendor = "apple")]
static APPLE_PIPE_SPAWN: Mutex<()> = Mutex::new(());

pub(crate) struct SpawnGuard {
    #[cfg(target_vendor = "apple")]
    _lock: MutexGuard<'static, ()>,
}

pub(crate) fn spawn_guard() -> SpawnGuard {
    SpawnGuard {
        #[cfg(target_vendor = "apple")]
        _lock: APPLE_PIPE_SPAWN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    }
}

/// Serialize subprocess spawns with internal pipe creation on Apple targets so no spawned helper
/// inherits an unrelated pipe descriptor across fork/exec.
pub fn with_spawn_guard<T>(f: impl FnOnce() -> T) -> T {
    let _guard = spawn_guard();
    f()
}

pub(crate) fn pipe() -> rustix::io::Result<(OwnedFd, OwnedFd)> {
    cfg_select! {
        target_vendor = "apple" => {
            use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
            use rustix::io::{FdFlags, fcntl_setfd};

            let _guard = APPLE_PIPE_SPAWN
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (reader, writer) = rustix::pipe::pipe()?;
            for fd in [&reader, &writer] {
                fcntl_setfd(fd, FdFlags::CLOEXEC)?;
                let flags = fcntl_getfl(fd)?;
                fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
            }
            Ok((reader, writer))
        }
        _ => {
            use rustix::pipe::{PipeFlags, pipe_with};

            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)
        }
    }
}

#[cfg(test)]
mod tests {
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
        assert_eq!(expired.wait(&[], &reader, PollFlags::IN), Ok(()));
        assert_eq!(expired.wait(&[&cancel], &reader, PollFlags::IN), Ok(()));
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
}
