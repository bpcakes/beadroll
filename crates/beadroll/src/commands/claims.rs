use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::state::{State, ThreadKey};
use beadroll_core::text::str_of;
use beadroll_core::time::event_time;
use beadroll_store::{MetadataRead, machine_aliases, view_outline};

use super::{Context, Failure, Line, Outcome, Tone, need_tracker};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThreadActivity {
    last: EventId,
}

impl ThreadActivity {
    pub(crate) fn of(
        st: &State,
        machine: &str,
        agent: Option<&str>,
        thread: Option<&str>,
        fallback: EventId,
    ) -> ThreadActivity {
        let key = ThreadKey {
            machine: machine.to_owned(),
            agent: agent.map(str::to_owned),
            thread: thread.map(str::to_owned),
        };
        let last = st.last_by_thread().get(&key).copied().unwrap_or(fallback);
        ThreadActivity { last }
    }

    pub(crate) fn millis(self) -> u64 {
        self.last.millis()
    }

    pub(crate) fn time(self) -> String {
        event_time(self.last.millis())
    }

    pub(crate) fn idle_minutes(self, now: f64) -> f64 {
        ((now - self.last.millis() as f64 / 1000.0) / 60.0)
            .trunc()
            .max(0.0)
    }

    pub(crate) fn idle_int(self, now: f64) -> Option<Int> {
        Int::from_f64(self.idle_minutes(now))
    }
}

struct ConfirmedClaim {
    id: String,
    title: Value,
    owner: String,
    machine: String,
    agent: Option<String>,
    thread: Option<String>,
    generation: Int,
    since: String,
    branch: Value,
    last_activity: String,
    idle_minutes: Option<Int>,
}

struct PendingClaim {
    id: String,
    title: Value,
    owner: Value,
    since: Value,
    state: String,
}

enum ClaimEntry {
    Confirmed(ConfirmedClaim),
    Pending(PendingClaim),
}

impl From<ClaimEntry> for Value {
    fn from(entry: ClaimEntry) -> Value {
        match entry {
            ClaimEntry::Confirmed(row) => Fields::new()
                .with("id", row.id)
                .with("title", row.title)
                .with("owner", row.owner)
                .with("machine", row.machine)
                .with("agent", row.agent)
                .with("thread", row.thread)
                .with("generation", row.generation)
                .with("since", row.since)
                .with("branch", row.branch)
                .with("state", "confirmed")
                .with("last_activity", row.last_activity)
                .with("idle_minutes", row.idle_minutes)
                .into_value(),
            ClaimEntry::Pending(row) => Fields::new()
                .with("id", row.id)
                .with("title", row.title)
                .with("owner", row.owner)
                .with("since", row.since)
                .with("state", row.state)
                .into_value(),
        }
    }
}

struct ClaimsResult {
    claims: Vec<Value>,
    last_sync: Value,
}

impl From<ClaimsResult> for Value {
    fn from(result: ClaimsResult) -> Value {
        Fields::new()
            .with("claims", Value::Array(result.claims))
            .with("last_sync", result.last_sync)
            .into_value()
    }
}

pub(crate) fn claims(ctx: &Context<'_>, now: f64) -> Result<Outcome, Failure> {
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let aliases = machine_aliases(&ctx.ws.settings);
    let mut rows: Vec<Value> = Vec::new();
    let mut lines: Vec<Line> = Vec::new();
    let mut push = |entry: ClaimEntry| {
        lines.push(line(&entry));
        rows.push(Value::from(entry));
    };
    for issue in st.issues_by_key() {
        let title = issue
            .read_field(Field::Title)?
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(held) = issue.claim() {
            let activity = ThreadActivity::of(
                &st,
                &held.machine,
                held.agent.as_deref(),
                held.thread.as_deref(),
                held.id,
            );
            let machine = (aliases.get(&*held.machine))
                .filter(|alias| !alias.is_empty())
                .map_or(&*held.machine, String::as_str);
            let branch = held
                .where_
                .as_ref()
                .filter(|place| place.truthy())
                .and_then(|place| place.get("branch"))
                .cloned()
                .unwrap_or(Value::Null);
            push(ClaimEntry::Confirmed(ConfirmedClaim {
                id: issue.key().to_owned(),
                title: title.clone(),
                owner: held.owner.to_string(),
                machine: machine.to_owned(),
                agent: held.agent.as_deref().map(str::to_owned),
                thread: held.thread.as_deref().map(str::to_owned),
                generation: held.generation.clone(),
                since: held.since(),
                branch,
                last_activity: activity.time(),
                idle_minutes: activity.idle_int(now),
            }));
        }
        for attempt in issue.provisional_claims() {
            push(ClaimEntry::Pending(PendingClaim {
                id: issue.key().to_owned(),
                title: title.clone(),
                owner: Value::from(&*attempt.owner),
                since: Value::from(attempt.since()),
                state: "provisional".to_owned(),
            }));
        }
        for pending in issue.unconfirmed() {
            push(ClaimEntry::Pending(PendingClaim {
                id: issue.key().to_owned(),
                title: title.clone(),
                owner: Value::from(pending.by.as_str()),
                since: Value::from(pending.at.as_str()),
                state: format!("unconfirmed {}", str_of(&pending.op)),
            }));
        }
    }
    let synced = ctx
        .ws
        .metadata(MetadataRead::Lenient)?
        .value("last_sync")
        .cloned();
    if lines.is_empty() {
        lines.push("Nothing is claimed".into());
    }
    let shown = synced
        .as_ref()
        .filter(|v| v.truthy())
        .map_or_else(|| "never".to_owned(), str_of);
    lines.push(Line::toned(
        Tone::Dim,
        format!("(as of this machine's last sync: {shown})"),
    ));
    let result = ClaimsResult {
        claims: rows,
        last_sync: synced.unwrap_or(Value::Null),
    };
    Ok(Outcome::new(result, lines).answered_from(st))
}

fn head(text: &str) -> String {
    text.chars().take(16).collect()
}

fn line(row: &ClaimEntry) -> Line {
    match row {
        ClaimEntry::Confirmed(row) => {
            let mut out = Line::new()
                .with(Tone::Id, row.id.as_str())
                .with(Tone::Plain, "  ")
                .with(Tone::Done, format!("{:<11}", "confirmed"))
                .with(Tone::Plain, " ")
                .with(Tone::Who, row.owner.as_str())
                .with(Tone::Plain, format!("  since {}", head(&row.since)));
            out.push(
                Tone::Plain,
                format!(
                    "  gen {}  last activity {}",
                    row.generation,
                    head(&row.last_activity)
                ),
            );
            if row.branch.truthy() {
                out.push(Tone::Dim, format!("  on {}", str_of(&row.branch)));
            }
            out
        }
        ClaimEntry::Pending(row) => Line::new()
            .with(Tone::Id, row.id.as_str())
            .with(Tone::Plain, "  ")
            .with(Tone::Warning, format!("{:<11}", row.state))
            .with(Tone::Plain, " ")
            .with(Tone::Who, str_of(&row.owner))
            .with(
                Tone::Plain,
                format!("  since {}", head(&str_of(&row.since))),
            ),
    }
}

#[cfg(test)]
mod tests {
    use beadroll_core::id::EventId;
    use beadroll_core::json::{Int, Value};
    use beadroll_core::replay::replay;
    use beadroll_test_support::events::{Event, id_at, journal};
    use beadroll_test_support::json;

    use super::{ThreadActivity, claims};
    use crate::commands::{Context, OutputMode};
    use crate::testing::{actor, tracker, workspace};

    #[test]
    fn thread_activity_clamps_future_timestamps_and_tracks_last_event() {
        let init_id = id_at(1_790_000_000_000, 1);
        let create_id = id_at(1_790_000_060_000, 2);
        let later_id = id_at(1_790_000_180_000, 3);
        let st = replay(journal(&[
            Event::new(&init_id, "init").replica("0000aa01").json(),
            Event::new(&create_id, "create")
                .replica("0000aa01")
                .deps(&[&init_id])
                .data(json!({"key": "ex-1", "fields": {"title": "Task"}}))
                .json(),
            Event::new(&later_id, "comment")
                .replica("0000aa01")
                .actor(json!({"agent": "codex", "thread": "t-1"}))
                .deps(&[&create_id])
                .issue(&create_id)
                .data(json!({"text": "note"}))
                .json(),
        ]))
        .unwrap();
        let fallback = EventId::parse(&create_id).unwrap();
        let expected_last = EventId::parse(&later_id).unwrap();

        let recorded = ThreadActivity::of(&st, "0000aa01", Some("codex"), Some("t-1"), fallback);
        assert_eq!(recorded.millis(), expected_last.millis());
        assert_eq!(recorded.idle_minutes(1_790_000_000.0), 0.0);
        assert_eq!(recorded.idle_int(1_790_000_000.0), Some(Int::from(0)));
        assert_eq!(recorded.idle_minutes(1_790_000_330.0), 2.0);
        assert_eq!(recorded.idle_int(1_790_000_330.0), Some(Int::from(2)));

        let unseen = ThreadActivity::of(&st, "0000aa01", Some("codex"), Some("other"), fallback);
        assert_eq!(unseen.millis(), fallback.millis());
    }

    #[test]
    fn claims_clamps_idle_minutes_to_zero_under_clock_skew() {
        let (sandbox, machine) = tracker();
        let created = machine.bead(["create", "Skewed claim"]).unwrap();
        let key = created
            .get("id")
            .and_then(Value::as_str)
            .unwrap()
            .to_owned();
        machine.bead(["claim", &key]);

        let ws = workspace(&machine, sandbox.origin(), &[]);
        let who = actor(&machine);
        let ctx = Context::new(&ws, &who, OutputMode::Json);
        let outcome = claims(&ctx, 0.0).expect("claims succeeds");
        let listed = outcome
            .result
            .as_ref()
            .and_then(|v| v.get("claims"))
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].get("idle_minutes"), Some(&Value::from(0)));
    }
}
