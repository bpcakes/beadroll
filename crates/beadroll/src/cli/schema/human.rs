use beadroll_core::code::Code;
use beadroll_core::event::FORMAT;

use crate::cli::spec::CommandSpec;
use crate::commands::{Line, Tone, VERSION, counted};

pub(super) fn render_human(commands: &[(String, &CommandSpec)]) -> Vec<Line> {
    if let [(name, parent)] = commands
        && !parent.subcommands.is_empty()
    {
        let children: Vec<_> = parent
            .subcommands
            .iter()
            .map(|child| (format!("{name} {}", child.id.as_str()), child))
            .collect();
        return render_rows(
            &children,
            counted(children.len(), "subcommand", "subcommands"),
        );
    }
    render_rows(commands, counted(commands.len(), "command", "commands"))
}

fn render_rows(commands: &[(String, &CommandSpec)], count: String) -> Vec<Line> {
    let mut lines = vec![Line::toned(
        Tone::Strong,
        format!(
            "bead {VERSION} schema (format {FORMAT}): {count}, {} error codes — use --json \
             for machine-readable output.",
            Code::ALL.len()
        ),
    )];
    let width = commands
        .iter()
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or(0)
        .max(10);
    for (name, spec) in commands {
        lines.push(
            Line::toned(Tone::Id, format!("  {name:<width$}  ")).with(Tone::Plain, spec.help),
        );
    }
    lines
}
