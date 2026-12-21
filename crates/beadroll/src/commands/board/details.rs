use beadroll_core::board::{MessageDetails, QuestionOption};
use beadroll_core::id::EventId;
use beadroll_core::json::Fields;

use super::links::{LinkResolver, link_line, link_value};
use super::preview::first_line_preview;
use crate::cli::visible_multiline;
use crate::commands::{Line, Tone};

pub(super) fn choice_fields(question: EventId, option: &QuestionOption) -> Fields {
    Fields::new()
        .with("question_uid", question)
        .with("key", option.key.as_str())
        .with("label", option.label.as_str())
}

pub(super) struct MessageView<'a> {
    text: &'a str,
    details: MessageDetails,
    resolver: Option<&'a LinkResolver<'a>>,
}

impl<'a> MessageView<'a> {
    pub(super) fn literal(text: &'a str) -> Self {
        Self {
            text,
            details: MessageDetails::default(),
            resolver: None,
        }
    }

    pub(super) fn full(body: &'a str) -> Self {
        match MessageDetails::parse(body) {
            Some((text, details)) => Self {
                text,
                details,
                resolver: None,
            },
            None => Self::literal(body),
        }
    }

    pub(super) fn checking(mut self, resolver: Option<&'a LinkResolver<'a>>) -> Self {
        self.resolver = resolver;
        self
    }

    pub(super) fn with_fields(self, fields: Fields) -> Fields {
        let options = self
            .details
            .options
            .into_iter()
            .map(|option| {
                Fields::new()
                    .with("key", option.key)
                    .with("label", option.label)
            })
            .collect();
        let links = self
            .details
            .links
            .iter()
            .map(|link| link_value(link, self.resolver))
            .collect();
        fields
            .with_non_empty("links", links)
            .with_non_empty("options", options)
            .with_some("recommend", self.details.recommend)
    }

    pub(super) fn preview(&self, indent: &str) -> Line {
        let count = self.details.options.len();
        let text = if count == 0 {
            first_line_preview(self.text)
        } else {
            first_line_preview(&format!("[{count} options] {}", self.text))
        };
        Line::toned(Tone::Plain, indent).with(Tone::Verbatim, text)
    }

    pub(super) fn push_links(&self, indent: &str, lines: &mut Vec<Line>) {
        for link in &self.details.links {
            lines.push(
                Line::toned(Tone::Plain, indent).with(Tone::Id, link_line(link, self.resolver)),
            );
        }
    }

    pub(super) fn push_lines(&self, indent: &str, lines: &mut Vec<Line>) {
        for line in visible_multiline(self.text).split('\n') {
            lines.push(Line::toned(Tone::Plain, indent).with(Tone::Verbatim, line));
        }
        self.push_links(indent, lines);
        for (index, option) in self.details.options.iter().enumerate() {
            let mut line = Line::toned(
                Tone::Strong,
                format!("{indent}{}. [{}", index + 1, option.key),
            );
            if self.details.recommend.as_ref() == Some(&option.key) {
                line.push(Tone::Warning, ", recommended");
            }
            lines.push(
                line.with(Tone::Strong, "] ")
                    .with(Tone::Plain, &option.label),
            );
        }
    }
}
