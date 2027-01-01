# Working on beadroll

beadroll is a Beads-compatible issue tracker for coding agents working across git worktrees and
machines (`Cargo.toml`, Rust 1.100 pinned by `rust-toolchain.toml`). `cargo build --package
beadroll` builds `target/debug/bead`; `cargo install --locked --force --path crates/beadroll
--root ~/.local` from the checkout root installs `~/.local/bin/bead`.

## Documentation policy

Only three markdown documents exist in this repository (`xtask` enforces this, alongside the
temporary `skills/board/SKILL.md` entry point for the board prototype):

- `README.md` — user guide, CLI quick start, boards workflow, Beads migration, and configuration.
- `AGENTS.md` (`CLAUDE.md` includes `@AGENTS.md`) — contributor rules, crate boundaries, Format 1
  and Format 2 contracts, testing, and release workflow.
- `CHANGELOG.md` — release notes, populated from `git log` only when cutting a release.

Keep comments minimal: rely on readable code and types, keeping `// SAFETY:` blocks,
`compile_fail` doctests, and short plain-English notes only where a non-obvious invariant would
otherwise be hidden. Never cite external tracker IDs (`roll-XXXX`) or unexplained private codes
(`X03`, `G55`, etc.) in source (`xtask` enforces this), and never add per-crate markdown files.
**Do not touch markdown files on internal refactors, bug fixes, or performance work.** Update
`README.md` or `AGENTS.md` only when user-facing CLI behavior, configuration, contributor rules,
or Format 1 / Format 2 contracts change, and do not append per-PR `[Unreleased]` entries to
`CHANGELOG.md`.

## Layout

- `crates/` — six crates that depend only downwards (enforced by Cargo):
  `beadroll-core` (pure: strict JSON and text, event validation, journals, causal replay,
  projections, queries, views, Beads import/export, `published::Tree` and `Snapshot`, plus pure
  Format 2 `board` replay, awaiting OR-Set, per-caller cursors, and snapshot codec; no I/O,
  processes, clock, or environment) and `beadroll-git` (the only code that starts `git`, always
  the `git` binary in an explicit `Env`, never a library) → `beadroll-store` (`Settings`,
  `BEAD_HOME`, `0700`/`0600` store files, `LockedFile` flock unlocked before close, `fsync(2)`
  atomic writes, checksummed caches, workspace/remote discovery, actor detection, failpoints, and
  `.boards/` detached board stores, cursors, and snapshots) → `beadroll-sync` (transactions,
  remote `Link`, `synchronise`, 24-round coordinated ownership, receipts, fences, plus `board_sync`
  and `board_tx`; projections and payloads dropped outside store locks) → `beadroll` (`bead`
  binary: `commands` and `cli`, the only code reading env, cwd, and wall clock); plus
  `beadroll-test-support` (`Sandbox` and `Machine` fixtures for black-box tests).
- Tests — unit tests beside code, and one integration-test binary per crate (`crates/<crate>/tests/<name>/main.rs`)
  organized by subject (`replay`, `storage`, `compat`, `commands`, `protocol`, `hardening`, and
  the slow `stress` and `sweep`), plus fixed reference outputs in `crates/beadroll/tests/golden/`
  and cross-version wire checks in `crates/beadroll/tests/cli/parity/`.
- `xtask/` — `cargo xtask check|coverage|timing|bead`, plus CI and repository hygiene tests.
- `fuzz/` — separate nightly workspace (`fuzz/rust-toolchain.toml`) with cargo-fuzz targets
  `segment`, `import`, and `board_segment`. Seed and keep corpora and `-artifact_prefix` outside
  the checkout (`fuzz/seed.sh ~/.cache/beadroll-fuzz`); never copy real tracker data into the
  repository.
- `infra/` — stdlib-Python cross-machine and real-export drivers with explicit process deadlines,
  plus `test_*.py` unit tests.
- `skills/` — what agents load rather than build. `skills/board` is the prototype of a message
  board for people and agents across projects, stdlib Python over `bead`: `scripts/board` (what
  each command prints; its docstring says what it needs), `scripts/messages.py` (the board
  through bead), `scripts/homes.py` (the homes Claude Code and Codex have on a machine, and what
  `board setup` puts in each) and `SKILL.md`, which sends an agent to `board prime`. It is here
  to be tried before `bead` learns the same commands, and goes when it has. No step of the
  baseline runs it; `python3 -B -m unittest discover -s skills/board/scripts` runs its tests.

## Format 1 contract

Format 1 (`"v": 1` on events, `"format": 1` in `manifest.json`) is frozen: **changes are additive
only** so older clients quarantine unfamiliar events under `integrity`, preserve them across sync,
and apply them once upgraded.

- Store layout (`0700` dirs, `0600` files regardless of umask; checkout files follow umask):
  - `$BEAD_HOME/replica.json`: `{"id": "<8 hex>", "alias": "<host>"}` (ASCII-escaped, spaced;
    installed via `link(2)` so first writer wins; hostname stays local).
  - `aliases.json`, `moved.json`, `<ws>/meta.json`: `indent=1`, ASCII-escaped, no trailing newline.
    `meta.json` stores `remote` (only when non-`origin`), `name`, `last_sync`, `published`, and
    `published_to`.
  - `<ws>/lock`: `flock(2)` exclusive; `<ws>/events/<machine>/NNNNNN.jsonl`: compact UTF-8 JSONL
    in fixed key order `v, id, replica, deps, actor, op, issue, data[, where]`, `O_APPEND` +
    `fsync(2)`, rotated at `BEAD_ROTATE_BYTES` (torn tails saved as `*.torn-<ns>`).
  - `<ws>/events/<machine>/claims/<event-id>.json`: immutable accepted attempts (compact JSONL,
    atomic write; mismatches saved as `*.fork-<ns>`).
  - `<ws>/pending/<id>.json` and `<id>.command`: pending attempt and command receipt. Receipts sign
    `{"actor": …, "args": …, "request": …}` with sorted keys, ASCII escapes, spaced separators, and
    no trailing newline (`parity::receipts` pins the bytes).
  - `.beadroll.json` (in checkout): `indent=1` + `"\n"`, ASCII-escaped, preserving existing key
    order.
  - Disposable caches (`<ws>/projection`, `<ws>/projection-texts`, `<ws>/history`,
    `<ws>/sync.git/journal-memo`) are build-scoped and outside Format 1: un-fsynced atomic
    replacements verified by checksums/identities, falling back to journal replay on any mismatch.
- Published ref (`refs/beads/journal`): `manifest.json` (`{"format": 1, "workspace": "<id>"}\n`)
  plus byte copies of `events/<machine>/NNNNNN.jsonl` and `events/<machine>/claims/<id>.json`,
  committed via `commit-tree` (`bead <claim|fence|sync> <12 hex>`, `bead <bead@localhost>`) and
  pushed `--porcelain --no-verify` as a fast-forward.
- CLI `--json`: one UTF-8 JSON document on stdout (see Format 2 below for `bead board wait
  --stream` and `bead board hook` exceptions); errors on stderr as ASCII-escaped
  `{"error": {"code": …, "message": …, "retryable": …, "hint": …}}` (plus optional `"details"`);
  exit `0` on success or closed stdout (`EPIPE`/`EIO`), `1` on error, `2` on `USAGE`. Never
  regenerate `tests/golden/` or `parity` fixtures to hide an unintended diff.

## Format 2 contract (boards)

Format 2 (`"v": 2` on events, `"format": 2` and `"kind": "board"` in `manifest.json`) is frozen:
**changes are additive only**. Unknown optional keys in `manifest.json` (preserved by raw blob OID
when the four authoritative fields match) and unknown top-level tree entries outside `events/`
(carried forward via `mktree -z` and counted in publish tree budgets) survive sync; unknown ops or
future integer event versions (`v != 2`) with valid envelopes and placed dependencies are recorded
as `BoardDiagnostic` with `TroubleKind::Flaw`, placed inertly as `PlacedKind::Flaw` in
`BoardAncestry`, preserved across sync, and applied once upgraded (non-integer or missing `v` is
`TroubleKind::Invalid`). `is_valid_board_kind` continues to recognize `"board-draft"` solely so
disposable pre-freeze local stores can still be listed, diagnosed (`doctor` warns), and retired via
`bead board leave ALIAS --forget`, while new `init`/`join` enforce `"board"` on `refs/beads/board`.

- Store layout under `$BEAD_HOME/.boards/` (`0700` dirs, `0600` files regardless of umask; leading
  `.` prevents collisions with Format 1 workspace names):
  - `$BEAD_HOME/.boards/registry.lock` + `registry.json` (`indent=1`, ASCII-escaped, no trailing
    newline; `version: 1`, machine `handle`, `default` alias, and per-alias `{dir, generation,
    handle}` only).
  - Per-store ABA-free directory `$BEAD_HOME/.boards/<store_id>-<generation>/` (`store_id =
    Sha256(ref_name + "\0" + workspace)[:16]`, 16-hex random `generation`), with strict 3-lock
    acquisition order `registry.lock` → `transport.lock` → `lock` (`ws.lock`, never held across
    network I/O, `maintain_board()`, or stdout rendering; `BoardProjection` loads in
    `beadroll-sync` go through `Deferred` so drops happen outside `ws.lock`, enforced by `xtask`).
  - `binding.json` (`indent=1`, ASCII-escaped, no trailing newline): sole authoritative record for
    `format`, `kind`, `store_id`, `generation`, `binding_epoch`, per-store minted `replica`,
    `workspace`, `prefix`, transport `object_format`, `ref_name`, `remote`, `endpoint`, and
    `ssh_command`.
  - `meta.json` (compact JSON, no trailing newline): `last_sync` and `published_state` pinned to
    `(endpoint, ssh_command, ref_name, workspace)` storing per-segment `{len, oid}`.
  - `uncertain-push.json` (compact JSON, durably written under `ws.lock` before spawning `git push`
    during installed-store `Exchange` rounds and reconciled 3-way on the next fetch; uncertain
    `board init` pushes fail before store installation and recover via remote check + `board join`),
    `publication-dirty` marker, and staged `.rekey-<replica>/` (cleaned up via
    `.rekey-done-<replica>/`) directories for crash-atomic replica rekeying.
  - `events/<replica>/NNNNNN.jsonl`: compact UTF-8 JSONL in fixed key order
    `v, id, replica, deps, actor, op, target, data`, `O_APPEND` + `fsync(2)`, rotated at
    `BEAD_ROTATE_BYTES`, max 262,144 bytes per encoded line including LF (`*.torn-<ns>`,
    `*.fork-<ns>`). Five core ops (`thread_open`, `message_add`, `thread_status`, `thread_await`,
    `message_retract`) plus internal inert `checkpoint` (emitted while
    `(placed_frontier ∪ own_predecessor).len() > 1,024`, or when compacting `deps` on an event
    whose encoded line would otherwise exceed 262,144 bytes).
    A choice uses a `message_add` with `reply_to`, only an explicit answer, and a canonical
    `Choice: KEY "LABEL"\n[bead choice v1 HEX]` body. The fingerprint binds the channel,
    opening kind, authors, bodies and direct recipients of the root and question, independent of
    rekeyed IDs. A mismatched choice remains readable but contributes no answer on replay.
  - `cursors/<caller_hash>.json` (machine-local only, never pushed; `indent=1` with compact
    fallback under 16 MiB): top-level `baseline_heads` (downward-closed >24h creation baseline),
    `unassigned_unknown` (plus optional `unassigned_unknown_overflow_digest`), and per-thread
    `threads.<thread_uid>.heads` (each carrying transitive `ancestry_digest`),
    `deferred_retracted`, and `deferred_unknown` (plus optional per-thread overflow digests).
  - `snoozes.json` (machine-local only, never pushed). This checksummed list holds up to
    4,096 reminders scoped by store generation, caller and thread UID. Readers take no locks.
    Updates hold `ws.lock` and replace the file atomically.
  - Disposable build-scoped caches outside Format 2: `board-projection` (single-file checksummed
    snapshot cache, un-fsynced atomic replacement under `ws.lock`), `hook-pull-attempt` (un-fsynced
    atomic pull-throttle timestamp for `bead board hook`), and `sync.git/` (`journal-memo`).
- Published ref (`refs/beads/board` by default; valid `refs/beads/<slug>` excluding `journal`,
  `remote`, `fetch`, `claims`, `heads`, and `tags`): `manifest.json`
  (`{"format": 2, "kind": "board", "prefix": "<prefix>", "workspace": "<id>"}\n`, sorted ASCII +
  LF) plus byte copies of `events/<replica>/NNNNNN.jsonl` and any preserved unknown top-level tree
  entries, committed via `commit-tree` (`bead <init|sync> <12 hex>`) and pushed
  `--porcelain --no-verify` with `--force-with-lease`.
- Board CLI contract exceptions:
  - `bead board wait --stream`: writes compact NDJSON (one UTF-8 JSON object per line) to stdout
    instead of a single JSON document.
  - `bead board hook <agent>`: guaranteed exit `0` on parse, config, timeout, lock, or output
    failures (`--help`/`-h` still show usage), bounded by one wall-clock deadline (default `8s`),
    `PullOnly` (never pushes and never mutates `cursors/`, though a stale pull may merge segments
    and refresh `meta.json`, `board-projection`, and `hook-pull-attempt`; when locks are busy or a
    pull times out, it may still emit a cached notice if remaining budget allows, and otherwise
    exits `0` silently), printing at most one `<= 512`-byte single-line untrusted-metadata notice.
  - Durable board writes (`post`, `reply`, `ack`, `ask`, `escalate`, `resolve`, `reopen`, `archive`,
    `retract`): once locally appended and fsynced, publication failures still exit `0`, reporting
    `"publication": "confirmed" | "unconfirmed" | "unknown"` in `--json` and warning on stderr
    (`{"warning": {"code", "message"}}` under `--json`) whenever publication is not confirmed
    (an actual stdout write failure other than closed pipe/EIO still reports `IO` and exits `1`
    even though the local event is already committed).
  - Signal cancellation (`SIGINT`/`SIGTERM` on reads, `sync`, `wait`, or before durable append):
    exits `130`.

## Rules every crate keeps

- **No ambient state in libraries.** Only `beadroll::cli` reads environment variables, the working
  directory, and the wall clock (`Settings.clock`: `now_ns` for event stamps, `real_ns` for local
  wall time), passing explicit `Settings`, `Env`, and paths downwards (`xtask` enforces this, and
  that `git` starts in one place each for the product, its tests, and `xtask`).
- **Boards reach a remote through a `Transport`.** `board_sync` and `board_tx` never name `Link`
  (`xtask` enforces this): `link::Git` is the transport over git, and a board may come to be on
  something else. `BoardRemote` says what a remote may do under which lock.
- **Structured errors with paths.** Crates define precise `thiserror` enums mapping to a `Code`
  (`bead prime` lists all of them). OS errors in `beadroll-store` and `beadroll-sync` always name
  their path via `IoError::at` (`"{strerror}: {path}"`, never `IoError::bare`).
- **No boolean parameters.** `clippy::fn_params_excessive_bools` is denied at `0` across libraries,
  tests, and tooling. Carry named mode enums directly rather than converting back into local bools.
- **No panics, `print*!`, or hash-order leaks in product crates.** `unwrap_used`, `expect_used`,
  `panic`, `todo`, `unimplemented`, `print_stdout`, and `print_stderr` are denied (`cli/output.rs`
  owns standard streams; `xtask` and `beadroll-test-support` allow printing/panicking at crate
  root). Never expose `HashMap`/`HashSet` iteration order in output, files, or events.
- **Lint exemptions and `unsafe`.** Exemptions sit at crate or module roots (`#![allow(...,
  reason = "...")]`), never on items except `beadroll_git::runner::detach` (`unsafe_code`) and
  `sweep::sweep` (`module_inception`), enforced by `xtask`. Workspace `unsafe` is limited to three
  modules, each use documented by `// SAFETY:`: `beadroll::sys`, `beadroll_git::runner`, and
  `xtask::timing::heap`.
- **`beadroll-core` is a library for other programs too.** They read published trackers and boards
  with it, so a public function without a caller in this workspace may have one elsewhere: never
  hide or remove one as unused. `tests/core/outside_readers.rs` reads a tracker as such a program
  does; a function that a reader turns out to need belongs in it.
- **Module and file hygiene.** Any remaining intra-doc links are verified by `cargo doc`; no
  `mod.rs` files; keep Rust files under 500 lines and split by subject well before the 800-line hard
  cap.

## Testing and verification

- **Store safety:** `~/.local/state/beadroll` holds this repository's live tracker. Always set
  `export BEAD_HOME=$(mktemp -d)` in a disposable repository for manual runs, never run `bead`,
  `br`, or `bv` in real checkouts for experiments, and never push test data anywhere except
  `$BEAD_TEST_REMOTE` (never its `main`). Do not alter SSH, git, or shell configuration.
- **Single Cargo process:** run no other `cargo` command in the same checkout while tests run;
  rebuilding `target/debug/bead` mid-run changes its inode and invalidates test projections.
- **Baseline and lints** (run before opening a PR; add `--stress` when touching sync/ownership):
  - `./check.sh` (`cargo xtask check`: nextest suite, doctests, and `infra/` Python unit tests)
  - `cargo fmt --all -- --check` and `rustfmt --check --edition 2024 fuzz/src/lib.rs fuzz/fuzz_targets/*.rs`
  - `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings -D clippy::mod_module_files`
  - `cargo clippy --manifest-path fuzz/Cargo.toml --all-targets --locked -- -D warnings`
  - `RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --locked`
- **Writing tests:** every behavior change includes a test in its subject module, named for the
  contract it checks (never a finding or issue ID, enforced by `xtask`). Inject faults via
  `BEAD_FAILPOINTS` (`crates/beadroll-store/src/failpoint.rs`, `backoff@always=skip`, and
  `beadroll_test_support::Gate` on a `this_build` machine, or `Settings` in-process), and wait on
  external processes with `wait_until` or `Sandbox::await_remote_settled` — never sleeps.
  Tests running `bead` under `ulimit` pass `beadroll_test_support::UNPROFILED`. A test needing
  what a machine may lack (locales, git's translations, `br` and `bv`) is `#[ignore]`d, so a run
  without it reports it skipped, never passed; the locale tests, run anyway, fail without theirs
  (`cargo nextest run --profile locales --run-ignored only`, as CI runs them with both installed).
- **Test and driver variables:** `BEAD_UNDER_TEST` (override `bead` binary path),
  `BEAD_FAILPOINTS` (fault specs; `ownership.before-publish=exit(98)` and
  `ownership.after-publish-ok=exit(99)` for crash tests), `BEAD_SWEEP=full` / `BEAD_SWEEP_GC=1` /
  `BEAD_SWEEP_CONCURRENT=1` (744-schedule ownership sweep variants), `BEAD_SCHEDULES` (how many
  generated board exchanges `board_sync::tests_schedules` runs), `RT_HOME` (`roundtrip.py`
  scratch store), and `BEAD_TEST_REMOTE` / `BEAD_DRIVE_*` / `BEAD_EXPECT_VERSION` (`infra/`
  drivers; see each script's docstring).
- Commit messages state what changed in behavior, in prose.

## Releasing

1. Summarize user-visible changes from `git log vPREV..HEAD` into a dated section in
   `CHANGELOG.md`; bump `[workspace.package] version` in `Cargo.toml`, run `cargo build` to update
   `Cargo.lock`, and run `cargo update --workspace --manifest-path fuzz/Cargo.toml`.
2. Verify `./check.sh --stress` and CI on `main`.
3. `git tag -a vX.Y.Z -m "beadroll X.Y.Z"` and `git push origin main vX.Y.Z`.
4. Upgrade local machines (`cargo install --locked --force --path crates/beadroll --root ~/.local`)
   and verify `bead --version`.

## Work tracking (bead)

This repository tracks its work with `bead` (beadroll): one tracker shared by every worktree,
clone and machine of this repository, stored outside the working tree, never on a code branch.

- Start every session with `bead prime` and follow it. It prints the current workflow, who you
  are and what you hold; it is the source of truth, not this file.
- Find work with `bead ready`, claim an issue before working on it, record progress and decisions
  with `bead comments add`, split follow-ups with `bead create "title" --parent ID`, and close with
  `bead close ID -r "what was done"`. Every write is published at once; when a command says
  "not yet published" (`--offline`, or the remote did not answer), run `bead sync` before you stop.
- A claim belongs to your agent thread and lasts until release, close or takeover. A new session
  continues its own earlier work with `bead takeover ID -r "same task, new session"`; never take
  over someone else's work without a reason you have verified.
- Add `--json` for machine-readable output. Errors are structured; `bead prime` lists the codes
  and what to do about each.
- If a `.beads/` directory is still here, it is history: do not edit it or run `br`/`bd` in this
  repository. `bead export` writes Beads JSONL when another tool needs it.

<!-- Project specifics go here: the issue prefix and the epics to start from, what "done" means
     (tests, docs, merged where), and the branch or PR conventions a close reason should name. -->

Project specifics: the prefix is `roll-`, and most of the backlog hangs off the open epics
(`bead list --type epic`). "Done" means the fast baseline and lints are green and the change is on
`main`. The work-tracking block above is `bead onboard`'s output verbatim (`ONBOARD` in
`crates/beadroll/src/cli/texts.rs`), enforced by test.
