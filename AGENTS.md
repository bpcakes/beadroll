# Working on beadroll

beadroll is a Beads-compatible issue tracker for coding agents working across git worktrees and
machines (`Cargo.toml`, Rust 1.100 pinned by `rust-toolchain.toml`). `cargo build --package
beadroll` builds `target/debug/bead`; `cargo install --locked --force --path crates/beadroll
--root ~/.local` from the checkout root installs `~/.local/bin/bead`.

## Documentation policy

Only three markdown documents exist in this repository (`xtask` enforces this, alongside the
temporary `skills/board/SKILL.md` entry point for the board prototype):

- `README.md` — user guide, CLI quick start, Beads migration, and configuration.
- `AGENTS.md` (`CLAUDE.md` includes `@AGENTS.md`) — contributor rules, crate boundaries, Format 1,
  testing, and release workflow.
- `CHANGELOG.md` — release notes, populated from `git log` only when cutting a release.

Keep comments minimal: rely on readable code and types, keeping `// SAFETY:` blocks,
`compile_fail` doctests, and short plain-English notes only where a non-obvious invariant would
otherwise be hidden. Never cite external tracker IDs (`roll-XXXX`) or unexplained private codes
(`X03`, `G55`, etc.) in source (`xtask` enforces this), and never add per-crate markdown files.
**Do not touch markdown files on internal refactors, bug fixes, or performance work.** Update
`README.md` or `AGENTS.md` only when user-facing CLI behavior, configuration, contributor rules,
or Format 1 changes, and do not append per-PR `[Unreleased]` entries to `CHANGELOG.md`.

## Layout

- `crates/` — six crates that depend only downwards (enforced by Cargo):
  `beadroll-core` (pure: strict JSON and text, event validation, journals, causal replay,
  projections, queries, views, Beads import/export, `published::Tree` and `Snapshot`; no I/O,
  processes, clock, or environment) and `beadroll-git` (the only code that starts `git`, always
  the `git` binary in an explicit `Env`, never a library) → `beadroll-store` (`Settings`,
  `BEAD_HOME`, `0700`/`0600` store files, `LockedFile` flock unlocked before close, `fsync(2)`
  atomic writes, checksummed caches, workspace/remote discovery, actor detection, failpoints) →
  `beadroll-sync` (transactions, remote `Link`, `synchronise`, 24-round coordinated ownership,
  receipts, fences; projections and payloads dropped outside the store lock) → `beadroll` (`bead`
  binary: `commands` and `cli`, the only code reading env, cwd, and wall clock); plus
  `beadroll-test-support` (`Sandbox` and `Machine` fixtures for black-box tests).
- Tests — unit tests beside code, and one integration-test binary per crate (`crates/<crate>/tests/<name>/main.rs`)
  organized by subject (`replay`, `storage`, `compat`, `commands`, `protocol`, `hardening`, and
  the slow `stress` and `sweep`), plus fixed reference outputs in `crates/beadroll/tests/golden/`
  and cross-version wire checks in `crates/beadroll/tests/cli/parity/`.
- `xtask/` — `cargo xtask check|coverage|timing|bead`, plus CI and repository hygiene tests.
- `fuzz/` — separate nightly workspace (`fuzz/rust-toolchain.toml`) with cargo-fuzz targets
  `segment` and `import`. Seed and keep corpora and `-artifact_prefix` outside the checkout
  (`fuzz/seed.sh ~/.cache/beadroll-fuzz`); never copy real tracker data into the repository.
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
- CLI `--json`: one UTF-8 JSON document on stdout; errors on stderr as ASCII-escaped
  `{"error": {"code": …, "message": …, "retryable": …, "hint": …}}` (plus optional `"details"`);
  exit `0` on success or closed stdout (`EPIPE`/`EIO`), `1` on error, `2` on `USAGE`. Never
  regenerate `tests/golden/` or `parity` fixtures to hide an unintended diff.

## Rules every crate keeps

- **No ambient state in libraries.** Only `beadroll::cli` reads environment variables, the working
  directory, and the wall clock (`Settings.clock`: `now_ns` for event stamps, `real_ns` for local
  wall time), passing explicit `Settings`, `Env`, and paths downwards.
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
  documented `// SAFETY:` blocks: `beadroll::sys`, `beadroll_git::runner`, and
  `xtask::timing::heap`.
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
  `BEAD_SWEEP_CONCURRENT=1` (744-schedule ownership sweep variants), `RT_HOME` (`roundtrip.py`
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
