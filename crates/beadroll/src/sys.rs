#![allow(
    unsafe_code,
    reason = "an audited unsafe module (AGENTS.md): a constructor that runs before main, signal handlers and dispositions, and descriptor flags"
)]

use std::io;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use beadroll_git::Cancel;
use nix::errno::Errno;

static STDIN_CLOSED: AtomicBool = AtomicBool::new(false);

// Runs before `main` so a closed fd 0 is observed before the runtime reopens it on `/dev/null`.
extern "C" fn probe_stdin() {
    // SAFETY: fcntl with F_GETFD only reads the flags of a descriptor number, and fails with EBADF
    // when it is not open; it touches no memory and is safe to call before main.
    let closed = unsafe { libc::fcntl(0, libc::F_GETFD) } == -1;
    STDIN_CLOSED.store(closed, Ordering::Relaxed);
}

cfg_select! {
    target_vendor = "apple" => {
        #[used]
        #[unsafe(link_section = "__DATA,__mod_init_func")]
        static PROBE: extern "C" fn() = probe_stdin;
    }
    _ => {
        #[used]
        #[unsafe(link_section = ".init_array")]
        static PROBE: extern "C" fn() = probe_stdin;
    }
}

pub(crate) fn stdin_closed() -> bool {
    STDIN_CLOSED.load(Ordering::Relaxed)
}

pub(crate) fn ignore_file_size_signal() {
    // SAFETY: setting a signal's disposition to SIG_IGN installs no handler, so no code can run in
    // a signal context; it is called once, at start-up, before bead starts any thread.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
    }
}

static CANCEL_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn interrupt(_: libc::c_int) {
    let saved = Errno::last_raw();
    let fd = CANCEL_FD.load(Ordering::Acquire);
    if fd >= 0 {
        // SAFETY: write is async-signal-safe. Both ends of the nonblocking pipe
        // live for the process lifetime, and a full pipe already signals cancellation.
        while unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) } == -1
            && Errno::last_raw() == libc::EINTR
        {}
    }
    Errno::set_raw(saved);
}

pub(crate) struct SignalGuard {
    cancel: Arc<Cancel>,
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

pub(crate) fn cancel_on_signal(cancel: &Arc<Cancel>) -> io::Result<SignalGuard> {
    let fd = cancel.signal_writer().as_raw_fd();
    CANCEL_FD
        .compare_exchange(-1, fd, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| io::Error::other("a cancellation handler is already installed"))?;
    let mut guard = SignalGuard {
        cancel: Arc::clone(cancel),
        previous: Vec::with_capacity(2),
    };
    // SAFETY: both sigaction objects have initialized storage. The C handler
    // uses only a lock-free atomic, errno and write, even on a helper thread.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_sigaction = interrupt as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
        for signal in [libc::SIGINT, libc::SIGTERM] {
            let mut current = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut current) == -1 {
                return Err(io::Error::last_os_error());
            }
            if current.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            let mut old = std::mem::zeroed();
            if libc::sigaction(signal, &action, &mut old) == -1 {
                return Err(io::Error::last_os_error());
            }
            guard.previous.push((signal, old));
        }
    }
    Ok(guard)
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (signal, old) in &self.previous {
            // SAFETY: restore the disposition saved for this signal at installation.
            unsafe {
                libc::sigaction(*signal, old, std::ptr::null_mut());
            }
        }
        CANCEL_FD.store(-1, Ordering::Release);
        // An in-flight handler may already have loaded the fd. Never let it be reused.
        if !self.previous.is_empty() {
            std::mem::forget(Arc::clone(&self.cancel));
        }
    }
}

pub(crate) fn keep_inherited_descriptors_from_children() {
    if mark_all_from_three() {
        return;
    }
    let numbers = listed(&["/dev/fd", "/proc/self/fd"]).unwrap_or_else(|| {
        let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
        every_number(limit).collect()
    });
    mark(numbers);
}

fn mark_all_from_three() -> bool {
    cfg_select! {
        target_os = "linux" => {
            // SAFETY: close_range with CLOSE_RANGE_CLOEXEC only sets the close-on-exec flag of the
            // open descriptors in the range; a kernel without it fails with ENOSYS or EINVAL and
            // changes nothing.
            let done = unsafe {
                libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC)
            };
            done == 0
        }
        _ => false,
    }
}

fn listed(dirs: &[&str]) -> Option<Vec<i32>> {
    dirs.iter().find_map(|dir| {
        let entries = std::fs::read_dir(dir).ok()?;
        let numbers = entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        Some(numbers)
    })
}

fn every_number(limit: Option<u64>) -> std::ops::Range<i32> {
    let limit = limit.unwrap_or(1 << 20);
    3..i32::try_from(limit).unwrap_or(i32::MAX)
}

fn mark(numbers: impl IntoIterator<Item = i32>) {
    for fd in numbers.into_iter().filter(|fd| *fd > 2) {
        // SAFETY: fcntl with F_GETFD and F_SETFD only reads and sets a descriptor's flags; on a
        // number that is not open it fails with EBADF and changes nothing.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disposition(signal: libc::c_int) -> libc::sighandler_t {
        // SAFETY: with a null action sigaction only copies the current one out.
        unsafe {
            let mut action = std::mem::zeroed();
            assert_eq!(libc::sigaction(signal, std::ptr::null(), &mut action), 0);
            action.sa_sigaction
        }
    }

    #[test]
    fn interrupts_wake_the_self_pipe_and_restore_the_previous_handlers() {
        use std::time::Duration;

        use beadroll_git::{Deadline, Env, Error};
        use rustix::process::{Signal, getpid, kill_process};

        use crate::cli::RunLifetime;

        const CHILD: &str = "BEAD_TEST_SIGNAL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.env(CHILD, "1").args([
                "--exact",
                "--test-threads=1",
                "sys::tests::interrupts_wake_the_self_pipe_and_restore_the_previous_handlers",
            ]);
            let run = beadroll_test_support::run_within(child, Duration::from_secs(30));
            assert!(run.assert_ok().stdout.contains("1 passed"), "{run:?}");
            return;
        }

        // Start from known default dispositions so an inherited SIG_IGN from a backgrounded
        // test runner does not suppress the active-handler assertions below.
        // SAFETY: SIG_DFL installs no handler in this isolated single-threaded child process.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
        }
        let handlers = || [libc::SIGINT, libc::SIGTERM].map(disposition);
        let previous = handlers();
        for signal in [Signal::INT, Signal::TERM] {
            let cancel = Arc::new(Cancel::new().unwrap());
            let retained = Arc::downgrade(&cancel);
            let env = Env::new([], None, std::env::temp_dir())
                .unwrap()
                .with_deadline(Deadline::Never, Arc::clone(&cancel));
            let guard = RunLifetime::Process.signals(&env).unwrap().unwrap();
            assert!(cancel_on_signal(&cancel).is_err());
            std::thread::scope(|scope| {
                scope.spawn(|| kill_process(getpid(), signal).unwrap());
                let result = cancel.sleep_until(Deadline::after(Duration::from_secs(5)));
                assert_eq!(result, Err(Error::Cancelled));
            });
            let sig = match signal {
                Signal::INT => libc::SIGINT,
                _ => libc::SIGTERM,
            };
            assert_eq!(disposition(sig), libc::SIG_DFL);
            drop(guard);
            assert_eq!(handlers(), previous);
            drop(env);
            drop(cancel);
            assert!(retained.upgrade().is_some());
        }

        // Preserve inherited SIG_IGN (for example, backgrounded shells).
        // SAFETY: SIG_IGN installs no handler; restored immediately before returning.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
        }
        let cancel = Arc::new(Cancel::new().unwrap());
        let env = Env::new([], None, std::env::temp_dir())
            .unwrap()
            .with_deadline(Deadline::Never, Arc::clone(&cancel));
        let guard = RunLifetime::Process.signals(&env).unwrap().unwrap();
        assert_eq!(disposition(libc::SIGINT), libc::SIG_IGN);
        assert_ne!(disposition(libc::SIGTERM), libc::SIG_DFL);
        drop(guard);
        assert_eq!(disposition(libc::SIGINT), libc::SIG_IGN);
        // SAFETY: restore SIGINT to the handler captured at process start.
        unsafe {
            libc::signal(libc::SIGINT, previous[0]);
        }
        assert_eq!(handlers(), previous);
    }

    #[test]
    fn without_a_listing_every_number_below_the_limit_is_tried() {
        let numbers = every_number(Some(1_048_576));
        assert_eq!((numbers.start, numbers.end), (3, 1_048_576));
        assert!(numbers.contains(&70_000));
        assert!(every_number(None).contains(&70_000));
    }

    #[test]
    fn the_fallback_marks_a_high_numbered_descriptor() {
        let null = std::fs::File::open("/dev/null").unwrap();
        let high = 200;
        // SAFETY: dup2 onto a number this test owns; it is closed again below.
        let duplicated = unsafe { libc::dup2(null.as_raw_fd(), high) };
        assert_eq!(duplicated, high);
        // SAFETY: fcntl F_GETFD only reads the flags of the descriptor just made.
        let before = unsafe { libc::fcntl(high, libc::F_GETFD) };
        assert_eq!(
            before & libc::FD_CLOEXEC,
            0,
            "dup2 leaves the copy inheritable"
        );
        let none: Option<Vec<i32>> = listed(&["/nonexistent/fd"]);
        assert!(none.is_none());
        mark(every_number(Some(256)));
        // SAFETY: as above.
        let after = unsafe { libc::fcntl(high, libc::F_GETFD) };
        // SAFETY: closes the copy made above.
        unsafe {
            libc::close(high);
        }
        assert_ne!(after & libc::FD_CLOEXEC, 0);
    }
}
