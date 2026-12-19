use std::io::{self, Write as _};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use beadroll_core::code::Code;
use beadroll_git::{Deadline, Env};
use rustix::event::PollFlags;
use rustix::fs::{FileType, OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{Errno, FdFlags, fcntl_dupfd_cloexec, fcntl_setfd};

use super::{Unwritten, hung_up_fd};
use crate::cli::paint::Color;
use crate::cli::report::format_warning;
use crate::commands::{Failure, OutputMode, StreamSink, StreamWrite, Streamed};

const DIRECT_CHUNK_BYTES: usize = 64 * 1024;
const PIPE_CHUNK_BYTES: usize = 512;
const STDERR_WRITE_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WritePolicy {
    Direct { chunk: usize },
    Worker { chunk: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerState {
    Idle,
    Aborted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadinessMode {
    PollBeforeWrite,
    DirectWrite,
}

fn write_policy_for(fd: BorrowedFd<'_>) -> WritePolicy {
    let file_type = rustix::fs::fstat(fd)
        .map(|stat| FileType::from_raw_mode(stat.st_mode))
        .ok();
    match file_type {
        Some(FileType::RegularFile) => WritePolicy::Direct {
            chunk: DIRECT_CHUNK_BYTES,
        },
        Some(FileType::CharacterDevice) => {
            if rustix::termios::isatty(fd) {
                WritePolicy::Worker { chunk: 1 }
            } else {
                WritePolicy::Direct {
                    chunk: DIRECT_CHUNK_BYTES,
                }
            }
        }
        Some(FileType::Fifo | FileType::Socket) | None | Some(_) => WritePolicy::Worker {
            chunk: PIPE_CHUNK_BYTES,
        },
    }
}

fn write_chunks(
    fd: BorrowedFd<'_>,
    git_env: &Env,
    data: &[u8],
    chunk_limit: usize,
    mode: ReadinessMode,
) -> Result<StreamWrite, Failure> {
    let mut remaining = data;
    while !remaining.is_empty() {
        git_env.check().map_err(beadroll_store::Error::from)?;
        if mode == ReadinessMode::PollBeforeWrite {
            git_env
                .wait_fd(&fd, PollFlags::OUT)
                .map_err(beadroll_store::Error::from)?;
        }
        let want = remaining.len().min(chunk_limit);
        match rustix::io::write(fd, &remaining[..want]) {
            Ok(0) => {
                return Err(Failure::new(
                    Code::Io,
                    "standard output accepted zero bytes",
                ));
            }
            Ok(written) => remaining = &remaining[written..],
            Err(Errno::INTR | Errno::AGAIN) => continue,
            Err(err) => match hung_up_fd(io::Error::from(err), fd) {
                Unwritten::Gone => return Ok(StreamWrite::Closed),
                Unwritten::Failed(io_err) => {
                    return Err(beadroll_git::IoError::bare(&io_err).into());
                }
            },
        }
    }
    Ok(StreamWrite::Written)
}

fn configure_ack_pipe_end(fd: &OwnedFd) -> Result<(), Failure> {
    fcntl_setfd(fd, FdFlags::CLOEXEC)
        .map_err(|err| Failure::from(beadroll_git::IoError::bare(&io::Error::from(err))))?;
    let flags = fcntl_getfl(fd)
        .map_err(|err| Failure::from(beadroll_git::IoError::bare(&io::Error::from(err))))?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK)
        .map_err(|err| Failure::from(beadroll_git::IoError::bare(&io::Error::from(err))))?;
    Ok(())
}

struct WorkerRequest {
    payload: Vec<u8>,
    env: Env,
}

struct WorkerWriter {
    tx: Option<mpsc::SyncSender<WorkerRequest>>,
    res_rx: mpsc::Receiver<Result<StreamWrite, Failure>>,
    ack_r: OwnedFd,
    handle: Option<JoinHandle<()>>,
    state: WorkerState,
}

impl WorkerWriter {
    fn new(fd: BorrowedFd<'_>, chunk: usize, mode: ReadinessMode) -> Result<Self, Failure> {
        let dup_fd = fcntl_dupfd_cloexec(fd, 0)
            .map_err(|err| Failure::from(beadroll_git::IoError::bare(&io::Error::from(err))))?;
        let (ack_r, ack_w) = rustix::pipe::pipe()
            .map_err(|err| Failure::from(beadroll_git::IoError::bare(&io::Error::from(err))))?;
        configure_ack_pipe_end(&ack_r)?;
        configure_ack_pipe_end(&ack_w)?;
        let (tx, rx) = mpsc::sync_channel::<WorkerRequest>(1);
        let (res_tx, res_rx) = mpsc::sync_channel::<Result<StreamWrite, Failure>>(1);
        let handle = thread::Builder::new()
            .name("bead-stream-io".to_owned())
            .spawn(move || {
                while let Ok(req) = rx.recv() {
                    let outcome = write_chunks(dup_fd.as_fd(), &req.env, &req.payload, chunk, mode);
                    let stop = !matches!(outcome, Ok(StreamWrite::Written));
                    let _ = res_tx.send(outcome);
                    loop {
                        match rustix::io::write(&ack_w, b"1") {
                            Ok(_) | Err(Errno::AGAIN | Errno::PIPE) => break,
                            Err(Errno::INTR) => continue,
                            Err(_) => break,
                        }
                    }
                    if stop {
                        break;
                    }
                }
            })
            .map_err(|err| Failure::from(beadroll_git::IoError::bare(&err)))?;
        Ok(Self {
            tx: Some(tx),
            res_rx,
            ack_r,
            handle: Some(handle),
            state: WorkerState::Idle,
        })
    }

    fn write_all(&mut self, git_env: &Env, payload: Vec<u8>) -> Result<StreamWrite, Failure> {
        git_env.check().map_err(beadroll_store::Error::from)?;
        if self.state == WorkerState::Aborted {
            return Err(Failure::new(
                Code::Io,
                "stream writer aborted after prior timeout or interruption",
            ));
        }
        let Some(tx) = self.tx.as_ref() else {
            return Ok(StreamWrite::Closed);
        };
        if tx
            .send(WorkerRequest {
                payload,
                env: git_env.clone(),
            })
            .is_err()
        {
            return Ok(StreamWrite::Closed);
        }
        if let Err(err) = git_env.wait_fd(&self.ack_r, PollFlags::IN) {
            self.state = WorkerState::Aborted;
            self.tx.take();
            return Err(beadroll_store::Error::from(err).into());
        }
        let mut drain = [0u8; 8];
        loop {
            match rustix::io::read(&self.ack_r, &mut drain) {
                Ok(_) | Err(Errno::AGAIN) => break,
                Err(Errno::INTR) => continue,
                Err(_) => break,
            }
        }
        match self.res_rx.recv() {
            Ok(outcome) => {
                if !matches!(outcome, Ok(StreamWrite::Written)) {
                    self.tx.take();
                }
                outcome
            }
            Err(_) => Ok(StreamWrite::Closed),
        }
    }
}

impl Drop for WorkerWriter {
    fn drop(&mut self) {
        self.tx.take();
        if self.state == WorkerState::Idle
            && let Some(handle) = self.handle.take()
        {
            let _ = handle.join();
        }
    }
}

enum FdWriterBackend {
    Direct { chunk: usize },
    Worker(Box<WorkerWriter>),
}

struct CancellableFdWriter {
    backend: FdWriterBackend,
}

impl CancellableFdWriter {
    fn new(fd: BorrowedFd<'_>) -> Result<Self, Failure> {
        let backend =
            match write_policy_for(fd) {
                WritePolicy::Direct { chunk } => FdWriterBackend::Direct { chunk },
                WritePolicy::Worker { chunk } => FdWriterBackend::Worker(Box::new(
                    WorkerWriter::new(fd, chunk, ReadinessMode::PollBeforeWrite)?,
                )),
            };
        Ok(Self { backend })
    }

    fn write_all(
        &mut self,
        fd: BorrowedFd<'_>,
        git_env: &Env,
        payload: Vec<u8>,
    ) -> Result<StreamWrite, Failure> {
        match &mut self.backend {
            FdWriterBackend::Direct { chunk } => {
                write_chunks(fd, git_env, &payload, *chunk, ReadinessMode::DirectWrite)
            }
            FdWriterBackend::Worker(worker) => worker.write_all(git_env, payload),
        }
    }
}

pub(crate) struct BoundedStderr {
    git_env: Env,
    output: OutputMode,
    stderr_color: Color,
    writer: Option<CancellableFdWriter>,
    disabled: bool,
}

impl BoundedStderr {
    pub(crate) fn new(git_env: Env, output: OutputMode, stderr_color: Color) -> Self {
        Self {
            git_env,
            output,
            stderr_color,
            writer: None,
            disabled: false,
        }
    }

    pub(crate) fn warn(&mut self, warning: &Failure) {
        if self.disabled {
            return;
        }
        self.write(format_warning(warning, self.output, self.stderr_color));
    }

    pub(crate) fn write(&mut self, mut text: String) {
        text.push('\n');
        let payload = text.into_bytes();

        let warn_deadline = Deadline::after(STDERR_WRITE_TIMEOUT).min(self.git_env.deadline());
        let warn_env = self.git_env.tighten_limits(warn_deadline, None);
        let stderr = io::stderr();
        let mut locked = stderr.lock();
        let _ = locked.flush();
        let writer = match self.writer.as_mut() {
            Some(existing) => existing,
            None => match CancellableFdWriter::new(locked.as_fd()) {
                Ok(created) => self.writer.insert(created),
                Err(_) => {
                    self.disabled = true;
                    return;
                }
            },
        };
        if !matches!(
            writer.write_all(locked.as_fd(), &warn_env, payload),
            Ok(StreamWrite::Written)
        ) {
            // Stop writing warnings if stderr closed, stalled past the bound, or was interrupted.
            self.disabled = true;
        }
    }
}

struct StdoutSink {
    git_env: Env,
    stdout_writer: Option<CancellableFdWriter>,
    warnings: BoundedStderr,
}

pub(super) fn write_batch(limits: &Env, text: String) -> Result<StreamWrite, Failure> {
    write_stdout(&mut None, limits, text.into_bytes())
}

fn write_stdout(
    writer: &mut Option<CancellableFdWriter>,
    limits: &Env,
    mut bytes: Vec<u8>,
) -> Result<StreamWrite, Failure> {
    bytes.push(b'\n');
    let stdout = io::stdout();
    let mut locked = stdout.lock();
    let _ = locked.flush();
    let writer = match writer.as_mut() {
        Some(existing) => existing,
        None => writer.insert(CancellableFdWriter::new(locked.as_fd())?),
    };
    writer.write_all(locked.as_fd(), limits, bytes)
}

impl StreamSink for StdoutSink {
    fn write_line(&mut self, line: &str) -> Result<StreamWrite, Failure> {
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        write_stdout(&mut self.stdout_writer, &self.git_env, bytes)
    }

    fn warn(&mut self, warning: &Failure) {
        self.warnings.warn(warning);
    }
}

pub(crate) fn run_stream(
    streamed: Streamed,
    output: OutputMode,
    stderr_color: Color,
) -> Result<(), Failure> {
    let git_env = streamed.git_env().clone();
    let mut sink = StdoutSink {
        warnings: BoundedStderr::new(git_env.clone(), output, stderr_color),
        git_env,
        stdout_writer: None,
    };
    streamed.run(&mut sink)
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::sync::Arc;
    use std::time::Duration;

    use beadroll_core::code::Code;
    use beadroll_git::{Cancel, Deadline, Env};
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

    use super::*;
    use crate::commands::ExitKind;

    fn write_fd_cancellable(
        fd: BorrowedFd<'_>,
        git_env: &Env,
        data: &[u8],
    ) -> Result<StreamWrite, Failure> {
        let mut writer = CancellableFdWriter::new(fd)?;
        writer.write_all(fd, git_env, data.to_vec())
    }

    fn fill_pipe(writer: BorrowedFd<'_>) {
        let orig = fcntl_getfl(writer).unwrap();
        fcntl_setfl(writer, orig | OFlags::NONBLOCK).unwrap();
        let chunk = [b'x'; 4096];
        loop {
            match rustix::io::write(writer, &chunk) {
                Ok(0) | Err(Errno::AGAIN) => break,
                Ok(_) | Err(Errno::INTR) => continue,
                Err(err) => panic!("unexpected error filling pipe: {err}"),
            }
        }
        fcntl_setfl(writer, orig).unwrap();
    }

    #[test]
    fn write_fd_cancellable_wakes_immediately_on_cancel_when_pipe_is_full() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        fill_pipe(writer.as_fd());

        let cancel = Arc::new(Cancel::new().unwrap());
        let env = Env::new([], None, std::env::temp_dir())
            .unwrap()
            .with_deadline(
                Deadline::after(Duration::from_secs(30)),
                Arc::clone(&cancel),
            );
        let (sync_r, sync_w) = rustix::pipe::pipe().unwrap();

        let err = std::thread::scope(|scope| {
            let cancel_bg = Arc::clone(&cancel);
            scope.spawn(move || {
                let mut byte = [0u8; 1];
                let _ = rustix::io::read(&sync_r, &mut byte);
                cancel_bg.cancel();
            });
            let _ = rustix::io::write(&sync_w, b"1");
            write_fd_cancellable(writer.as_fd(), &env, b"{\"type\":\"message\"}\n").unwrap_err()
        });
        drop(reader);
        assert_eq!(err.exit_kind(), ExitKind::Interrupted, "{err:?}");
    }

    #[test]
    fn worker_writer_cancels_even_when_blocking_write_stalls_after_readiness_race() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        fill_pipe(writer.as_fd());

        // Simulate the shared-pipe readiness race: worker enters blocking `write(2)` directly
        // on a full blocking pipe without `poll` stopping it first.
        let cancel = Arc::new(Cancel::new().unwrap());
        let env = Env::new([], None, std::env::temp_dir())
            .unwrap()
            .with_deadline(Deadline::after(Duration::from_millis(80)), cancel);
        let mut worker =
            WorkerWriter::new(writer.as_fd(), PIPE_CHUNK_BYTES, ReadinessMode::DirectWrite)
                .unwrap();
        let err = worker
            .write_all(&env, b"{\"type\":\"message\"}\n".to_vec())
            .unwrap_err();
        drop(reader);
        assert_eq!(err.code, Code::Timeout, "{err:?}");
    }

    #[test]
    fn write_fd_cancellable_times_out_when_pipe_stays_full() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        fill_pipe(writer.as_fd());

        let cancel = Arc::new(Cancel::new().unwrap());
        let env = Env::new([], None, std::env::temp_dir())
            .unwrap()
            .with_deadline(Deadline::after(Duration::from_millis(60)), cancel);

        let err =
            write_fd_cancellable(writer.as_fd(), &env, b"{\"type\":\"message\"}\n").unwrap_err();
        drop(reader);
        assert_eq!(err.code, Code::Timeout, "{err:?}");
    }

    #[test]
    fn write_fd_cancellable_returns_closed_on_epipe() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        drop(reader);

        let cancel = Arc::new(Cancel::new().unwrap());
        let env = Env::new([], None, std::env::temp_dir())
            .unwrap()
            .with_deadline(Deadline::after(Duration::from_secs(5)), cancel);

        let result =
            write_fd_cancellable(writer.as_fd(), &env, b"{\"type\":\"message\"}\n").unwrap();
        assert_eq!(result, StreamWrite::Closed);
    }

    #[test]
    fn write_fd_cancellable_delivers_large_multi_chunk_payload_intact() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        let cancel = Arc::new(Cancel::new().unwrap());
        let env = Env::new([], None, std::env::temp_dir())
            .unwrap()
            .with_deadline(Deadline::after(Duration::from_secs(10)), cancel);

        let payload = format!("{}\n", "a".repeat(70_000));
        let received = std::thread::scope(|scope| {
            let reader_handle = scope.spawn(move || {
                let mut file = std::fs::File::from(reader);
                let mut out = Vec::new();
                file.read_to_end(&mut out).unwrap();
                out
            });
            let written = write_fd_cancellable(writer.as_fd(), &env, payload.as_bytes()).unwrap();
            assert_eq!(written, StreamWrite::Written);
            drop(writer);
            reader_handle.join().unwrap()
        });
        assert_eq!(received, payload.as_bytes());
    }
}
