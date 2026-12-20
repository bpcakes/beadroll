use super::MessageView;
use crate::commands::{Line, Tone};
use beadroll_core::board::choice::ChoiceReport;
use beadroll_core::json::Fields;

pub(super) fn present(
    report: &ChoiceReport,
    body: &str,
    fields: &mut Fields,
    lines: &mut Vec<Line>,
) {
    match report {
        ChoiceReport::Matched { question, option }
        | ChoiceReport::Conflict { question, option } => {
            let state = match report {
                ChoiceReport::Conflict { .. } => {
                    lines.push(Line::toned(
                        Tone::Warning,
                        "    Conflicting choices for this question",
                    ));
                    "conflict"
                }
                _ => "matches_question",
            };
            lines.push(
                Line::toned(Tone::Strong, format!("    Choice [{}] ", option.key))
                    .with(Tone::Plain, &option.label),
            );
            fields.set("choice_status", state).set(
                "choice",
                Fields::new()
                    .with("question_uid", *question)
                    .with("key", option.key.as_str())
                    .with("label", option.label.as_str()),
            );
        }
        ChoiceReport::Unavailable => {
            fields.set("choice_status", "unavailable");
            lines.push(Line::toned(
                Tone::Warning,
                "    Cannot check this choice. The question is unavailable.",
            ));
        }
        ChoiceReport::Mismatch => {
            fields.set("choice_status", "mismatch");
            lines.push(Line::toned(
                Tone::Warning,
                "    This choice does not match the question.",
            ));
        }
    }
    if matches!(report, ChoiceReport::Mismatch | ChoiceReport::Unavailable) {
        MessageView::literal(body).push_lines("    ", lines);
    }
}
