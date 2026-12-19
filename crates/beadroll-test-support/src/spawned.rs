use std::io::{self, Read, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process, kill_process_group};

use crate::wait::poll_until;
use crate::{Invocation, Run, exited_within};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessGroup {
    Own,
    Inherited,
}

pub struct Spawned {
    child: Child,
    group: ProcessGroup,
    output: Option<(Drained, Drained)>,
}

pub type Drained = Receiver<Vec<u8>>;

impl Invocation<'_> {
    pub fn spawn(self, group: ProcessGroup) -> Spawned {
        Spawned::start(self.command(), group)
    }
}

pub fn run_within(command: Command, timeout: Duration) -> Run {
    Spawned::start(command, ProcessGroup::Inherited).communicate(timeout)
}

fn piped(command: &mut Command, stdin: Stdio) -> io::Result<Child> {
    command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Required,
    BestEffort,
}

pub fn output_with_input(
    command: &mut Command,
    input: Option<&[u8]>,
    mode: InputMode,
) -> io::Result<Output> {
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = piped(command, stdin)?;
    let pipe = child.stdin.take();
    std::thread::scope(|scope| {
        let feeder = pipe
            .zip(input)
            .map(|(mut pipe, bytes)| scope.spawn(move || pipe.write_all(bytes)));
        let output = child.wait_with_output()?;
        if let Some(feeder) = feeder {
            let sent = feeder.join().expect("the stdin writer");
            if mode == InputMode::Required {
                sent?;
            }
        }
        Ok(output)
    })
}

impl Spawned {
    pub fn start(mut command: Command, group: ProcessGroup) -> Spawned {
        if group == ProcessGroup::Own {
            command.process_group(0);
        }
        let mut child = piped(&mut command, Stdio::null())
            .unwrap_or_else(|error| panic!("cannot start {:?}: {error}", command.get_program()));
        let stdout = drain(child.stdout.take().expect("the standard output"));
        let stderr = drain(child.stderr.take().expect("the standard error"));
        Spawned {
            child,
            group,
            output: Some((stdout, stderr)),
        }
    }

    fn poll(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().expect("bead's status")
    }

    pub fn kill(&self) -> rustix::io::Result<()> {
        self.signal(Signal::KILL)
    }

    pub fn signal(&self, signal: Signal) -> rustix::io::Result<()> {
        let pid = Pid::from_child(&self.child);
        match self.group {
            ProcessGroup::Own => kill_process_group(pid, signal),
            ProcessGroup::Inherited => kill_process(pid, signal),
        }
    }

    fn streams(&mut self) -> (Drained, Drained) {
        self.output.take().expect("bead's output, read once")
    }

    pub fn within(&mut self, limit: Duration) -> Option<Run> {
        let deadline = Instant::now() + limit;
        let status = exited_within(&mut self.child, limit)?;
        let (stdout, stderr) = self.streams();
        let receive = |pipe: Drained, stream: &str| {
            let left = deadline.saturating_duration_since(Instant::now()) + Duration::from_secs(5);
            pipe.recv_timeout(left)
                .unwrap_or_else(|_| panic!("bead's {stream} had not ended"))
        };
        Some(Run::utf8(Output {
            status,
            stdout: receive(stdout, "standard output"),
            stderr: receive(stderr, "standard error"),
        }))
    }

    pub fn finish_by(mut self, deadline: Instant) -> Option<Run> {
        let (stdout, stderr) = self.streams();
        let receive = |pipe: Drained| {
            pipe.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok()
        };
        let stdout = receive(stdout)?;
        let stderr = receive(stderr)?;
        let status = poll_until(deadline, Duration::from_millis(1), || self.poll())?;
        Some(Run::utf8(Output {
            status,
            stdout,
            stderr,
        }))
    }

    pub fn communicate(&mut self, limit: Duration) -> Run {
        let run = self.within(limit);
        run.unwrap_or_else(|| panic!("bead had not ended after {limit:?}"))
    }

    pub fn wait_for(&mut self, marker: &Path, limit: Duration) {
        let deadline = Instant::now() + limit;
        while !marker.exists() {
            if self.poll().is_some() {
                let printed = self.communicate(Duration::from_secs(10));
                panic!("bead ended before {}: {printed:?}", marker.display());
            }
            assert!(
                Instant::now() < deadline,
                "{} never came within {limit:?}",
                marker.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.kill();
            let _ = self.child.wait();
        }
    }
}

pub fn drain(mut pipe: impl Read + Send + 'static) -> Drained {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        let _ = sender.send(bytes);
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Machine, Sandbox, executable};

    #[test]
    fn large_binary_input_is_drained_while_the_command_writes() {
        let bytes = (0..=255).cycle().take(2 * 1024 * 1024).collect::<Vec<u8>>();
        let output =
            output_with_input(&mut Command::new("cat"), Some(&bytes), InputMode::Required).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, bytes);
    }

    #[test]
    fn only_a_best_effort_writer_accepts_a_closed_input_pipe() {
        let bytes = vec![0; 2 * 1024 * 1024];
        let closed = |mode| output_with_input(&mut Command::new("true"), Some(&bytes), mode);
        assert!(closed(InputMode::BestEffort).unwrap().status.success());
        assert_eq!(
            closed(InputMode::Required).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    fn stand_in() -> (Sandbox, Machine) {
        let this = std::env::current_exe().expect("the running test's own executable");
        let sandbox = Sandbox::selecting(this, None);
        let script = sandbox.root().join("bead");
        executable(
            &script,
            "#!/bin/sh\ncase \"$1\" in\n  print) echo out; echo err >&2; exit 3 ;;\n  \
             mark) touch \"$2\"; exec sleep 60 ;;\n  *) exec sleep 60 ;;\nesac\n",
        );
        let machine = Machine::new(&sandbox, "m").with_bead(script);
        (sandbox, machine)
    }

    #[test]
    fn what_a_spawned_bead_printed_comes_back_once_it_ends() {
        let (_sandbox, m) = stand_in();
        let print = || m.cmd(["print"]).spawn(ProcessGroup::Inherited);
        let limit = Duration::from_secs(10);
        for run in [
            print().communicate(limit),
            print().finish_by(Instant::now() + limit).unwrap(),
        ] {
            assert_eq!(
                (run.returncode(), run.stdout.as_str(), run.stderr.as_str()),
                (3, "out\n", "err\n")
            );
        }
    }

    #[test]
    fn finishing_by_a_deadline_returns_none_for_a_still_running_command() {
        let (_sandbox, m) = stand_in();
        let waiting = m.cmd(["wait"]).spawn(ProcessGroup::Own);
        assert!(waiting.finish_by(Instant::now()).is_none());
    }

    #[test]
    fn a_bead_still_running_is_not_ended_within_its_limit_and_a_kill_ends_it() {
        let (_sandbox, m) = stand_in();
        let mut waiting = m.cmd(["wait"]).spawn(ProcessGroup::Own);
        assert!(waiting.within(Duration::from_millis(100)).is_none());
        waiting.kill().expect("its process group");
        assert_eq!(
            waiting.communicate(Duration::from_secs(10)).returncode(),
            -9
        );
    }

    #[test]
    fn a_marker_bead_makes_is_waited_for() {
        let (sandbox, m) = stand_in();
        let marker = sandbox.root().join("marker");
        let marker_arg = marker.to_str().expect("a UTF-8 path");
        let mut marking = m.cmd(["mark", marker_arg]).spawn(ProcessGroup::Own);
        marking.wait_for(&marker, Duration::from_secs(10));
    }

    #[test]
    #[should_panic(expected = "bead ended before")]
    fn a_bead_that_ends_before_its_marker_fails_the_test_with_what_it_printed() {
        let (sandbox, m) = stand_in();
        let mut printing = m.cmd(["print"]).spawn(ProcessGroup::Inherited);
        printing.wait_for(&sandbox.root().join("never"), Duration::from_secs(10));
    }
}
