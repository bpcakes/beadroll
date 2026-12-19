use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::code::Code;
use beadroll_git::{Cancel, Deadline, Env};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

use super::*;
use crate::commands::ExitKind;

fn timed_env(timeout: Duration) -> Env {
    Env::new([], None, std::env::temp_dir())
        .unwrap()
        .with_deadline(Deadline::after(timeout), Arc::new(Cancel::new().unwrap()))
}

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
    let env = timed_env(Duration::from_millis(80));
    let mut worker = WorkerWriter::new(
        writer.as_fd(),
        WORKER_CHUNK_BYTES,
        ReadinessMode::DirectWrite,
    )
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

    let env = timed_env(Duration::from_millis(60));

    let err = write_fd_cancellable(writer.as_fd(), &env, b"{\"type\":\"message\"}\n").unwrap_err();
    drop(reader);
    assert_eq!(err.code, Code::Timeout, "{err:?}");
}

#[test]
fn a_timed_out_pipe_write_cannot_finish_the_line_when_the_reader_resumes() {
    let (reader, writer) = rustix::pipe::pipe().unwrap();
    fill_pipe(writer.as_fd());
    let mut reader = std::fs::File::from(reader);
    reader.read_exact(&mut [0; rustix::pipe::PIPE_BUF]).unwrap();
    let mut line = vec![b'a'; 2 * rustix::pipe::PIPE_BUF];
    line.push(b'\n');
    let env = timed_env(Duration::from_millis(150));

    let err = write_fd_cancellable(writer.as_fd(), &env, &line).unwrap_err();
    assert_eq!(err.code, Code::Timeout);
    drop(writer);
    let mut received = Vec::new();
    reader.read_to_end(&mut received).unwrap();
    assert!(!received.ends_with(b"\n"));
}

#[test]
fn a_board_line_can_span_multiple_socket_datagrams() {
    let (reader, writer) = std::os::unix::net::UnixDatagram::pair().unwrap();
    let env = timed_env(Duration::from_secs(2));
    let line = format!("{}\n", "a".repeat(2048));
    let result = write_fd_cancellable(writer.as_fd(), &env, line.as_bytes()).unwrap();
    assert_eq!(result, StreamWrite::Written);
    reader
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut received = Vec::new();
    let mut buf = [0; 4096];
    while received.len() < line.len() {
        let n = reader.recv(&mut buf).unwrap();
        assert!((1..line.len()).contains(&n), "expected several datagrams");
        received.extend_from_slice(&buf[..n]);
    }
    assert_eq!(received, line.as_bytes());
}

#[test]
fn write_fd_cancellable_returns_closed_on_epipe() {
    let (reader, writer) = rustix::pipe::pipe().unwrap();
    drop(reader);

    let env = timed_env(Duration::from_secs(5));

    let result = write_fd_cancellable(writer.as_fd(), &env, b"{\"type\":\"message\"}\n").unwrap();
    assert_eq!(result, StreamWrite::Closed);
}

#[test]
fn write_fd_cancellable_delivers_large_multi_chunk_payload_intact() {
    let (reader, writer) = rustix::pipe::pipe().unwrap();
    let env = timed_env(Duration::from_secs(10));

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

#[test]
fn disabled_stderr_skips_direct_writes_too() {
    let mut stderr = BoundedStderr::new(timed_env(Duration::ZERO), OutputMode::Human, Color::Plain);
    stderr.disabled = true;
    stderr.write("suppressed".to_owned());
    assert!(stderr.writer.is_none());
}

#[cfg(target_vendor = "apple")]
#[test]
fn worker_ack_pipe_creation_is_serialized_with_child_spawns() {
    let (_reader, writer) = rustix::pipe::pipe().unwrap();
    let (begin, started) = mpsc::channel();
    let (finish, done) = mpsc::channel();
    thread::scope(|scope| {
        beadroll_git::with_spawn_guard(|| {
            scope.spawn(move || {
                begin.send(()).unwrap();
                let _worker = WorkerWriter::new(
                    writer.as_fd(),
                    WORKER_CHUNK_BYTES,
                    ReadinessMode::PollBeforeWrite,
                )
                .unwrap();
                finish.send(()).unwrap();
            });
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(
                done.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
        });
        done.recv_timeout(Duration::from_secs(5)).unwrap();
    });
}

#[test]
fn hook_skips_embedded_sockets_and_sends_one_complete_notice_for_processes() {
    let (reader, writer) = std::os::unix::net::UnixDatagram::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    let env = timed_env(Duration::from_secs(3));
    let line = format!("{}\n", "a".repeat(511));
    let nonblock = || fcntl_getfl(&writer).unwrap().contains(OFlags::NONBLOCK);
    let was_nonblock = nonblock();
    let mut buf = [0; 513];
    write_hook_fd(writer.as_fd(), &env, line.clone(), RunLifetime::Embedded);
    assert_eq!(
        reader.recv(&mut buf).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    write_hook_fd(writer.as_fd(), &env, line.clone(), RunLifetime::Process);
    let len = reader.recv(&mut buf).unwrap();
    assert_eq!(&buf[..len], line.as_bytes());
    assert_eq!(nonblock(), was_nonblock);
}

#[test]
fn cancelled_hook_never_writes_to_a_ready_pipe() {
    let (reader, writer) = beadroll_git::nonblocking_pipe().unwrap();
    let env = timed_env(Duration::from_secs(3));
    env.cancellation().unwrap().cancel();
    write_hook_fd(
        writer.as_fd(),
        &env,
        "ignored\n".to_owned(),
        RunLifetime::Process,
    );
    assert_eq!(rustix::io::read(&reader, &mut [0]), Err(Errno::AGAIN));
}
