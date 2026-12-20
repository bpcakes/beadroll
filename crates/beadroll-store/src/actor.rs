mod bounded;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::{Claim, Issue, Provisional, actor_label};
use beadroll_core::text::{is_space, parse_ascii_integer, printed_text, repr_str, strip};

use crate::error::Error;
use crate::settings::Settings;

pub use bounded::{EnvPs, nearest_harness_in_env, nearest_nested_harness, run_ps_in_env};

pub(crate) type Ps<'a> = dyn Fn(u32) -> Option<(i32, String)> + 'a;

pub(crate) enum PsStep {
    Found(&'static str),
    Parent(u32),
    Stop,
}

pub(crate) fn classify_ps_line(status: i32, stdout: &str) -> PsStep {
    let line = strip(stdout);
    if status != 0 || line.is_empty() {
        return PsStep::Stop;
    }
    let (parent, args) = line.split_once(' ').unwrap_or((line, ""));
    let Some(first) = args.split(is_space).find(|word| !word.is_empty()) else {
        return PsStep::Stop;
    };
    let command = first.rsplit('/').next().unwrap_or_default();
    if command.starts_with("codex") || first.contains("/codex") {
        return PsStep::Found("codex");
    }
    if command == "claude" || (command == "node" && args.contains("claude")) {
        return PsStep::Found("claude");
    }
    if command.starts_with("cursor")
        || command == "Cursor"
        || first.contains("/cursor")
        || first.contains("/Cursor.app/")
        || (command == "node" && args.contains("cursor"))
    {
        return PsStep::Found("cursor");
    }
    if command == "agy" {
        return PsStep::Found("antigravity");
    }
    // pid 1 too: in a PID namespace, such as agy's sandbox, pid 1 is the harness itself
    match parse_ascii_integer::<u32>(strip(parent)).filter(|&next| next > 0) {
        Some(next) => PsStep::Parent(next),
        None => PsStep::Stop,
    }
}

pub fn nearest_harness(parent: u32, ps: &Ps<'_>) -> Option<&'static str> {
    walk_harness(parent, |pid| Ok(ps(pid))).ok().flatten()
}

fn walk_harness(
    parent: u32,
    ps: impl Fn(u32) -> Result<Option<(i32, String)>, Error>,
) -> Result<Option<&'static str>, Error> {
    let mut pid = parent;
    for _ in 0..12 {
        let Some((status, stdout)) = ps(pid)? else {
            return Ok(None);
        };
        match classify_ps_line(status, &stdout) {
            PsStep::Found(harness) => return Ok(Some(harness)),
            PsStep::Parent(next) => pid = next,
            PsStep::Stop => return Ok(None),
        }
    }
    Ok(None)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Actor {
    pub value: Value,
    pub writable: bool,
    given: Option<Given>,
}

#[derive(Clone, Debug, PartialEq)]
struct Given {
    agent: OsString,
    thread: Option<OsString>,
    name: Option<OsString>,
}

impl Actor {
    pub fn writable(value: Value) -> Actor {
        Actor {
            value,
            writable: true,
            given: None,
        }
    }

    pub fn label(&self, replica: impl Into<Option<ReplicaId>>) -> Label {
        let replica = replica.into();
        let replica = replica.as_ref().map_or("?", ReplicaId::as_str);
        let Some(given) = &self.given else {
            return Label(actor_label(Some(&self.value), replica).into_bytes());
        };
        let set = |member: &Option<OsString>| member.clone().filter(|m| !m.is_empty());
        if let Some(name) = set(&given.name) {
            return Label(name.into_vec());
        }
        let mut label = given.agent.clone().into_vec();
        if let Some(thread) = set(&given.thread) {
            label.push(b':');
            label.extend_from_slice(thread.as_bytes());
        }
        label.push(b'@');
        label.extend_from_slice(replica.as_bytes());
        Label(label)
    }
}

impl Actor {
    pub fn problem(&self) -> Option<String> {
        let given = self.given.as_ref()?;
        let blank = |value: &OsStr| strip(&value.to_string_lossy()).is_empty();
        if let Some(name) = given.name.as_ref().filter(|name| !name.is_empty()) {
            return Self::name_problem(name);
        }
        if blank(&given.agent) {
            return Some("BEAD_AGENT holds only spaces: name the agent, or unset it".to_owned());
        }
        if given
            .agent
            .as_bytes()
            .iter()
            .any(|b| matches!(b, b':' | b'@'))
        {
            return Some(format!(
                "the agent {} holds ':' or '@', which part an owner's label \
                 (agent:thread@machine): name it without them",
                repr_str(&given.agent.to_string_lossy())
            ));
        }
        if let Some(thread) = &given.thread {
            if blank(thread) {
                return Some("BEAD_THREAD holds only spaces: name the thread, or unset it".into());
            }
            if thread.as_bytes().contains(&b'@') {
                return Some(format!(
                    "the thread {} holds '@', which parts an owner's label from its machine: \
                     name it without one",
                    repr_str(&thread.to_string_lossy())
                ));
            }
        }
        None
    }

    fn name_problem(name: &OsStr) -> Option<String> {
        if strip(&name.to_string_lossy()).is_empty() {
            return Some("--actor or BEAD_ACTOR holds only spaces: give a name".to_owned());
        }
        ends_in_a_machine(name.as_bytes()).then(|| {
            format!(
                "the name {} ends in '@' and a machine id, as another thread's label does: \
                 name the actor otherwise",
                repr_str(&name.to_string_lossy())
            )
        })
    }
}

impl Actor {
    pub fn other_threads(&self, replica: ReplicaId) -> Option<OtherThreads> {
        let member = |key: &str| self.value.get(key).and_then(Value::as_str);
        let (agent, named) = match &self.given {
            Some(given) => (
                given.agent.as_bytes().to_vec(),
                given.name.as_ref().is_some_and(|name| !name.is_empty()),
            ),
            None => (
                member("agent").unwrap_or("human").as_bytes().to_vec(),
                self.value.get("name").is_some_and(Value::truthy),
            ),
        };
        (!named).then(|| OtherThreads {
            agent,
            machine: replica,
            own: self.label(replica),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherThreads {
    agent: Vec<u8>,
    machine: ReplicaId,
    own: Label,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Holder<'a> {
    pub owner: &'a str,
    pub machine: &'a str,
    pub agent: Option<&'a str>,
    pub thread: Option<&'a str>,
}

impl<'a> From<&'a Claim> for Holder<'a> {
    fn from(claim: &'a Claim) -> Self {
        Self {
            owner: &claim.owner,
            machine: &claim.machine,
            agent: claim.agent.as_deref(),
            thread: claim.thread.as_deref(),
        }
    }
}

impl<'a> From<&'a Provisional> for Holder<'a> {
    fn from(offline: &'a Provisional) -> Self {
        Self {
            owner: &offline.owner,
            machine: &offline.machine,
            agent: offline.agent.as_deref(),
            thread: offline.thread.as_deref(),
        }
    }
}

impl OtherThreads {
    pub fn thread_of<'h>(&self, holder: &Holder<'h>) -> Option<&'h str> {
        if self.own.is(holder.owner) || holder.machine != self.machine.as_str() {
            return None;
        }
        let agent = holder.agent.unwrap_or("human");
        if agent.as_bytes() != self.agent.as_slice() {
            return None;
        }
        let thread = holder.thread.filter(|thread| !thread.is_empty());
        let label = match thread {
            Some(thread) => format!("{agent}:{thread}@{}", self.machine),
            None => format!("{agent}@{}", self.machine),
        };
        (holder.owner == label).then_some(thread.unwrap_or(""))
    }

    pub fn agent(&self) -> String {
        printed_text(&self.agent)
    }
}

fn ends_in_a_machine(name: &[u8]) -> bool {
    name.len() > 9
        && name[name.len() - 9] == b'@'
        && ReplicaId::from_bytes(&name[name.len() - 8..]).is_some()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label(Vec<u8>);

impl Label {
    pub fn is(&self, owner: &str) -> bool {
        self.0 == owner.as_bytes()
    }

    pub fn claim_id_on(&self, issue: &Issue) -> Option<EventId> {
        issue
            .claim()
            .filter(|held| self.is(&held.owner))
            .map(|held| held.id)
    }

    pub fn holds_provisionally(&self, issue: &Issue) -> bool {
        issue
            .provisional_claims()
            .iter()
            .any(|held| self.is(&held.owner))
    }

    pub fn shown(&self) -> String {
        printed_text(&self.0)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

type Harness = (&'static str, Option<OsString>);

pub(crate) fn detect_harness_env(settings: &Settings) -> Vec<Harness> {
    let raw = |key: &str| settings.var(key).map(OsStr::to_os_string);
    let claude_thread = raw("CLAUDE_CODE_SESSION_ID");
    let codex_thread = raw("CODEX_THREAD_ID").or_else(|| raw("CODEX_SESSION_ID"));
    let cursor_thread = raw("CURSOR_CONVERSATION_ID");
    let antigravity_conversation = raw("ANTIGRAVITY_CONVERSATION_ID");

    let mut detected = Vec::new();
    if codex_thread.is_some() {
        detected.push(("codex", codex_thread));
    }
    if claude_thread.is_some() || raw("CLAUDECODE").is_some() {
        detected.push(("claude", claude_thread));
    }
    if cursor_thread.is_some() || raw("CURSOR_AGENT").is_some() {
        detected.push(("cursor", cursor_thread));
    }
    if antigravity_conversation.is_some() || raw("ANTIGRAVITY_AGENT").is_some() {
        let root = raw("ANTIGRAVITY_SOURCE_METADATA").and_then(|m| root_conversation(&m));
        detected.push(("antigravity", root.or(antigravity_conversation)));
    }
    detected
}

pub(crate) fn select_harness(
    detected: Vec<Harness>,
    nearest: Option<&'static str>,
) -> Option<Harness> {
    if detected.is_empty() {
        return nearest.map(|agent| (agent, None));
    }
    let index = nearest
        .and_then(|agent| detected.iter().position(|(kind, _)| *kind == agent))
        .unwrap_or(0);
    detected.into_iter().nth(index)
}

/// With more than one harness's variables set, the nearest harness in the process tree decides
/// when it is one of them; otherwise the first in the fallback order Codex, Claude, Cursor,
/// Antigravity does. A harness learned later goes last, so every earlier pair keeps its answer.
pub fn detect_actor(
    settings: &Settings,
    name: Option<&OsStr>,
    nearest: &dyn Fn() -> Option<&'static str>,
) -> Actor {
    let mut writable = true;
    let mut text = |value: &OsStr| -> String {
        writable &= value.to_str().is_some();
        printed_text(value.as_bytes())
    };
    let raw = |key: &str| settings.var(key).map(OsStr::to_os_string);
    let (agent, thread) = if let Some(agent) = raw("BEAD_AGENT") {
        (agent, None)
    } else {
        let detected = detect_harness_env(settings);
        let nearest = if detected.len() > 1 { nearest() } else { None };
        let (agent, thread) = select_harness(detected, nearest).unwrap_or(("human", None));
        (OsString::from(agent), thread)
    };
    let thread = raw("BEAD_THREAD").or(thread);
    let name = name
        .filter(|n| !n.is_empty())
        .map(OsStr::to_os_string)
        .or_else(|| raw("BEAD_ACTOR"));
    let actor = Fields::new()
        .with("agent", text(&agent))
        .with_some("thread", thread.as_deref().map(&mut text))
        .with_some("name", name.as_deref().map(&mut text))
        .into_value();
    Actor {
        value: actor,
        writable,
        given: Some(Given {
            agent,
            thread,
            name,
        }),
    }
}

/// A subagent's metadata names its parent's conversation as the root, so it acts as that thread.
fn root_conversation(metadata: &OsStr) -> Option<OsString> {
    let parsed = beadroll_core::json::parse(metadata.as_bytes()).ok()?;
    let root = parsed.value.get("rootConversationId")?.as_str()?;
    (!strip(root).is_empty()).then(|| OsString::from(root))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: &[(u32, &str)]) -> impl Fn(u32) -> Option<(i32, String)> {
        move |pid| {
            rows.iter()
                .find(|(at, _)| *at == pid)
                .map_or(Some((1, String::new())), |(_, out)| {
                    Some((0, (*out).to_owned()))
                })
        }
    }

    #[test]
    fn the_walk_finds_the_nearest_harness() {
        let ps = table(&[
            (10, "  20 /usr/bin/zsh -l\n"),
            (20, "30 node /opt/claude/cli.js"),
            (30, "1 codex"),
        ]);
        assert_eq!(nearest_harness(10, &ps), Some("claude"));
        for (row, expected) in [
            ("20 /opt/bin/codex --worker", Some("codex")),
            ("20 /opt/bin/cursor-agent --worker", Some("cursor")),
            (
                "20 /opt/cursor-agent/versions/2026.11/node index.js",
                Some("cursor"),
            ),
            (
                "20 /Applications/Cursor.app/Contents/MacOS/Cursor",
                Some("cursor"),
            ),
            ("20 node /opt/cursor/cli.js", Some("cursor")),
            ("20 /opt/bin/agy -p prompt", Some("antigravity")),
            ("1 /bin/sh", None),
        ] {
            assert_eq!(nearest_harness(10, &table(&[(10, row)])), expected, "{row}");
        }
        assert_eq!(nearest_harness(10, &|_| None), None);
    }

    #[test]
    fn the_walk_looks_at_pid_1_and_stops_there() {
        let ps = table(&[
            (10, "7 /bin/bash -c bead info"),
            (7, "1 /bin/bash"),
            (1, "0 /opt/bin/agy"),
        ]);
        assert_eq!(nearest_harness(10, &ps), Some("antigravity"));
        let asked = std::cell::RefCell::new(Vec::new());
        let rows = table(&[
            (10, "1 /bin/sh"),
            (1, "0 /sbin/init splash"),
            (0, "0 claude"),
        ]);
        let ps = |pid| {
            asked.borrow_mut().push(pid);
            rows(pid)
        };
        assert_eq!(nearest_harness(10, &ps), None);
        assert_eq!(*asked.borrow(), [10, 1]);
    }

    #[test]
    fn a_row_without_a_command_ends_the_walk() {
        for row in ["42", "42 \t "] {
            let rows = [(10, row), (42, "1 claude")];
            assert_eq!(nearest_harness(10, &table(&rows)), None, "{row:?}");
        }
    }
}
