use beadroll_core::json::{Fields, Value};

use super::{BoardAgent, BoardCommandOutput, OnboardArgs};
use crate::cli::layout::paragraph_lines;
use crate::commands::{Line, Reply, Tone};

pub(crate) const BOARD_SANDBOX_HINT: &str = "Codex and Antigravity sandboxes block outbound \
    network access and writes outside the workspace (including $BEAD_HOME/.boards/). Allowlist \
    $BEAD_HOME (default ~/.local/state/beadroll) for local board writes and cursors; if only \
    outbound network is blocked, use --local for reads and --offline for writes inside the \
    sandbox and run `bead board sync` outside the sandbox (if $BEAD_HOME is read-only, use \
    `read --local`, `pending --local`, or `inbox --local --peek` and run writes/syncs outside \
    the sandbox).";

const CODEX_SANDBOX_HINT: &str = "Codex sandbox: outbound network and writes outside the \
    workspace ($BEAD_HOME/.boards/) are blocked by default. Allowlist $BEAD_HOME (default \
    ~/.local/state/beadroll) for local writes and cursors; if only network is blocked, pass \
    --local on reads and --offline on writes inside the sandbox and run `bead board sync` \
    outside the sandbox (when $BEAD_HOME is read-only, use `read --local`, `pending --local`, \
    or `inbox --local --peek` and run writes/syncs outside the sandbox).";

const ANTIGRAVITY_SANDBOX_HINT: &str = "Antigravity sandbox: outbound network and writes outside \
    the workspace ($BEAD_HOME/.boards/) are blocked by default. Allowlist $BEAD_HOME (default \
    ~/.local/state/beadroll) for local writes and cursors and run network syncs with sandbox \
    bypass; if only network is blocked, pass --local on reads and --offline on writes inside the \
    sandbox and run `bead board sync` outside the sandbox (when $BEAD_HOME is read-only, use \
    `read --local`, `pending --local`, or `inbox --local --peek` and run writes/syncs outside \
    the sandbox).";

const CLAUDE_SNIPPET: &str = r#"{
  "hooks": {
    "UserPromptSubmit": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "bead board hook claude"
          }
        ]
      }
    ]
  }
}"#;

const CODEX_SNIPPET: &str = r#"{
  "hooks": {
    "UserPromptSubmit": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "bead board hook codex"
          }
        ]
      }
    ]
  }
}"#;

const CURSOR_SNIPPET: &str = r#"{
  "version": 1,
  "hooks": {
    "sessionStart": [
      {
        "command": "bead board hook cursor"
      }
    ]
  }
}"#;

const ANTIGRAVITY_SNIPPET: &str = r#"{
  "bead-board": {
    "PreInvocation": [
      {
        "type": "command",
        "command": "bead board hook antigravity",
        "timeout": 10
      }
    ]
  }
}"#;

struct AgentGuide {
    agent: BoardAgent,
    title: &'static str,
    config_path: &'static str,
    hook_command: &'static str,
    snippet: &'static str,
    sandbox_hint: Option<&'static str>,
}

fn guide_for(agent: BoardAgent) -> AgentGuide {
    match agent {
        BoardAgent::Claude => AgentGuide {
            agent,
            title: "Claude Code",
            config_path: "~/.claude/settings.json",
            hook_command: "bead board hook claude",
            snippet: CLAUDE_SNIPPET,
            sandbox_hint: None,
        },
        BoardAgent::Codex => AgentGuide {
            agent,
            title: "Codex",
            config_path: "~/.codex/hooks.json",
            hook_command: "bead board hook codex",
            snippet: CODEX_SNIPPET,
            sandbox_hint: Some(CODEX_SANDBOX_HINT),
        },
        BoardAgent::Cursor => AgentGuide {
            agent,
            title: "Cursor",
            config_path: "~/.cursor/hooks.json",
            hook_command: "bead board hook cursor",
            snippet: CURSOR_SNIPPET,
            sandbox_hint: None,
        },
        BoardAgent::Antigravity => AgentGuide {
            agent,
            title: "Antigravity",
            config_path: "~/.gemini/config/hooks.json",
            hook_command: "bead board hook antigravity",
            snippet: ANTIGRAVITY_SNIPPET,
            sandbox_hint: Some(ANTIGRAVITY_SANDBOX_HINT),
        },
    }
}

fn snippet_lines(lines: &mut Vec<Line>, snippet: &str, width: Option<usize>) {
    // Only reflow JSON whitespace. A hook command must stay inside one string literal.
    let columns = width.unwrap_or(usize::MAX);
    let mut emit = |text: &str, indent: usize| {
        let indent = indent.min(columns.saturating_sub(text.len()));
        lines.push(Line::toned(Tone::Verbatim, format!("{:indent$}{text}", "")));
    };
    for line in snippet.lines() {
        let content = line.trim_start();
        let indent = line.len() - content.len();
        if line.len() > columns
            && let Some((key, value)) = content.split_once(": ")
        {
            emit(&format!("{key}:"), indent);
            emit(value, indent + 2);
        } else {
            emit(content, indent);
        }
    }
}

pub(crate) fn onboard(args: OnboardArgs, width: Option<usize>) -> BoardCommandOutput {
    let selected: Vec<BoardAgent> = match args.agent {
        Some(agent) => vec![agent],
        None => BoardAgent::ALL.to_vec(),
    };
    let guides: Vec<AgentGuide> = selected.into_iter().map(guide_for).collect();

    let mut agent_values = Vec::with_capacity(guides.len());
    let mut lines = vec![Line::toned(Tone::Heading, "Board onboarding")];
    lines.extend(paragraph_lines(
        "These hands-off snippets leave your harness files unchanged. Hooks only pull, never \
         write cursors, and always exit 0. The default timeout is 8s. Start sessions with \
         `bead board prime` and read full messages with `bead board inbox`.",
        width,
    ));

    for guide in &guides {
        let mut entry = Fields::new()
            .with("agent", guide.agent.as_str())
            .with("title", guide.title)
            .with("config_path", guide.config_path)
            .with("hook_command", guide.hook_command)
            .with("snippet", guide.snippet);
        if let Some(hint) = guide.sandbox_hint {
            entry = entry.with("sandbox_hint", hint);
        } else {
            entry = entry.with("sandbox_hint", Value::Null);
        }
        agent_values.push(entry.into_value());

        lines.push(Line::new());
        lines.push(Line::toned(Tone::Strong, guide.title));
        lines.push(Line::toned(Tone::Id, guide.config_path));
        snippet_lines(&mut lines, guide.snippet, width);
        if let Some(hint) = guide.sandbox_hint {
            lines.push(Line::toned(Tone::Warning, "Sandbox hint:"));
            lines.extend(paragraph_lines(hint, width));
        }
    }

    let mut sandbox_hints = Fields::new();
    let include_codex = args.agent.is_none() || args.agent == Some(BoardAgent::Codex);
    let include_antigravity = args.agent.is_none() || args.agent == Some(BoardAgent::Antigravity);
    if include_codex {
        sandbox_hints = sandbox_hints.with("codex", CODEX_SANDBOX_HINT);
    }
    if include_antigravity {
        sandbox_hints = sandbox_hints.with("antigravity", ANTIGRAVITY_SANDBOX_HINT);
    }

    let mut result = Fields::new()
        .with("hands_off", true)
        .with("agents", agent_values);
    if let Some(agent) = args.agent {
        result = result.with("agent", agent.as_str());
    }
    if include_codex || include_antigravity {
        result = result.with("sandbox_hints", sandbox_hints.into_value());
    }
    BoardCommandOutput::ok(Reply::new(result.into_value(), lines))
}
