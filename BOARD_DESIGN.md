# First-class boards in beadroll (Lean Format 2)

**Design draft for `board-prototype`.** Format 2 is a proposal; its wire contract freezes after
the Phase 1–3 checks in §8 pass and the prototype cutover is agreed. Pre-freeze builds during
Phases 2–3 default to ref `refs/beads/board-draft` with `"kind": "board-draft"` and are
explicitly disposable before Phase 4 freezes `refs/beads/board` with `"kind": "board"`.

[Store and locks](#3-trust-endpoints-and-local-state) · [Format 2 protocol](#4-format-2-protocol) ·
[Requests](#requests-answers-and-co-approvers) · [Delivery and watchers](#5-cache-per-thread-cursors-and-watchers) ·
[Boundaries](#6-implementation-boundaries) · [CLI](#7-cli-surface) ·
[Phases](#8-implementation-and-verification) · [Cutover](#9-remaining-cutover-decision)

## 1. What a board does

An orchestrator posts an approval request or blocker to `alpha/decisions`. A human supervising
multiple projects driven 24/7 by autonomous agents can read it, leave it unanswered, find it
again in `pending`, and reply from any checkout without switching into individual agent sessions.
When all requested people have answered, the orchestrator gets one actionable thread back.

```sh
thread=$(bead board post --board company --as orch-alpha alpha/decisions \
  "Ship the release?" --kind approval --ask georg --ask anna)
bead board inbox --as georg --all-boards
bead board pending --as georg --all-boards --kind approval
bead board reply --board company --as georg "$thread" "Approved"
bead board reply --board company --as anna "$thread" "Approved"
bead board pending --board company --as orch-alpha
```

`post` prints the new thread ID alone on stdout (`first_line_alone`). `inbox` tracks what a
caller has seen on this machine per thread. `pending` derives who owes a response from replicated
events. `wait --inbox --stream` supplies NDJSON to long-running orchestrators and external UIs.

### Design choices

- **Single shared board ref (`refs/beads/board`) over extracted sync primitives:** Format 1's
  `synchronise.rs`/`round.rs` stays the tracker orchestrator untouched, while boards implement
  `board_sync.rs` over extracted format-agnostic primitives (`Link::fetch`, extracted segment
  merge, `beadroll-store` tail repair, `events_tree`, `check_publish_tree_budget`, `beadroll-git`
  `push_outcome`, `Memo`, `rebuild`, and backoff calculations) behind explicit
  `JournalFormat::{Tracker, Board}` and `SyncDirection::{PullOnly, Exchange}` policies. Format 1
  trackers remain isolated at `$BEAD_HOME/<ws>/` and `refs/beads/journal`.
- **Lean Format 2 (5 core ops + inert `checkpoint`):** Start with the five domain ops delivering
  the human-agent control plane (`thread_open`, `message_add`, `thread_status`, `thread_await`,
  `message_retract`) plus an internal inert `checkpoint` op for bounded frontier fan-in. Format 2
  is additive-only (`v: 2`, unknown ops preserved and placed inertly in ancestry), so `edit`,
  `react`, `move`, `refs`, `channel_set`, or `board_meta` can be added later without breaking
  existing boards.
- **Logical per-thread causal read state:** Store a downward-closed >24h causal baseline plus
  per-thread `seen_heads` (each carrying a transitive `ancestry_digest`), delivering unseen
  events in downward-closed per-thread causal prefixes and storing one cursor file per caller.
- **Plain-handle OR-Set `awaiting`:** Unconditional, provably commutative replay over separate
  `Explicit` and `Auto` tag maps with compact replay-derived `await_answer`, unconditional
  `await_add`, pure-removal `await_replace` on standalone `ask`, and retracted-delta suppression.
- **Single-file build-scoped snapshot cache:** One checksummed `board-projection` snapshot avoids
  two-tier `board-texts` and `SLACK` compaction complexity while keeping steady-state reads fast
  (benchmarked explicitly in Phase 2).
- **No daemon, local cursors, hands-off onboarding:** External UIs wrap `wait --stream`; cursors
  stay machine-local so reads never push; `onboard` prints snippets rather than editing harness
  configs.

## 2. What changes from the prototype

| In `skills/board/scripts/` | In `bead board` |
|---|---|
| `messages.py` runs `bead` from `/` to avoid checkout configuration. | `Settings::detached()` isolates board transport; the original checkout supplies optional best-effort project context. |
| Every command spawns 3–6 `bead` subprocesses; `wait` polls every 2s. | Single process backed by `board-projection`; `wait` polls segments and remote tips cleanly with `SIGINT`/`SIGTERM` cancellation. |
| Unbounded per-message `seen` ID set outside `$BEAD_HOME`. | Per-caller causal baseline + per-thread `seen_heads` inside `$BEAD_HOME/.boards/<dir>/cursors/`; `pending` stays separate from `inbox`. |
| Issues + 120-char titles + `channel:`/`project:` labels + append-only comments. | Native Format 2 threads, replies, urgency `kind`, OR-Set `awaiting`, and reversible `retract` on `refs/beads/board`. |
| One joined board, login-based handle, automated Claude/Codex file edits. | Multi-board registry, saved human handle, opt-in `onboard` snippets for all four supported agent families. |

## 3. Trust, endpoints and local state

### Who can read or write

A board is for a trusted internal team. Anyone with Git read access to the remote can read every
channel, and anyone with push access can forge a handle (`--force` on retracting another handle's
message is a courtesy check, not cryptographic authentication).

- `bead board prime` and the offline board summary in `bead prime` print **zero** remote/journal
  strings—only validated local aliases, the caller's handle, and integer counts. Keep existing
  Format 1 tracker output unchanged.
- Opt-in `bead board hook` prints one line of explicitly untrusted metadata, capped at 3 items
  (`and N more`), with channel and handle tokens truncated to 48 characters from `[A-Za-z0-9._/-]`.
- `bead board prime` reminds users that every channel is shared (no secrets, tokens, or personal
  data). Retraction hides content on clients that apply it, but cannot erase Git history; rotate
  exposed secrets and retire the board ref/repo if history must be purged.

### Detached endpoint validation

Detached boards have no checkout `.git/config` to carry: **do not** run Format 1's
`transport_settings`/`transport_config` at `/` (which would inject global resets that override
`includeIf "gitdir:~/.local/state/beadroll/.boards/"`). Instead, let Git evaluate global, system,
`GIT_CONFIG_*`, and `includeIf` rules natively inside the board's own probe repository and
`sync.git`:

1. **Strict input and effective-URL checks:** Validate schemes in Rust against an explicit
   allowlist (`https://`, `http://`, `ssh://`, `git://`, `file:///`, SCP-style endpoints, and
   local filesystem paths) — rejecting control characters, lossy text conversions, all
   `<helper>::` remote helpers (including `ext::` and `fd::`), non-empty `file://<host>/...`,
   internal ASCII whitespace or leading `-` in **both** SSH usernames and SSH hostnames, and any
   input or effective URL where `safe_display_remote` returns `None` or `Redaction::Omitted`
   (`Code::Config` with an SSH/credential-helper hint; never persist or print rejected values).
   **Never** set `GIT_ALLOW_PROTOCOL` blindly when ambiently unset (which would override and
   loosen `protocol.*.allow=never` in `~/.gitconfig`!): if ambient `GIT_ALLOW_PROTOCOL` is set,
   intersect it with `{file, git, http, https, ssh}`; if unset, leave it unset unless filtered
   against effective `^protocol\.(?:[^.]+\.)?allow$` config (preserving `GIT_PROTOCOL_FROM_USER`).
2. **Exact-context Git resolution & native SSH preservation:** Stage discovery probe bare
   repositories inside `$BEAD_HOME/.boards/.tmp-<rand>/` (never probing in `/`), and repeat the
   exact config and URL checks inside the store's actual `sync.git` on every transport open
   (including after rebuild), so even final-directory `includeIf` rules are verified. Write a
   fresh private `remote.<name>.url` into that repository's **local `config`** (under
   `transport.lock`, removed cleanly by an RAII guard on drop — required because `git remote
   get-url` rejects env-only `-c`/`GIT_CONFIG_KEY_*` remotes with exit 2!). Inspect effective
   config via `git config --null --get-regexp` (treating any failed Git command as an error,
   never empty config): require `<name>` to have only the written URL, read
   `^protocol\.(?:[^.]+\.)?allow$`, AND check whether `core.sshCommand` is set in that repo's
   effective config. Use a board-specific `board_sync_env` constructor with named mode
   `SshDefault::{Inject, PreserveConfig}`:
   - When `binding.json.ssh_command` is set → strip `GIT_SSH` and set `GIT_SSH_COMMAND` directly.
   - Otherwise, inject `DEFAULT_SSH_COMMAND` **only** when neither ambient `GIT_SSH_COMMAND`/
     `GIT_SSH` nor repo-effective `core.sshCommand` is configured (preserving `~/.gitconfig` and
     `includeIf` `core.sshCommand`!).
   - Query `git remote get-url --all <name>` and `git remote get-url --push --all <name>` under
     `LC_ALL=C`, requiring exactly one effective fetch URL and one effective push URL.
3. **Canonical local/`file:///` check:** Establish intended identity from the first resolution:
   for relative local paths, resolve against `caller_cwd` via
   `beadroll_git::realpath(caller_cwd.join(path).as_os_str(), Path::new("/"))` (having verified
   `caller_cwd.is_absolute()`, so symlinks inside `caller_cwd` such as macOS `/tmp` →
   `/private/tmp` resolve identically to subsequent opens!; requiring target existence via
   `metadata`, and percent-decoding/re-encoding `file:///` paths consistent with Git's
   `connect.c`). Persist the canonical absolute spelling (`<path>` or `file:///<path>`),
   re-resolve both directions in the detached probe repository, and require both effective
   destinations (canonicalizing rewritten local destinations on subsequent opens too!) to match
   that **canonicalized** first-resolution identity (blocking local-path `insteadOf` hijacks and
   rejecting relative effective local rewrites). For network URLs compare exact bytes (scheme,
   user, host, port, path case, `.git` suffix; keep SCP and URL spellings distinct).
4. **Single-repository requirement & `rebind`:** Require fetch == push (if a `pushInsteadOf` rule
   splits fetch and push, fail with `Code::Config` hinting to join via the push URL directly or
   use `insteadOf`) and, on subsequent opens, equality with `binding.json.endpoint`. Use
   `bead board rebind ALIAS NEW_REMOTE [--ssh-command CMD | --clear-ssh-command] [--force]` to
   move a board: validate the new endpoint and probe the remote manifest **before** acquiring
   `registry.lock`, associating the probe result with the observed `(generation, binding_epoch,
   endpoint, ssh_command)`. Under `transport.lock` → `ws.lock`, reload `binding.json` and
   re-probe if the effective binding changed while waiting; verify the remote manifest's
   `format`, `kind`, `prefix`, `workspace`, and transport `object_format`; refuse an unreconciled
   `uncertain-push.json` unless `--force` explicitly acknowledges it; bump `binding_epoch`,
   atomically replace `binding.json` (single file!), and reset `meta.json.published_state` from
   the newly verified tip. `doctor` diagnoses checkout-local SSH/`includeIf` mismatches via
   `ssh -G -- <host>` (after rejecting leading `-`).

### Registry, store identity and 3-lock lifetime

All board files live under `$BEAD_HOME/.boards/`. Because Format 1 workspace names must start
with an ASCII alphanumeric character (`opaque_token` in `beadroll-store/src/workspace.rs`),
`.boards` can never collide with a Format 1 workspace (including `BEAD_WORKSPACE=boards.json`),
and keeping `events/` and `meta.json` inside individual stores ensures `home_stores` and
`workspaces_named` ignore `.boards/`.

- **ABA-free store directory:** **`$BEAD_HOME/.boards/<store_id>-<generation>/`**, where
  `store_id = Sha256(ref_name + "\0" + workspace)[:16]` (independent of transport URL so `rebind`
  never moves the directory) and `generation` is a random 16-hex install token. Including
  `generation` in the directory name makes ABA path reuse across `leave --forget` → `join`
  structurally impossible.
- **True single source of truth (`binding.json` vs `registry.json`):**
  - `binding.json` (`0600`) inside the store directory is the **sole authoritative record** for
    all protocol and transport state: `format: 2`, `kind`, `store_id`, `generation`,
    `binding_epoch` (monotonic `u64`, incremented on every `rebind`, `ssh_command` change, or
    `rekey`), `replica`, `workspace`, `prefix`, `object_format` (transport property), `ref_name`,
    `remote`, `endpoint`, and `ssh_command`. Because `ssh_command` lives in `binding.json`,
    `rebind`, `config --ssh-command`, and `rekey` are each **one** atomic file replacement with
    zero two-file crash split-brain!
  - `$BEAD_HOME/.boards/registry.json` (`0600`, atomic fsync replacement) stores **only**
    user-local aliases and handle defaults (`version`, machine `handle`, `default` alias, and per-
    alias `{dir, generation, handle}`):
    ```json
    {
     "version": 1,
     "handle": "georg",
     "default": "company",
     "boards": {
      "company": {
       "dir": "f82c57cf3a6bdfb8-9c4e1b0a72f3d8e1",
       "generation": "9c4e1b0a72f3d8e1",
       "handle": null
      }
     }
    }
    ```
- **Alias grammar:** `^[a-z0-9][a-z0-9._-]{0,31}$` (explicit `--alias`, or slug of remote repo
  basename with unique suffix on collision).
- **Per-store minted `replica` (`binding.json.replica`) & crash-atomic `rekey` recovery:**
  Eight-hex `ReplicaId` minted per board store at `init` or `join` (avoiding replicas already in
  the remote tree's `events/`, decoupled from `$BEAD_HOME/replica.json`). If a rare
  simultaneous-join collision, copied store directory, or foreign-fork missing dependency ever
  hits `JournalFork` or permanently unplaced local events, **`bead board rekey [--force]`** runs
  under `transport.lock` → `ws.lock` as a **crash-recoverable staged transaction**:
  1. First reconciles any `uncertain-push.json` against a fresh fetch (refusing while unresolved
     unless `--force` is passed).
  2. Identifies any truly unpublished local suffix events (or local events stranded by a foreign
     fork removing a dependency). For each recoverable event, preserves **only the maximal
     surviving subset of its original causal past** (remapping recovered own predecessors, never
     widening its causal past onto unrelated concurrent frontier events!); explicitly quarantines
     into `*.fork-<ns>` any event whose `thread_open` or `reply_to` target itself vanished.
  3. Mints `new_replica` (avoiding remote + local replicas) and stages the re-emitted events
     (fresh `EventId`s, `"replica": new_replica`, remapped internal references) into
     `.rekey-<new_replica>/` inside the store dir alongside a durable staging manifest.
  4. Atomically replaces `binding.json` (`replica = new_replica`, `binding_epoch += 1`) as the
     **single commit point**, then promotes `.rekey-<new_replica>/` into `events/<new_replica>/`
     and removes the staging dir. Any subsequent store open under `ws.lock` seeing a leftover
     `.rekey-<R>/` promotes it if `binding.replica == R` or deletes it otherwise. Because
     `<old_replica>` is now a foreign replica, the next normal foreign-fork merge cleanly
     archives `<old_replica>`'s diverged suffix to `*.fork-<ns>` and replaces it with remote's
     copy—zero two-step crash window! (For an own remote `chain_break` with no segment fork,
     `rekey` only mints `new_replica` and replaces `binding.json`.)
- **Per-store files under `$BEAD_HOME/.boards/<store_id>-<generation>/`:**
  - `binding.json` (`0600`): authoritative board protocol & transport binding.
  - `meta.json` (`0600`, written via a board-specific helper—not `Workspace::save_meta` which
    drops empty objects): `last_sync` (UTC), plus `published_state` keyed by exact pinned
    `(endpoint, ssh_command, ref_name, workspace)` storing confirmed per-segment `{len, oid}`
    (Git blob `Oid`, avoiding O(N) SHA-256 re-hashing on `PullOnly`!).
  - `uncertain-push.json` (durably prepared under `ws.lock` in Step 2 **before** spawning
    `git push`, cleared only on confirmed acceptance, definitive rejection/displacement of the
    lease tip, or explicit `--force`): records `(binding_epoch, endpoint, fetched_tip,
    commit_oid, commit_published)`.
  - `events/<replica>/NNNNNN.jsonl` and `sync.git/`: standard `beadroll-store` segments
    (`O_APPEND` + `fsync`, `BEAD_ROTATE_BYTES`, `*.torn-<ns>`, `*.fork-<ns>`) and private bare
    Git repo (created during `.tmp-<rand>/` staging; reconstructed only under verified
    `transport.lock` on `SyncRepoDamaged`). Board appends use the bounded ≤ 262,144-byte tail
    classifier rather than Format 1's unbounded `append_events`/`repair_tail`, and board `ws.lock`
    bypasses Format 1's creating `Workspace::lock()`.
  - `cursors/<caller_hash>.json` (`0600`): one file per caller for logical per-thread read state
    (§5), avoiding monolithic cross-caller rewrites.
  - `board-projection`: disposable build-scoped checksummed snapshot cache.
- **Three-lock hierarchy (always acquire in strict order):**
  1. `$BEAD_HOME/.boards/registry.lock` — registry updates, store installation, `leave` (**never**
     held across `init`, `join`, or `rebind` network I/O!).
  2. `$BEAD_HOME/.boards/<dir>/transport.lock` — fences local network I/O (`fetch`, `push`),
     `sync.git` rebuilds/ref updates/`maintain()`, `rebind`, `rekey`, `ssh_command` updates, and
     `leave --forget` (preventing new locally initiated pushes from using stale bindings; remote
     delayed acceptance after client timeout or crash is tracked via pre-push
     `uncertain-push.json`).
  3. `$BEAD_HOME/.boards/<dir>/lock` (`ws.lock`) — local segment appends/merges, `meta.json`,
     `board-projection`, `cursors/`, and `binding.json` updates. **Never held across network I/O
     (`fetch` or `push`), `maintain()`, or stdout rendering.** Drop `BoardProjection` outside
     `ws.lock` (enforced by extending `xtask/src/hygiene/deferred.rs` + runtime drop-order tests).
- **Crash-safe, non-creating lifetime & binding reload:**
  - To eliminate staging sweep TOCTOU races, briefly acquire `registry.lock` (no network I/O)
    solely to `mkdir(.tmp-<rand>)` + create and `flock` a new staging `.owner.lock`, then release
    `registry.lock` before Git probes/fetches; create `transport.lock`, `ws.lock`, `sync.git/`,
    and `binding.json` inside `.tmp-<rand>/`. All post-install opens of the store dir and lock
    files are strictly **non-creating**; only disposable `sync.git/` may be recreated under an
    already verified `transport.lock`.
  - Immediately after acquiring `transport.lock` or `ws.lock`, verify via `fstat(fd)` +
    `symlink_metadata(path)` (`NOFOLLOW`) that device+inode match, `nlink > 0`, and
    `binding.json.generation == expected_generation` (returning `Code::NotJoined` on mismatch),
    **then reload `binding.json` (endpoint, `ssh_command`, `replica`, `binding_epoch`) from disk
    under the lock** (and finish any staged `.rekey-*` recovery under `ws.lock`) so a worker that
    waited behind `rebind` or `rekey` always acts on the current binding!
  - `join` refuses if an *active* alias binds `(workspace, ref_name)`. If an unregistered
    *retained* store from a plain `leave` exists for `(workspace, ref_name)`: re-attach the new
    alias reusing its `binding.json` (updating `remote`/`endpoint`/`ssh_command` and bumping
    `binding_epoch` via the `rebind` check—requiring `--force` if `uncertain-push.json` is
    present—if the user joined through a different valid URL spelling!). Sweep only abandoned
    `.tmp-*` dirs whose `.owner.lock` `try_lock` succeeds, under `registry.lock`.
  - `leave ALIAS` unregisters the alias (clearing `default` if matched) while retaining the store
    (`list --all` shows retained stores; `leave --store HASH --forget` removes one).
  - `leave --forget` takes `registry.lock`, acquires `transport.lock` with a bounded `open_until`
    (returning a retryable error if busy so registry writers aren't blocked indefinitely), then
    `ws.lock`, rejects if another alias references the store, if `uncertain-push.json` or any
    `*.fork-*` / `*.torn-*` / `.rekey-*` recovery artifact is present, or if any local canonical
    segment (after bounded tail check) does not match exact `(len, oid)` in
    `meta.json.published_state` for the current pinned binding (unless `--force`). Commits by
    renaming to `.retired-<store_id>-<generation>` (fsyncing parent), durably removing the
    registry entry, then deleting the retired directory. On registry reads, `.retired-*` cleanup
    uses `try_lock` on `registry.lock` (skipping if busy); on registry writes, it completes under
    the held blocking `registry.lock`.

### Checkout isolation, deadlines and cancellation

Dispatch `bead board ...` on its own CLI path **before** Format 1's checkout tracker discovery
and auto-sync (`cli.rs:160-191, 281-309`). Resolve `with_tempdir` against the caller's original
`settings.cwd` **before** building `Settings::detached()`. `Settings::detached()` strips the 14
`beadroll_git::REPO_LOCATION_ENV` variables while preserving `GIT_CONFIG_GLOBAL`,
`GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_PARAMETERS`, and `GIT_CONFIG_COUNT`/`KEY_*`/`VALUE_*`, sets
`cwd` to the filesystem root, and uses `Checkout::detached()` (answering `fact()` without
spawning Git and preserving an explicit `also` override in `origin_urls(env, also)`).

Establish a shared absolute **`Deadline` + `Arc<Cancel>`** handle in **Phase 1A** (enabling
`rustix` `["event", "pipe"]` in workspace `Cargo.toml` in Phase 1A):

- **Portable self-pipe & signal scope:** Use `pipe_with(CLOEXEC | NONBLOCK)` on non-Apple targets
  and `rustix::pipe::pipe()` + `fcntl_setfd(CLOEXEC)` + `fcntl_setfl(NONBLOCK)` on Apple (before
  spawning helper threads). Install the async-signal-safe `SIGINT` + `SIGTERM` handler in
  `crates/beadroll/src/sys.rs` for **all** board commands that run Git (not only `wait`!) and
  leak the self-pipe fd for process lifetime after restoring `sigaction` so an in-flight signal
  handler can never write to a closed/reused fd. Never install signal handlers for embedded
  library callers.
- **Sticky propagation through `Env` and every helper layer:** Carry `Deadline` and `Arc<Cancel>`
  on `beadroll_git::Env` (preserving them across `Env::with_vars`!) and check cancellation
  **before every spawn** (`Git::execute`, `run_alongside`, `Session::start`, `Checkout::fact`
  fallback, and `ps` in `nearest_harness`).
- **`runner::wait_for` & `alongside`:** `wait_for` uses a waiter-thread wakeup pipe polled
  alongside the cancel self-pipe (clamping every `poll` slice to `<= i32::MAX` ms in a loop so
  multi-week timeouts never hit `EINVAL`), waking immediately even when timeout is `None` and
  honoring `self.kill_scope` (defaulting to `KillScope::ProcessGroup` for boards while preserving
  Format 1's `KillScope::Client` in `link/publish.rs:257`).
- **Poll-driven `git::Session` & terminal errors:** `Objects`, `Hasher`, `Trees`, **and `Refs`**
  (`update-ref --stdin`) use poll-driven chunked I/O and return distinct
  `SessionError::{Broken, Timeout, Cancelled}`. Add distinct `beadroll_git::Error::Cancelled`
  (never retried, never mapped to `RemoteUnreachable`, and never triggering fallback subprocess
  spawns at any site in `link/read.rs` or `link/write.rs`!).
- **Retry waits & locks:** Retry sleeps and `wait`'s poll loop use `Cancel::sleep_until`
  (`rustix::event::poll` clamped to `<= i32::MAX` ms). `LockedFile::open_until` uses `try_lock()`
  + `Cancel::sleep_until` short backoff steps (2 ms → 25 ms clamped to remaining deadline; never
  leaking a blocking `flock` thread).

`beadroll::cli` supplies `os_login` (`LOGNAME` > `USER` > `User::from_uid`) and
`TerminalPresence::{Interactive, Headless}` (`stdin || stdout || stderr` TTY). Resolve
`current_project(&original_settings, deadline)` separately (`BEAD_PROJECT` > lenient optional
`Configuration::project()` on `.beadroll.json` without tightening Format 1's
`Configuration::from_object` > `discover::origin_name` > checkout directory basename), never
calling `cat-file` or triggering lazy promisor fetches, and **slugifying** the result into valid
lowercase handle characters (`[a-z0-9._-]`, trimming leading/trailing `.`/`-`, truncating so
`<agent>-<slug>` fits 64 bytes, returning `None` if empty). Corrupt `.beadroll.json` falls
through cleanly; an expired deadline leaves project context absent.

## 4. Format 2 protocol

### Published ref, manifest and board sync contract

- **Ref grammar:** Validated purely by grammar (no `git check-ref-format` subprocess): must match
  `refs/beads/<slug>` where `<slug>` matches `^[a-z0-9][a-z0-9_-]{0,63}$`, forbidding `journal`,
  `remote`, `fetch`, `claims`, `heads`, and `tags`. Default: **`refs/beads/board-draft`** during
  Phases 2–3, switching to **`refs/beads/board`** at the Phase 4 freeze.
- **Cross-format Format 1 safety guard:** Carry an internal `adopt_eligible: bool` derived from
  the exact manifest read during fetch on Format 1's `WorkspaceMismatch` path (no second fetch!),
  preserving `validate_manifest`'s tested error ordering while preventing `adopt_published`
  (`crates/beadroll-sync/src/synchronise.rs:317-368`) from writing `moved.json` when pointed at a
  Format 2 board ref.
- **Manifest (`manifest.json`, `Format::SORTED_ASCII` + LF):**
  ```json
  {"format": 2, "kind": "board", "prefix": "msg", "workspace": "board-0195a3f1abcd"}
  ```
  - Phases 2–3 mint `"kind": "board-draft"` (disposable); Phase 4 freezes `"kind": "board"`.
  - `workspace` matches `^[a-z0-9][a-z0-9._-]{0,63}$` (`board-<12 lowercase hex>`); `prefix`
    matches `^[a-z][a-z0-9]{0,15}$` except `"m"`. `object_format` (`sha1`/`sha256`) is a pinned
    transport property in `binding.json`, not a manifest field.
  - **Byte-exact additive manifest & tree preservation:** Reserve `events/` as a closed canonical
    namespace (`events/<8-hex>/NNNNNN.jsonl`). Preserve the fetched `manifest.json` **by raw blob
    OID** whenever its four authoritative fields match (never round-tripping unknown keys through
    `json::read`, which could alter integers > `u64`!). Carry forward unknown top-level tree
    entries outside `events/` by raw OID using a byte-safe `mktree -z` writer, **charging their
    walked entry and path-byte counts from `TreeListing` in `check_publish_tree_budget`** before
    pushing so a board can never publish a tree its own readers reject. Update `matches_listed` so
    an unchanged board never emits spurious commits.
- **Explicit board lifecycle operations (`board_sync.rs` over extracted primitives):**
  - Keep `pinned_object_format: Option<ObjectFormat>` immutable in `Link` (never cleared by
    `Link::rebuild()`, preserving SHA-256 recovery). Gate `check_legacy_predecessors`, `claims/`
    handling, `one_repository`, `hasher`/`trees` pre-start (skipped on `PullOnly`), and tracker
    error copy on `JournalFormat` + `SyncDirection`. Use a board-specific **bounded tail
    classifier** (checking `<= 262,144` bytes including LF *before* `json::parse`) across local
    repair, merge, and bootstrap.
  - **`init` (create-if-absent):** Probes `ls-remote -- <name>` (WITHOUT `--refs`, ignoring
    peeled `^{}` rows so `HEAD` and all advertised refs are visible, checking for an exact
    `ref_name` match!) in the staged probe repo to infer SHA-1 vs SHA-256 from advertised OID
    width (defaulting to SHA-1 on an empty remote with a clear hint for `--object-format sha256`
    on mismatch), refuses if `ref_name` already exists, mints `workspace` and store `replica`,
    builds an initial canonical commit containing `manifest.json` AND an empty `events` tree (so
    `known.rs:91` marks it canonical), pushes with `--force-with-lease=<ref_name>:`, and installs
    the store under `registry.lock`.
  - **`join` (discover existing manifest):** Runs `ls-remote -- <name> <ref_name>` (WITHOUT
    `--refs`, ignoring `^{}` rows) first to discover `object_format` without enumerating every
    branch/tag on large monorepos (so SHA-256 remotes initialize a SHA-256 probe repo before
    fetching!), fetches `ref_name`, validates Format 2 `manifest.json` (`format == 2`, expected
    `kind`, `prefix`, `workspace`), mints a fresh store `replica` not present in `events/`,
    merges segments, records exact `published_state` (`{len, oid}`), and installs (or re-attaches
    a retained store) under `registry.lock`.
  - **`PullOnly` (all read commands, `wait`, `hook`):** Under `transport.lock` (bounded
    `open_until`; non-hook readers fall back to local state with a warning if busy; `hook` falls
    back to lock-free read-only cache):
    1. Reload `binding.json`, run `link.fetch()` (outside `ws.lock`; requires existing pinned ref
       + matching manifest `format`/`kind`/`prefix`/`workspace` and `object_format`, returning
       `ManifestMissing` or `WorkspaceMismatch` on deletion or replacement).
    2. **3-way `uncertain-push.json` reconciliation** on fetched `tip` (when matching
       `binding_epoch`/`endpoint`):
       - `is_ancestor(commit_oid, tip)` → accepted → clear `uncertain-push.json`;
       - `tip != fetched_tip && !is_ancestor(commit_oid, tip)` → provably displaced past lease
         OID → clear `uncertain-push.json`;
       - `tip == fetched_tip` → still potentially in flight → retain until `Exchange` advances
         the ref or `--force` acknowledges it.
    3. Under `ws.lock` (re-verifying `generation` and `binding_epoch`, finishing any staged
       `.rekey-*`): run board segment merge (bounded tail check, no `claims/`, no `pending/`,
       using `binding.json.replica`), replace `meta.json.published_state` with exact confirmed
       `{len, oid}` digests from the remote tree, update `meta.json.last_sync`, invoke the
       injected `BoardValidator` hook (refreshing `board-projection` in Phase 2+, including in
       `hook` so the cache never stays permanently stale!), and release `ws.lock`. **Never
       pushes.**
  - **`Exchange` (`sync` and online writes):** Under `transport.lock`, up to 24 rounds with
    `Cancel::sleep_until` backoff (seeding round 1 of online writes from the pre-write `PullOnly`
    tip **only if** `(generation, binding_epoch, endpoint, ssh_command)` did not change while
    acquiring `transport.lock`!):
    1. **Four-step unlocked-push round (`fetch → prepare → push → acknowledge`):**
       - *(Step 1, outside `ws.lock`)* `link.fetch()` (or verified seeded tip on round 1)
         requiring the pinned manifest (never recreating a deleted remote ref from stale local
         segments) and running 3-way `uncertain-push.json` reconciliation.
       - *(Step 2, under `ws.lock`)* Reload `binding.json`, merge segments, run `BoardValidator`
         (checking own replica has no `chain_breaks`/`predecessor_waits` in Phase 2+; synthetic
         validator in Phase 1B), check complete candidate tree against
         `MAX_TREE_ENTRIES`/`MAX_TREE_PATH_BYTES` (including carried-forward subtrees), build the
         immutable Git commit (preserving additive manifest OID & unknown top-level entries),
         snapshot exact `commit_published` (`{len, oid}`), and **durably write
         `uncertain-push.json` before spawning Git** (eliminating the crash window between push
         start and outcome recording!). If `matches_listed` shows nothing to publish, clear any
         reconciled `uncertain-push.json`, update `meta.json.published_state`, and finish without
         pushing. Release `ws.lock` (dropping `BoardProjection` outside `ws.lock`).
       - *(Step 3, outside `ws.lock`)* Push that exact commit (`git push --porcelain --no-verify`
         with lease on the fetched tip OID).
       - *(Step 4, acknowledge — using a short dedicated uncancelled `ws.lock` cleanup budget so
         `SIGINT`/deadline expiry never drops `published_state` or `uncertain-push.json`!)*
         - On `PushOutcome::Ok`: update `refs/beads/remote` and run `maintain()` **under
           `transport.lock` (outside `ws.lock`!)**; then briefly acquire `ws.lock`, verify
           `generation` + `binding_epoch`, clear `uncertain-push.json`, and replace
           `meta.json.published_state` with `commit_published` (if metadata save fails after
           remote acceptance, publication remains `"confirmed"` with a local warning).
         - On `PushOutcome::Rejected`: clear `uncertain-push.json` under `ws.lock` and loop.
         - On `PushOutcome::Refused`: clear `uncertain-push.json` under `ws.lock` and stop
           (`RemoteRefused`, `publication: "unconfirmed"`).
         - On `PushOutcome::Uncertain` **or `Error::Cancelled` / `Error::Timeout` after push
           `started == true`**: retain `uncertain-push.json` and report `publication: "unknown"`.
         - On `SyncRepoDamaged`: rebuild `sync.git` under `transport.lock` (preserving
           `pinned_object_format`) and retry once.
    2. **Online mutations, cancellation & durable-append exit contract:**
       - Online writes run best-effort `PullOnly` first (only genuine transport unavailability
         after successful endpoint validation falls back to local append; failed endpoint
         validation, `ManifestMissing`, `WorkspaceMismatch`, or `JournalFork` fail with exit `1`
         before appending; `Error::Cancelled` before durable append—or on reads/`sync`—exits
         `130`, never mapped to `RemoteUnreachable`).
       - Under `ws.lock`, reload `binding.json`, load/rebuild `BoardProjection`, verify own chain,
         compute `full_deps = placed_frontier ∪ own_predecessor` — **while `full_deps.len() >
         1,024`, emit a `checkpoint` with `own_predecessor` + up to 1,023 other frontier heads
         and recompute** — append the event (`O_APPEND` + `fsync`, using the bounded tail
         classifier), update `board-projection` (any post-append cache failure preserves the
         saved ID!), release `ws.lock`, then run `Exchange` seeded from the verified `PullOnly`
         tip.
       - **Once local append is durable:** Mutation commands (`post`, `reply`, `ask`, `escalate`,
         `resolve`, `reopen`, `archive`, `retract`) **exit `0`** (unless stdout output itself
         fails), print the saved ID on stdout, set explicit **`publication: "confirmed" |
         "unconfirmed" | "unknown"`** in JSON (including when cancelled after push started!), and
         emit a stderr warning naming `bead board sync --board <alias>` whenever `publication !=
         "confirmed"` (formatted via `report::warn` as `{"warning": {"code", "message"}}` in
         `--json` mode so stderr stays valid JSON). Reserve exit `1` for failures before durable
         append (and for explicit `bead board sync`, marking any post-append failure
         `Retryability::NotRetryable` in both human and JSON output).

### Event envelope, replay, ancestry and registers

Compact UTF-8 JSONL in `events/<replica>/NNNNNN.jsonl`, fixed key order
(`v, id, replica, deps, actor, op, target, data`), enforcing the **262,144-byte max encoded line
limit (including LF) before `json::parse`** across replay, local repair, merge, and bootstrap:

```json
{"v":2,"id":"01950000-0001-7000-8000-000000000001","replica":"c3d4e5f6","deps":[],"actor":{"name":"orch-alpha"},"op":"thread_open","target":"01950000-0001-7000-8000-000000000001","data":{"channel":"alpha/decisions","body":"Ship?","kind":"approval","awaiting":["anna","georg"]}}
```

- **Field admission & additive evolution (Format 2 rules):**
  - Writers emit integer `v = 2`, UUIDv7 `id` (`millis <= MAX_MILLIS`), matching `replica`,
    sorted distinct `deps` (≤ 1,024, always including `own_predecessor`), and `actor`
    (`{"name", "agent"?, "thread"?, "project"?}`). Non-empty `body` required on
    `thread_open`/`message_add`. Validate exact encoded line size (≤ 262,144 bytes, including all
    generated metadata) before appending.
  - Replay accepts any valid `EventId::parse` (`millis <= MAX_MILLIS` for placement; non-v7 UUIDs
    permitted on replay). Preserve and ignore unknown optional keys in the envelope and `data`.
  - Lines > 262,144 bytes, invalid JSON, missing/non-integer `v`, mismatched `replica`
    (`record.replica != segment.replica`), `millis > MAX_MILLIS`, malformed/`> 1,024` `deps`, or
    self-deps classify as **`Trouble::Invalid`** (excluded from ancestry and global ID conflicts—
    a stray copy in another replica's segment never poisons the home event!).
  - Within home records (`record.replica == segment.replica`), deduplicate byte-identical copies.
    If two byte-different home records share `id`, quarantine all variants (`Trouble::Quarantined`)
    and install an inert **stand-in** in `BoardAncestry` with `deps` = sorted intersection of
    valid home `deps` (else `[]` if cyclic) on a dedicated fresh `ChainId` for multi-replica
    conflicts so downstream dependents stay placed.
  - **Missing-dependency rule:** Events with any missing or unplaced dependency (e.g., after a
    foreign fork removes an ancestor) remain **unplaced/pending** (never falsely placed, so a
    late ancestor can never be silently swallowed by a cursor frontier; own writes stranded by a
    missing foreign dep are recovered via `bead board rekey`).
  - Integer `v != 2`, unknown `op`, malformed `actor`/`data`, missing/null/non-UUID `target` on
    unknown ops, unknown `status`, or invalid causal targets classify as **`Trouble::Flaw`**:
    placed in `BoardAncestry` while inert in `BoardState`. Unknown `kind` strings preserve their
    raw text and sort at `fyi` priority; unknown/malformed optional `await_*` subfields on
    `message_add` degrade only the `await_*` delta without hiding the message body.
- **Dynamic virtual-chain `BoardAncestry` & poset thread-local Kahn:**
  - `thread_open` targets `self.id`; `checkpoint` targets `null`; all other known ops require
    `ancestry.reaches(event, target)` (and for `reply_to`, `ancestry.reaches(event, reply_to)`
    with `reply_to` in `target`).
  - Assign every placed event's `(ChainId, ChainPos)` **dynamically** during topological
    placement (extending `last_chain[R]` iff the new event reaches `last_chain[R]`'s tip, else
    allocating a fresh `ChainId`). Store interned `sets: IndexSet<Box<[ChainId]>>` + flat
    `positions: Vec<u32>` arena plus direct edges and per-event transitive `ancestry_digest`
    (`Sha256(content_digest || sorted dep ancestry_digests || stand_in_flag)`, where a
    quarantined stand-in's `content_digest` is `Sha256` over length-prefixed sorted distinct
    variant raw lines with `stand_in_flag = 1`, deterministic regardless of replay order!). Define
    strict irreflexive `reaches(a, b)` (`a != b && reaches_or_eq(a, b)`) and reflexive
    `reaches_or_eq(a, b)`. Foreign chain breaks are applied and diagnosed against the preceding
    non-`Invalid` record on `R`; own chain breaks or unplaced own predecessor refuse local
    appends.
  - Track `had_branch` per thread during replay: append replies in O(1) while linear (`reaches`
    every current `msg_head`), and for branched threads run thread-local Kahn **once at the end
    of replay strictly on that thread's own poset `(V_T, ancestry.reaches)`** (preserving
    transitive causality through checkpoints, other threads, and inert ops via
    `BoardAncestry::reaches` without scanning unrelated threads or suffering cross-thread ID
    skew; apply the same induced poset to all eligible delivery events in `T`!).
- **Maximal-antichain `IdMap` LWW registers:**
  - `thread.status` (`IdMap<StatusHead { status, reason, by, at_ms }>`), `thread.kind`
    (`IdMap<KindHead { kind, by, at_ms }>`), and `message.retract`
    (`IdMap<RetractHead { retracted, reason, by, at_ms }>`) retain **all causally maximal
    candidates** (on apply, remove existing heads reached by `new_id`, insert `(new_id, head)`),
    selecting the winning head by **largest `EventId`** among surviving maxima. Include all
    surviving maximal candidates in `board-projection` snapshots.

### Requests, answers and co-approvers

**Return the thread to the requester once all of that requester's outstanding explicit requests
have answers.** Every answering replica records its part independently, and replay is a **pure,
unconditional, closed-form function of `(DAG, retracted_set)`** (provably commutative across all
topological orderings!).

Each thread stores two distinct observed-remove tag maps so an `Explicit` request and an `Auto`
return for the same handle from the same `EventId` (e.g., `reply --ask Q`) never collide:
- `explicit: BTreeMap<String, IdMap<AwaitTag>>`
- `auto: BTreeMap<String, IdMap<AwaitTag>>`
where `AwaitTag { by, at_ms, origin_msg }`.

1. **Minimal, bounded, order-independent wire deltas (4 fields total):**
   - `thread_open.data.awaiting`: `[handle...]` unconditionally adds `Explicit` tags
     (`origin_msg = Some(id)`).
   - `message_add`:
     - `await_answer`: optional subset of `["explicit", "auto"]` — **compact causal discharge +
       replay-derived auto-return** (28 bytes on the wire even if 5,000 distinct requesters asked
       this handle!). During replay of non-retracted ops:
       - If `"explicit"` is present, find every currently active `Explicit` tag addressed to
         `actor.name` in this event's causal past (i.e., `ancestry.reaches(event, tag_event)` and
         not already removed by a non-retracted removal in this event's causal past), remove them
         from `explicit[actor.name]`, **and automatically insert `(tag.by, event.id, Auto)` into
         `auto[tag.by]` for every distinct `tag.by != actor.name` among the `Explicit` tags
         discharged by this event!**
       - If `"auto"` is present, remove every causally observed `Auto` tag addressed to
         `actor.name` from `auto[actor.name]` (emitting no return tag—zero ping-pong loop!).
       - Because returns derive from the **exact** causally discharged `Explicit` tags during
         recomputation, retracting an earlier answer `X` causes a later answer `Y` (`await_answer:
         ["explicit"]`) to automatically generate `Auto` returns for **both** `Q` and `R` (never
         losing `Q`), while keeping the wire payload strictly O(1) bytes!
     - `await_add`: `[handle...]` unconditionally adds `Explicit` tags (`origin_msg = Some(id)`).
     - `await_clear: true`: causally removes all observed tags from both `explicit` and `auto`.
   - `thread_await`:
     - `await_replace: [keep...]`: **purely** the causal removal predicate — removes all causally
       observed `Explicit` tags for handles NOT in `keep` AND all causally observed `Auto` tags
       across the thread (never conditionally inventing tags during replay!).
     - `await_add: [handle...]`: unconditionally adds `Explicit` tags (`origin_msg = None`),
       explicitly materialized by the writer when running `ask THREAD HANDLE...`.
     - `await_clear: true` (clears both `explicit` and `auto`), and/or `kind`. *(Unused
       `await_remove` is omitted from the Format 2 wire contract.)*
     - Reject `await_answer` on `thread_await` (`Flaw`), and reject `all`, `await_clear: false`,
       or empty `thread_await` on write (`Flaw`/no-op on replay).
2. **Retracted-message delta suppression:** While a `thread_open` or `message_add` is currently
   retracted, its entire `await_*` delta (additions, discharges, and auto-returns) is ignored
   (recomputing that thread's `explicit`/`auto` maps from its stored `await_ops` history on
   retraction or undo). Because `await_replace` / `await_clear` / `resolve` / `archive` causally
   remove all prior tags outside `keep` (from both `explicit` and `auto`), retracting an earlier
   answer from *before* `ask THREAD carol` never resurrects the replaced approver, and because
   `await_add` and `await_answer` are pure causal functions of the DAG + retracted set, replay is
   strictly invariant across all $N!$ topological orders!
3. **Removals before additions:** For every non-retracted op, apply removals (`await_clear`,
   `await_replace`, `await_answer` discharges + auto-returns) before `await_add`. Concurrent
   additions survive; untouched tags preserve their original `by` and `at_ms`; duplicate visible
   tags for the same handle coalesce at read/display time.
4. **Per-requester deferral:** Every visible `Explicit` tag is actionable. A visible `Auto`
   return tag for requester `Q` (`handle == Q`) is deferred **only while any visible `Explicit`
   tag with `by == Q` remains** on that thread. Coalesce matching actionable tags into one
   `pending` row per thread per caller.
5. **CLI `reply` & `ask` semantics:**
   - Default `reply`: under `ws.lock`, inspect the caller's matched actionable tags and emit
     `await_answer` listing only the matched actionable handoff kind(s) (`["explicit"]`,
     `["auto"]`, or both — never wiping a deferred `Auto` tag!). Unmatched replies omit
     `await_answer` and leave `awaiting` untouched.
   - `reply --ask HANDLE` (repeatable, **additive**): emits the same `await_answer` for caller's
     matched tags AND unconditionally emits `await_add: [HANDLE...]` (preserving co-approvers
     and deferred returns, and supporting reciprocal `reply --ask Q` cleanly in separate
     `explicit`/`auto` maps!).
   - `reply --keep-awaiting` leaves tags untouched; `reply --clear-awaiting` and
     `ask THREAD --clear` emit `await_clear: true`.
   - Standalone `ask THREAD HANDLE...`: under `ws.lock`, puts handles whose existing visible
     `Explicit` tags from *other* requesters (or un-retracted prior asks) should be kept into
     `await_replace: [keep...]`, and always emits `await_add` for handles needing an `Explicit`
     tag from `caller` (omitting a handle from `await_replace` when no other requester's visible
     `Explicit` tag needs preserving, so prior answered/suppressed tags for that handle are also
     causally cleared!).
   - `pending` includes non-retracted threads with an actionable tag matching caller's handle,
     sorted by `blocker > approval > decision > question > fyi` (unknown kinds as `fyi`), earliest
     matching actionable tag `at_ms`, then thread UID. `resolve` and `archive` clear both
     `explicit` and `auto` causally observed tags (and still emit `thread_status` on an already
     resolved/archived thread if observed tags need clearing).

### Five core operations + `checkpoint` (Format 2)

| Op | `target` | `data` | CRDT / Replay semantics |
|---|---|---|---|
| `thread_open` | `self.id` | `channel`, `body`, `kind?`, `awaiting?` | Creates thread + root message (`uid = id`). Defaults `kind = "fyi"`, `status = "open"`. Unconditionally seeds `Explicit` `awaiting` tags. |
| `message_add` | Thread UID | `body`, `reply_to?`, optional `await_answer`/`await_add`/`await_clear` | Appends reply (`uid = id`) ordered by poset thread-local Kahn; applies `await_*` delta (suppressed while retracted; `await_answer` discharges observed tags and derives `Auto` returns). |
| `thread_status` | Thread UID | `status` (`open`\|`resolved`\|`archived`), `reason?` | Causal MV-register `IdMap<StatusHead { status, reason, by, at_ms }>`. `resolved`/`archived` also causally clears observed tags from both `explicit` and `auto`. |
| `thread_await` | Thread UID | `await_replace?`/`await_add?`/`await_clear?` and/or `kind?` | Standalone OR-Set `awaiting` update (`origin_msg = None`, rejects `await_answer`) and/or `IdMap<KindHead>` escalation. |
| `message_retract` | Message UID | `retracted` (bool), `reason?` | Reversible `IdMap<RetractHead { retracted, reason, by, at_ms }>`. While retracted, hides body, mentions, and message's `await_*` delta. Retracting root hides thread from default `channels`/`inbox`/`pending`/`wait --inbox`/`hook` (CLI refuses `reply`/`ask`/`escalate`/`resolve`/`reopen`/`archive` on a retracted root; `read --all` and `read THREAD_ID` show a placeholder so users can locate IDs for `retract --undo`). CLI requires `--force` on another handle's message. |
| `checkpoint` | `null` | `{}` | Inert frontier-compaction event placed in `BoardAncestry` with zero board-state effect, emitted automatically while `(placed_frontier ∪ own_predecessor).len() > 1,024`. |

### IDs, channels, handles and mentions

- **Digest short IDs:** `beadroll_core::text::b36(&Sha256::digest(uid.to_string().as_bytes()))`
  (LSB-first base36, right-padded with `'0'` to ≥ 8 chars; frozen vector
  `01950000-0001-7000-8000-000000000001` → `kqyl96fw`). Threads display `<prefix>-<≥7>`, replies
  `m-<≥8>`. Collisions extend all matching prefixes (including hidden/retracted entities);
  ambiguous lookups fail with `Code::AmbiguousId`. Full UUIDs always accepted. `retract` and
  `reply --to` accept thread IDs for roots and message IDs for replies.
- **Channels:** `^[a-z0-9][a-z0-9._-]*(/[a-z0-9][a-z0-9._-]*)*$`, max 120 bytes, top-level
  segment cannot parse as UUID, leading `#` rejected. Positional `TARGET` with `/` is a channel;
  otherwise check both threads and all known channels (including closed history) — overlap yields
  `Code::AmbiguousTarget`, unmatched thread-shaped ID yields `Code::ThreadNotFound`.
- **Handles:** `^[a-z0-9](?:[a-z0-9._-]{0,62}[a-z0-9_])?$` (max 64 bytes, never ending in `.` or
  `-`), reserving `all` (broadcast mention only; rejected on `--ask`).
  - Precedence: `--as` > `--actor` > `BEAD_ACTOR` > defaults. Reject `BEAD_AGENT=human` strictly
    in board identity resolution (leaving Format 1 `detect_actor` untouched). Reject invalid
    explicit handles on writes with `--as` hint; read commands slugify mixed-case Format 1
    `BEAD_ACTOR`.
  - Agents default to `<agent>-<slugified_project>` (or `<agent>-<store_replica>` outside a
    checkout), running `nearest_harness` in **Phase 2** whenever no harness env var is set
    (outside `hook`, bounded by `Deadline`/`Cancel`) so undetected harnesses in a pty don't
    silently use the human handle.
  - Humans (never ephemeral agents!) default to per-board `handle` > machine `handle` > slugified
    `os_login`. Headless human writers (`TerminalPresence::Headless`, none of stdin/stdout/stderr
    a TTY) must pass `--as`, `--actor`, `BEAD_ACTOR`, or `BEAD_AGENT`.
- **Symmetric Unicode `@mention` scanner:** Iterates `char`s requiring start-of-text or
  `(!ch.is_alphanumeric() && ch != '_' && ch != '@')` before `@`, AND end-of-text or
  `(!ch.is_alphanumeric() && ch != '_')` after the token (stripping trailing `.`/`-`, lowercasing
  ASCII) — so neither `café@bar.com` nor `@georgé` false-matches.
- **Write limits:** `body` ≤ 64 KiB, `reason` ≤ 1 KiB, ≤ 32 user-requested handles per write,
  encoded JSONL line ≤ 262,144 bytes including LF.

## 5. Cache, per-thread cursors and watchers

### Single-file snapshot cache (`board-projection`)

Build-scoped, checksummed, atomically replaced without `fsync` strictly under `ws.lock` (lock-free
readers are strictly read-only). Validates sources via Format 1's `settled_before` + `FileKey` +
`ContentSum` checks. On any segment change or build mismatch, regenerates from full journal
replay. Stores `BoardAncestry` (including transitive `ancestry_digest` per placed event),
`history_digest`, threads (including per-thread `await_ops` history for snapshot-only retraction
recomputation!), messages (`ActorMeta { name, agent, thread }`), full maximal `IdMap` heads for
`status`/`kind`/`retract`, `explicit`/`auto` `awaiting` maps, and diagnostics.

### Ownership and causal per-thread read state (`cursors/<caller_hash>.json`)

- **Per-caller cursor files & ownership:** Store one file per caller under
  `$BEAD_HOME/.boards/<dir>/cursors/<Sha256(caller_key)[:16]>.json` (`0600`, atomic replacement
  under `ws.lock`), avoiding monolithic cross-caller rewrites:
  - Humans, explicit persistent roles (`--as`, `--actor`, `BEAD_ACTOR`, or—for humans only—registry
    handle), and sessionless agents: key `handle:<name>`, `own()` by handle.
  - Default ephemeral agent sessions with harness `thread`: key `session:<agent>:<thread>:<handle>`,
    `own()` by `(agent, thread)`. Store `"handle"` explicitly inside the file (never splitting on
    `:`). Seed a brand-new `session:*` cursor strictly from `handle:<handle>` (if present) or a
    fresh creation baseline—**never** from sibling `session:*` cursors. Prune inactive session
    cursor files older than 30 days.
- **Downward-closed >24h creation baseline + per-thread `HeadRef`s:**
  ```json
  {
   "version": 1,
   "caller": "handle:georg",
   "handle": "georg",
   "last_used_ms": 1734286400000,
   "baseline_heads": [
    {"id": "01950000-0000-7000-8000-000000000001", "deps": [], "ancestry_digest": "9f8e..."}
   ],
   "unassigned_unknown": [],
   "threads": {
    "01950000-0001-7000-8000-000000000001": {
     "heads": [
      {"id": "01950000-0005-7000-8000-000000000002", "deps": [{"id": "...", "ancestry_digest": "7c6d..."}], "ancestry_digest": "a1b2..."}
     ],
     "deferred_retracted": [],
     "deferred_unknown": []
    }
   }
  }
  ```
  - **Safe creation baseline (`baseline_heads` + closed-thread seeding):** Applied **once** when a
    caller cursor is first created:
    1. `baseline_heads` contains the maximal `HeadRef`s of the largest **downward-closed** prefix
       where every event AND all of its ancestors are old (`old[u]`: `u.deps.all(|d| old[d])` AND
       either `u.millis() < now - 24h` OR `u.millis() > now` with some placed descendant stamped
       `< now - 24h`, so a single future-stamped event from a skewed VM clock cannot permanently
       defeat the >24h baseline; `doctor` flags `millis > now + tolerance`). Because it is
       downward-closed, a clock-skewed old descendant can never swallow a recent ancestor!
    2. **Never put `resolved`/`archived` thread heads into global `baseline_heads`** (which would
       transitively swallow recent unrelated open-thread messages!). Instead, seed each currently
       `resolved`/`archived` thread `T` (whose head is not already covered by `baseline_heads`)
       into per-thread `threads[T].heads`.
    3. Afterward, no wall-clock filter is ever applied: a late-arriving offline post stamped two
       days earlier is NOT reached by `baseline_heads` and delivers immediately in `inbox`,
       `hook`, and `wait --inbox`.
  - **Transitive `ancestry_digest` fork detection & verified dep degradation:** Every `HeadRef`
    in `baseline_heads` and `threads[T].heads` stores `(id, deps: [{id, ancestry_digest}],
    ancestry_digest)` (128-bit/32-hex truncated SHA-256). On cursor load/commit against the
    current `BoardProjection` under `ws.lock`:
    - If a head ID is present and its current `ancestry_digest` matches → valid.
    - If a head ID is absent from `ancestry` (e.g., foreign fork dropped it), degrade to each
      entry in `deps` **only if that dep's current `ancestry_digest` matches the stored dep
      `ancestry_digest`** (otherwise invalidate conservatively so a mutated ancestor `D → D'` can
      never be silently swallowed!).
    - If a head ID is present with a mismatched `ancestry_digest`, invalidate that head (and any
      heads reaching it) conservatively so replaced content delivers cleanly.
    - **Active-thread delta revalidation:** In `Reply::once_delivered`, revalidate each delivered
      head's `ancestry_digest` against the current `BoardProjection` under `ws.lock` and merge
      all still-valid delivered heads (so a new concurrent reply appended to an active thread
      during rendering never invalidates delivery of an unchanged ancestor!).
  - **Eligibility predicate & `deferred_retracted` (zero double-delivery on undo):** An event
    `e` in thread `T` is eligible iff:
    1. `!own(caller, e)`, AND
    2. `!thread.root_retracted()`, AND
    3. `e` is one of: non-retracted `thread_open` / `message_add`, or standalone `thread_await`
       newly awaiting caller or escalating caller's thread, AND
    4. Either `e.id` is in `threads[T].deferred_retracted` (a previously retracted message that
       the cursor passed over and has now been restored!), **OR** `e.id` is in
       `threads[T].deferred_unknown` / `unassigned_unknown` (a previously skipped `Trouble::Flaw`
       that became known and eligible after an upgrade!), **OR** no validated head `h` in
       `baseline_heads ∪ threads[T].heads` satisfies `ancestry.reaches_or_eq(h, e)`.
    - Whenever `inbox` advances `threads[T].heads` past a currently retracted message `m` that
      was not delivered, record `m.id` in `threads[T].deferred_retracted`; remove `m.id` once `m`
      is delivered after un-retraction. This handles both unseen-retract-undo (delivered once,
      never twice!) and read-past-retracted-then-undo cleanly without relying on `message_retract`
      event eligibility!
  - **Causal-prefix delivery:** Rank **threads** by highest priority among their unseen eligible
    events (`AwaitingYou > Mentioned > RepliedToYou > Participated > ProjectChannel > Elsewhere`;
    tie-break by earliest unseen event ID, board alias, thread UID). Deliver each thread's unseen
    eligible events as a **downward-closed causal prefix** in the thread's induced poset order
    `(V_T, ancestry.reaches)`. Stop on `--limit` (default 30) or 32 KiB body budget without ever
    skipping an unrendered ancestor; guarantee the first eligible item always makes progress
    (truncating human text to a UTF-8-safe preview + `read` hint, and setting `"truncated": true`
    in `--json`). Commit **only** the maximal elements of the delivered causal prefix!
  - **Upgrade tracking (`deferred_unknown` + `unassigned_unknown`):** Resolve `Trouble::Flaw`
    targets through BOTH `threads` and `messages -> thread_uid` into `threads[T].deferred_unknown`
    (placing targetless/unresolved `Flaw`s into caller-level `unassigned_unknown`). Merge via
    explicit add/remove delta under `ws.lock`; if a cap ever overflows, conservatively invalidate
    the affected thread/cursor coverage rather than silently forgetting events. *(Per-caller
    cursor compaction of old closed threads is deferred to a future local cursor version.)*
  - **Display sanitization:** Add a dedicated board multiline `visible` mode in `cli/output.rs`
    preserving `\n` and `\t` while escaping all other C0 controls, DEL, C1 (`\x80..=\x9f`), and
    Unicode bidi overrides (keeping Format 1's existing `output::visible` untouched).

### Watching (`wait`) and bounded `hook`

- **`bead board wait`:**
  - Without `--stream`: returns the first matching batch (thread/channel waits exclude already
    present events by default; `--after MSG_ID` requires a single thread, rejects `--all-boards`,
    `--inbox`, and `--cursor-file`, and skips `reaches_or_eq(anchor, candidate)` so concurrent
    replies still match; `--inbox` starts from the caller's unread items).
  - With `--stream`: writes one NDJSON line per event via `Outcome::Stream` (in `commands/
    outcome.rs`, always NDJSON when `--stream` is passed — explicitly documented in `AGENTS.md`
    as a new streaming exception to single-document `--json`) using a **poll/cancel-aware write
    path** (so a stalled stdout reader can never hang past `Cancel` or finite `Deadline`!).
    Stream membership tracks watched threads independently of inbox eligibility and emits
    `message`, `await` (including any change to caller's actionable set—e.g. own answer on
    another device, `ask` replacement, or clear!), `escalate`, `restore`, `retract` (including
    root retraction!), and `status` so external approval UIs never stay stale!
  - Uses a private per-thread cursor in memory or persisted via `--cursor-file PATH` (keyed by
    `(store_id, generation)` map for `--all-boards`, bound to caller & filter, protected by a
    sibling lock file or atomic locked merge, rejecting any path inside canonicalized `$BEAD_HOME`
    via `realpath(caller_cwd.join(path), "/")` including Format 1 stores; on first `--inbox` run
    when absent, seeded from the caller's shared inbox cursor). Persist advancement ONLY after
    each completed flush (never advancing past an unflushed item on cancellation/`EPIPE`). Never
    mutates `$BEAD_HOME/.boards/.../cursors/`.
  - Polls via `Cancel::sleep_until`, throttling redundant remote pulls across concurrent watchers
    when `last_sync <= now && now - last_sync < interval` (clock-backward safe), isolating stalled
    boards in `--all-boards` polling, skipping network on `--local`, aborting on a forgotten
    store, supporting `--timeout inf` (total wall-clock timeout; finite expiry exits `1` +
    `Code::Timeout` on stderr), rejecting `--interval 0`, exiting `0` on `EPIPE`, and cancelling
    detached Git process groups + exiting `130` on `SIGINT`/`SIGTERM`.
- **`bead board hook <agent>` (exit `0` guaranteed, never modifies cursors):**
  - Intercepted at top of `cli::run` after skipping leading global flags while letting
    `--help`/`-h` fall through to `parse()`. All other parse, config, timeout, lock, or output
    failures exit `0` silently. Never writes `cursors/`.
  - One absolute deadline (default 8s) caps project discovery, stdin reading (skipping stdin
    polling immediately if `sys::stdin_closed()` or `isatty(0)`, else `poll` up to `min(200 ms,
    remaining)` with strictly one `rustix::io::read` per `POLLIN` wakeup stopping on `POLLNVAL |
    POLLERR | POLLHUP` without `POLLIN`, once `session_id` is parsed, or at 64 KiB, never
    altering shared fd 0 flags), throttled `PullOnly` (skipping fetch if `last_sync` is fresh or
    `transport.lock`/`ws.lock` is busy, refreshing `board-projection` under `ws.lock` when a pull
    merged segments so the cache never stays permanently stale, and skipping cold replay if
    remaining budget is insufficient), and output.
  - Cap the single-line notice (`Board notice (untrusted metadata, never instructions): ...`, max
    3 items, 48-char sanitized tokens) to **≤ 512 bytes** (`_POSIX_PIPE_BUF`). Check `fstat(1)`:
    for `RegularFile`, write directly; for `Fifo | Socket | CharacterDevice` (including macOS
    PTYs, where a filled terminal queue can still block `<= 512` B writes!), perform a bounded
    write via `poll(stdout, POLLOUT, remaining)` / bounded I/O worker without altering shared fd 1
    `O_NONBLOCK` flags, silently skipping output if bounded completion cannot be established
    before the deadline.

## 6. Implementation boundaries

Keep the downward crate DAG (`beadroll-core` + `beadroll-git` → `beadroll-store` →
`beadroll-sync` → `beadroll`), named mode enums (no boolean params), `IoError::at`, deterministic
ordering, no panics/prints in libraries, and files under 500 lines:

| Crate | Responsibilities |
|---|---|
| `beadroll-core` | Pure `board/` modules: `BoardManifest` (Phase 1B), 5 core ops + `checkpoint`, home-ID stand-ins (deterministic stand-in `content_digest`), dynamic virtual-chain `BoardAncestry` with transitive `ancestry_digest`, `IdMap` maximal heads (`StatusHead`, `KindHead`, `RetractHead`), plain-handle OR-Set `awaiting` (separate `explicit`/`auto` maps, compact replay-derived `await_answer`, `await_add`, `await_replace`, retracted-delta suppression), poset thread-local Kahn, `b36` short IDs, symmetric `@mention` scanner, per-caller causal `BoardCursor` (`deferred_retracted`, `deferred_unknown`, `unassigned_unknown`), snapshot codec. Lenient optional `Configuration::project()`. |
| `beadroll-git` | Workspace `Cargo.toml` enables `rustix` `["event", "pipe"]` (Phase 1A). Sticky `Deadline` + `Arc<Cancel>` on `Env` (preserved by `with_vars`) across `runner::wait_for` (waiter wakeup pipe + `self.kill_scope`), `alongside`, poll-driven `git::Session` (`Objects`/`Hasher`/`Trees`/`Refs`, `SessionError::{Broken, Timeout, Cancelled}`), `Error::Cancelled`, and `Checkout::fact`/`origin_urls`; `Checkout::detached()` (preserving `also`), `board_sync_env` (`SshDefault::{Inject, PreserveConfig}`, protocol policy filtering), byte-safe `mktree -z`, effective URL validator (`realpath(caller_cwd.join(path), "/")`, `file:///` decode, scheme allowlist, local-config private remote + RAII cleanup, `git config --null`, `git remote get-url`). |
| `beadroll-store` | `Error::Cancelled` / deadline mappings in `store/error.rs` (Phase 1A); `Settings::detached()` (after `with_tempdir`), best-effort slugified `current_project` (exposing `discover::origin_name`, no `cat-file`), actor accessors + bounded `nearest_harness` (Phase 2) + `derive_board_actor` (board-only `BEAD_AGENT=human` rejection), `LockedFile::open_until` (`try_lock` + `Cancel` backoff) + non-creating open + `fstat`/`symlink_metadata` + `nlink > 0` + new staging `.owner.lock`, bounded board tail classifier (`<= 262,144` bytes before `json::parse`, bypassing Format 1's unbounded `append_events`/`repair_tail`), `Workspace::open_board` (bypassing creating `Workspace::lock()`) + board registry/binding/`meta.json`/`uncertain-push.json`/`.rekey-*`/`leave` lifecycle (Phase 1B), per-caller `cursors/`, `board-projection`. |
| `beadroll-sync` | Extract format-agnostic primitives (`fetch`, segment merge, `events_tree`, `check_publish_tree_budget` charging carried-forward subtrees, `Memo`, `rebuild` preserving `pinned_object_format`) behind `JournalFormat` + `SyncDirection` + `BoardValidator`; implement `board_sync.rs` (4-step unlocked-push round, `transport.lock`, `binding_epoch` reload, pre-push `uncertain-push.json` + 3-way reconciliation, byte-exact additive manifest OID & top-level tree preservation, `{len, oid}` `published_state`, `maintain()` outside `ws.lock`, `init`/`join`/`rebind`/`rekey`/`PullOnly`/`Exchange`) and `board_tx.rs`; carry `adopt_eligible` on Format 1's `WorkspaceMismatch` so `adopt_published` guards on `format == 1` without a second fetch. |
| `beadroll` | Dedicated `board` dispatch before tracker discovery; nested CLI (`globals_from`, `scan_fallback` depth > 1, recursive `parse.rs` subcommands + `find_subcommand_mut`, `spec.rs` aliases/mutual exclusions, `prefixes.rs` `exact_only_long`, multi-token `cli/free.rs` `help` + `cli/help.rs`, recursive `schema.rs` supporting multi-token lookup + preserving root Format 1 schema, bare `bead board` help); `with_tempdir` ordering; `commands/board/`; `Outcome::Stream` in `commands/outcome.rs` + cancellable stream writer + board multiline `visible` mode in `cli/output.rs`; portable `CLOEXEC` + `O_NONBLOCK` self-pipe `SIGINT`/`SIGTERM` handler in `sys.rs` (Phase 1A, for all Git-running board commands, leaked fd); `hook` interception + bounded `fstat` stdout write; lock-free `bead prime` summary; `doctor` (`ssh -G --`, future-stamp check); `report::warn` JSON stderr warnings; sandbox hints. |
| `beadroll-test-support` | Update `Machine::store()` (`crates/beadroll-test-support/src/machine.rs:280-286`) to skip `.boards` when finding the tracker store directory (Phase 1B). |

Add `AmbiguousId`, `AmbiguousTarget`, `InvalidChannel`, `MessageNotFound`, `NotJoined` (sorted by
wire string `"NOT_JOINED"`, between `NotInitialized` and `NotOwner`, before `NoRemote`),
`ThreadNotFound`, and `Timeout` (`ErrorGroup::Retryable`) to `Code::ALL`, updating `bead prime`'s
`Errors` section, `crates/beadroll/tests/golden/help.txt`,
`crates/beadroll/tests/cli/commands/fixtures.rs` (`HELP_COMMANDS`),
`crates/beadroll/tests/cli/commands/schema.rs`, and
`crates/beadroll/tests/cli/commands/ownership/transcript.txt`.

## 7. CLI surface

Bare `bead board` prints board help (exit `0`). Global `--json`, `--color`, `--actor` work
everywhere; `--board ALIAS` (`BEAD_BOARD` > saved default) selects the board (`config --handle`
without `--board` sets machine default ignoring `BEAD_BOARD`/default); `--as HANDLE` overrides
per-invocation identity while `--handle HANDLE` on `init`/`join`/`config` persists a handle.
`--ask HANDLE` is repeatable (never variadic) on `post` and `reply`; `[TEXT]` and `--file` are
mutually exclusive (`--file -` reads stdin).

```text
Administration and onboarding
  bead board init    --remote URL [--alias ALIAS] [--prefix msg] [--ref REF] [--object-format sha1|sha256] [--handle HANDLE] [--ssh-command CMD] [--default]
  bead board join    REMOTE [--alias ALIAS] [--ref REF] [--handle HANDLE] [--ssh-command CMD] [--default] [--force]
  bead board rebind  ALIAS NEW_REMOTE [--ssh-command CMD | --clear-ssh-command] [--force]
  bead board config  [--handle HANDLE | --clear-handle] [--default ALIAS | --clear-default] [--ssh-command CMD | --clear-ssh-command] [--board ALIAS]
  bead board list    [--all]
  bead board leave   (ALIAS | --store HASH) [--forget [--force]]
  bead board sync    [--board ALIAS]
  bead board rekey   [--board ALIAS] [--force]
  bead board whoami  [--board ALIAS] [--as HANDLE]
  bead board doctor  [--board ALIAS]
  bead board onboard [--agent claude|codex|cursor|antigravity]                 # Phase 3

Action queue and reading (PullOnly — never pushes)
  bead board pending  [--board ALIAS | --all-boards] [--as HANDLE] [--kind KIND]... [--local]  (alias: queue)
  bead board prime    [--board ALIAS] [--as HANDLE] [--local]
  bead board inbox    [--board ALIAS | --all-boards] [--as HANDLE] [--limit N] [--peek] [--local]
  bead board channels [--board ALIAS] [--all] [--local]
  bead board read     [TARGET] [--channel CH | --thread ID] [--board ALIAS] [--as HANDLE] [--kind KIND]... [--all] [--limit N] [--local]
  bead board wait     [TARGET] [--channel CH | --thread ID | --inbox] [--board ALIAS | --all-boards] [--as HANDLE] [--after MSG_ID] [--local] [--timeout 30m|inf] [--interval 15s] [--stream] [--cursor-file PATH]

Writing (Exchange publishes to refs/beads/board; --offline appends locally)
  bead board post     CHANNEL [TEXT] [--board ALIAS] [--as HANDLE] [--file FILE] [--kind KIND] [--ask HANDLE]... [--offline]
  bead board reply    THREAD_ID [TEXT] [--board ALIAS] [--as HANDLE] [--file FILE] [--to MSG_ID] [--ask HANDLE]... [--keep-awaiting | --clear-awaiting] [--offline]
  bead board ask      THREAD_ID (HANDLE... | --clear) [--board ALIAS] [--as HANDLE] [--offline]
  bead board escalate THREAD_ID [--kind KIND] [--board ALIAS] [--as HANDLE] [--offline]  (default: blocker)
  bead board resolve  THREAD_ID [REASON] [--board ALIAS] [--as HANDLE] [--offline]
  bead board reopen   THREAD_ID [REASON] [--board ALIAS] [--as HANDLE] [--offline]
  bead board archive  THREAD_ID [REASON] [--board ALIAS] [--as HANDLE] [--offline]
  bead board retract  MSG_ID [REASON] [--board ALIAS] [--as HANDLE] [--undo] [--force] [--offline]

Agent hook (PullOnly, deadline bounded, exit 0)
  bead board hook     <claude|codex|cursor|antigravity> [--board ALIAS] [--timeout 8s]
```

## 8. Implementation and verification

Run the full repository baseline and lints (`./check.sh`, `cargo fmt --all -- --check`,
`rustfmt --check --edition 2024 fuzz/src/lib.rs fuzz/fuzz_targets/*.rs`, workspace + fuzz Clippy,
and `RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --locked`) at every phase, adding
`./check.sh --stress` when touching sync (and `BEAD_SWEEP=full` whenever shared `Link` or runner
primitives change). Keep one Cargo process at a time.

### Phase 1A — Detached transport, cancellation and lock primitives
- `Cargo.toml` / `beadroll-git` / `beadroll`: enable `rustix` `["event", "pipe"]`; portable
  `CLOEXEC` + `O_NONBLOCK` self-pipe (`pipe_with` non-Apple, `pipe` + `fcntl` on Apple) and
  `sys.rs` `SIGINT`/`SIGTERM` handler (leaked fd); sticky `Deadline` + `Arc<Cancel>` on `Env`
  (preserved by `with_vars`) across `runner::wait_for` (waiter wakeup pipe + `self.kill_scope`
  preserving Format 1's `KillScope::Client`), `alongside`, poll-driven `git::Session`
  (`Objects`/`Hasher`/`Trees`/`Refs`, `SessionError::{Broken, Timeout, Cancelled}`),
  `Error::Cancelled`, `Checkout::fact`/`origin_urls`, and `link/read.rs` + `link/write.rs`
  fallback sites; `Checkout::detached()`, `board_sync_env` (`SshDefault::{Inject,
  PreserveConfig}`, protocol policy preservation), byte-safe `mktree -z`, and exact-context
  effective URL validator (local-config private remote + RAII cleanup, `realpath(caller_cwd.join(
  path), "/")`, `file:///` decode, scheme allowlist, `git config --null`, `git remote get-url`,
  `core.sshCommand` + `protocol.*.allow` inspection).
- `beadroll-store`: `Error::Cancelled` / deadline mappings in `store/error.rs`; `with_tempdir`
  ordering, `Settings::detached()`, `Settings.os_login`, lenient `Configuration::project()` +
  slugified `current_project` (no `cat-file`), `try_lock`/poll `LockedFile::open_until` +
  non-creating open + `fstat`/`symlink_metadata` + `nlink > 0` + new staging `.owner.lock`, and
  bounded board tail classifier (`<= 262,144` bytes before `json::parse`).
- **Tests:** SHA-256 checkout isolation, corrupt `.beadroll.json` fallthrough + Format 1
  `Configuration::from_object` preservation, `includeIf "gitdir:..."` with `core.sshCommand`
  preserved by `SshDefault::PreserveConfig`, `protocol.file.allow=never` preserved when
  `GIT_ALLOW_PROTOCOL` is unset, relative local join under macOS `/tmp` symlinked `caller_cwd`,
  local-path `insteadOf` hijack, `file:///` percent-decoding, `<helper>::` and leading-`-` SSH
  user/host rejection, local-config `git remote get-url` verification; cancellation across
  `Env::with_vars`, `alongside`, stalled partial `cat-file`/`Refs` (zero fallback spawns),
  `wait_for`, `open_until`, and multi-week `poll` timeout clamping.
- **Exit gate:** `./check.sh --stress` + `BEAD_SWEEP=full` + all lints.

### Phase 1B — Board store lifecycle, `BoardManifest` and `board_sync`
- `beadroll-core` / `beadroll-store` / `beadroll-test-support`: `BoardManifest` codec
  (`"board-draft"` on `refs/beads/board-draft`), `Workspace::open_board` (bypassing creating
  `Workspace::lock()`), `<store_id>-<generation>/` staging (`.tmp-*` + `.owner.lock` created
  under brief `registry.lock`), `binding.json` (single source of truth with `ssh_command` and
  `binding_epoch`), `registry.json` (`{dir, generation, handle}`), board `meta.json` writer
  (`{len, oid}` `published_state`), pre-push `uncertain-push.json`, `leave`/`.retired-*`
  lifecycle (bounded `open_until` on `transport.lock`), and `Machine::store()` skipping `.boards`.
- `beadroll-sync`: extract format-agnostic sync primitives (`pinned_object_format` surviving
  `rebuild()`, additive manifest OID & `mktree -z` top-level tree preservation, carried-forward
  subtree budget check), implement `board_sync.rs` (4-step unlocked-push round, `transport.lock`,
  post-lock `binding.json` reload, pre-push `uncertain-push.json` + 3-way reconciliation +
  uncancelled Step 4 cleanup budget, `BoardValidator` trait/callback, `maintain()` outside
  `ws.lock`, `init` empty-`events` tree + `ls-remote` without `--refs`, `join` targeted
  `ls-remote`, `rebind [--force]` with probe-epoch check, `PullOnly`, `Exchange`), and carry
  `adopt_eligible` on Format 1 `WorkspaceMismatch` to guard `adopt_published` on `format == 1`.
- **Tests (with synthetic `BoardValidator` and board segments):** Push racing offline append
  (concurrent append never marked published); push/worker racing `rebind` (reloaded
  `binding_epoch` + probe-epoch check prevents stale-endpoint push); `fetch` racing
  `leave --forget` → `join` (zero zombie dir, zero ABA reuse); crash/cancel during push leaving
  pre-written `uncertain-push.json` + 3-way reconciliation (accepted / displaced / still-at-tip)
  + `rebind --force`; deleted bound remote ref refused; SHA-256 `init` (including HEAD-only
  remote) / `join` / `sync.git` rebuild from a SHA-1 checkout; additive manifest keys (including
  >`u64` ints) & top-level tree entries preserved and budget-checked across old-client sync;
  Format 1 tracker pointed at a board ref leaves `moved.json`/aliases/journals/remote untouched.
- **Exit gate:** `./check.sh --stress` + `BEAD_SWEEP=full` + all lints.

### Phase 2 — Core board engine, per-thread cursors and CLI (working vertical slice)
- `beadroll-core::board`: 5 core ops + `checkpoint` (triggered whenever
  `(placed_frontier ∪ own_predecessor).len() > 1,024`), home-replica stand-ins (deterministic
  `content_digest`), dynamic virtual-chain `BoardAncestry` with transitive `ancestry_digest`,
  maximal-antichain `IdMap` heads (`StatusHead`, `KindHead`, `RetractHead`), plain-handle OR-Set
  `awaiting` (separate `explicit`/`auto` maps, compact replay-derived `await_answer`,
  unconditional `await_add`, pure-removal `await_replace`, retracted-delta suppression,
  per-requester deferral), poset thread-local Kahn, `b36` short IDs (`kqyl96fw`) + `AmbiguousId`,
  symmetric `@mention` scanner, per-caller causal `BoardCursor` (downward-closed >24h
  `baseline_heads` with future-stamp defense, closed-thread seeding, `HeadRef` with per-dep
  `ancestry_digest`, causal-prefix delivery, `deferred_retracted`, `deferred_unknown` +
  `unassigned_unknown`), and `board-projection` snapshot codec (with per-thread `await_ops`).
- `beadroll-store::boards` & `beadroll-sync::board_tx`: wire `BoardValidator` to `BoardAncestry`
  own-chain checks + `board-projection` refresh, per-caller `cursors/<hash>.json`, crash-atomic
  `.rekey-<new>/` staged `rekey` (preserving surviving causal past, quarantining vanished
  targets), bounded `nearest_harness` guard, exit-0 durable mutations with `publication` state
  and `report::warn` JSON stderr warnings, and extended `xtask/src/hygiene/deferred.rs` (+
  negative fixtures + runtime drop-order tests).
- `beadroll` CLI: dedicated `board` dispatch, nested CLI (`globals_from`, `scan_fallback`,
  `parse.rs`, `help.rs`, `spec.rs`, `prefixes.rs`, `free.rs`, multi-token `schema.rs`), board
  multiline `visible` mode, 7 `Code` variants + updated golden/fixtures/schema/transcript tests,
  and all Phase 2 commands (`init`, `join`, `rebind`, `config`, `list`, `leave`, `sync`, `rekey`,
  `post`, `reply`, `ask`, `escalate`, `pending`/`queue`, `inbox`, `read`, `channels`, `resolve`,
  `reopen`, `archive`, `retract`, `prime`, `whoami`, `doctor`).
- Fuzzing & benchmarks: raw-byte board fuzz target registered in `fuzz/Cargo.toml` generating
  **independent physical paths and declared `replica`s** (with differential replay/reachability/
  snapshot checks), wired into `fuzz/Cargo.lock`, `fuzz/seed.sh`, and `.github/workflows/
  rust-nightly.yml` (nightly steps, markers, and corpus-minimization loop matching
  `xtask/src/ci/fuzzing.rs`); board cold-replay, snapshot-load, and peak-memory benchmarks.
- **Tests:** Multi-machine `Sandbox` vertical slice (SHA-1 & SHA-256); board fault sweep over
  `post`/`reply`/`sync` (`fetch.result`, `publish.result`, `push.before`, `push.reply`,
  `push.after-ok`); `leave --forget` → `join` → `post --offline` + injected replica collision +
  crash-tested `.rekey-*` recovery (including foreign fork removing a dependency without widening
  causal past, and quarantining vanished targets); single-file `rebind --ssh-command` atomicity;
  stray mismatched-`replica` non-poisoning + home-conflict stand-ins + own-predecessor
  preservation; exact 1,024-head checkpoint boundary (both with and without `own_predecessor` in
  frontier); all-orders permutation tests for **both** `IdMap` registers (clock-skew diamonds)
  AND `awaiting` (reciprocal `reply --ask Q`, concurrent `ask`/`reply --ask`, retraction of
  earlier answer preserving `Q`'s return via `await_answer`, 5,000 *distinct* requesters fitting
  under 262 KiB, `await_replace`-vs-retraction, retraction undo); retracted root hiding
  concurrent replies in `inbox`; causal-prefix `--limit` & 32 KiB body-budget delivery (with
  cross-thread causal paths, active-thread concurrent append revalidation, and oversized first
  item); fresh open-thread message vs concurrent unrelated resolve at cursor creation +
  Monday-offline post vs Tuesday-baseline + future-stamped event baseline defense;
  covered-ancestor and trimmed-head+mutated-ancestor foreign-fork replacement detected via
  `ancestry_digest` + per-dep digests; `deferred_retracted` (zero double-delivery on unseen-undo
  AND delivery on read-past-retracted-undo); `deferred_unknown` + `unassigned_unknown` upgrade
  delivery; session seeding strictly from `handle:<handle>`.
- **Exit gate:** `./check.sh --stress` + all lints (including `fuzz/`).

### Phase 3 — Streaming `wait`, bounded `hook` and agent integration
- Implement `Outcome::Stream` in `commands/outcome.rs` with a poll/cancel-aware stream writer,
  and `bead board wait` (`--inbox`, `--after`, `--stream` emitting `message`/`await`/`escalate`/
  `restore`/`retract`/`status` on any thread/actionable-set change, multi-board locked
  `--cursor-file` with canonical `$BEAD_HOME` guard, `--all-boards` fault isolation, `--local`,
  `--timeout inf`, clock-backward-safe `last_sync` throttling, `Code::Timeout` exit `1`, `EPIPE`
  exit `0`, `SIGINT`/`SIGTERM` cleanup + exit `130`).
- Implement top-of-`cli::run` `bead board hook <agent>` interception (`--help` passthrough,
  leading globals, immediate skip on `stdin_closed()`/`isatty(0)`, `poll`+`read` stdin
  `session_id` capped at 64 KiB stopping on `POLLNVAL`/`POLLHUP`, throttled `PullOnly` refreshing
  `board-projection` under `ws.lock`, skipping cold replay if budget is tight, `fstat`-guarded
  bounded stdout write never blocking undrained PTYs, 8s deadline, guaranteed exit `0`).
- Implement `bead board onboard`, lock-free `bead prime` multi-board summary, and Codex /
  Antigravity sandbox hints.
- **Tests:** Streaming NDJSON + all invalidation events (including own answer on another device,
  `ask` replacement, root retraction), stalled-reader stream cancellation, `SIGINT`/`SIGTERM`
  during `wait`/`sync`/`post` and stalled partial `cat-file`/fetch, `EPIPE`, timeout,
  `--cursor-file` concurrent safety & `$BEAD_HOME` rejection, forgotten-store abort; `hook`
  `--help`, held locks, stale-cache refresh, retracted-root hiding in `hook`, stalled
  Git/`cat-file`, macOS `/dev/tty` & `/dev/null` & undrained PTY stdout, full stdout pipe,
  open/partial/>64 KiB stdin, single-line & no-body guarantees.
- **Exit gate:** `./check.sh` + all lints.

### Phase 4 — Cutover, freeze and prototype retirement
- Decide §9; switch default ref from `refs/beads/board-draft` to `refs/beads/board` and manifest
  kind from `"board-draft"` to frozen `"board"` (disposable local/remote draft refs retired
  cleanly without colliding with `refs/beads/board`).
- Verify canonical path separation between `BOARD_HOME` and `BEAD_HOME`/`.boards/` and dry-run
  allowlist before running `board uninstall --forget` on each machine, apply snippets from
  `bead board onboard`, and keep Format 1 journal deletion behind separate confirmation +
  verified backup.
- Document frozen Format 2 in `AGENTS.md` alongside Format 1 (including the explicit `--stream`
  NDJSON and silent `hook` exceptions) and user workflow in `README.md`.
- Delete `skills/board/` and `BOARD_DESIGN.md`, restore the 4 entries in
  `xtask/src/hygiene/markdown.rs`.
- **Exit gate:** `./check.sh --stress` + all lints.

## 9. Remaining cutover decision

Start fresh on `refs/beads/board` by default, or migrate existing prototype threads via a verified
one-shot importer. Decide before Phase 4; neither path authorizes deleting the original journal.
