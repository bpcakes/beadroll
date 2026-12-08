use beadroll_core::code::{Code, RetryPolicy};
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
    retryable: bool,
    hint: &'a str,
}

impl From<ErrorEnvelope<'_>> for Value {
    fn from(envelope: ErrorEnvelope<'_>) -> Value {
        let error = Fields::new()
            .with("code", envelope.code)
            .with("message", envelope.message)
            .with_some("details", envelope.details.cloned())
            .with("retryable", envelope.retryable)
            .with("hint", envelope.hint)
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

pub(super) fn json_error(failure: &Failure) -> String {
    let spec = failure.code.spec();
    let retryable = match failure.retryable() {
        Some(Retryability::Retryable) => true,
        Some(Retryability::NotRetryable) => false,
        None => spec.retryability == RetryPolicy::Always,
    };
    let hint = failure.hint().unwrap_or(spec.default_hint);
    match &failure.raw {
        Some(raw) => {
            let mut out = format!(
                "{{\"error\": {{\"code\": {}, \"message\": {}",
                json_ascii_bytes(failure.code.as_str().as_bytes()),
                json_ascii_bytes(raw)
            );
            if let Some(details) = failure.details()
                && let Ok(serialized) = json::write(details, Format::ASCII)
            {
                out.push_str(", \"details\": ");
                out.push_str(&serialized);
            }
            out.push_str(", \"retryable\": ");
            out.push_str(if retryable { "true" } else { "false" });
            out.push_str(", \"hint\": ");
            out.push_str(&json_ascii_bytes(hint.as_bytes()));
            out.push_str("}}");
            out
        }
        None => {
            let body = Value::from(ErrorEnvelope {
                code: failure.code.as_str(),
                message: failure.message.as_str(),
                details: failure.details(),
                retryable,
                hint,
            });
            json::write(&body, Format::ASCII).unwrap_or_default()
        }
    }
}

pub(super) fn report(failure: &Failure, output: OutputMode, color_mode: Color) -> u8 {
    let text = if output == OutputMode::Json {
        json_error(failure)
    } else {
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
    };
    let _ = emit(Some(&text), Stream::Stderr);
    if failure.code == Code::Usage { 2 } else { 1 }
}

#[cfg(test)]
mod tests {
    use beadroll_core::code::{Code, RetryPolicy};
    use beadroll_core::json::{self, Fields};

    use super::json_error;
    use crate::commands::{Failure, Retryability, UnresolvedKind};

    #[test]
    fn json_error_applies_code_spec_defaults_for_every_code() {
        for code in Code::ALL {
            let spec = code.spec();
            let rendered = json_error(&Failure::new(code, "boom"));
            let parsed = json::parse(rendered.as_bytes()).expect("valid error JSON");
            let err = parsed.value.get("error").expect("error object");
            assert_eq!(
                err.get("code").and_then(|v| v.as_str()),
                Some(code.as_str())
            );
            assert_eq!(err.get("message").and_then(|v| v.as_str()), Some("boom"));
            assert_eq!(
                err.get("retryable").and_then(|v| v.as_bool()),
                Some(spec.retryability == RetryPolicy::Always),
                "{code}"
            );
            assert_eq!(
                err.get("hint").and_then(|v| v.as_str()),
                Some(spec.default_hint),
                "{code}"
            );
        }
    }

    #[test]
    fn json_error_preserves_metadata_on_non_utf8_raw_failures() {
        let details = Fields::new().with("path", "bad").into_value();
        let failure = Failure::bytes(Code::Io, b"bad \xff path".to_vec())
            .with_details(details)
            .with_retryable(Retryability::Retryable)
            .with_hint("custom raw hint");
        let rendered = json_error(&failure);
        assert!(rendered.is_ascii(), "{rendered}");
        assert!(rendered.contains(r"bad \ufffd path"), "{rendered}");
        let parsed = json::parse(rendered.as_bytes()).expect("valid raw error JSON");
        let err = parsed.value.get("error").expect("error object");
        assert_eq!(err.get("code").and_then(|v| v.as_str()), Some("IO"));
        assert_eq!(
            err.get("details")
                .and_then(|v| v.get("path"))
                .and_then(|v| v.as_str()),
            Some("bad")
        );
        assert_eq!(err.get("retryable").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            err.get("hint").and_then(|v| v.as_str()),
            Some("custom raw hint")
        );
    }

    #[test]
    fn json_error_preserves_explicit_unresolved_variants() {
        let pending = json::parse(
            json_error(&Failure::unresolved(
                UnresolvedKind::PendingSync,
                "still pending",
            ))
            .as_bytes(),
        )
        .expect("pending JSON");
        assert_eq!(
            pending
                .value
                .get("error")
                .and_then(|e| e.get("retryable"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        let corrupt = json::parse(
            json_error(&Failure::unresolved(
                UnresolvedKind::CorruptAttempt,
                "corrupt attempt",
            ))
            .as_bytes(),
        )
        .expect("corrupt JSON");
        assert_eq!(
            corrupt
                .value
                .get("error")
                .and_then(|e| e.get("retryable"))
                .and_then(|v| v.as_bool()),
            Some(false)
        );
    }
}
