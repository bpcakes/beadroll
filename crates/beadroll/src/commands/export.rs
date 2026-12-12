use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::text::printed_text;
use beadroll_store::{FileMode, normalize_path, view, write_atomic};

use super::{Context, Failure, Outcome, Reply, need_tracker};

struct ExportResult {
    exported: usize,
    path: String,
}

impl From<ExportResult> for Value {
    fn from(result: ExportResult) -> Value {
        Fields::new()
            .with("exported", result.exported as i64)
            .with("path", result.path)
            .into_value()
    }
}

pub(crate) fn export(ctx: &Context<'_>, output: Option<&OsStr>) -> Result<Outcome, Failure> {
    let st = view(ctx.ws)?;
    need_tracker(&st)?;
    let mut text = String::new();
    for record in st.hydrated()?.export_records() {
        let line = json::write(&Value::from(record), Format::COMPACT)?;
        text.push_str(&line);
        text.push('\n');
    }
    let Some(output) = output else {
        return Ok(Outcome::Raw {
            text,
            state: Box::new(st),
        });
    };
    if output.is_empty() {
        return Err(Failure::usage(
            "-o needs a file: leave it out to write to standard output",
            "",
        ));
    }
    write_atomic(
        &normalize_path(output),
        text.as_bytes(),
        FileMode::Checkout,
        &ctx.ws.settings.failpoints,
    )?;
    let count = st.issues().count();
    let shown = printed_text(output.as_bytes());
    let line = format!("Exported {count} issues to {shown}");
    let result = ExportResult {
        exported: count,
        path: shown,
    };
    Ok(Reply::new(result, vec![line]).answered_from(st).into())
}
