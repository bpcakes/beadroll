# beadroll-store crate guide

## Purpose

`crates/beadroll-store` is this machine's side of bead: the settings the CLI hands down,
`BEAD_HOME`, the store's files and modes, the lock's file, atomic writes, journal segments and torn
tails, attempt and pending files, identity and aliases, workspace discovery and
remote resolution, actor detection, `view`, and the failpoint registry.

## Key entrypoints

- `src/layout.rs`: the names of what the home and each store hold (`replica.json`, `aliases.json`,
  `moved.json`, `meta.json`, `sync.git`; in a store, `events/` and each machine's `claims/`,
  `pending/`, `lock` and the caches `history`, `projection`, `projection-texts`, and
  `sync.git/journal-memo`); a path to one of them joins its constant, never a literal, in this
  crate and in sync.
- `src/workspace/lock.rs`: `Workspace::lock` returns a `WorkspaceLock` owning the OS lock and
  cache phase, and returns `IO` if the same workspace handle already holds a guard. Drop invalidates claim
  identities before releasing the file lock, including unwind, and unlocks the file before it
  closes it: a `flock` lasts until every descriptor of the open file is closed, which a child
  another thread is starting delays until its exec (roll-x9x5). External callers managing their
  own locks retain `set_holding`, which always resets claim caches when entering a locked phase
  and cannot drop an active `WorkspaceLock`'s phase.

- `src/settings.rs`: `Settings` (the variables, the environment git inherits, the working directory,
  the clock; `home()` with the `BEAD_HOME` rules; `checkout` and `fact`: what checkout-side git says
  of the repository, asked once, `crates/beadroll-git/AGENTS.md`; `toplevel`, the checkout's top as
  git names it, whitespace and all), `Clock`, `normalize_path`, `join_path`. For the store's unit
  tests, `Settings::at_home`, a machine whose home is a directory, under failpoints when given;
  `src/testing.rs`, what they share besides: `set_modified`, a file's or directory's time moved.
- `src/fs.rs`: `private_dirs`, `private_dir`, `write_atomic`, `write_cache_parts`, `fsync`,
  `LockedFile` (`src/fs/locked.rs`: exclusive `flock` guards unlocked before descriptor close,
  used by `WorkspaceLock`, `RecapCursor::save` and `projection/writeback.rs`),
  `dir_entries`, `glob_ending`, `abandoned::remove` (the temporary files a killed writer left
  beside the caches, which the projection's write-back removes, `src/fs/abandoned.rs`,
  roll-lqjj.52),
  `read_json_text` and file-read diagnostics (`os_error_str`, `utf8_error`).
- `src/fs/prepared.rs`: `prepare_atomic` writes and flushes a private temporary file;
  `PreparedAtomic::install` consumes it to rename it, and dropping it discards it. The writer
  must exclude overlapping preparations for the same target throughout both phases.
  Preparation takes the explicit failpoint registry: `atomic-flush:` can fail before fsync,
  and `atomic-flushed:` observes successful fsync before installation. Caches reach neither.
- `src/history.rs`: `history`, causal display metadata cached under `history`, with the build,
  every source file's settled identity and a content checksum checked on each hit. A miss
  loads and settles the journal. Pending attempts, current issue keys and aliases are not cached.
- `src/identity.rs`: `replica_id` (the identity if there is one), `ensure_replica_id` (minted first
  if there is none), `machine_aliases`, `uuid7`, `hex_token`.
- `src/recap.rs`: `home_stores`, every store under `BEAD_HOME` without a checkout (an unusable
  one with its workspace id when its name is one), and `RecapCursor`, `bead recap`'s cursor: for
  each tracker a `Mark`, the frontier of what was shown or the window it is owed, saved under a
  lock held only to read and replace it, and merged with a recap that saved meanwhile
  (`Mark::with`: this recap's frontier, with the ids of the other's that its read did not place)
  (roll-dih8.2).
- `src/actor.rs`: `detect_actor`, `nearest_harness` (its `ps` passed in by the CLI); an `Actor` is
  its JSON value, whether it can write (only with valid UTF-8 text), and its `label` derived from
  the original bytes: claims are compared by `Label::is`, never by the printed text, so an actor
  that is not UTF-8 holds nothing.
- `src/failpoint.rs`: `Failpoints`, the registry `Settings` carries (`BEAD_FAILPOINTS` and the two
  crash hooks): `hit`, `hit_path` for `atomic-write:`/`atomic-written:`, `has`, and `hits`, which
  in-crate tests read to check that a fault fired; `POINTS`, every point bead has.
- `src/workspace.rs`: `Workspace` (`metadata`, typed counts read once a command while the file keeps its identity;
  `meta`, the generic compatibility view,
  `save_meta`, `note_sync`, `ref_name`), `stamp`, `relative` and `relative_name` (`relative`
  borrowed from the path when the path is the workspace directory and a UTF-8 name, as the store's
  listings make them, roll-lqjj.47). Its `CommandState` keeps durable commitment separate from
  publication scheduling: publishing clears scheduled work without clearing the command's effect;
  `src/workspace/remote.rs`: what a remote given to bead means (`resolve_endpoint`, `endpoint`,
  an `Endpoint` being the URL, whether it is a remote's own push URL and the name it was chosen
  by; `Endpoint::chosen`, the remote as it was chosen, which a store remembers and compares and
  advice gives; `remote`, its URL; `remembered_remote`, `is_origin_url`)
  and a remote's URL as git is configured with it (`configured_url`, which discovery reads origin
  with); `src/discover.rs`: `find_workspace`, `checked_config`, `moved_workspaces`,
  `tracked_config_warning` (a `.beadroll.json` the other checkouts do not see), `workspaces_named`.
- `src/journal.rs`: segment, attempt and pending files, `append_events`, `repair_tail` (a segment
  that ends with a newline is whole, and only its last byte is read), `load_journal`,
  `load_pending` (strictly read-only, never sweeps even while locked), `sweep_pending` (requires
  `&WorkspaceLock`, fails on unreadable files and removes a junk attempt's `.command` receipt
  before its `.json`), `view`, `pending_listed` (what `view` makes of a state a caller has already,
  roll-lqjj.29); `src/place.rs`: `capture_where`, `merged_into_default` (every commit a command
  shows, asked of git at once: roll-lqjj.26);
  `src/elsewhere.rs`: `elsewhere`, the branches and worktrees whose copy of a file (Beads'
  `.beads/issues.jsonl`) has changes the checkout lacks, for an import's dry run.
- `src/projection.rs`: `projection` and the state `view` reads (roll-lqjj.2): the store's
  projection, `<store>/projection`, read when the journal's files are the ones it was made from,
  caught up when records were only appended to them, else the journal replayed, and written back
  when the files held still: by a command that reads whatever it caught up, by one that writes only
  once the records it applied hold more than a 64th of the projection's bytes (`kept_for`,
  roll-lqjj.36), copying what did not change since it was read (roll-lqjj.44): `current` lets go of
  the bytes it was read from (`Projection::let_go`) once it has written it back or decided not to,
  so that a command going on with it never holds them; `src/projection/file.rs`: its header, sums
  and what it was made from, written before the state and the index as parts (`file::head`,
  `file::parts`), so that they are not copied behind them first;
  `src/projection/sources.rs`: `Sourced`, a projection with the journal files it was made from
  (each segment's identity as `current` read it, the attempt files by the listing and identities
  the locked phase keeps; `src/projection.rs`'s `projection_sourced` makes one), and
  `Sourced::into_current`, which says whether they are still the store's files (roll-lqjj.37).
  `projection/extension.rs` loads the exact locations an owned core `Extension` requests and
  applies it, with replay on missing or damaged texts. A settled, unchanged cache can answer
  a state read without its index. For catch-up, the checksummed source metadata records whether
  new records can be applied. `from_stored` lists attempts after reading any segment tails and
  rejects stale sources before reading the index. `extend_projection` takes records and
  `extend_appended` takes an already-read batch. Both use the same text-loading path.
  `projection/writeback.rs` persists the core's borrowed `Writeback` and acknowledges its own
  places and generation only after both writes succeed. Failed writes leave new places
  unacknowledged for retry, with existing cache durability and lock order.
- `src/listing.rs`: `Claims`, the in-memory accepted-attempt names shared by `claim_files`
  (in `src/journal.rs`, with `claim_keys` and `claim_files_afresh`),
  validated against each directory's identity on every call and cleared at lock boundaries.
  A directory change re-lists it; the file identities used by the memo and projection are still
  checked individually (roll-lqjj.12): `claim_keys` stats each file once a locked phase, whoever
  asks, and each time outside the lock (roll-lqjj.30). `claim_files_afresh` is the listing a
  reader takes once it has read the segments, every directory read again outside the lock (X13),
  with the `Stamp` of the listing: the identity each claims directory had when it was listed,
  which tells a later reader that a file was added, removed or renamed over, whoever wrote it
  (roll-lqjj.37). A claims directory that is not there has one empty listing for every call, so
  that the combined listing is kept while nothing changed (roll-lqjj.47).
- `src/memo.rs`: `Memo`, what the store remembers of each journal file between commands (its
  identity on disk, `FileKey`, its lines and its blob in `sync.git`), kept as
  `sync.git/journal-memo` (`memo_path`) by the holder of the store lock (roll-lqjj.1);
  `Memo::load_only`, the entries of a few files, the memo still checked whole (the lines of the
  others for their shape alone, which makes nothing of them, roll-lqjj.47), never written back.
- `tests/store/`: store files, settings, discovery, compatibility and damage handling;
  `tests/store/storage.rs`: the journal's lines (`encode_events`) read back by the segment and
  attempt readers as the values written, and a segment cut in its last line losing only that line,
  on seeded values (`beadroll_test_support::values`, roll-k2wy.14.4).

## Edit here for X

- A file in the store, its name, mode or how it is written: here.
- Workspace discovery, identity, actor detection: here.
- A failpoint's registry, parsing and the list of points and actions: `src/failpoint.rs`; the
  points themselves sit where they fire. A new point joins `POINTS` and the list in the module's
  docs, and an action a point can take joins `allowed`.

## Invariants

- The bytes on disk follow the frozen format 1 (`docs/REVIEWING.md` §1), readable by every
  compatible version.
  The memo is no part of it: a cache in `sync.git` that goes with it, and a memo that is
  missing, cannot be read or names a file whose identity changed counts for nothing. Nor is the
  projection: a cache that one build of bead (`Settings::build`) reads and writes, whole or not
  at all, never into a store that is not there; a damaged, cut, foreign or stale one is replayed
  past, and the answers are replay's either way.
- Directories 0700 and files 0600 throughout the store, whatever the umask; files written into a
  checkout follow the umask.
- Atomic writes use the established temporary names and `fsync(2)` through `rustix`, not `sync_all`
  (`docs/REVIEWING.md` §2); appends use `O_APPEND`. The one exception is `write_cache_parts`, for
  the projection, its text file and history metadata (and the text file's appends): checksummed caches, renamed in
  whole but not fsynced, whose every reader checks them against their sums (`docs/REVIEWING.md`
  §2, the durability bullet). Before it writes either, the projection's write-back (`save`)
  removes both caches' temporary files whose process id no longer exists (`fs/abandoned.rs`,
  roll-lqjj.52), the text file's too, though it may only append to that. Live or reused process
  ids and cleanup errors can leave copies behind, and the check assumes the store's writers share
  one host and PID namespace. History write-back sweeps its own abandoned temporary files by the
  same rule. The journal's are never swept. A new file that is read without a
  sum to check, or that is a source of anything, is written with `write_atomic`.
- A caller that goes on from a projection it read earlier in a locked phase takes it with
  `projection_sourced` and asks `Sourced::into_current` before it does, and reads the store again
  when that says a file was written since (`Tx::on` does, roll-lqjj.37). Identities suffice
  because every write bead makes to a journal file changes a length (an append) or an inode (a file
  renamed into place) or the set of files. The check stats each segment again, and takes the
  attempt files' listing and identities from the phase, with the identity each claims directory had
  when it was listed (`Claims::stamp`): a file added, removed or renamed over changes its
  directory's, so a write is seen whether the writer told the phase (`write_attempt_file`; the
  merge's `write_journal` with a separate `forget_claims`) or not (a bare `write_atomic`), and it
  costs nothing more per attempt file. An attempt file rewritten in place leaves its directory as
  it is and is not stat-ed again under the lock, so it is seen only if the writer told the phase,
  and otherwise not at any length or time; nothing in bead rewrites one in place, and nothing in
  the window writes at all.
- An identity taken of an attempt file is kept only while the store lock is held, for the rest of
  that phase, and forgotten when bead writes that file (`Workspace::forget_claims`); a reader
  outside the lock stats each file afresh, after the segments it reads (X13, roll-lqjj.30).
- Settings arrive as values (`Settings`); this crate never reads the process environment or the
  working directory. A numeric `BEAD_*` setting that is not a number is a `CONFIG` error when
  the settings are built, where Python died with a traceback (`docs/REVIEWING.md` §2).
- The repository's top, common directory and format are asked through `Settings::fact` (one
  `rev-parse`, each answer matching its separate call), never one call a question; the
  default coordination ref is valid without `check-ref-format`. `git` is set before the first
  question: the answers are its environment's. Nothing that can change while bead runs is kept:
  `find_workspace` asks origin's URLs each time it runs (`Checkout::origin_urls`), and
  `capture_where` asks HEAD and its branch each time it runs (`head_and_branch`). Each transaction
  captures these under the store lock at its start, so events record HEAD as it is then.
- Failpoints reach code through `Settings` only, never the process environment; anything they cannot
  do as written (an unknown point, an action the point cannot take, a second spec for one point)
  is `CONFIG` when the settings are built.
- It depends on `beadroll-core` and `beadroll-git` only, of the workspace.

## Common commands

- `cargo test -p beadroll-store`
- `cargo clippy -p beadroll-store --all-targets -- -D warnings -D clippy::mod_module_files`
