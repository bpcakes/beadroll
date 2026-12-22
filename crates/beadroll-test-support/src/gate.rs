use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::{Invocation, Run, Sandbox};

const PATIENCE: Duration = Duration::from_secs(120);

pub struct Gate {
    path: PathBuf,
}

impl Gate {
    pub fn new(sandbox: &Sandbox, name: &str) -> Gate {
        Self::from_path(sandbox.root().join(name))
    }

    pub fn from_path(path: PathBuf) -> Gate {
        Gate { path }
    }

    pub fn action(&self) -> String {
        format!("pause-until({})", self.path.display())
    }

    pub fn at(&self, point: &str) -> String {
        format!("{point}={}", self.action())
    }

    pub fn ready(&self) -> PathBuf {
        self.with(".ready")
    }

    /// Returns the command's output and the value observed while it waited at the point.
    #[track_caller]
    pub fn run_at<T>(
        &self,
        point: &str,
        command: Invocation<'_>,
        step: impl FnOnce() -> T,
    ) -> (Run, T) {
        self.run_paused(command.failpoints(&self.at(point)), step)
    }

    /// Like run_at for a command whose failpoints already include this gate.
    #[track_caller]
    pub fn run_paused<T>(&self, command: Invocation<'_>, step: impl FnOnce() -> T) -> (Run, T) {
        let (run, met) = self.run_and_meet(|| command.run(), step);
        let Some(value) = met else {
            panic!(
                "command missed gate {}: {}",
                self.path.display(),
                run.stderr
            );
        };
        (run, value)
    }

    /// Runs the worker on a scoped thread and the step on the caller if the gate is reached.
    pub fn run_and_meet<R: Send, T>(
        &self,
        worker: impl FnOnce() -> R + Send,
        step: impl FnOnce() -> T,
    ) -> (R, Option<T>) {
        with_worker(worker, |finished| self.meet(finished, step))
    }

    pub fn meet<T>(&self, finished: &dyn Fn() -> bool, step: impl FnOnce() -> T) -> Option<T> {
        self.meet_for(PATIENCE, finished, step)
    }

    pub fn meet_for<T>(
        &self,
        timeout: Duration,
        finished: &dyn Fn() -> bool,
        step: impl FnOnce() -> T,
    ) -> Option<T> {
        let ready = self.ready();
        let _open = Open(self.with(".go"));
        let deadline = Instant::now() + timeout;
        while !ready.exists() {
            if finished() || Instant::now() > deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Some(step())
    }

    pub fn open(&self) {
        std::fs::write(self.with(".go"), b"").expect("the gate's go file");
    }

    fn with(&self, suffix: &str) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }
}

pub struct Open(pub PathBuf);

impl Drop for Open {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, b"");
    }
}

struct Done<'a>(&'a AtomicBool);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub fn alongside<M, H: Send>(
    main: impl FnOnce() -> M,
    helper: impl FnOnce(&dyn Fn() -> bool) -> H + Send,
) -> (M, H) {
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let helper = scope.spawn(|| helper(&|| done.load(Ordering::SeqCst)));
        let out = {
            let _done = Done(&done);
            main()
        };
        let met = helper
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (out, met)
    })
}

pub fn beside<T>(
    bead: impl FnOnce() -> Run + Send,
    test: impl FnOnce(&dyn Fn() -> bool) -> T,
) -> (Run, T) {
    with_worker(bead, test)
}

fn with_worker<R: Send, T>(
    worker: impl FnOnce() -> R + Send,
    test: impl FnOnce(&dyn Fn() -> bool) -> T,
) -> (R, T) {
    std::thread::scope(|scope| {
        let running = scope.spawn(worker);
        let met = test(&|| running.is_finished());
        let run = running
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (run, met)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> Sandbox {
        let this = std::env::current_exe().expect("the running test's own executable");
        Sandbox::selecting(this, None)
    }

    #[test]
    fn the_spec_names_the_point_and_the_gate() {
        let sandbox = sandbox();
        let gate = Gate::new(&sandbox, "g");
        let path = sandbox.root().join("g");
        assert_eq!(
            gate.at("publish.before@always"),
            format!("publish.before@always=pause-until({})", path.display())
        );
        assert_eq!(gate.ready(), sandbox.root().join("g.ready"));
    }

    #[test]
    fn a_meeting_runs_the_step_while_the_process_waits_and_then_lets_it_go() {
        let sandbox = sandbox();
        let gate = Gate::new(&sandbox, "g");
        let (ready, go) = (gate.ready(), sandbox.root().join("g.go"));
        let caller = std::thread::current().id();
        let (worker, met) = gate.run_and_meet(
            || {
                std::fs::write(&ready, b"").expect("the ready file");
                crate::wait_until("the gate to open", PATIENCE, || go.exists());
                std::thread::current().id()
            },
            || {
                assert_eq!(std::thread::current().id(), caller);
                go.exists()
            },
        );
        assert_ne!(worker, caller);
        assert_eq!(met, Some(false), "the gate opened before the step");
    }

    #[test]
    fn a_process_that_finishes_without_reaching_the_gate_is_not_met() {
        let sandbox = sandbox();
        let gate = Gate::new(&sandbox, "g");
        let ((), met) = gate.run_and_meet(|| (), || ());
        assert_eq!(met, None);
        assert!(
            sandbox.root().join("g.go").exists(),
            "the gate is left open"
        );
    }

    #[test]
    fn a_worker_panic_reaches_the_caller_without_waiting_for_the_gate() {
        let sandbox = sandbox();
        let gate = Gate::new(&sandbox, "g");
        let start = Instant::now();
        let failure = std::panic::catch_unwind(|| {
            gate.run_and_meet(
                || panic!("worker failed before the gate"),
                || panic!("step ran without a ready worker"),
            )
        })
        .unwrap_err();
        assert_eq!(
            failure.downcast_ref::<&str>(),
            Some(&"worker failed before the gate")
        );
        assert!(start.elapsed() < PATIENCE, "waited for the gate timeout");
        assert!(sandbox.root().join("g.go").exists());
    }
}
