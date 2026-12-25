# beadroll

[![CI](https://github.com/bpcakes/beadroll/actions/workflows/rust.yml/badge.svg)](https://github.com/bpcakes/beadroll/actions/workflows/rust.yml)

An event-sourced issue tracker for coding agents working across Git worktrees,
clones, and machines. beadroll provides the `bead` command: a shared tracker
with remote-confirmed exclusive claims, causal conflict tracking, dependency
graphs, and Beads JSONL import and export.

- Claims are settled by a conditional fast-forward push on your Git remote, so
  two agents across worktrees or machines cannot hold the same task. Offline
  claims stay provisional until synced, and unanswered attempts are confirmed or
  fenced off on the next sync.
- Each machine appends to its own [causal event journal](#how-it-works). Every
  event records which earlier changes its writer had seen, so concurrent edits
  to the same field or status are both kept and flagged until settled, rather
  than overwritten by a machine clock.
- Tracker state lives outside your checkout and syncs through one dedicated Git
  ref (`refs/beads/journal`) using Git plumbing. Every worktree and clone shares
  one store, while your code branches stay free of tracker files, merge
  conflicts, and commits.
- First-class [discussion boards](#boards) (`bead board`) provide a detached,
  cross-repo human-agent control plane synced on `refs/beads/board` (Format 2)
  for approvals, blockers, and status threads across projects.
- One Rust binary uses your existing Git remote and credentials, with no server,
  background daemon, or database. Local query caches are checksummed and
  disposable, rebuilding from the journals on any mismatch.

[Install](#install) · [Quick start](#quick-start) · [For agents](#for-agents) ·
[Boards](#boards) · [Coming from Beads](#coming-from-beads) ·
[Performance](#performance) · [How it works](#how-it-works) ·
[Configuration](#configuration) · [Contributing](#contributing)

## Install

Requirements: Linux or macOS, git 2.40+, and [rustup](https://rustup.rs).
beadroll builds from source. From a new checkout:

```sh
git clone https://github.com/bpcakes/beadroll.git
cd beadroll
cargo install --locked --force --path crates/beadroll --root ~/.local
export PATH="$HOME/.local/bin:$PATH"
bead --version
```

Run the install command from the repository root so rustup picks up
[rust-toolchain.toml](rust-toolchain.toml) and installs Rust 1.100.0. The binary
goes in `~/.local/bin`; keep that directory on your `PATH`. To upgrade, pull
the latest source and run the install command again.

<details>
<summary>Install directly from Git without a checkout</summary>

```sh
rustup toolchain install 1.100.0 --profile minimal
cargo +1.100.0 install --locked --force --config net.git-fetch-with-cli=true \
  --git https://github.com/bpcakes/beadroll.git beadroll --root ~/.local
```

The explicit toolchain is required because `cargo install --git` does not
read the repository's toolchain file. Add `~/.local/bin` to your `PATH` as above.

</details>

## Quick start

In a Git repository whose `origin` you can push to, initialize a tracker once:

```sh
cd your-project
bead init --prefix app
bead prime
bead create "Fix the rate limiter after a restart" -t bug -p 1
```

`init` publishes the tracker to `refs/beads/journal` on `origin`. It writes
no files in your checkout and makes no commits on your code branches. The
origin URL identifies the tracker across worktrees, clones, and machines.

Use the issue ID printed by `create` in place of `app-zs43` below:

```sh
bead ready
bead claim app-zs43
bead comments add app-zs43 "The counter resets before the first tick."
# Make and verify the fix, then record the outcome.
bead close app-zs43 -r "The counter now survives a restart."
bead show app-zs43
```

A confirmed claim belongs to its owner until release, close, takeover, or explicit reclaim.
Other agents cannot claim it, and `bead ready` excludes it while held.

`bead claim --next` does `ready`, `claim`, and `show` in one command: it claims
the first ready issue as the remote has it now, passing over any that another
agent claimed since your last sync or whose branch work has already merged into
the default branch, and prints the issue in full.

On another machine, run these commands in any clone of the same repository:

```sh
bead sync
bead ready
```

Writes publish automatically. With `--offline`, or when the remote does not
answer, changes remain local and bead reports what is unpublished. Run
`bead sync` to publish them and fetch other machines' work. It also names any
offline claim of yours that lost to another holder. Reads such as
`ready`, `show`, and `list` use local state and never contact the network;
sync first when you need the latest changes.

## Common commands

| Task | Command |
|---|---|
| Find available work | `bead ready`, `bead ready EPIC --sort leverage`, `--uncontested`, `--include-excluded` |
| Take the next available issue | `bead claim --next [EPIC]`, with `--sort leverage`, `--context`, or filters (`-t`, `-l`, `--label-any`, `--exclude-label`, `-p`, `--max-priority`, `--include-excluded`) |
| Inspect an issue and its context | `bead show ID`, `bead context ID`, `bead log ID [-v]` |
| View hierarchy, health, and blockers | `bead tree [ID]`, `bead stats [ID]`, `bead blocked [ID] [--bottlenecks]`, `bead dep tree ID` |
| List or search issues | `bead list` (`--mine`, `--unclaimed`, `--subtree`, `--conflicted`, `--offset`, `--sort`, `-l`, `--label-any`, `--exclude-label`), `bead search "query" [--snippets]` |
| Count matching issues | `bead count [FILTERS...] [--by FIELD]`, for example `bead count --subtree ID --all --by status` |
| Manage exclusive dimension labels | `bead set-state ID dim=value [-r REASON]`, `bead set-state ID dim=`, `bead lint` |
| See who is working on what | `bead claims` |
| Find open issues referenced by merged commits | `bead landed [--since DATE] [--limit N] [--match-short]` |
| Find inactive issues | `bead stale --days 14` |
| Preview abandoned claims | `bead reclaim --landed --idle 7d -r "merged and inactive"` |
| Hand back or settle conflicts | `bead release ID -r "why"`, `bead conflicts`, `bead resolve ID`, `bead close --recursive ID` |
| Create a child task | `bead create "Title" --parent ID` |
| File a follow-up once per live reference | `bead create "Title" --external-ref KEY --if-absent` |
| Link and close an issue | `bead duplicate ID --of CANON`, `bead supersede OLD --with NEW` |
| Catch up on changes | `bead sync`, `bead diff --since CURSOR`, `bead recap` |
| Inspect the store, schema, and machines | `bead info`, `bead machines`, `bead schema --json` |
| Read the whole tracker at once, for a program | `bead snapshot --json` |

Run `bead` for the command overview, `bead help COMMAND` for usage and options,
and `bead schema --json` for machine-readable command and error schemas. Add
`--json` for machine-readable output and `--fields a,b` to project JSON fields.

`bead comments ID` and `bead dep ID` list what is recorded. To write, use
`bead comments add ID "a note"` or `bead dep add A B` (A depends on B).
Extra text or issue IDs without `add` are errors.

For recurring reports, give each problem a stable reference. For example,
`bead create "Repair failing build" --external-ref ci:build --if-absent`
returns the live issue with that exact reference, leaving it unchanged.
The check and creation share the local store lock. Settled closed and deleted
issues free the reference for reuse, and `--if-absent` cannot be combined with
`--status closed`. On a match, `--json` includes `"existing": true` and
`--silent` prints just the ID. A match never triggers a push.

Sync first to include other machines' work. If two machines file the same
reference before exchanging changes, both issues survive. Subsequent
`--if-absent` calls return the lexicographically smallest live ID.
`bead lint` reports each other ID with the shared reference and the selected
ID (`kind` is `duplicate_external_ref` in JSON, with `external_ref` and
`duplicate_of`).

Use `bead duplicate ID --of CANON` to close ID and record that it duplicates
CANON. Use `bead supersede OLD --with NEW` to close OLD and record that NEW
supersedes OLD. When a remote is configured, each command coordinates online
(requiring a reachable remote unless `--offline`), publishes the non-blocking
link and closure atomically, reports newly unblocked work, and uses the other
issue's ID in the close reason unless you supply `-r REASON`. A foreign claim on the issue being closed
requires `--force`; a claim on CANON or NEW is left intact. Closed CANON or NEW
issues are allowed, running on an already-closed issue records the link if it is
missing, and with `--offline` a concurrent remote takeover can leave the link
active while replay ignores the close.

`bead ready` prints the first 50 issues and says how many it left out. Use
`--limit 0` to print them all. With `--json` it returns every ready issue
unless you pass `--limit`.

Label filters (`-l` / `--label` for AND, `--label-any` for OR, and
`--exclude-label` to skip) work across `list`, `count`, `ready`, `search`, and
`claim --next`. Each accepts comma-separated or repeated values and supports
`*` and `?` wildcards (for example, `--exclude-label 'waiting:*'`).

`bead count` uses the same filters as `bead list` and counts every match
before pagination. Both skip deferred, closed and deleted issues by default.
Use `--deferred` to include deferred work or `--all` for every status. The
command reads the local outline without loading issue bodies or comments.
It prints a single number, or `{"count": 3}` with `--json`.

Group by `status`, `label`, `type`, `priority` (P0 through P4) or `assignee`
with `--by`. For example, `bead count -l 'waiting:*' --by label --json`
counts each matching issue once in the total and once under **each** of its
labels, including labels outside `waiting:*`. Group counts can therefore add
up to more than the total.

Grouped output starts with the total and lists groups in ascending key order.
JSON adds a `groups` array of `{"key": "waiting:review", "count": 2}` objects,
empty when nothing matches. Issues without a label or assignee group first
under `(unlabeled)` or `(unassigned)`, with a `null` key in JSON.

Use `bead set-state ID dim=value [-r REASON]` to manage exclusive `dim:value`
labels (or `dim=` to clear the dimension): it emits `label_remove` for seen
`dim:*` labels, `label_add` for `dim:value`, and an optional comment in one
transaction and one publish without overwriting concurrent unrelated labels.
Concurrent `set-state` writes to different values of the same dimension keep
both labels on replay; `bead lint` surfaces multi-value dimension drift (scoped
by `exclusive_dimensions` when configured in `.beadroll.json`) and, when
`lint_closed_dimensions` is configured, dimension labels left on closed issues.

`bead recap` works from any directory and reads all local trackers without
syncing. The first recap shows the last 24 hours. Terminal output marks
activity as seen; pipes, files, and `--json` only read it unless you pass
`--advance`.

## For agents

Add the workflow to your repository's agent instructions:

```sh
bead onboard >> AGENTS.md
```

Use `CLAUDE.md` instead if that is where your agent reads instructions. Fill
in the project specifics at the end of the generated block. Each agent then
starts a session with `bead prime`, which reports its identity, held issues,
workflow, and error codes.

bead detects Claude Code, Codex, Cursor, and Antigravity CLI (`agy`) session
identities from their environments. A claim belongs to the agent thread that
made it, so a new session holds nothing. An Antigravity subagent acts as its
parent conversation's thread, as a Claude Code subagent does. `bead prime`
names the issues other threads of the same agent hold on this machine, with
their branch and how long each thread has been idle. To continue your own work
in a new session:

```sh
bead takeover ID -r "same task, new session"
```

`bead prime`, `bead ready`, and `bead claims` also check local Git history
against the default branch: `prime` and `ready` flag open issues whose branch
work a merge commit has brought in (with `claim --next` skipping them), and
`claims` reports whether each active claim's branch has landed, is ahead, or is
not local. These checks ask only local refs and leave out work that was
fast-forwarded, rebased, or squashed, which cannot be told apart from the
default branch's own commits.

Use `--actor NAME` or `BEAD_ACTOR` for an explicit identity. Verify who owns a
task before taking it over. Claims never expire automatically.

### Reviewing references in merged commits

Run `bead landed` to find `open` and `in_progress` issues mentioned on the
default branch, even when the owner claimed the issue on that branch and
never ran bead on the feature branch.

```sh
bead landed --since 2026-10-01 --limit 20
bead landed --match-short --json
```

The command reads the local issue outline and up to 2,000 first-parent
commits from the local and remote-tracking refs for the default branch.
It never fetches. It looks for full keys such as `app-zs43` or `app-zs43.1`
(matching all keys in the tracker, ASCII case-insensitively) in first-parent
commit subjects and bodies, including merge and squash messages; individual
commits inside a non-squashed merged branch are not scanned separately.
`--match-short` also recognizes a short ID followed by a hyphen and a
description in the last component of a merged branch name, as in
`Merge pull request #42 from team/fix/zs43-retry`,
`Merge branch 'fix/zs43-retry'`, or
`Merge remote-tracking branch 'origin/fix/zs43-retry'`. The ID before any
child number must have at least four ASCII letters or digits, including at
least one letter.

Each issue appears once, with its first match walking back from the tips.
Issues in the same commit are sorted by key. `--since` includes the given
ISO date or timestamp (UTC by default). `--limit` caps the number of issues
shown and defaults to 0 for all matches in the window. JSON includes
`commits_scanned`, `history_incomplete`, `history_truncated`, `count`,
`total`, `has_more`, and `issues` (plus `default_branch` when a local
default branch exists), with `commit`, `commit_date`, `subject`, and
`match_kind` (`full_key` or `branch_name`) on each issue. When a match
resolves through a renumbered or case-colliding key, `matched_key` records
the referenced key, and `ambiguous` is set when more than one issue could
match. `history_incomplete` flags shallow or missing local history, and
`history_truncated` flags when more than 2,000 first-parent commits exist
within the requested range.

A reference can mention work that remains to be done. Verify the acceptance
criteria before using `bead close`. The report never changes an issue.

### Returning abandoned claims to the queue

`bead stale --days N` lists local `open` and `in_progress` issues whose last
update was at least N full days ago, oldest first. It reads the local issue
outline. Its JSON result includes `count` and `issues`, with `updated_at` and
`idle_days` on each issue. A holder can be active elsewhere even when an issue
is stale.

After verifying that a session has ended, use `bead reclaim` to return its
confirmed claims to `open`. Use `bead release` for your own claims. For the
last command below, set `owner` to the exact `owner` string for the issue
from `bead claims --json`.

```sh
bead claims --json
bead reclaim --landed --idle 7d -r "merged and inactive"
bead reclaim app-zs43 --expect-owner "$owner" -r "confirmed the session ended"
```

**IDs apply immediately** unless you pass `--dry-run`. Without
IDs, supply a filter. Filter-only commands preview the selection unless you
add `--apply`. Every invocation needs a reason and a reachable coordination
remote. Previews fetch the journal without publishing. Applying a selection
returns all matching issues to the queue in one conditional push and restores
their previous assignees. If you also hold a provisional claim on an issue,
filters skip it and an explicit ID requires you to release your provisional
claim first.

Reclaim keeps the holder's recorded work tip. When location capture is
enabled, it can record a later branch tip that Git verifies has landed.
A handoff comment by the operator leaves that work tip intact.

- `--landed` and `--not-local` use the local Git checks from `bead claims`.
  `--landed` skips branches with unmerged commits ahead of the default branch.
  Giving both matches either status. A branch missing here may still be
  active on another machine.
- `--idle 30m`, `--idle 12h`, or `--idle 7d` requires at least that much time
  since the holder's last activity anywhere in this tracker. Both `claims`
  and `reclaim` count activity under the same explicit `--actor` name across
  machines and threads. Filters narrow any IDs you supply. JSON reports
  `dry_run`, `count`, and `issues`.
- `--expect-owner OWNER` works with `takeover`, `reclaim`, `close`, `reopen`,
  and `delete`. On `duplicate` and `supersede` it checks the issue being closed.
  An absent or different confirmed owner fails the batch with
  `EXPECTATION_MISMATCH`, even with `--force`. Matching the owner leaves the
  usual permission checks in place. Online commands check again if the remote
  changes during the push. With `--offline`, status changes check only the
  locally known owner. Takeover and reclaim refuse `--offline`.

After a successful reclaim, repeating the command by ID acts on whoever now
holds the issue. Use `--expect-owner` to protect a new holder from a repeat.

### Scripting

For automation, use `--json` (with optional `--fields` projection) and inspect
structured error codes such as `ALREADY_CLAIMED`; error documents include `code`,
`message`, `retryable`, `hint`, and optional `details`. `bead prime [--sync]
[--compact] --json` returns the full session briefing (current branch matches,
active peers, anomalies, epics, top ready items, and a causal `cursor` for `bead
diff --since CURSOR`), and `bead schema --json` exports the full command,
argument, and error-code schema. Issue objects returned by commands such as
`create`, `show`, `list`, and `ready` include both the display key (`id`) and
the permanent `uid` (commands that accept `--fields`, such as `show`, `list`,
`ready`, `search`, and `claim`, return only the requested fields; `create
--silent --json` omits `uid`, and non-issue rows such as `dep list --json` have
no `uid`); pass `--by-uid` to resolve every issue argument on a command strictly
by UID rather than key, even if a key is renumbered after sync. If a write
succeeds but bead cannot count unpublished events, the result stays on stdout
and a warning goes to stderr (`{"warning": {"code", "message"}}` under `--json`).
Do not repeat a successful write because of that warning; follow its repair
instructions.

The top level of a `--json` answer depends on the command:

- **An array:** `ready`, `search`, `blocked`, `log`, `machines`, `comments ID`
  and `show`, and the commands that change issues by ID (`claim`, `update`,
  `close`, `reopen`, `delete` and `release`), with one item per issue.
- **An object:** the other commands. Those that list things keep the array under
  a key, such as `issues` for `list`, `stale` and `landed`, `claims` for `claims`
  and `findings` for `lint`. `create` answers with the new issue itself.

A bare array cannot say that a limit cut it short. `log` returns the last 30
events unless you pass `--limit 0`.

A program that shows a tracker reads it with `bead snapshot --json`: what
`bead info` says of where it lives and syncs, the journal's `frontier`, and
every issue as `bead show` details it (without the checkout-derived `merged`
status on closed issues), each with a `uid` that stays with the issue when a
sync renames its key. It is one read of the journal. A program polling
`bead info --json` between snapshots should check the store identity
(`workspace`, `path`, `machine`), the journal state (`frontier`, `events`,
`waiting_events`, `pending_ownership`, `integrity`), the tracker metadata
(`remote_id`, `ref`, `name`, `last_sync`), and the optional `unpublished` count
(treating its appearance, change, or disappearance as a change). To guard against
the checkout switching to another configured remote or ref before syncing, it
passes `bead sync --expect-remote REMOTE_ID --expect-ref REF` using the
snapshot's opaque `remote_id` (which omits query credentials, works for
non-UTF-8 paths, and binds relative local paths to the checkout's resolved
destination; plain URLs are also accepted for literal byte comparison, so use
`remote_id` to guard a relative remote across checkouts) and `ref`: if the
checkout's configured remote URL or ref has changed (or the remote was removed),
the sync is refused with `EXPECTATION_MISMATCH` and nothing is exchanged
(configuration errors such as a conflicting `.beadroll.json` still report
`CONFIG` first). (Git transport rewrites such as `url.*.insteadOf` still apply
when Git connects.)

### Under Antigravity's sandbox

`agy` runs an agent's commands in a sandbox in auto mode, its default, and with
`--sandbox`. Tried with agy 1.5.23 and 1.5.25 in print mode on Linux:

- Inside the sandbox `~` is read-only, so bead cannot write its default store
  and fails with `Read-only file system` and the store's path (an `IO` error).
  A `write_file` allow rule naming the store's absolute path, passed for one
  session with `agy --settings`, makes it writable there; Antigravity's docs
  keep rules for every session in `~/.gemini/antigravity-cli/settings.json`:

  ```json
  {"permissions": {"allow": ["write_file(/home/<name>/.local/state/beadroll)"]}}
  ```

- The sandbox has no network and no SSH agent, so a remote over SSH cannot be
  reached from it. A write such as `bead create` or `bead comments add` is
  recorded locally and reported as not yet published (`REMOTE_UNREACHABLE`);
  run `bead sync` outside the sandbox to publish it. A command that changes who
  holds an issue (`claim`, `claim --next`, `takeover`, `reclaim`, `release`, or an
  `update` that claims) needs the remote. It fails with `REMOTE_UNREACHABLE`
  and records nothing, and an `--offline` claim is provisional, never
  exclusive. Take and hand back issues from outside the sandbox.

Taken from the Sandbox and Permissions pages of
[Antigravity's docs](https://antigravity.google/docs), not tried: a
`command(bead)` allow rule lets bead run without an approval prompt, inside or
outside the sandbox, and business and enterprise accounts use an
`unsandboxed(bead)` rule to run it outside instead.

## Boards

`bead board` is a detached, cross-repo human-agent control plane synced through
a dedicated Git ref (`refs/beads/board`, Format 2) and stored locally under
`$BEAD_HOME/.boards/`. Unlike a project tracker, a board does not belong to any
single checkout: an orchestrator or coding agent in one repository can ask for a
decision or approval, and a human or peer agent can answer from any directory
without switching into individual sessions.

### Board quick start

Initialize a board once on a shared Git remote, or join an existing one on each
machine:

```sh
# On the first machine:
bead board init --remote git@example.com:team/board.git --alias company --handle georg

# On another machine:
bead board join git@example.com:team/board.git --alias company --handle anna
```

Both `board init` and `board join` accept a remote as a positional argument or
with `--remote URL`. Use one form per invocation.

Post a thread requesting action, check what is waiting on you or unread, reply,
and resolve when done. In human mode `post` and `reply` print just the new
thread or message ID on stdout. Repeat `--ask` or use `--ask georg,anna`.

```sh
thread=$(bead board post --board company --as orch-alpha alpha/decisions \
  "Ship the release?" --kind approval --ask georg --ask anna)

bead board pending --as georg --all-boards --kind approval   # alias: queue
bead board inbox --as georg --all-boards
bead board read --board company "$thread"

bead board reply --board company --as georg "$thread" "Approved"
bead board reply --board company --as anna "$thread" "Approved"
# Once every requested handle answers, the thread returns to orch-alpha:
bead board pending --board company --as orch-alpha
bead board resolve --board company --as orch-alpha "$thread" "Shipped"
```

For `resolve`, `reopen`, `archive` and `retract`, you can pass the reason as
a positional argument or use `-r TEXT` or `--reason TEXT`.

### Offering choices

Use `--option KEY=LABEL` on a post or reply to offer two to nine choices.
The author can suggest one with `--recommend KEY`. A suggestion never records
an answer or changes who is awaiting a response.

```sh
bead board post release "Send the preview build?" --as alice --ask bob \
  --kind decision --option send="Send preview" --option hold="Wait for QA" \
  --recommend hold
```

Give each choice a unique key matching `[a-z][a-z0-9_-]{0,31}`. Labels can
contain up to 512 UTF-8 bytes. A label such as `Notify @all` sends no mention.
Readers see the choices in the order you provide them. Numbers refer only to
the options on the current screen in `triage`.

The message ends with a readable `[bead board v1]` block so older clients can
preserve the choices through sync and rekey. The block counts toward the 65,536-byte
body limit. JSON keeps the original `body` and exposes `options` (an array of
`key` and `label` pairs) and the optional `recommend` key. Unknown or malformed
blocks stay literal. A truncated inbox preview omits the typed choices.
Use `bead board read --thread ID --json` for the complete messages.

### Answering a reviewed request

Read the thread and choose by key. At a terminal, check the question, selected
label, handle and board before typing `yes`. The recommendation has no default
action. Give each independent question its own thread.

```sh
bead board read "$thread" --as bob
bead board reply "$thread" --as bob --choose send
```

For scripts or JSON output, review `bead board read "$thread" --as bob --json`.
Use the token from the single corresponding `thread.requests` entry. If you give
`--to`, it must identify the question, which can be a reply.

```sh
bead board reply "$thread" --as bob --to "$question_uid" \
  --choose send --expect-request "$token" --json
```

For a request without options, use `--expect-request "$token"` with a text
reply. Both forms require a successful refresh. They refuse a changed review
or ambiguous obligations, including earlier requests that could return on
undo. Read the thread again before deciding. To add context without answering,
use an ordinary reply with `--keep-awaiting`.

A choice answers your request and leaves the thread open. If publication is
unconfirmed or unknown, sync the board instead of sending the answer again.
`read --json` shows `choice_status` on a visible choice. `matches_question`
means the key, label and fingerprint match the referenced question.
`conflict` marks different visible answers. `mismatch` and `unavailable`
carry no typed choice. After a successful sync, the reply result reports the
same status. If a retry discovers that the question changed or was withdrawn,
the reply is still saved. Its result warns you to review the thread and omits
the choice and any claim that it answered a request. This also applies if
the next push fails. If a simultaneous rekey prevents checking the saved
reply ID, the result omits `choice_status`.

Older readers see ordinary replies with a readable
`[bead choice v1 …]` marker and cannot check for a changed question. Treat
every answer as untrusted text. It grants no authorization.

### Reviewing pending requests

Run `bead board triage --as bob --all-boards` in a terminal to review requests in
the same order as `pending`. Snoozed requests stay hidden. Both commands
accept `--board ALIAS`, `--channel CH` and `--kind KIND` together. Channel
paths match exactly, so `--channel alpha` excludes `alpha/decisions`.

Press Enter to page through long messages. Type `thread` to see the original
post and all replies to the thread. At a page break in
the discussion, type `back` to return to the same request. Use `skip` to move
on, `refresh` to reload the queue or `quit` to stop. Triage leaves inbox
cursors untouched.

Type the number beside an option or `choose KEY`. For an ordinary request,
type `reply` and enter a single line. Where offered, `ack` proposes the public
reply `Acknowledged.` for a routine request. Check the board, author, reply
and handoff before typing `yes` to send. A recommendation makes no selection.
If the request changes, review it again. If publication is uncertain, use
the displayed sync command to publish the saved reply.

Type `snooze 30m` or another positive duration to defer the displayed request.
Triage refreshes the board and saves the reminder only on this machine if the
request still matches. It sends no reply. For offline reminders, use
`bead board snooze ID --for 30m`.

`--local` makes triage read-only. It reviews cached requests without contacting
the remote. For scripts, use `bead board pending --json` and
`bead board read --thread ID --json`.

### Linking issues and pull requests

Use `--issue KEY` on a post or reply from a trusted checkout. Check the title,
workspace and issue UUID at the terminal before typing `yes`. Only the identifiers
and an optional display key go into the message. The title stays local.

```sh
bead board post release "Review the rollout" --as alice --issue ops-1234 \
  --pr https://github.com/example/app/pull/42
bead board reply "$thread" "Also affects billing" --as alice \
  --issue-ref "$workspace/$uid"
bead board read "$thread" --resolve-links
```

A key can pass to another issue during sync. For scripts, JSON output, copied or
historical keys, use `--issue-ref WORKSPACE/UID`. Obtain `workspace` from
`bead info --json` in the source checkout and `uid` from the original creation
result or a verified `bead show ID --json` record. An explicit pair works
outside a checkout and is stored without verification. For a local-only tracker,
the workspace ID is derived from a private checkout path. Share that identifier
only if you intend to. The interactive shortcut rejects these IDs.

Repeat these flags for up to 16 different links. Use a full HTTPS URL ending in
`/OWNER/REPO/pull/NUMBER`, without credentials, a query or a fragment.
Links survive as message text and appear in `links` on complete JSON messages.
`read --resolve-links` checks only the matching local workspace and exact UID.
Treat the optional `key_when_posted` label as untrusted history. Use the workspace
and UID for identity. Resolution reports the current key in `current_id`
or marks the issue missing, deleted, unavailable or in a different workspace.
Bead never follows a link over the network, updates an issue or infers whether
a pull request merged.

### Everyday board commands

| Task | Command |
|---|---|
| See what awaits your response or is unread | `bead board pending [--all-boards] [--channel CH] [--kind KIND]` (alias `queue`), `bead board inbox [--all-boards] [--mine] [--peek] [--limit N]` |
| Review and answer requests interactively | `bead board triage [--all-boards] [--channel CH] [--kind KIND] [--local]` |
| Defer a reminder locally | `bead board snooze ID (--for DURATION \| --clear)` (alias `defer`), `bead board pending --snoozed` |
| Read channels and threads | `bead board channels [--all]`, `bead board read [TARGET \| --channel CH \| --thread ID] [--all]` |
| Find posts and replies | `bead board search [TEXT] [--issue KEY \| --issue-ref WORKSPACE/UID \| --pr URL] [--all-boards] [--all]` |
| Open, reply, hand off, or escalate | `bead board post CHANNEL (TEXT \| --file FILE) [--kind KIND] [--ask HANDLE]...`, `bead board reply ID (TEXT \| --file FILE \| --choose KEY) [--expect-request TOKEN] [--expect-read] [--to MSG_ID] [--ask HANDLE]... [--keep-awaiting \| --clear-awaiting]`, `bead board ask ID (HANDLE... \| --clear)`, `bead board escalate ID [--kind KIND]` |
| Send a receipt for a routine handoff | `bead board ack ID [--expect-request TOKEN]` |
| Close, reopen, or hide messages | `bead board resolve ID [REASON]`, `bead board reopen ID [REASON]`, `bead board archive ID [REASON]`, `bead board retract MSG_ID [REASON] [--undo] [--force]` |
| Wait or stream live updates | `bead board wait [TARGET \| --channel CH \| --thread ID \| --inbox [--mine]] [--all-boards] [--after MSG_ID] [--timeout 30m\|inf] [--interval 15s] [--stream] [--cursor-file PATH]` |
| Check identity, standing, and health | `bead board prime`, `bead board whoami`, `bead board doctor [--all-boards]`, `bead board sync [--all-boards]` |
| Manage boards and agent hooks | `bead board list [--all]`, `bead board config`, `bead board rebind ALIAS NEW_REMOTE`, `bead board rekey`, `bead board leave ALIAS [--forget [--force]]`, `bead board leave --store HASH --forget [--force]`, `bead board onboard [--agent AGENT]` |

- **Board selection and identity:** Pass `--board ALIAS` (or set `BEAD_BOARD`;
  otherwise the saved default alias is used). `pending`, `triage`, `inbox`, `search`, `wait`,
  `sync` and `doctor` accept `--all-boards`. Pass `--as HANDLE` to override your handle for one
  command, or persist a default human handle with `bead board config --handle
  HANDLE` (globally) or `--board ALIAS --handle HANDLE` (per board). Detected
  agent sessions default to `<agent>-<project>` (from `BEAD_PROJECT`,
  `.beadroll.json`, or the checkout) with per-session inbox cursors, whereas
  humans, explicit identities (`--as`, `--actor`, `BEAD_ACTOR`), and
  sessionless agents share handle-based cursors (`bead board whoami` reports
  your resolved handle and ownership mode). On writes, explicit handles still
  record the enclosing agent harness when run inside an agent process tree.
- **Personal inbox scope and unread reply guard:** Pass `--mine` on
  `bead board inbox` or `bead board wait --inbox` to limit delivery to threads
  awaiting you, mentioning you (or `@all`), replying directly to you, or where
  you have participated, leaving general project-channel and elsewhere threads
  unread until a message or request involves you (at which point earlier unseen
  context on that thread is delivered in causal order). Pass `--expect-read` on
  `bead board reply` to refuse sending (`EXPECTATION_MISMATCH`) if the target
  thread still has unread messages or standalone requests in your inbox cursor
  (requires a fresh pull; cannot be combined with `--offline`).
- **Previews and limits.** Human `read` lists and `pending` show up to 120
  terminal columns of the first line. Read a thread for the full text or use
  `--json` for complete list bodies. A list shows the 20 most recently active
  threads by default. A single thread shows all messages in order, starting
  with the oldest even when you pass `--limit N`. Use `--limit 0` for all.
  The inbox has a separate 32 KiB body budget. If the first message exceeds
  it, its preview ends before the first grapheme that would exceed the budget.
  Use `bead board read --thread ID` to see the rest.
- **Read-only pulls, `--local`, and `--offline`:** Read commands (`pending`,
  `inbox`, `read`, `search`, `channels`, `prime`, `wait`) are pull-only and keep read
  cursors strictly local under `$BEAD_HOME/.boards/.../cursors/` so reading
  never pushes. Pass `--local` on reads to inspect cached local state with no
  network access. Pass `--offline` on writes (`post`, `reply`, `ask`,
  `escalate`, `resolve`, `reopen`, `archive`, `retract`) to append locally and
  publish later with `bead board sync`. A successful offline write reports
  `publication: unconfirmed` and an `UNPUBLISHED` warning in JSON mode. Sync
  the board to publish it without repeating the write. When a separate problem
  occurs, the warning uses that problem's code.
- **Streaming and external UIs:** `bead board wait --inbox --stream` writes one
  compact NDJSON line per event (`message`, `await`, `escalate`, `restore`,
  `retract`, `status`) and supports `--cursor-file PATH` (outside `$BEAD_HOME`)
  for private watcher cursors without mutating your interactive inbox cursor.
  Streaming always uses JSON warnings and errors on stderr. On a terminal,
  non-ASCII characters in each event are escaped so the decoded data is unchanged.
  A finite watch exits 1 with `TIMEOUT` when its window ends, even after delivering
  events. Look for `error.details.reason` equal to `wait_timeout` to distinguish
  an idle watch from a transport timeout. Pass `--timeout inf` to keep watching.
  Both `wait` and `hook` accept durations such as `500ms`, `1m30s` and `1d`.
  Hooks have a maximum timeout of 24 hours.
  With `wait --all-boards`, use a channel name such as `general` or specify
  `--channel CH` explicitly when the name looks like a thread ID.
- **Recovery and administration:** `bead board rebind ALIAS NEW_REMOTE` moves a
  joined board to a new remote URL (and optionally updates `--ssh-command` or
  `--clear-ssh-command`) without changing its local store directory; use
  `bead board config --ssh-command CMD` to change only the pinned SSH command.
  `bead board rekey` mints a fresh store replica identity if a copied store or
  foreign fork leaves local events diverged. If `JOURNAL_FORK` names a board
  event whose history differs from what local edits observed, syncing,
  online reads and rekeying stop to protect those edits. Preserve the local
  board store under `$BEAD_HOME/.boards/` and restore the original remote
  history before retrying. `bead board doctor` checks store
  metadata, recovery artifacts, journal chain integrity, clock skew, and
  detached SSH configuration. A completed doctor report exits 0 even if a
  check fails. For scripts, inspect `healthy` in the JSON report. Doctor
  reports whether an SSH command is pinned and masks its value. Inspect the
  command locally with `bead board config --board ALIAS`.
  `doctor --all-boards` returns the overall verdict and per-board reports
  in `boards`. `sync --all-boards` tries each board in alias order and exits
  1 if any fail. In that case the JSON error on stderr lists successful boards
  in `details.boards` and failures in `details.failed`.
- **Configuration scope.** With `BEAD_BOARD` set, supply `--board ALIAS` to
  change a board's handle and SSH settings together. Use separate calls for a
  machine-wide handle and a board-specific SSH command. Leaving your default
  board clears the default. Choose a new one with
  `bead board config --default ALIAS`.
- **Retiring pre-freeze draft boards:** If a machine joined a disposable
  `refs/beads/board-draft` board before Format 2 froze, sync or check it first,
  retire it with `bead board leave ALIAS --forget`, and switch your default to
  the frozen `refs/beads/board` alias (`--default` on `init`/`join`, or
  `bead board config --default ALIAS`).

### Finding board messages

```sh
bead board search "release plan" --all-boards --local
bead board search --issue app-123 --all
bead board search "approved" --pr https://github.com/team/app/pull/42
```

Give literal text, one exact link, or both to match the same message.
Text searches are case-insensitive and cover the full post or reply,
including option labels and links. Each result shows a short excerpt.
Use `--channel CH` and `--kind KIND` to narrow the results. By default
search finds the 20 newest matching messages in open threads across
the selected boards. Pass `--limit 0` for every match and `--all` to include
resolved and archived threads. A retracted message stays hidden, and
retracting a root hides the entire thread from search.

`--issue KEY` looks up the current issue in this checkout's local tracker.
If a key has changed hands, use `--issue-ref WORKSPACE/UID`. Exact filters
match structured links by issue workspace and UID or by full PR URL.
Search never fetches a tracker or PR and leaves inbox cursors untouched.

JSON `matches` include the board alias, `workspace`, `ref_name`, `thread_uid`
and message `uid`. Use `bead board read --board ALIAS --thread UID` with
the thread UID to see the discussion. Search includes local writes.
Sync before sharing identifiers because rekeying can replace unpublished IDs.

### Acknowledging a board request

Run `bead board ack ID --as bob` to send the visible reply `Acknowledged.`
for one routine request. A direct request returns to the requester once
everyone they asked has responded. Acknowledging that automatic return
finishes the handoff. A receipt grants no approval and leaves the thread
open. It does not advance your inbox cursor. An answered standalone ask
stops appearing in the inbox because it is no longer pending.

The command requires a successful pull. It refuses threads with a decision,
approval or structured question in their history, and histories where a
receipt could answer another request after a retraction or undo. Review the
thread with `bead board read ID --as bob`. Use a separate thread for each
independent request or reply with `--keep-awaiting` to leave all requests open.
If a request is pending on a resolved or archived thread, reopen the thread
before acknowledging it.

For scripts, pass the matching `requests[].token` from `pending --json` or
`read --as bob --json` as `--expect-request TOKEN`. A changed request needs
fresh review. If no request remains for your handle, even a repeated
command with the old token returns `changed: false` in JSON without sending
a new receipt. The command can still sync previously saved local writes.
Two replicas acting concurrently can both send receipts. If a receipt is
saved locally but publication is uncertain, use `bead board sync`.

The acknowledgment JSON reports `board`, `author`, `thread_id`, `thread_uid`,
`changed` and `publication`. A new receipt adds its `id` and `uid`, the answered
`request_uid` and `await_answered` (an array with `explicit` or `auto`).
`reply_to_uid` appears when the request came from a message. The receipt
omits the fixed body and the ordinary reply fields `reply_to`, `await_added`
and `await_cleared`.

### Selecting board output

`bead board read --as bob` marks threads awaiting Bob's action with
`[awaiting you]`. On a single thread it identifies the messages or standalone
asks behind the requests. JSON includes `awaiting_you` and `requests`.
Selecting either field without `--as` uses the caller's usual board identity.

`bead board pending --as bob --all-boards --json --fields board,uid,requests`
returns one row per thread. Each request gives the event UID, requester,
handoff (`explicit` or `auto`), time and source `message_uid` (null for a
standalone ask). Use the row's board and thread UID with
`bead board read --board ALIAS --thread UID --as bob --json` to match each
source to the full text in `thread.messages`. Neither command consumes inbox
items. An ordinary reply can answer multiple requests in the thread, even
with `--to`. Use `--keep-awaiting` to leave them pending.

Each request's opaque `token` identifies the reviewed state on this machine.
Review again if the caller or session, thread history, board binding or local
board registry changes. The author’s project also matters. Changing checkouts
or losing access to Git can change the inferred project. Set `BEAD_PROJECT`
to keep it consistent. A token provides no proof of identity or approval.

Use `--fields` with `--json` on `board list`, `channels`, `pending`, `read`, `search` and
`inbox --peek` to choose fields in the order you want. Metadata such as the
result count stays in the response. Inbox projections require `--peek` so
omitting a message body never marks it read. For example, run
`bead board read --as bob --fields id,channel,awaiting_you --json`.
Use `bead schema board` to list commands and `bead schema board read --json`
to see which fields are available on thread summaries and on a single thread.

### Snoozing a board reminder

Run `bead board snooze ID --as bob --for 1h30m` to hide a pending thread
from Bob's queue on this machine. The command uses local board state. It
leaves the shared request, unread items, hooks and watches alone. A changed
request or escalation brings the thread back early. To wake it yourself, run
`bead board snooze ID --as bob --clear`.

`bead board pending --as bob --snoozed` lists just those reminders, with
`snoozed_until` and `snoozed_until_ms` in JSON. The `snoozed` count in
`pending`, `board prime` and `prime` is separate from active requests.
Snoozes follow inbox ownership. Explicit handles share a queue, while
detected agent sessions have their own reminders. Rejoining a retained store
preserves reminders for unchanged requests. Forgetting the store removes them.

Each store holds up to 4,096 reminders in `snoozes.json`. If this file is
unreadable, the queue warns and shows all pending work. Check the file or
move it aside to reset the local reminders for everyone using that store.

### Board onboarding and sandboxes

Run `bead board onboard` (optionally `--agent claude|codex|cursor|antigravity`)
to print hands-off hook configuration snippets and sandbox notes; `onboard`
never edits harness config files for you.

Each snippet invokes `bead board hook <agent>`, which is bounded by one
wall-clock deadline (`8s` default), pull-only (never pushes and never modifies
cursors, though a stale pull refreshes local segments and cache under
`$BEAD_HOME/.boards/`), defaults to `--mine` scope so uninvolved chatter stays
silent (pass `--all` / `-a` to notify on every unread thread), emits at most one
`<= 512`-byte untrusted-metadata notice line (never message bodies), and always
exits `0`. `bead prime` also includes a lock-free local standing summary for any
joined boards.

Inside Codex or Antigravity sandboxes where outbound network and writes outside
the workspace are blocked by default, allowlist `$BEAD_HOME` (default
`~/.local/state/beadroll`) for local board writes and cursors; if only outbound
network is blocked, pass `--local` on reads and `--offline` on writes inside the
sandbox and run `bead board sync` outside it (if `$BEAD_HOME` is read-only, use
`read --local`, `pending --local`, or `inbox --local --peek`).

### Board visibility and secrets

A board is for a trusted internal team. Anyone with Git read access to the board
remote can read every channel, and anyone with push access can write under any
handle. **Never post secrets, API tokens, credentials, or personal data.**
`bead board retract` hides content on clients that apply it, but cannot erase
Git history — rotate exposed secrets and retire the board ref or repository if
history must be purged.

## Coming from Beads

beadroll reads and writes [Beads](https://github.com/steveyegge/beads) JSONL,
including issue IDs, parent-child keys, dependencies, comments, labels,
statuses, and timestamps.

It uses per-machine event journals rather than SQLite or Dolt. Tracker data
moves out of `.beads/` on your code branches into an external store synced on
`refs/beads/journal`, shared across every worktree and clone without a database
or background daemon. Claims become exclusive once confirmed by your Git remote,
and concurrent edits surface as explicit conflicts rather than being resolved by
wall clock or file merges.

1. If changes live only in `br` or `bd`'s database, flush them first (`br sync
   --flush-only` or `bd export`), and merge any branches or worktrees with
   unmerged `.beads/issues.jsonl` edits.
2. Preview the import (which checks every record, infers the shared prefix, and
   warns about unmerged `.beads/issues.jsonl` copies), then run it once on one
   machine:

   ```sh
   bead init --import .beads/issues.jsonl --dry-run
   bead init --import .beads/issues.jsonl
   ```

3. Replace `br`/`bd` instructions in `AGENTS.md` / `CLAUDE.md` with `bead onboard`.
   Other clones and machines simply run `bead sync`.

After migration, `.beads/` is no longer read or updated automatically. Imported
`in_progress` issues arrive without an owner (`bead list --status in_progress`
lists them so someone can `claim` or reopen each). Claims have no Beads
equivalent and export as `in_progress`. To export for `bv` or move back to
Beads:

```sh
bead export -o .beads/issues.jsonl
br sync --import-only
```

Imports containing memory records (`_type: memory`) are rejected. Unimplemented
Beads features include `epic status`, `graph`, saved queries,
templates, and external-project dependencies.

## Performance

**beadroll had the fastest local agent loop** at all three tracker sizes,
both after import and after 1,000 prior loops. Each loop ran five separate
commands to list ready work, claim a task, show it, add a comment, and close it.

| Issues | Prior loops | `bead` 0.2.0 | `br` 0.7.6 | `bd` 1.4.0 |
|---:|---:|---:|---:|---:|
| 250 | 0 | 119 ms | 692 ms | 4.76 s |
| 250 | 1,000 | 126 ms | 651 ms | 5.05 s |
| 2,500 | 0 | 180 ms | 1.71 s | 5.26 s |
| 2,500 | 1,000 | 205 ms | 1.92 s | 5.63 s |
| 25,000 | 0 | 1.37 s | 24.06 s | 22.78 s |
| 25,000 | 1,000 | 1.20 s | 15.23 s | 23.48 s |

These are median wall times over 20 runs after one warm-up. The
[comparison harness](infra/compare.py) imports the same synthetic issues,
rotates the tool order, and checks the ready lists and issue details.
We built `bead` in release mode at
[`50249a2a`](https://github.com/bpcakes/beadroll/commit/50249a2a17c01c72bb3fb00f4fb7e866ed3d3e05).
Each benchmark group ran on four cores of an AMD Ryzen Threadripper 3970X
under Linux. Groups shared the disk, so timings can vary with load.

Writes stayed local. `bead` used `--offline`, so claims were provisional,
and `bd` used embedded Dolt.

With four or eight concurrent agents, `bd` with a persistent Dolt server
had the highest throughput at every size. At 25,000 issues and eight agents,
it completed 1.39 loops per second. `bead` completed 0.48 loops per second
while publishing each write to a local Git remote.

## How it works

### Per-machine causal journals

Each machine appends only to its own event journal under
`~/.local/state/beadroll/<workspace>/events/<machine>/`, fsynced in place and
rotated into numbered segments. Because machines never write to one another's
journal files, syncing journals never produces a text merge conflict. Closing an
issue adds an event; reopening it adds another. `bead log ID` reads the full
history.

Every event records which earlier events its writer had seen. Replay uses that
causal graph rather than wall-clock timestamps, so any two machines with the
same events reconstruct the same issue state, and concurrent edits to the same
field or status are preserved as explicit conflicts instead of being dropped by
last-write-wins.

### Sync and remote-confirmed claims

Worktrees and clones on the same machine share one store, coordinated with
`flock(2)` and no background daemon. Across machines, beadroll syncs through a
private bare repository (`sync.git`) using Git plumbing (`commit-tree` and
conditional fast-forward pushes to `refs/beads/journal` on the coordination
remote, which defaults to `origin`), leaving your checkout's index, branches,
and working tree untouched.

The remote ref acts as a single coordination point for task ownership. A claim
is exclusive only after the remote accepts the fast-forward push; an offline
claim is provisional. Before pushing a claim or ownership change, beadroll
records a local pending attempt and command receipt. If the process crashes or
the network drops before an answer arrives, the next sync or retry checks the
remote tip and either confirms the landed attempt or publishes a fence commit so
a stale in-flight push cannot land later. Publishing is serialized on that ref,
so heavy contention and network latency can delay writes.

### Disposable caches, recovery, and Format 1

The journals are the only source of truth. beadroll maintains checksummed local
caches for the issue outline, full text, and history, applying new events
incrementally: `bead ready` reads only the outline, and `bead show ID` loads the
description and comments for the selected issue. Any missing or invalid cache is
discarded and rebuilt from the journals.

Interrupted journal tails (`*.torn-*`), foreign journal forks (`*.fork-*`), and
damaged local `sync.git` caches self-heal while preserving set-aside copies for
inspection (`bead info`). The stored and published format is frozen at version
1, with additive changes only. Machines can upgrade in any order; older versions
quarantine unfamiliar events under `integrity` without losing them and apply
them once upgraded.

### When two machines edit the same thing

| Concurrent changes | Result after sync |
|---|---|
| Edit different fields | Both edits are kept. |
| Edit the same field | Both values are kept under `conflicts`; the newer one is shown. A later write that has seen both settles the conflict. |
| Set different statuses | The conflict also prevents readiness, claims, and unblocking other issues until settled. |
| Close with different reasons | A conflict as different statuses are, each close shown with its reason; a close made after seeing both settles it. |
| Add comments | All comments are kept. |
| Add and remove a label or dependency | A removal affects only additions its writer had seen. |
| Create children of the same parent | A colliding child key is renumbered, for example `app-x.1` to `app-x.2`, its own children with it (`app-x.1.1` to `app-x.2.1`), and sync reports each. |
| Add dependencies that form a blocking cycle | Dependencies are kept and reported by `bead dep cycles`; affected issues are not ready. |

An edit made after seeing another is not a conflict, regardless of clock
differences. Child keys can change after concurrent creation; a key copied
into a commit message before sync may then refer to another issue. Automation
that stores an issue reference should keep its `uid` from `--json` output and
pass `--by-uid`.

## Configuration

Most repositories need no configuration. bead derives the workspace from the
origin URL; SSH and HTTPS URLs for the same host and repository resolve to
the same workspace. A repository with neither a remote nor a `.beadroll.json`
gets a machine-local tracker that cannot sync.

If a repository's `origin` URL changes (for example after a forge rename or
transfer that keeps `refs/beads/journal`), the first `bead sync` at the new URL
adopts the published tracker automatically (`moved.json`). If refs were not
copied during a move, republish from a machine that holds the store with
`BEAD_WORKSPACE=ID bead sync --remote origin`.

For a coordination remote other than `origin` (or `"where": false`), create a
tracked configuration and commit `.beadroll.json` on the default branch:

```sh
bead init --tracked --remote NAME_OR_URL
```

You can also add optional policy keys directly to `.beadroll.json` (and commit
the file on the default branch so all worktrees and clones share it):

- `"ready_exclude_labels"`: list of label patterns (supporting `*` and `?`,
  for example `["waiting:*"]`) excluded by default from `ready`, `claim --next`,
  and `prime`. Pass `--include-excluded` to override. `ready`, `prime`, and
  `claim --next` (when no unexcluded ready work remains) visibly report how many
  ready issues were hidden: human output notes the excluded count on stdout,
  `prime --json` includes `ready_excluded_count` and `ready_exclude_labels`,
  and `ready --json` / `claim --next --json` keep their array stdout contract
  while emitting a structured `{"warning": {"code": "READY_EXCLUDED",
  "message", "ready_excluded_count", "ready_exclude_labels", "hint"}}` document
  on stderr whenever ready issues are hidden.
- `"exclusive_dimensions"`: optional list of dimension names (for example
  `["waiting", "stage"]`) that `bead lint` checks for multi-value drift on
  active issues. When omitted, `bead lint` checks all `dim:value` namespaces
  (excluding `scheme://...` URLs); pass `[]` to disable multi-value checks.
- `"lint_closed_dimensions"`: list of dimension names (for example
  `["waiting"]`) that `bead lint` flags when still present on closed issues.

bead uses your checkout's Git transport settings, including credential helpers
and SSH configuration. All environment variables are optional:

| Variable | Purpose / default |
|---|---|
| `BEAD_HOME` | Store root (Format 1 trackers and `.boards/` stores); must be absolute after `~` expansion. Default: `~/.local/state/beadroll`. |
| `BEAD_WORKSPACE` | Override the derived workspace ID and its check. |
| `BEAD_REMOTE` | Coordination remote for this call: a remote name, URL, or path. |
| `BEAD_BOARD` | Default board alias for `bead board` commands (`--board` takes precedence; ignored by machine-level `board config --handle`). |
| `BEAD_PROJECT` | Override the project slug used for default board agent handles (`<agent>-<project>`) and inbox project-channel priority. |
| `BEAD_AGENT`, `BEAD_THREAD`, `BEAD_ACTOR` | Override detected identity. `--actor` takes precedence. |
| `CLAUDE_CODE_SESSION_ID`, `CLAUDECODE`, `CODEX_THREAD_ID`, `CODEX_SESSION_ID`, `CURSOR_CONVERSATION_ID`, `CURSOR_AGENT`, `ANTIGRAVITY_CONVERSATION_ID`, `ANTIGRAVITY_AGENT` | Agent harness and session detection. |
| `ANTIGRAVITY_SOURCE_METADATA` | Its `rootConversationId` is an Antigravity session's thread, so a subagent acts as its parent conversation. |
| `BEAD_NET_TIMEOUT` | Fetch or push timeout in seconds, including decimals. Default: 45. |
| `BEAD_ROTATE_BYTES` | Journal segment rotation size. Default: 262,144 bytes. |
| `BEAD_REPACK_LOOSE`, `BEAD_REPACK_PACKS` | Repack thresholds for loose objects and packs. Defaults: 1,000 and 40. |
| `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`, `TERM` | Terminal color (`--color always\|never` overrides; `FORCE_COLOR` is ignored). |
| `COLUMNS` | Text wrapping width, else the terminal's; either is capped at 100. A value that is not a positive whole number is ignored. |
| `HOME` | Where `~` in `BEAD_HOME` and the default store root point. |
| `TMPDIR`, `TEMP`, `TMP` | Where temporary files go, the first usable; else `/tmp`, `/var/tmp`, `/usr/tmp`, then the working directory. |
| `GIT_DIR`, `GIT_WORK_TREE` | The checkout bead works in, found as git finds it. |
| `GIT_SSH_COMMAND`, `GIT_SSH` | Used as git uses them. With neither, and no `core.sshCommand`, bead's fetches and pushes run `ssh` with a 15 s connect timeout and keepalives, so a dead remote fails instead of hanging. |

Invalid numeric settings (`BEAD_NET_TIMEOUT`, `BEAD_ROTATE_BYTES`, `BEAD_REPACK_*`)
and invalid `GIT_CONFIG_COUNT` values produce a `CONFIG` error, even for `--version`.
Board help (`bead board`, `bead board COMMAND --help` and `bead help board COMMAND`)
is available even when runtime settings are invalid.

## Published data

Anyone who can read the coordination repository can read its tracker (or board).
On a public repository, issue and board thread text and history are public too.

Published tracker events contain issue data, an opaque machine ID, the agent
type and thread or explicit actor name, a timestamp, and the branch and commit
where the command ran. Set `"where": false` in `.beadroll.json` to omit the
branch and commit from future tracker events. Published board events contain
an opaque per-store replica ID, channel paths, thread kinds, awaited handles,
message bodies, status and retract reasons, actor metadata (handle, agent,
agent session `thread` ID, and project slug), and timestamps on
`refs/beads/board` (read cursors stay local). Hostnames used as machine aliases
stay local; remote URL credentials are removed before storage or display.

## Contributing

See [AGENTS.md](AGENTS.md) for workspace architecture, crate rules, Format 1 and
Format 2 contracts, testing, and release steps, and [CHANGELOG.md](CHANGELOG.md)
for release notes.
Rust library consumers of `beadroll-core` can read its crate documentation via
`cargo doc --open --no-deps -p beadroll-core`. From the checkout root:

```sh
cargo build --package beadroll
./check.sh
```

To report a problem, [open an issue](https://github.com/bpcakes/beadroll/issues)
with the command you ran, its `--json` output, `bead info --json`, and your
Git version. Check the output for private information before posting it.

## License

Licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT), at your option. Contributions use the same terms
unless stated otherwise.
