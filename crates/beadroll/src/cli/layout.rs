use std::ffi::OsStr;

use beadroll_core::text::parse_integer;
use textwrap::core::display_width;
use textwrap::{Options, WordSeparator, WordSplitter};

use crate::commands::{Line, Tone};

const READABLE: usize = 100;

const NARROWEST: usize = 20;

const WIDEST_TERM: usize = 30;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Block<'a> {
    Text(&'a str),
    Rows(&'a [Row<'a>]),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Row<'a> {
    pub(crate) heading: &'a str,
    pub(crate) term: &'a str,
    pub(crate) about: &'a str,
}

pub(crate) const fn row<'a>(heading: &'a str, term: &'a str, about: &'a str) -> Row<'a> {
    Row {
        heading,
        term,
        about,
    }
}

pub(crate) const BLANK: Row<'static> = row("", "", "");

pub(crate) fn width(variable: Option<&OsStr>) -> Option<usize> {
    let given = variable
        .and_then(OsStr::to_str)
        .and_then(parse_integer)
        .map(|number| number.as_i128())
        .filter(|number| *number > 0)
        .map(|number| usize::try_from(number).unwrap_or(usize::MAX));
    let width = given.or_else(|| match rustix::termios::tcgetwinsize(std::io::stdout()) {
        Ok(size) if size.ws_col > 0 => Some(usize::from(size.ws_col)),
        _ => None,
    })?;
    Some(width.min(READABLE))
}

pub(crate) fn lay_out(blocks: &[Block<'_>], width: Option<usize>) -> String {
    let lines: Vec<String> = lay_out_lines(blocks, width)
        .iter()
        .map(Line::text)
        .collect();
    format!("{}\n", lines.join("\n"))
}

pub(crate) fn lay_out_lines(blocks: &[Block<'_>], width: Option<usize>) -> Vec<Line> {
    let mut lines = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            lines.push(Line::new());
        }
        match block {
            Block::Text(text) => lines.extend(paragraph_lines(text, width)),
            Block::Rows(rows) => lines.extend(table(rows, width)),
        }
    }
    lines
}

pub(crate) fn paragraph(text: &str, width: Option<usize>) -> String {
    fill(text, width, 0, 0).join("\n")
}

pub(crate) fn paragraph_lines(text: &str, width: Option<usize>) -> Vec<Line> {
    fill(text, width, 0, 0)
        .into_iter()
        .map(Line::from)
        .collect()
}

fn length(text: &str) -> usize {
    display_width(text)
}

const KEPT: char = '\u{a0}';

const BETWEEN_TERMS: &str = "   ";

fn fill(text: &str, width: Option<usize>, first: usize, rest: usize) -> Vec<String> {
    let line = width.map(|width| width.saturating_sub(first.max(rest)));
    let (first, rest) = (" ".repeat(first), " ".repeat(rest));
    let Some(width) = width else {
        return vec![format!("{first}{text}")];
    };
    let listed = text.contains(BETWEEN_TERMS);
    let kept: Vec<String> = text
        .split(BETWEEN_TERMS)
        .map(|term| {
            let whole = listed && line.is_some_and(|line| length(term) <= line);
            let mut depth = 0_usize;
            term.chars()
                .map(|c| {
                    match c {
                        '[' => depth += 1,
                        ']' => depth = depth.saturating_sub(1),
                        ' ' if whole || depth > 0 => return KEPT,
                        _ => {}
                    }
                    c
                })
                .collect()
        })
        .collect();
    let kept = kept.join(BETWEEN_TERMS);
    let options = Options::new(width)
        .initial_indent(&first)
        .subsequent_indent(&rest)
        .break_words(false)
        .word_separator(WordSeparator::AsciiSpace)
        .word_splitter(WordSplitter::NoHyphenation);
    textwrap::wrap(&kept, options)
        .into_iter()
        .map(|line| line.replace(KEPT, " "))
        .collect()
}

fn table(rows: &[Row<'_>], width: Option<usize>) -> Vec<Line> {
    let headings = rows
        .iter()
        .map(|row| length(row.heading))
        .max()
        .unwrap_or(0);
    let heading_width = if headings == 0 { 0 } else { headings + 2 };
    let room = width.map(|width| width.saturating_sub(heading_width));
    let widest = room.map_or(WIDEST_TERM, |room| WIDEST_TERM.min(room / 2));
    let term_width = rows
        .iter()
        .filter(|row| !row.term.is_empty() && !row.about.is_empty())
        .map(|row| length(row.term) + 2)
        .filter(|term| *term <= widest)
        .max()
        .unwrap_or(widest);
    if room.is_some_and(|room| room < term_width + NARROWEST) {
        return stacked(rows, width, if headings == 0 { 0 } else { 2 });
    }
    let column = heading_width + term_width;
    let mut lines = Vec::new();
    for row in rows {
        if row.heading.is_empty() && row.term.is_empty() && row.about.is_empty() {
            lines.push(Line::new());
            continue;
        }
        let mut text: Vec<Line> = Vec::new();
        if row.term.is_empty() {
            text.extend(plain(
                fill(row.about, width, heading_width, heading_width),
                heading_width,
            ));
        } else if row.about.is_empty() || length(row.term) + 2 > term_width {
            let term = fill(row.term, width, heading_width, heading_width + 2);
            text.extend(terms(term, heading_width));
            if !row.about.is_empty() {
                text.extend(plain(fill(row.about, width, column, column), heading_width));
            }
        } else {
            let mut about = fill(row.about, width, column, column).into_iter();
            let first = about.next().unwrap_or_default();
            text.push(
                Line::toned(Tone::Term, row.term)
                    .with(Tone::Plain, " ".repeat(term_width - length(row.term)))
                    .with(Tone::Plain, first.trim_start()),
            );
            text.extend(plain(about.collect(), heading_width));
        }
        for (index, line) in text.into_iter().enumerate() {
            let lead = if index == 0 {
                let gap = heading_width.saturating_sub(length(row.heading));
                Line::toned(Tone::Heading, row.heading).with(Tone::Plain, " ".repeat(gap))
            } else {
                Line::toned(Tone::Plain, " ".repeat(heading_width))
            };
            lines.push(lead.then(line));
        }
    }
    lines
}

fn plain(lines: Vec<String>, at: usize) -> Vec<Line> {
    lines
        .into_iter()
        .map(|line| Line::from(line.get(at..).unwrap_or_default().to_owned()))
        .collect()
}

fn terms(lines: Vec<String>, at: usize) -> Vec<Line> {
    lines
        .into_iter()
        .map(|line| {
            let rest = line.get(at..).unwrap_or_default();
            let term = rest.trim_start();
            Line::toned(Tone::Plain, &rest[..rest.len() - term.len()]).with(Tone::Term, term)
        })
        .collect()
}

fn stacked(rows: &[Row<'_>], width: Option<usize>, indent: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    for row in rows {
        if !row.heading.is_empty() {
            lines.push(Line::toned(Tone::Heading, row.heading));
        }
        if row.term.is_empty() && row.about.is_empty() {
            if row.heading.is_empty() {
                lines.push(Line::new());
            }
            continue;
        }
        if row.term.is_empty() {
            lines.extend(plain(fill(row.about, width, indent, indent), 0));
            continue;
        }
        lines.extend(terms(fill(row.term, width, indent, indent + 2), 0));
        if !row.about.is_empty() {
            lines.extend(plain(fill(row.about, width, indent + 2, indent + 2), 0));
        }
    }
    lines
}

#[cfg(test)]
mod tests;
