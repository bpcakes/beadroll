#[cfg(test)]
mod tests;

use std::io::{self, IsTerminal as _, Write as _};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use beadroll_core::code::Code;
use beadroll_core::json::{self, Format, Value};
use beadroll_git::{Deadline, Env};
use rustix::event::PollFlags;
use rustix::fs::FileType;
use rustix::io::{Errno, fcntl_dupfd_cloexec};

use super::{Unwritten, hung_up_fd};
use crate::cli::RunLifetime;
use crate::cli::paint::Color;
use crate::cli::report::format_warning;
use crate::commands::{Failure, OutputMode, StreamSink, StreamWrite, Streamed};

const DIRECT_CHUNK_BYTES: usize = 64 * 1024;
const WORKER_CHUNK_BYTES: usize = 512;
const STDERR_WRITE_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerState {
    Idle,
    Aborted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadinessMode {
    PollBeforeWrite,
    Hook,
    DirectWrite,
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
        if mode != ReadinessMode::DirectWrite {
            let ready = git_env
                .wait_fd_events(&fd, PollFlags::OUT)
                .map_err(beadroll_store::Error::from)?;
            if mode == ReadinessMode::Hook
                && (!ready.contains(PollFlags::OUT)
                    || ready.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL))
            {
                return Ok(StreamWrite::Closed);
            }
        }
        git_env.check().map_err(beadroll_store::Error::from)?;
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
        let (ack_r, ack_w) = beadroll_git::nonblocking_pipe()
            .map_err(|err| Failure::from(beadroll_git::IoError::bare(&io::Error::from(err))))?;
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

enum CancellableFdWriter {
    Direct,
    Worker(Box<WorkerWriter>),
}

impl CancellableFdWriter {
    fn new(fd: BorrowedFd<'_>) -> Result<Self, Failure> {
        let file_type = rustix::fs::fstat(fd)
            .map(|stat| FileType::from_raw_mode(stat.st_mode))
            .ok();
        let chunk = match file_type {
            Some(FileType::RegularFile) => return Ok(Self::Direct),
            Some(FileType::CharacterDevice) if !rustix::termios::isatty(fd) => {
                return Ok(Self::Direct);
            }
            // A larger blocking write can finish a line after its deadline when the pipe drains.
            Some(FileType::Fifo) => rustix::pipe::PIPE_BUF,
            _ => WORKER_CHUNK_BYTES,
        };
        Self::worker(fd, chunk, ReadinessMode::PollBeforeWrite)
    }

    fn worker(fd: BorrowedFd<'_>, chunk: usize, mode: ReadinessMode) -> Result<Self, Failure> {
        Ok(Self::Worker(Box::new(WorkerWriter::new(fd, chunk, mode)?)))
    }

    fn write_all(
        &mut self,
        fd: BorrowedFd<'_>,
        git_env: &Env,
        payload: Vec<u8>,
    ) -> Result<StreamWrite, Failure> {
        match self {
            Self::Direct => write_chunks(
                fd,
                git_env,
                &payload,
                DIRECT_CHUNK_BYTES,
                ReadinessMode::DirectWrite,
            ),
            Self::Worker(worker) => worker.write_all(git_env, payload),
        }
    }
}

pub(crate) fn write_hook_notice(env: &Env, line: String, lifetime: RunLifetime) {
    write_hook_fd(io::stdout().as_fd(), env, line, lifetime);
}

fn write_hook_fd(fd: BorrowedFd<'_>, env: &Env, line: String, lifetime: RunLifetime) {
    if line.is_empty() || env.check().is_err() {
        return;
    }
    let Ok(stat) = rustix::fs::fstat(fd) else {
        return;
    };
    let writer = match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => Ok(CancellableFdWriter::Direct),
        // Only a standalone process can abandon a blocked worker, including on non-TTY devices.
        FileType::Fifo | FileType::Socket | FileType::CharacterDevice
            if lifetime == RunLifetime::Process =>
        {
            CancellableFdWriter::worker(fd, WORKER_CHUNK_BYTES, ReadinessMode::Hook)
        }
        _ => return,
    };
    if let Ok(mut writer) = writer {
        let _ = writer.write_all(fd, env, line.into_bytes());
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
        self.write(format_warning(warning, self.output, self.stderr_color));
    }

    pub(crate) fn write(&mut self, mut text: String) {
        if self.disabled {
            return;
        }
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

pub(crate) fn confirm(env: &Env, review: String, question: &str) -> Result<Option<bool>, Failure> {
    let stderr = io::stderr();
    let mut writer = CancellableFdWriter::new(stderr.as_fd())?;
    if writer.write_all(stderr.as_fd(), env, review.into_bytes())? == StreamWrite::Closed {
        return Ok(None);
    }
    drop(writer);
    discard_pending_input()?;
    Ok(prompt(env, question.to_owned())?.map(|answer| answer == "yes"))
}

// Input queued before review must not act on an unseen selection.
pub(crate) fn discard_pending_input() -> Result<(), Failure> {
    rustix::termios::tcflush(io::stdin(), rustix::termios::QueueSelector::IFlush)
        .map_err(|error| Failure::from(beadroll_git::IoError::bare(&io::Error::from(error))))
}

pub(crate) fn prompt(env: &Env, text: String) -> Result<Option<String>, Failure> {
    let stderr = io::stderr();
    let mut writer = CancellableFdWriter::new(stderr.as_fd())?;
    if writer.write_all(stderr.as_fd(), env, text.into_bytes())? == StreamWrite::Closed {
        return Ok(None);
    }
    let stdin = io::stdin();
    let modes = rustix::termios::tcgetattr(&stdin)
        .map_err(|error| beadroll_git::IoError::bare(&io::Error::from(error)))?;
    let canonical = modes
        .local_modes
        .contains(rustix::termios::LocalModes::ICANON);
    let mut line = [0u8; 4096];
    let mut used = 0;
    while used < line.len() {
        env.wait_fd(&stdin, PollFlags::IN)
            .map_err(beadroll_store::Error::from)?;
        match rustix::io::read(&stdin, &mut line[used..]) {
            Ok(0) => return Ok(None),
            Ok(n) => {
                used += n;
                if let Some(answer) = line[..used].strip_suffix(b"\n") {
                    let answer = answer.strip_suffix(b"\r").unwrap_or(answer);
                    let answer = std::str::from_utf8(answer)
                        .map_err(|_| Failure::new(Code::Validation, "input must be valid UTF-8"))?;
                    return Ok(Some(answer.to_owned()));
                }
                // A short canonical record ending in Ctrl-D is a complete, cancelled response.
                if canonical && used < line.len() {
                    return Ok(None);
                }
            }
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(err) => match hung_up_fd(io::Error::from(err), stdin.as_fd()) {
                Unwritten::Gone => return Ok(None),
                Unwritten::Failed(error) => return Err(beadroll_git::IoError::bare(&error).into()),
            },
        }
    }
    Err(Failure::new(
        Code::Validation,
        "terminal response is too long",
    ))
}

struct StdoutSink {
    git_env: Env,
    format: Format,
    stdout_writer: Option<CancellableFdWriter>,
    warnings: BoundedStderr,
}

pub(crate) fn write_batch(limits: &Env, text: String) -> Result<StreamWrite, Failure> {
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
    fn write_event(&mut self, event: Value) -> Result<StreamWrite, Failure> {
        let line = json::write(&event, self.format)?;
        write_stdout(&mut self.stdout_writer, &self.git_env, line.into_bytes())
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
        format: Format {
            ascii: io::stdout().is_terminal(),
            ..Format::COMPACT
        },
        warnings: BoundedStderr::new(git_env.clone(), output, stderr_color),
        git_env,
        stdout_writer: None,
    };
    streamed.run(&mut sink)
}
