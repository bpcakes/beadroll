use std::ffi::{OsStr, OsString};
use std::os::fd::AsFd;

use clap::builder::styling::{AnsiColor, Style};

use super::output::visible;
use crate::commands::{Line, Tone};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Color {
    #[default]
    Plain,
    Ansi,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum When {
    #[default]
    Auto,
    Always,
    Never,
}

impl When {
    pub(crate) const NAMES: [&'static str; 3] = ["auto", "always", "never"];

    pub(crate) fn named(text: &OsStr) -> Option<When> {
        match text.to_str()? {
            "auto" => Some(When::Auto),
            "always" => Some(When::Always),
            "never" => Some(When::Never),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Colors {
    pub(crate) stdout: Color,
    pub(crate) stderr: Color,
}

pub(crate) fn colors(when: When, var: &dyn Fn(&str) -> Option<OsString>) -> Colors {
    Colors {
        stdout: shows(when, var, std::io::stdout()),
        stderr: shows(when, var, std::io::stderr()),
    }
}

fn shows(when: When, var: &dyn Fn(&str) -> Option<OsString>, stream: impl AsFd) -> Color {
    let set = |key: &str| var(key).filter(|value| !value.is_empty());
    let colored = match when {
        When::Always => true,
        When::Never => false,
        When::Auto if set("NO_COLOR").is_some() => false,
        When::Auto if set("CLICOLOR_FORCE").is_some_and(|value| value != "0") => true,
        When::Auto if set("CLICOLOR").is_some_and(|value| value == "0") => false,
        When::Auto if set("TERM").is_some_and(|value| value == "dumb") => false,
        When::Auto => rustix::termios::isatty(stream),
    };
    if colored { Color::Ansi } else { Color::Plain }
}

fn style(tone: Tone) -> Style {
    let colour = |colour: AnsiColor| Style::new().fg_color(Some(colour.into()));
    match tone {
        Tone::Plain | Tone::Verbatim => Style::new(),
        Tone::Id | Tone::Term => colour(AnsiColor::Cyan),
        Tone::Strong => Style::new().bold(),
        Tone::Dim | Tone::Gone | Tone::Low => Style::new().dimmed(),
        Tone::Done => colour(AnsiColor::Green),
        Tone::Active | Tone::High | Tone::Warning => colour(AnsiColor::Yellow),
        Tone::Held => colour(AnsiColor::Red),
        Tone::Urgent | Tone::Error => colour(AnsiColor::Red).bold(),
        Tone::Deferred => colour(AnsiColor::Blue),
        Tone::Who => colour(AnsiColor::Magenta),
        Tone::Heading => colour(AnsiColor::Green).bold(),
    }
}

pub(crate) fn render(line: &Line, color: Color) -> String {
    let marked;
    let parts = match line.parts() {
        [(Tone::Plain, text)] if text.starts_with("✓ ") => {
            marked = [
                (Tone::Done, "✓".to_owned()),
                (Tone::Plain, text["✓".len()..].to_owned()),
            ];
            &marked[..]
        }
        parts => parts,
    };
    let mut out = String::new();
    for (tone, text) in parts {
        let text = if *tone == Tone::Verbatim {
            text.clone()
        } else {
            visible(text)
        };
        let style = style(*tone);
        if color == Color::Ansi && style != Style::new() {
            out.push_str(&format!("{style}{text}{style:#}"));
        } else {
            out.push_str(&text);
        }
    }
    out
}

pub(crate) fn render_all(lines: &[Line], color_mode: Color) -> String {
    let rendered: Vec<String> = lines.iter().map(|line| render(line, color_mode)).collect();
    rendered.join("\n")
}

#[cfg(test)]
mod tests;
