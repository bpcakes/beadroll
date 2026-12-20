use std::io::{self, IsTerminal as _};

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

use crate::cli::output::{self, BoundedStderr};
use crate::cli::paint::{self, Colors};
use crate::cli::{layout, visible};
use crate::commands::board::triage::{self, Answer, Item, Request, Review};
use crate::commands::board::{BoardCommandOutput, BoardContext, BoardWarnings, PendingArgs};
use crate::commands::{Failure, Line, Outcome, OutputMode, Reply, StreamWrite, Tone};

struct Session<'a> {
    ctx: &'a BoardContext,
    colors: Colors,
}

enum Action {
    Skip,
    Refresh,
    Quit,
    Send(Answer),
}

fn navigation(command: &str) -> Option<Action> {
    match command {
        "s" | "skip" => Some(Action::Skip),
        "r" | "refresh" => Some(Action::Refresh),
        "q" | "quit" => Some(Action::Quit),
        _ => None,
    }
}

fn done(message: &str) -> BoardCommandOutput {
    BoardCommandOutput::ok(Reply::new(Value::Null, vec![message]))
}

pub(super) fn run(
    ctx: &BoardContext,
    args: PendingArgs,
    output_mode: OutputMode,
    colors: Colors,
) -> Result<BoardCommandOutput, Failure> {
    if output_mode == OutputMode::Json
        || !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || !io::stderr().is_terminal()
    {
        return Err(Failure::new(
            Code::Usage,
            "board triage requires a terminal for input, output and prompts",
        )
        .with_hint(
            "For scripts, use bead board pending --json and bead board read --thread ID --json.",
        ));
    }
    let mut warnings = BoundedStderr::new(ctx.detached.git.clone(), output_mode, colors.stderr);
    let session = Session { ctx, colors };
    'reload: loop {
        let (items, notices) = triage::load(ctx, &args)?;
        for notice in &notices {
            warnings.warn(notice);
        }
        if items.is_empty() {
            return Ok(done("No pending requests."));
        }
        for (index, item) in items.iter().enumerate() {
            let mut review = item.review(&args)?;
            review.lines.insert(
                0,
                Line::toned(
                    Tone::Strong,
                    format!("Request {} of {}", index + 1, items.len()),
                ),
            );
            match session.review(item, &review)? {
                Action::Skip => continue,
                Action::Refresh => continue 'reload,
                Action::Quit => return Ok(done("Triage ended.")),
                Action::Send(answer) => {
                    let Some(request) = review.request else {
                        return Err(Failure::new(Code::Validation, "review only"));
                    };
                    let output = request.publish(ctx, answer)?;
                    if let BoardWarnings::Failures(notices) = &output.warnings
                        && notices.is_empty()
                        && ctx.detached.git.check_cancel().is_ok()
                        && let Outcome::Structured(reply) = &output.outcome
                    {
                        if session.write(&wrap(&reply.lines, session.width()))?
                            == StreamWrite::Closed
                        {
                            return Ok(done("Triage ended."));
                        }
                    } else {
                        return Ok(output);
                    }
                }
            }
        }
        return Ok(done("Review complete."));
    }
}

impl Session<'_> {
    fn review(&self, item: &Item, review: &Review) -> Result<Action, Failure> {
        if let Some(action) = self.page(&review.lines)? {
            return Ok(action);
        }
        let request = review.request.as_ref();
        loop {
            let answer_help = match request {
                Some(r) if r.options.is_empty() => "reply · ",
                Some(_) => "Option number or choose KEY · ",
                None => "",
            };
            let prompt = format!("{answer_help}thread · skip · refresh · quit");
            let Some(command) = self.ask(&prompt, "Action > ")? else {
                return Ok(Action::Quit);
            };
            let command = command.trim();
            if let Some(action) = navigation(command) {
                return Ok(action);
            }
            if matches!(command, "thread" | "t") {
                if let Some(action) = self.page(&item.thread()?)? {
                    return Ok(action);
                }
                continue;
            }
            let Some(request) = request else {
                continue;
            };
            let answer = if request.options.is_empty() && command == "reply" {
                let Some(body) = self.ask("One line, blank to cancel", "Reply > ")? else {
                    return Ok(Action::Quit);
                };
                if body.trim().is_empty() {
                    continue;
                }
                Answer::Reply(body)
            } else if let Some(answer) = choice(request, command) {
                answer
            } else {
                continue;
            };
            if let Some(action) = self.page(&request.confirmation(&answer))? {
                return Ok(action);
            }
            let prompt = layout::paragraph("Send this public reply?", Some(self.width()));
            let Some(confirmed) =
                output::confirm(&self.ctx.detached.git, format!("{prompt}\n"), "Type yes > ")?
            else {
                return Ok(Action::Quit);
            };
            if confirmed {
                if self.write(&[Line::from("Sending reply…")])? == StreamWrite::Closed {
                    return Ok(Action::Quit);
                }
                return Ok(Action::Send(answer));
            }
        }
    }

    fn width(&self) -> usize {
        layout::width(self.ctx.original.var("COLUMNS")).unwrap_or(80)
    }

    fn ask(&self, help: &str, question: &str) -> Result<Option<String>, Failure> {
        let help = layout::paragraph(help, Some(self.width()));
        output::prompt(&self.ctx.detached.git, format!("{help}\n{question}"))
    }

    fn write(&self, lines: &[Line]) -> Result<StreamWrite, Failure> {
        let text = paint::render_all(lines, self.colors.stdout);
        output::write_batch(&self.ctx.detached.git, text)
    }

    fn page(&self, lines: &[Line]) -> Result<Option<Action>, Failure> {
        let height = rustix::termios::tcgetwinsize(io::stdout())
            .ok()
            .map(|size| usize::from(size.ws_row))
            .filter(|&rows| rows > 0)
            .unwrap_or(24);
        let rows = wrap(lines, self.width());
        let mut pages = rows.chunks(height.saturating_sub(4).max(1)).peekable();
        while let Some(page) = pages.next() {
            if self.write(page)? == StreamWrite::Closed {
                return Ok(Some(Action::Quit));
            }
            if pages.peek().is_some() {
                loop {
                    let Some(answer) =
                        self.ask("Enter for more · s skip · r refresh · q quit", "More > ")?
                    else {
                        return Ok(Some(Action::Quit));
                    };
                    if answer.is_empty() {
                        break;
                    }
                    if let Some(action) = navigation(answer.trim()) {
                        return Ok(Some(action));
                    }
                }
            }
        }
        Ok(None)
    }
}

fn choice(request: &Request, command: &str) -> Option<Answer> {
    let option = if let Some(key) = command.strip_prefix("choose ") {
        request.options.iter().find(|option| option.key == key)?
    } else {
        let [digit @ b'1'..=b'9'] = command.as_bytes() else {
            return None;
        };
        request.options.get(usize::from(digit - b'1'))?
    };
    Some(Answer::Choose(option.clone()))
}

// Keep all whitespace in messages and split long runs only between graphemes.
fn wrap(lines: &[Line], width: usize) -> Vec<Line> {
    let mut rows = Vec::new();
    for line in lines {
        let mut row = Line::new();
        let mut used = 0;
        for (tone, raw) in line.parts() {
            let text = visible(raw);
            let mut start = 0;
            for (offset, cluster) in text.grapheme_indices(true) {
                let cells = cluster.width();
                if used > 0 && used + cells > width {
                    row.push(*tone, &text[start..offset]);
                    rows.push(row);
                    row = Line::new();
                    start = offset;
                    used = 0;
                }
                used += cells;
            }
            row.push(*tone, &text[start..]);
        }
        rows.push(row);
    }
    rows
}
