use super::parse::Namespace;
use crate::cli::OutputMode;
use beadroll_store::Clock;

use crate::commands::{Failure, Layout, RecapArgs};

pub(super) fn args(
    ns: &Namespace,
    output: OutputMode,
    clock: &Clock,
) -> Result<RecapArgs, Failure> {
    let layout = match ns.text("format") {
        None => Layout::Events,
        Some(name) => (name.to_str().and_then(Layout::named)).ok_or_else(|| {
            Failure::usage(
                format!(
                    "invalid value '{}' for '--format <FORMAT>' [possible values: events, \
                     issues, full]",
                    name.to_string_lossy()
                ),
                "",
            )
        })?,
    };
    let terminal = output == OutputMode::Human && rustix::termios::isatty(std::io::stdout());
    Ok(RecapArgs {
        all: ns.flag("all"),
        advance: ns.flag("advance") || (terminal && !ns.flag("no_advance")),
        layout,
        now: clock.real_ms(),
    })
}
