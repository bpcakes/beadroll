use beadroll_core::code::Code;
use beadroll_core::event::status;
use beadroll_core::json::Int;
use beadroll_core::time::parse_timestamp_nanos;

use super::{Context, Failure, Reply, Tone, row};

const DAY_NS: i128 = 86_400_000_000_000;

pub(crate) fn stale(ctx: &Context<'_>, days: Option<&Int>, now: i128) -> Result<Reply, Failure> {
    let days = days.ok_or_else(|| Failure::new(Code::Usage, "stale requires --days N"))?;
    let st = ctx.tracker_outline()?;
    let mut inactive: Vec<_> = st
        .issues()
        .filter(|issue| matches!(issue.status(), status::OPEN | status::IN_PROGRESS))
        .filter_map(|issue| {
            let updated = parse_timestamp_nanos(issue.updated_at())?;
            let age = now.saturating_sub(updated).div_euclid(DAY_NS);
            (age >= days.as_i128()).then_some((updated, issue, age))
        })
        .collect();
    inactive.sort_unstable_by_key(|&(updated, issue, _)| (updated, issue.key()));
    let mut lines = Vec::with_capacity(inactive.len());
    let mut rows = Vec::with_capacity(inactive.len());
    for (_, issue, age) in inactive {
        lines.push(row(&st, issue).with(Tone::Dim, format!("  {age}d since last update")));
        rows.push(
            st.brief(issue)
                .into_fields()
                .with("idle_days", Int::from_i128(age))
                .into_value(),
        );
    }
    Ok(Reply::counted_rows("issues", rows, lines, "No stale issues").answered_from(st))
}
