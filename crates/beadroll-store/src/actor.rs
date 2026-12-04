//! Caller identity from harness environment, with BEAD_* and --actor overrides.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use beadroll_core::json::{Object, Value};
use beadroll_core::state::actor_label;
use beadroll_core::text::{printed_text, repr_str, strip};

use crate::settings::Settings;

/// What one `ps -o ppid=,args= -p PID` gave: its exit status and standard output (decoded leniently),
/// or `None` when `ps` could not be run. The CLI supplies the function that runs it, from `PATH`.
pub(crate) type Ps<'a> = dyn Fn(u32) -> Option<(i32, String)> + 'a;

/// Walks up the process tree from `parent` (the caller's parent process) to the closest coding
/// agent, at most 12 levels: `codex`, `claude`, or `cursor`, or `None`. It settles nested
/// harnesses, where an agent started from another agent's session inherits more than one set of
/// variables.
pub fn nearest_harness(parent: u32, ps: &Ps<'_>) -> Option<&'static str> {
    let mut pid = parent;
    for _ in 0..12 {
        let (status, stdout) = ps(pid)?;
        let line = stdout.trim_matches(beadroll_core::text::is_space);
        if status != 0 || line.is_empty() {
            return None;
        }
        let (parent, args) = line.split_once(' ').unwrap_or((line, ""));
        let words: Vec<&str> = args
            .split(beadroll_core::text::is_space)
            .filter(|w| !w.is_empty())
            .collect();
        // A row without a command ends the process-tree walk.
        let first = words.first().copied()?;
        let command = first.rsplit('/').next().unwrap_or_default();
        if command.starts_with("codex") || first.contains("/codex") {
            return Some("codex");
        }
        if command == "claude" || (command == "node" && args.contains("claude")) {
            return Some("claude");
        }
        if command.starts_with("cursor")
            || command == "Cursor"
            || first.contains("/cursor")
            || first.contains("/Cursor.app/")
            || (command == "node" && args.contains("cursor"))
        {
            return Some("cursor");
        }
        let parent = parent.trim_matches(beadroll_core::text::is_space);
        if parent.is_empty() || !parent.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        match parent.parse::<u32>() {
            Ok(next) if next > 1 => pid = next,
            _ => return None,
        }
    }
    None
}

/// The recorded actor and validity of its text. Invalid UTF-8 bytes prevent writes from being
/// encoded and match no receipt or claim owner. Human-readable labels replace each invalid byte
/// with `?`; the original identity remains distinct from a literal question mark.
#[derive(Clone, Debug, PartialEq)]
pub struct Actor {
    /// `{"agent", "thread"?, "name"?}`, as bead prints it.
    pub value: Value,
    /// Whether its text is valid UTF-8.
    pub writable: bool,
    /// Its members as they were given, byte for byte; `None` when `value` is all there is.
    given: Option<Given>,
}

/// The members of an actor as they were given.
#[derive(Clone, Debug, PartialEq)]
struct Given {
    agent: OsString,
    thread: Option<OsString>,
    name: Option<OsString>,
}

impl Actor {
    /// An actor whose text is valid UTF-8.
    pub fn writable(value: Value) -> Actor {
        Actor {
            value,
            writable: true,
            given: None,
        }
    }

    /// The actor's owner label on `replica`: explicit name, else agent:thread@replica or
    /// agent@replica. Retains the original bytes.
    pub fn label(&self, replica: &str) -> Label {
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
    /// Why this identity cannot be used, when it cannot: one that holds nothing (an agent, thread
    /// or name of spaces alone), or one whose parts would print another identity's label. A label
    /// is `agent:thread@machine`, the machine eight lowercase hex digits, or a name alone, and an
    /// owner is its label: an agent holding `:` or `@`, or a thread holding `@`, splits two ways
    /// (`a:b` with `c` and `a` with `b:c`), and a name ending in `@` and a machine id is a label.
    pub fn problem(&self) -> Option<String> {
        let given = self.given.as_ref()?;
        let blank = |value: &OsStr| strip(&value.to_string_lossy()).is_empty();
        // a name is the whole label: the agent and thread beside it print nothing that could
        // collide, and are read as given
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

    /// Why `name`, an explicit name that is the whole label, cannot be used, when it cannot.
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
    /// The owner labels of this actor's agent on machine `replica` under other threads than its
    /// own: what an earlier or a parallel session of the same agent on this machine holds, which
    /// this one does not ([`Label::is`]). `None` for an actor with a name (`--actor`,
    /// `BEAD_ACTOR`): the name is its whole label on every machine and thread, so what any session
    /// under that name holds is its own already.
    pub fn other_threads(&self, replica: &str) -> Option<OtherThreads> {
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
            machine: replica.to_owned(),
            own: self.label(replica),
        })
    }
}

/// The owner labels of one agent on one machine under every thread but one
/// ([`Actor::other_threads`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherThreads {
    agent: Vec<u8>,
    /// The machine's id.
    machine: String,
    own: Label,
}

/// Who holds a claim, as the claim records it: the owner's label, and the machine, the agent and
/// the thread of the actor that made it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Holder<'a> {
    /// The owner's label: `agent:thread@machine`, or a name the actor gave.
    pub owner: &'a str,
    /// The machine that made the claim.
    pub machine: &'a str,
    /// The agent, as the claim's actor named it; `None` for one that named none.
    pub agent: Option<&'a str>,
    /// The agent's thread; `None` for none.
    pub thread: Option<&'a str>,
}

impl OtherThreads {
    /// The thread `holder` is, `""` for none, when the claim was made by the agent on the machine
    /// under another thread than the actor's own, with no name of its own: its owner is the label
    /// its machine, agent and thread make, `agent@machine` or `agent:THREAD@machine`. `None` for
    /// every other holder: another agent, another machine, a name, the actor itself. What the
    /// claim recorded decides, not how its label reads, so an agent whose name holds a `:` is
    /// never taken for another agent's thread, nor a name shaped like a label for a thread.
    pub fn thread_of<'h>(&self, holder: &Holder<'h>) -> Option<&'h str> {
        if self.own.is(holder.owner) || holder.machine != self.machine {
            return None;
        }
        // an actor naming no agent is `human`'s, as its label says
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

    /// The agent, as bead prints it: a `?` for each byte that is not UTF-8.
    pub fn agent(&self) -> String {
        printed_text(&self.agent)
    }
}

/// Whether `name` ends in `@` and eight lowercase hex digits, as a thread's label ends in its
/// machine's id.
fn ends_in_a_machine(name: &[u8]) -> bool {
    name.len() > 9
        && name[name.len() - 9] == b'@'
        && (name[name.len() - 8..].iter()).all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// An actor label as its original bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label(Vec<u8>);

impl Label {
    /// Whether the journal's UTF-8 owner matches this label. A label containing invalid UTF-8
    /// matches no owner.
    pub fn is(&self, owner: &str) -> bool {
        self.0 == owner.as_bytes()
    }

    /// As bead prints it: a `?` for each byte that is not UTF-8.
    pub fn shown(&self) -> String {
        printed_text(&self.0)
    }

    /// Original label bytes for messages, escaping invalid bytes as `\udcXX` in JSON.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// The caller's actor: `{"agent", "thread"?, "name"?}` in that order. `BEAD_AGENT` (with
/// `BEAD_THREAD`) wins; when more than one harness's session variables are in the environment
/// (Claude Code, Codex, Cursor), the nearest matching harness in the process tree decides
/// (falling back to Codex, then Claude, then Cursor when none is found); otherwise the detected
/// harness, else `human`. `BEAD_THREAD` overrides the thread, and `name` (`--actor`) or
/// `BEAD_ACTOR` names it.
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
    let claude_thread = raw("CLAUDE_CODE_SESSION_ID");
    let codex_thread = raw("CODEX_THREAD_ID").or_else(|| raw("CODEX_SESSION_ID"));
    let cursor_thread = raw("CURSOR_CONVERSATION_ID");
    let (agent, thread): (OsString, Option<OsString>) = if let Some(agent) = raw("BEAD_AGENT") {
        (agent, raw("BEAD_THREAD"))
    } else {
        // Fallback priority when more than one harness is present and the process tree does not
        // decide: Codex, then Claude, then Cursor.
        let mut detected: Vec<(&'static str, Option<OsString>)> = Vec::new();
        if codex_thread.is_some() {
            detected.push(("codex", codex_thread));
        }
        if claude_thread.is_some() || raw("CLAUDECODE").is_some() {
            detected.push(("claude", claude_thread));
        }
        if cursor_thread.is_some() || raw("CURSOR_AGENT").is_some() {
            detected.push(("cursor", cursor_thread));
        }
        let chosen = match detected.len() {
            0 => ("human", None),
            1 => detected.into_iter().next().unwrap_or(("human", None)),
            _ => {
                let index = nearest()
                    .and_then(|agent| detected.iter().position(|(kind, _)| *kind == agent))
                    .unwrap_or(0);
                detected.into_iter().nth(index).unwrap_or(("human", None))
            }
        };
        (OsString::from(chosen.0), chosen.1)
    };
    let thread = raw("BEAD_THREAD").or(thread);
    let mut actor = Object::new();
    actor.insert("agent".into(), Value::from(text(&agent)));
    if let Some(thread) = &thread {
        actor.insert("thread".into(), Value::from(text(thread)));
    }
    let name = name
        .filter(|n| !n.is_empty())
        .map(OsStr::to_os_string)
        .or_else(|| raw("BEAD_ACTOR"));
    if let Some(name) = &name {
        actor.insert("name".into(), Value::from(text(name)));
    }
    Actor {
        value: Value::from(actor),
        writable,
        given: Some(Given {
            agent,
            thread,
            name,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `ps` that answers from a table of `pid -> output`, 1 for anything else.
    fn table(rows: &'static [(u32, &'static str)]) -> impl Fn(u32) -> Option<(i32, String)> {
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
        let ps = table(&[(10, "20 /opt/bin/codex --worker")]);
        assert_eq!(nearest_harness(10, &ps), Some("codex"));
        let ps = table(&[(10, "20 /opt/bin/cursor-agent --worker")]);
        assert_eq!(nearest_harness(10, &ps), Some("cursor"));
        let ps = table(&[(10, "20 /opt/cursor-agent/versions/2026.11/node index.js")]);
        assert_eq!(nearest_harness(10, &ps), Some("cursor"));
        let ps = table(&[(10, "20 /Applications/Cursor.app/Contents/MacOS/Cursor")]);
        assert_eq!(nearest_harness(10, &ps), Some("cursor"));
        let ps = table(&[(10, "20 node /opt/cursor/cli.js")]);
        assert_eq!(nearest_harness(10, &ps), Some("cursor"));
        let ps = table(&[(10, "1 /bin/sh")]);
        assert_eq!(nearest_harness(10, &ps), None);
        assert_eq!(nearest_harness(10, &|_| None), None);
    }

    #[test]
    fn a_row_without_a_command_ends_the_walk() {
        let ps = table(&[(10, "42"), (42, "1 claude")]);
        assert_eq!(nearest_harness(10, &ps), None);
        let ps = table(&[(10, "42 \t "), (42, "1 claude")]);
        assert_eq!(nearest_harness(10, &ps), None);
    }
}
