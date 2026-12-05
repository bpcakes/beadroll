use super::parse::command;
use super::spec::CommandSpec;
use crate::cli::paint::Color;

pub(crate) fn page(spec: &CommandSpec, width: Option<usize>, color: Color) -> String {
    let mut root = command(width);
    root.build();
    let rendered = match root.find_subcommand_mut(spec.name) {
        Some(sub) => sub.render_help(),
        None => root.render_help(),
    };
    match color {
        Color::Ansi => rendered.ansi().to_string(),
        Color::Plain => rendered.to_string(),
    }
}

#[cfg(test)]
mod tests;
