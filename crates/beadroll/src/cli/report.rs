use beadroll_core::code::Code;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::text::json_text_bytes;

use super::OutputMode;
use super::output::{BoundedStderr, Stream, emit};
use super::paint::{self, Color};
use crate::commands::{ExitKind, Failure, Line, Tone};

fn message_fields(failure: &Failure) -> Fields {
    let message = failure
        .raw
        .as_deref()
        .map(json_text_bytes)
        .unwrap_or_else(|| failure.message.clone());
    Fields::new()
        .with("code", failure.code.as_str())
        .with("message", message)
}

pub(crate) fn json_warning(failure: &Failure) -> String {
    warning_envelope(message_fields(failure))
}

fn warning_envelope(fields: Fields) -> String {
    let body = Fields::new().with("warning", fields).into_value();
    json::write(&body, Format::ASCII).unwrap_or_default()
}

fn human_warning(message: impl Into<String>, color_mode: Color) -> String {
    let line = Line::toned(Tone::Warning, "Warning:")
        .with(Tone::Plain, " ")
        .with(Tone::Plain, message);
    paint::render_all(&[line], color_mode)
}

pub(super) fn warn_unpublished(message: &str, output: OutputMode, color_mode: Color) {
    let text = match output {
        OutputMode::Json => warning_envelope(
            Fields::new()
                .with("code", "UNPUBLISHED")
                .with("message", message),
        ),
        OutputMode::Human => human_warning(message, color_mode),
    };
    let _ = emit(&text, Stream::Stderr);
}

pub(crate) fn format_warning(failure: &Failure, output: OutputMode, color_mode: Color) -> String {
    if output == OutputMode::Json {
        json_warning(failure)
    } else {
        human_warning(failure.printed(), color_mode)
    }
}

pub(crate) fn warn(failure: &Failure, output: OutputMode, color_mode: Color) {
    let text = format_warning(failure, output, color_mode);
    let _ = emit(&text, Stream::Stderr);
}

pub(super) fn json_error(failure: &Failure) -> String {
    let spec = failure.code.spec();
    let retryable = failure.is_retryable();
    let hint = failure.hint().unwrap_or(spec.default_hint);
    let render = |details: Option<&Value>| {
        let error = message_fields(failure)
            .with_some("details", details.cloned())
            .with("retryable", retryable)
            .with("hint", hint);
        let body = Fields::new().with("error", error).into_value();
        json::write(&body, Format::ASCII)
    };
    match render(failure.details()) {
        Ok(rendered) => rendered,
        Err(_) if failure.raw.is_some() => render(None).unwrap_or_default(),
        Err(_) => String::new(),
    }
}

pub(super) enum ReportContext {
    Standard,
    Board(Option<beadroll_git::Env>),
}

fn board_guidance(lines: &mut Vec<Line>, failure: &Failure) {
    let items = |key| {
        failure
            .details()
            .and_then(|details| details.get(key))
            .and_then(Value::as_array)
            .unwrap_or_default()
    };
    match failure.code {
        Code::AmbiguousTarget => {
            for id in items("threads").iter().filter_map(Value::as_str) {
                lines.push(Line::from("  Thread: ").with(Tone::Id, id));
            }
        }
        Code::AmbiguousId => {
            for candidate in items("candidates") {
                let Some(id) = candidate.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let mut line = Line::from("  Candidate: ").with(Tone::Id, id);
                if let Some(uid) = candidate.get("uid").and_then(Value::as_str)
                    && uid != id
                {
                    line.push(Tone::Plain, format!(" ({uid})"));
                }
                lines.push(line);
            }
        }
        _ => {}
    }
    let hint = failure.hint().or_else(|| {
        matches!(failure.code, Code::ThreadNotFound | Code::MessageNotFound)
            .then(|| failure.code.spec().default_hint)
    });
    if let Some(hint) = hint {
        lines.push(hint_line(hint));
    }
}

/// Continuation lines are indented so that text quoted in a message cannot pass for bead's own.
fn message_lines(message: &str) -> Vec<Line> {
    let mut said = message
        .split('\n')
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.trim().is_empty());
    let first = Line::toned(Tone::Error, "Error:")
        .with(Tone::Plain, " ")
        .with(Tone::Plain, said.next().unwrap_or_default());
    std::iter::once(first)
        .chain(said.map(|line| Line::from(format!("  {line}"))))
        .collect()
}

pub(super) fn report(
    failure: &Failure,
    output: OutputMode,
    color_mode: Color,
    context: ReportContext,
) -> u8 {
    let text = if output == OutputMode::Json {
        json_error(failure)
    } else {
        let mut lines = message_lines(&failure.printed());
        if matches!(context, ReportContext::Board(_)) {
            board_guidance(&mut lines, failure);
        }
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
        if matches!(context, ReportContext::Standard) {
            lines.extend(tracker_hint(failure));
        }
        paint::render_all(&lines, color_mode)
    };
    if let ReportContext::Board(Some(limits)) = context {
        BoundedStderr::new(limits, output, color_mode).write(text);
    } else {
        let _ = emit(&text, Stream::Stderr);
    }
    exit_code(failure)
}

fn hint_line(hint: &str) -> Line {
    Line::toned(Tone::Heading, "Hint: ").with(Tone::Plain, hint)
}

/// A hint that points into `details` is left to `--json`, which alone prints them.
fn tracker_hint(failure: &Failure) -> Option<Line> {
    failure
        .hint()
        .or_else(|| {
            failure
                .is_retryable()
                .then(|| failure.code.spec().default_hint)
        })
        .filter(|hint| !hint.contains("`details"))
        .map(hint_line)
}

pub(crate) fn exit_code(failure: &Failure) -> u8 {
    if failure.exit_kind() == ExitKind::Interrupted {
        130
    } else if failure.code == Code::Usage {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use beadroll_core::code::{Code, RetryPolicy};
    use beadroll_core::json::{self, Fields};

    use super::{exit_code, json_error, json_warning};
    use crate::commands::{ExitKind, Failure, Retryability, UnresolvedKind};

    #[test]
    fn board_guidance_shows_only_actionable_fields_and_escapes_controls() {
        let details = Fields::new()
            .with("threads", vec!["msg-123\u{1b}"])
            .with("warnings", vec!["hidden detail"])
            .into_value();
        let failure = Failure::new(Code::AmbiguousTarget, "multiple matches")
            .with_details(details)
            .with_hint("try --thread\n\u{202e}");
        let mut lines = Vec::new();
        super::board_guidance(&mut lines, &failure);
        let text = super::paint::render_all(&lines, super::Color::Plain);
        assert_eq!(
            text,
            "  Thread: msg-123\\x1b\nHint: try --thread\\x0a\\u202e"
        );
    }

    #[test]
    fn error_text_breaks_lines_indented_and_escapes_other_controls() {
        let lines =
            super::message_lines("cannot reach it: fatal: no\r\n\nHint: forged\u{1b}[31m\tend");
        assert_eq!(
            super::paint::render_all(&lines, super::Color::Plain),
            "Error: cannot reach it: fatal: no\n  Hint: forged\\x1b[31m\\x09end"
        );
    }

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
    fn json_errors_replace_each_invalid_byte_and_keep_the_envelope_on_bad_details() {
        let failure = Failure::bytes(Code::Io, b"bad \xe2\x82".to_vec())
            .with_details(json::Value::Float(f64::NAN))
            .with_hint("hint")
            .with_retryable(Retryability::Retryable);
        assert_eq!(
            json_error(&failure),
            r#"{"error": {"code": "IO", "message": "bad \ufffd\ufffd", "retryable": true, "hint": "hint"}}"#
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

    #[test]
    fn json_warning_emits_ascii_escaped_warning_envelope() {
        let rendered = json_warning(&Failure::new(
            Code::RemoteUnreachable,
            "saved locally; run `bead board sync --board team` (é)",
        ));
        assert!(rendered.is_ascii(), "{rendered}");
        let parsed = json::parse(rendered.as_bytes()).expect("valid warning JSON");
        let warning = parsed.value.get("warning").expect("warning object");
        assert_eq!(
            warning.get("code").and_then(|v| v.as_str()),
            Some("REMOTE_UNREACHABLE")
        );
        assert_eq!(
            warning.get("message").and_then(|v| v.as_str()),
            Some("saved locally; run `bead board sync --board team` (é)")
        );

        let raw = json_warning(&Failure::bytes(Code::Io, b"bad \xff path".to_vec()));
        assert!(raw.is_ascii(), "{raw}");
        assert_eq!(
            raw,
            r#"{"warning": {"code": "IO", "message": "bad \ufffd path"}}"#
        );
    }

    #[test]
    fn exit_code_maps_interrupted_usage_and_standard_failures() {
        let cancelled = Failure::from(beadroll_store::Error::Cancelled);
        assert_eq!(cancelled.exit_kind(), ExitKind::Interrupted);
        assert_eq!(cancelled.retryable(), Some(Retryability::NotRetryable));
        assert_eq!(exit_code(&cancelled), 130);
        let cancelled_json = json_error(&cancelled);
        assert!(
            cancelled_json.contains("interrupted; rerun the command"),
            "{cancelled_json}"
        );

        let wrapped = Failure::from(beadroll_sync::Error::WithHint {
            source: Box::new(beadroll_sync::Error::Store(
                beadroll_store::Error::Cancelled,
            )),
            hint: "created ref".into(),
        });
        assert_eq!(exit_code(&wrapped), 130);

        assert_eq!(exit_code(&Failure::from(beadroll_store::Error::Timeout)), 1);
        assert_eq!(exit_code(&Failure::new(Code::Usage, "bad flag")), 2);
    }

    #[test]
    fn a_failure_after_acceptance_says_so_and_keeps_its_code_path_and_hint() {
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/store/\xff"));
        let eio = beadroll_git::IoError::at(&std::io::Error::from_raw_os_error(5), path);
        let eio = beadroll_sync::Error::Store(beadroll_store::Error::Io(eio));
        let failed = Failure::from(beadroll_sync::Error::AfterAcceptance(Box::new(eio)));
        assert_eq!(failed.code, Code::Io);
        assert!(!failed.is_retryable());
        let raw = failed.raw.as_deref().expect("the path as it is");
        assert!(raw.starts_with(b"the remote has accepted this command, but"));
        assert!(raw.ends_with(b": /store/\xff"));
        assert!(failed.message.starts_with("the remote has accepted"));
        let hint = failed.hint().expect("a hint");
        assert!(hint.starts_with("check path permissions"), "{hint}");
        assert!(!hint.contains("retry"), "{hint}");
        assert!(hint.contains("`bead claims`"), "{hint}");

        let after = |error| Failure::from(beadroll_sync::Error::AfterAcceptance(Box::new(error)));
        for failed in [
            after(beadroll_sync::Error::RemoteUnreachable("offline".into())),
            after(beadroll_sync::Error::SyncConflict("moving".into())),
            after(beadroll_sync::Error::SyncRepoDamaged("broken".into())),
        ] {
            assert!(!failed.is_retryable(), "{failed:?}");
            let hint = failed.hint().expect("a hint");
            assert!(!hint.contains("retry"), "{hint}");
            assert!(hint.ends_with("only if it should be done again"), "{hint}");
        }
        let damaged = beadroll_sync::Error::SyncRepoDamaged("broken".into());
        let hint = Code::SyncRepoDamaged.spec().default_hint;
        assert_eq!(
            Failure::from(damaged).hint(),
            Some(hint),
            "text shows it too"
        );
        // Here this means to run `bead sync`, not the command.
        let unresolved = after(beadroll_sync::Error::Unresolved("a push".into()));
        assert!(unresolved.is_retryable());
        assert!(
            unresolved
                .hint()
                .expect("a hint")
                .starts_with("run `bead sync`")
        );
    }

    #[test]
    fn tracker_text_hints_when_retrying_or_a_hint_of_its_own_helps() {
        let shown = |failure: &Failure| {
            super::tracker_hint(failure)
                .map(|line| super::paint::render(&line, super::Color::Plain))
        };
        assert_eq!(shown(&Failure::new(Code::Validation, "boom")), None);
        assert_eq!(
            shown(&Failure::new(Code::RemoteUnreachable, "boom")),
            Some(format!(
                "Hint: {}",
                Code::RemoteUnreachable.spec().default_hint
            ))
        );
        let own = Failure::new(Code::IssueNotFound, "boom");
        assert_eq!(
            shown(&own.clone().with_hint("use app-2")),
            Some("Hint: use app-2".to_owned())
        );
        assert_eq!(shown(&own.with_hint("inspect `details.cycle`")), None);
    }
}
