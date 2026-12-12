use beadroll_core::event::FORMAT;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_store::Settings;

use super::paint::{self, Color, Colors};
use super::parse::command;
use super::spec::CommandSpec;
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

pub(crate) fn page(spec: &CommandSpec, width: Option<usize>, color: Color) -> String {
    let mut root = command(width);
    root.build();
    let rendered = match root.find_subcommand_mut(spec.id.as_str()) {
        Some(sub) => sub.render_help(),
        None => root.render_help(),
    };
    match color {
        Color::Ansi => rendered.ansi().to_string(),
        Color::Plain => rendered.to_string(),
    }
}

pub(crate) fn page_json(spec: &CommandSpec) -> Result<String, Failure> {
    let result = Value::from(HelpResult {
        help: page(spec, None, Color::Plain),
    });
    Ok(json::write(&result, Format::ASCII)?)
}

#[cfg(test)]
mod tests;
