use std::io::{self, Write as _};
use std::os::fd::{AsFd, BorrowedFd};

use beadroll_core::code::Code;
use beadroll_git::Env;
use rustix::event::PollFlags;
use rustix::fs::FileType;
use rustix::io::Errno;

use super::{Unwritten, hung_up_fd};
use crate::cli::paint::Color;
use crate::cli::report::warn;
use crate::commands::{Failure, OutputMode, StreamSink, StreamWrite, Streamed};

const DIRECT_CHUNK_BYTES: usize = 64 * 1024;
const PIPE_CHUNK_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WritePolicy {
    Direct { chunk: usize },
    PollFirst { chunk: usize },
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
                WritePolicy::PollFirst { chunk: 1 }
            } else {
                WritePolicy::Direct {
                    chunk: DIRECT_CHUNK_BYTES,
                }
            }
        }
        Some(FileType::Fifo | FileType::Socket) | None | Some(_) => WritePolicy::PollFirst {
            chunk: PIPE_CHUNK_BYTES,
        },
    }
}

pub(crate) fn write_fd_cancellable(
    fd: BorrowedFd<'_>,
    git_env: &Env,
    data: &[u8],
) -> Result<StreamWrite, Failure> {
    let policy = write_policy_for(fd);
    let mut remaining = data;
    while !remaining.is_empty() {
        git_env.check().map_err(beadroll_store::Error::from)?;
        let chunk_limit = match policy {
            WritePolicy::Direct { chunk } => chunk,
            WritePolicy::PollFirst { chunk } => {
                git_env
                    .wait_fd(&fd, PollFlags::OUT)
                    .map_err(beadroll_store::Error::from)?;
                chunk
            }
        };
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

struct StdoutSink {
    git_env: Env,
    output: OutputMode,
    stderr_color: Color,
}

impl StreamSink for StdoutSink {
    fn write_line(&mut self, line: &str) -> Result<StreamWrite, Failure> {
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        let stdout = io::stdout();
        let mut locked = stdout.lock();
        let _ = locked.flush();
        write_fd_cancellable(locked.as_fd(), &self.git_env, &buf)
    }

    fn warn(&mut self, warning: &Failure) {
        warn(warning, self.output, self.stderr_color);
    }
}

pub(crate) fn run_stream(
    streamed: Streamed,
    output: OutputMode,
    stderr_color: Color,
) -> Result<(), Failure> {
    let mut sink = StdoutSink {
        git_env: streamed.git_env().clone(),
        output,
        stderr_color,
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
