use beadroll_core::event::FORMAT;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_store::Settings;

use super::layout::{Block, row};
use super::paint::{self, Color, Colors};
use super::parse::{GLOBAL, command_from, find_subcommand_mut_path};
use super::spec::{COMMANDS, CommandId, CommandSpec};
use super::{layout, texts};
use crate::commands::{Failure, OutputMode, VERSION};

struct VersionResult {
    version: &'static str,
    format: i64,
}

impl From<VersionResult> for Value {
    fn from(result: VersionResult) -> Value {
        Fields::new()
            .with("version", result.version)
            .with("format", result.format)
            .into_value()
    }
}

struct HelpResult {
    help: String,
}

impl From<HelpResult> for Value {
    fn from(result: HelpResult) -> Value {
        Fields::new().with("help", result.help).into_value()
    }
}

pub(crate) fn version(output: OutputMode) -> Result<String, Failure> {
    if output == OutputMode::Json {
        let result = Value::from(VersionResult {
            version: VERSION,
            format: FORMAT,
        });
        Ok(json::write(&result, Format::ASCII)?)
    } else {
        Ok(format!("bead {VERSION}"))
    }
}

pub(crate) fn overview(
    output: OutputMode,
    settings: &Settings,
    colors: Colors,
) -> Result<String, Failure> {
    if output == OutputMode::Json {
        let result = Value::from(HelpResult {
            help: layout::lay_out(texts::OVERVIEW, None),
        });
        Ok(json::write(&result, Format::ASCII)?)
    } else {
        let width = layout::width(settings.var("COLUMNS"));
        let overview = layout::lay_out_lines(texts::OVERVIEW, width);
        Ok(paint::render_all(&overview, colors.stdout))
    }
}

fn board_overview(board: &CommandSpec, width: Option<usize>, color: Color) -> String {
    let labels = GLOBAL.each_ref().map(|global| match global.metavar {
        Some(name) => format!("--{} <{name}>", global.name),
        None => format!("--{}", global.name),
    });
    let mut options = vec![row("Options", "-h, --help", "print help")];
    for (global, label) in GLOBAL.iter().zip(&labels) {
        let help = board.global_help(global.name).unwrap_or(global.help);
        options.push(row("", label, help));
    }
    let mut blocks = vec![
        Block::Text(board.help),
        Block::Text("Usage: bead board [OPTIONS] [COMMAND]"),
    ];
    blocks.extend_from_slice(texts::BOARD_OVERVIEW);
    blocks.push(Block::Rows(&options));
    let lines = layout::lay_out_lines(&blocks, width);
    format!("{}\n", paint::render_all(&lines, color))
}

pub(crate) fn page_in(
    commands: &'static [CommandSpec],
    path: &[&CommandSpec],
    width: Option<usize>,
    color: Color,
) -> String {
    if let [board] = path
        && board.id == CommandId::Board
    {
        return board_overview(board, width, color);
    }
    let mut root = command_from(commands, width);
    for global in GLOBAL {
        if let Some(help) = path.last().and_then(|spec| spec.global_help(global.name)) {
            root = root.mut_arg(global.name, |arg| arg.help(help));
        }
    }
    root.build();
    let rendered = match find_subcommand_mut_path(&mut root, path) {
        Some(sub) => sub.render_help(),
        None => root.render_help(),
    };
    match color {
        Color::Ansi => rendered.ansi().to_string(),
        Color::Plain => rendered.to_string(),
    }
}

pub(crate) fn page_path(path: &[&CommandSpec], width: Option<usize>, color: Color) -> String {
    page_in(&COMMANDS, path, width, color)
}

#[cfg(test)]
pub(crate) fn page(spec: &CommandSpec, width: Option<usize>, color: Color) -> String {
    page_path(&[spec], width, color)
}

pub(super) fn show_command(
    path: &[&CommandSpec],
    output: OutputMode,
    columns: Option<&std::ffi::OsStr>,
    colors: Colors,
) -> Result<Option<super::Printed>, Failure> {
    use super::output::{Unwritten, emit_raw};
    if output == OutputMode::Json {
        return Ok(Some(super::Printed::from(page_path_json(path)?)));
    }
    let page = page_path(path, layout::width(columns), colors.stdout);
    match emit_raw(page.as_bytes()) {
        Ok(()) | Err(Unwritten::Gone) => Ok(None),
        Err(Unwritten::Failed(error)) => Err(beadroll_git::IoError::bare(&error).into()),
    }
}

pub(crate) fn page_path_json(path: &[&CommandSpec]) -> Result<String, Failure> {
    let result = Value::from(HelpResult {
        help: page_path(path, None, Color::Plain),
    });
    Ok(json::write(&result, Format::ASCII)?)
}

#[cfg(test)]
mod tests;
