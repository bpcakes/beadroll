use std::io::{self, IsTerminal as _};
use std::time::Duration;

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
    Snooze(Duration),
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
    'reload: loop {
        let ctx = &ctx.fresh();
        let session = Session { ctx, colors };
        let (items, notices) = triage::load(ctx, &args)?;
        for notice in &notices {
            warnings.warn(notice);
        }
        if items.is_empty() {
            return Ok(done("No pending requests."));
        }
        for (index, item) in items.iter().enumerate() {
            let mut review = item.review(ctx, &args)?;
            review.lines.insert(
                0,
                Line::toned(
                    Tone::Strong,
                    format!("Request {} of {}", index + 1, items.len()),
                ),
            );
            let action = session.review(item, &review)?;
            let request = || {
                review
                    .request
                    .ok_or_else(|| Failure::new(Code::Validation, "review only"))
            };
            let mut warned = false;
            let output = match action {
                Action::Skip => continue,
                Action::Refresh => continue 'reload,
                Action::Quit => return Ok(done("Triage ended.")),
                Action::Send(answer) => request()?.publish(ctx, answer)?,
                Action::Snooze(duration) => request()?.snooze(ctx, duration, |notice| {
                    warnings.warn(notice);
                    warned = true;
                })?,
            };
            let Outcome::Structured(reply) = &output.outcome else {
                return Ok(output);
            };
            warned |= match &output.warnings {
                BoardWarnings::Failures(notices) => {
                    for notice in notices {
                        super::warn(notice, output_mode, colors.stderr);
                    }
                    !notices.is_empty()
                }
                BoardWarnings::Unpublished(message) => {
                    super::warn_unpublished(message, output_mode, colors.stderr);
                    true
                }
            };
            if session.receipt(&reply.lines)? == StreamWrite::Closed
                || warned
                || ctx.detached.git.check_cancel().is_err()
            {
                return Ok(done("Triage ended."));
            }
        }
        return Ok(done("Review complete."));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PageMode {
    Required,
    Thread,
}

struct Prompt {
    help: String,
    question: &'static str,
    height: usize,
}

impl Prompt {
    fn new(help: &str, question: &'static str, width: usize) -> Self {
        let help = layout::paragraph(help, Some(width));
        let height = help
            .lines()
            .chain([question])
            .map(|line| line.width().max(1).div_ceil(width))
            .sum();
        Self {
            help: format!("{help}\n"),
            question,
            height,
        }
    }
}

impl Session<'_> {
    fn review(&self, item: &Item, review: &Review<'_>) -> Result<Action, Failure> {
        let request = review.request.as_ref();
        let answer_help = match request {
            Some(r) if r.can_ack => "reply · ack · snooze 30m · ",
            Some(r) if r.options.is_empty() => "reply · snooze 30m · ",
            Some(_) => "Option number or choose KEY · snooze 30m · ",
            None => "",
        };
        let menu = Prompt::new(
            &format!("{answer_help}thread · skip · refresh · quit"),
            "Action > ",
            self.width(),
        );
        let lines = review
            .lines
            .iter()
            .cloned()
            .chain(review.messages().flatten())
            .chain(review.notices.iter().cloned());
        if let Some(action) = self.page(lines, &menu, PageMode::Required)? {
            return Ok(action);
        }
        if request.is_some() {
            output::discard_pending_input()?;
        }
        loop {
            let Some(command) = self.ask(&menu)? else {
                return Ok(Action::Quit);
            };
            let command = command.trim();
            if let Some(action) = navigation(command) {
                return Ok(action);
            }
            if matches!(command, "thread" | "t") {
                if let Some(action) =
                    self.page(item.thread()?.flatten(), &menu, PageMode::Thread)?
                {
                    return Ok(action);
                }
                continue;
            }
            let (verb, arg) = command
                .split_once(char::is_whitespace)
                .unwrap_or((command, ""));
            let Some(request) = request else {
                if matches!(verb, "ack" | "snooze")
                    && self.explain("Review only. Cannot acknowledge or snooze this request.")?
                        == StreamWrite::Closed
                {
                    return Ok(Action::Quit);
                }
                continue;
            };
            if verb == "snooze" {
                if let Some(action) = self.snooze(arg)? {
                    return Ok(action);
                }
                continue;
            }
            let answer = if command == "ack" {
                if !request.can_ack {
                    if self.explain(
                        "A receipt cannot answer a decision, approval or question with options.",
                    )? == StreamWrite::Closed
                    {
                        return Ok(Action::Quit);
                    }
                    continue;
                }
                Answer::Ack
            } else if request.options.is_empty() && command == "reply" {
                let prompt = Prompt::new("One line, blank to cancel", "Reply > ", self.width());
                let Some(body) = self.ask(&prompt)? else {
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
            let confirm = Prompt::new("Send this public reply?", "Type yes > ", self.width());
            let lines = request.confirmation(&answer).into_iter();
            if let Some(action) = self.page(lines, &confirm, PageMode::Required)? {
                return Ok(action);
            }
            let Some(confirmed) =
                output::confirm(&self.ctx.detached.git, confirm.help, confirm.question)?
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

    fn snooze(&self, arg: &str) -> Result<Option<Action>, Failure> {
        let message = match super::duration::parse(arg, "snooze") {
            Ok(duration) if triage::valid_snooze_duration(self.ctx, duration) => {
                return Ok(Some(match self.write(&[Line::from("Refreshing…")])? {
                    StreamWrite::Closed => Action::Quit,
                    StreamWrite::Written => Action::Snooze(duration),
                }));
            }
            Ok(duration) if !duration.is_zero() => {
                "The reminder is beyond the supported calendar. Use a shorter duration."
            }
            _ => "Use a positive duration such as snooze 30m or snooze 1h30m.",
        };
        let status = self.explain(message)?;
        Ok((status == StreamWrite::Closed).then_some(Action::Quit))
    }

    fn width(&self) -> usize {
        layout::width(self.ctx.original.var("COLUMNS")).unwrap_or(80)
    }

    fn ask(&self, prompt: &Prompt) -> Result<Option<String>, Failure> {
        output::prompt(
            &self.ctx.detached.git,
            format!("{}{}", prompt.help, prompt.question),
        )
    }

    fn write(&self, lines: &[Line]) -> Result<StreamWrite, Failure> {
        let text = paint::render_all(lines, self.colors.stdout);
        output::write_batch(&self.ctx.detached.git, text)
    }

    fn explain(&self, message: &str) -> Result<StreamWrite, Failure> {
        let rows = wrap_line(Line::toned(Tone::Warning, message), self.width()).collect::<Vec<_>>();
        self.write(&rows)
    }

    fn receipt(&self, lines: &[Line]) -> Result<StreamWrite, Failure> {
        let rows: Vec<_> = wrap(lines.iter().cloned(), self.width()).collect();
        let text = paint::render_all(&rows, self.colors.stdout);
        // The action is durable. Finish this write once before honoring cancellation.
        self.ctx.detached.failpoints.hit("triage.before-receipt");
        match output::emit(&text, output::Stream::Stdout) {
            Ok(()) => Ok(StreamWrite::Written),
            Err(output::Unwritten::Gone) => Ok(StreamWrite::Closed),
            Err(output::Unwritten::Failed(error)) => {
                Err(beadroll_git::IoError::bare(&error).into())
            }
        }
    }

    fn page(
        &self,
        lines: impl Iterator<Item = Line>,
        end: &Prompt,
        mode: PageMode,
    ) -> Result<Option<Action>, Failure> {
        let height = rustix::termios::tcgetwinsize(io::stdout())
            .ok()
            .map(|size| usize::from(size.ws_row))
            .filter(|&rows| rows > 0)
            .unwrap_or(24);
        let width = self.width();
        let help = match mode {
            PageMode::Required => "Enter for more · s skip · r refresh · q quit",
            PageMode::Thread => "Enter for more · b back · s skip · r refresh · q quit",
        };
        let more = Prompt::new(help, "More > ", width);
        let prompt_rows = more.height.max(end.height);
        if height <= prompt_rows {
            let required = prompt_rows + 1;
            return Err(Failure::new(
                Code::Usage,
                format!("board triage needs at least {required} rows at this width"),
            )
            .with_hint("Enlarge the terminal or use bead board pending and bead board read."));
        }
        let capacity = height - prompt_rows;
        let mut rows = wrap(lines, width).peekable();
        loop {
            self.ctx
                .detached
                .git
                .check()
                .map_err(beadroll_store::Error::from)?;
            let page: Vec<_> = rows.by_ref().take(capacity).collect();
            if page.is_empty() {
                return Ok(None);
            }
            if self.write(&page)? == StreamWrite::Closed {
                return Ok(Some(Action::Quit));
            }
            if rows.peek().is_none() {
                return Ok(None);
            }
            loop {
                let Some(answer) = self.ask(&more)? else {
                    return Ok(Some(Action::Quit));
                };
                if answer.is_empty() {
                    break;
                }
                if mode == PageMode::Thread && matches!(answer.trim(), "b" | "back") {
                    return Ok(None);
                }
                if let Some(action) = navigation(answer.trim()) {
                    return Ok(Some(action));
                }
            }
        }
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

fn display_part(tone: Tone, raw: &str, mut column: usize) -> String {
    if tone != Tone::Verbatim || !raw.contains('\t') {
        return visible(raw);
    }
    let mut text = String::new();
    for (index, segment) in raw.split('\t').enumerate() {
        if index != 0 {
            let spaces = 8 - column % 8;
            text.extend(std::iter::repeat_n(' ', spaces));
            column += spaces;
        }
        let segment = visible(segment);
        column += segment.width();
        text.push_str(&segment);
    }
    text
}

fn wrap(lines: impl Iterator<Item = Line>, width: usize) -> impl Iterator<Item = Line> {
    lines.flat_map(move |line| wrap_line(line, width))
}

// Yield one row at a time, even for long, tab-heavy lines.
fn wrap_line(line: Line, width: usize) -> impl Iterator<Item = Line> {
    let mut index = 0;
    let mut current = None;
    let mut start = 0;
    let mut finished = false;
    std::iter::from_fn(move || {
        if finished {
            return None;
        }
        let mut row = Line::new();
        let mut used = 0;
        while let Some((tone, raw)) = line.parts().get(index) {
            let text = current.get_or_insert_with(|| display_part(*tone, raw, used));
            let part = &text[start..];
            for (offset, cluster) in part.grapheme_indices(true) {
                let cells = cluster.width();
                if used > 0 && used + cells > width {
                    row.push(*tone, &part[..offset]);
                    start += offset;
                    return Some(row);
                }
                used += cells;
            }
            row.push(*tone, part);
            current = None;
            start = 0;
            index += 1;
        }
        finished = true;
        Some(row)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_one_page_does_not_render_the_rest_of_the_discussion() {
        let mut rendered = 0;
        let messages = (0..100).map(|_| {
            rendered += 1;
            vec![Line::from("界".repeat(1024))]
        });
        let first = wrap(messages.flatten(), 20).take(4).collect::<Vec<_>>();
        assert_eq!(rendered, 1);
        assert_eq!(first, vec![Line::from("界".repeat(10)); 4]);
    }
}
