use beadroll_core::code::Code;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::text::json_ascii_bytes;

use super::OutputMode;
use super::output::{Stream, emit};
use super::paint::{self, Color};
use crate::commands::{Failure, Line, Retryability, Tone};

struct ErrorEnvelope<'a> {
    code: &'a str,
    message: &'a str,
    details: Option<&'a Value>,
    retryable: Option<bool>,
    hint: Option<&'a str>,
}

impl From<ErrorEnvelope<'_>> for Value {
    fn from(envelope: ErrorEnvelope<'_>) -> Value {
        let error = Fields::new()
            .with("code", envelope.code)
            .with("message", envelope.message)
            .with_some("details", envelope.details.cloned())
            .with_some("retryable", envelope.retryable)
            .with_some("hint", envelope.hint)
            .into_value();
        Fields::new().with("error", error).into_value()
    }
}

pub(super) fn warn(failure: &Failure, output: OutputMode, color_mode: Color) {
    let text = if output == OutputMode::Json {
        let raw = failure.raw.as_deref().unwrap_or(failure.message.as_bytes());
        format!(
            "{{\"warning\": {{\"code\": {}, \"message\": {}}}}}",
            json_ascii_bytes(failure.code.as_str().as_bytes()),
            json_ascii_bytes(raw)
        )
    } else {
        let line = Line::toned(Tone::Warning, "Warning:")
            .with(Tone::Plain, " ")
            .with(Tone::Plain, failure.printed());
        paint::render_all(&[line], color_mode)
    };
    let _ = emit(Some(&text), Stream::Stderr);
}

pub(super) fn report(failure: &Failure, output: OutputMode, color_mode: Color) -> u8 {
    let text = match (output == OutputMode::Json, &failure.raw) {
        (true, Some(raw)) => format!(
            "{{\"error\": {{\"code\": {}, \"message\": {}}}}}",
            json_ascii_bytes(failure.code.as_str().as_bytes()),
            json_ascii_bytes(raw)
        ),
        (true, None) => {
            let body = Value::from(ErrorEnvelope {
                code: failure.code.as_str(),
                message: failure.message.as_str(),
                details: failure.details(),
                retryable: failure
                    .retryable()
                    .map(|kind| kind == Retryability::Retryable),
                hint: failure.hint(),
            });
            json::write(&body, Format::ASCII).unwrap_or_default()
        }
        (false, _) => {
            let mut lines = vec![
                Line::toned(Tone::Error, "Error:")
                    .with(Tone::Plain, " ")
                    .with(Tone::Plain, failure.printed()),
            ];
            if let Some(after) = &failure.after {
                lines.push(Line::new());
                lines.extend(
                    after
                        .split('\n')
                        .map(|line| match line.strip_prefix("Usage:") {
                            Some(usage) => {
                                Line::toned(Tone::Heading, "Usage:").with(Tone::Plain, usage)
                            }
                            None => Line::from(line),
                        }),
                );
            }
            paint::render_all(&lines, color_mode)
        }
    };
    let _ = emit(Some(&text), Stream::Stderr);
    if failure.code == Code::Usage { 2 } else { 1 }
}
