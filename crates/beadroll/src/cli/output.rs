mod hook;
mod stream;

use std::io::{self, Write as _};
use std::os::fd::{AsFd, BorrowedFd};

pub(crate) use hook::read_hook_input;
pub(crate) use stream::{BoundedStderr, run_stream, write_hook_notice};

use super::Printed;
use crate::commands::{Failure, StreamWrite};

pub(super) fn deliver(printed: Printed, limits: Option<&beadroll_git::Env>) -> Result<(), Failure> {
    if let Some(limits) = limits {
        if stream::write_batch(limits, printed.text)? == StreamWrite::Closed {
            return Ok(());
        }
    } else {
        match emit(&printed.text, Stream::Stdout) {
            Ok(()) => {}
            Err(Unwritten::Gone) => return Ok(()),
            Err(Unwritten::Failed(error)) => {
                return Err(Failure::new(
                    beadroll_core::code::Code::Io,
                    beadroll_git::IoError::bare(&error).to_string(),
                ));
            }
        }
    }
    if let Some(delivered) = printed.delivered {
        delivered.done()?;
    }
    if let Some(limits) = limits {
        // A deadline that expires after acknowledgment cannot make the batch retryable.
        limits.check_cancel().map_err(beadroll_store::Error::from)?;
    }
    if let Some(warning) = printed.stderr_warning {
        let _ = emit(&warning, Stream::Stderr);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

#[derive(Debug)]
pub(crate) enum Unwritten {
    Gone,
    Failed(io::Error),
}

pub(crate) fn emit(text: &str, stream: Stream) -> Result<(), Unwritten> {
    let written = match stream {
        Stream::Stdout => write_to(&mut io::stdout().lock(), text),
        Stream::Stderr => write_to(&mut io::stderr().lock(), text),
    };
    written.map_err(|error| hung_up(error, stream))
}

fn write_to(out: &mut impl io::Write, text: &str) -> io::Result<()> {
    out.write_all(text.as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()
}

pub(crate) fn emit_raw(data: &[u8]) -> Result<(), Unwritten> {
    let mut out = io::stdout().lock();
    out.write_all(data)
        .and_then(|()| out.flush())
        .map_err(|error| hung_up(error, Stream::Stdout))
}

fn hung_up(error: io::Error, stream: Stream) -> Unwritten {
    match stream {
        Stream::Stdout => hung_up_fd(error, io::stdout().as_fd()),
        Stream::Stderr => hung_up_fd(error, io::stderr().as_fd()),
    }
}

pub(super) fn hung_up_fd(error: io::Error, fd: BorrowedFd<'_>) -> Unwritten {
    if error.kind() == io::ErrorKind::BrokenPipe {
        return Unwritten::Gone;
    }
    if error.raw_os_error() == Some(libc_eio()) && is_character_device_fd(fd) {
        return Unwritten::Gone;
    }
    Unwritten::Failed(error)
}

fn libc_eio() -> i32 {
    rustix::io::Errno::IO.raw_os_error()
}

fn is_character_device_fd(fd: BorrowedFd<'_>) -> bool {
    rustix::fs::fstat(fd).is_ok_and(|stat| {
        rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::CharacterDevice
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VisibleMode {
    SingleLine,
    MultiLine,
}

fn format_visible(text: &str, mode: VisibleMode) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let code = u32::from(c);
        let preserved_whitespace = mode == VisibleMode::MultiLine && matches!(c, '\n' | '\t');
        let control = !preserved_whitespace
            && (code <= 0x1f
                || (0x7f..=0x9f).contains(&code)
                || matches!(code, 0x061c | 0x2028 | 0x2029 | 0x200e | 0x200f)
                || (0x202a..=0x202e).contains(&code)
                || (0x2066..=0x2069).contains(&code));
        if !control {
            out.push(c);
        } else if code < 0x100 {
            out.push_str(&format!("\\x{code:02x}"));
        } else {
            out.push_str(&format!("\\u{code:04x}"));
        }
    }
    out
}

pub(crate) fn visible(text: &str) -> String {
    format_visible(text, VisibleMode::SingleLine)
}

pub(crate) fn visible_multiline(text: &str) -> String {
    format_visible(text, VisibleMode::MultiLine)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_print_as_visible_escapes() {
        assert_eq!(
            visible("a\tb\u{1b}[31m\u{9b}\u{202e}é"),
            "a\\x09b\\x1b[31m\\x9b\\u202eé"
        );
        assert_eq!(visible("\u{2028}\u{61c}\u{7f}"), "\\u2028\\u061c\\x7f");
    }

    #[test]
    fn multiline_visible_preserves_newlines_and_tabs_while_escaping_controls_and_bidi() {
        let input = "line1\n\tline2\r\x00\u{1b}[31m\x7f\u{80}\u{9b}\u{9f}\u{061c}\u{200e}\u{200f}\u{2028}\u{2029}\u{202a}\u{202e}\u{2066}\u{2069}é";
        assert_eq!(
            visible_multiline(input),
            "line1\n\tline2\\x0d\\x00\\x1b[31m\\x7f\\x80\\x9b\\x9f\\u061c\\u200e\\u200f\\u2028\\u2029\\u202a\\u202e\\u2066\\u2069é"
        );
        assert_eq!(visible("line1\n\tline2"), "line1\\x0a\\x09line2");
    }
}
