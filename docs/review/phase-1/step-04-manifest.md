# Review brief: Phase 1 step 4, manifest, creation and the directory lock

Step 4 of the order of work in `docs/design/05-phase-1-decisions.md` makes a database a database:
the manifest format and its two files (`MANIFEST.a`, `MANIFEST.b`), creation with a mark that is
renamed into the first manifest, opening (classify the directory, choose a copy, check slot 0 of
`main.db`, make both copies good), updates at checkpoints, the lock of the data directory that
outlives a killed process's I/O, and the refusal of links and mounts below the data directory. A
database whose manifest cannot be used does not open; a manifest that names the wrong place in the
log loses acknowledged data; two processes in one directory destroy it. The governing notes are
P1-D5, P1-A18 (all sections) and P1-A24, which amends P1-A12. The step contains `unsafe` code
(Linux system calls and `io_uring` entries in `columnite-sys`). This brief condenses the earlier
briefs, [lock](../directory-lock-s4.md), [format](../manifest-format-s4.md) and
[two files](../manifest-files-s4.md); read them for detail. New here are `create` and P1-A24.
Reviewers get the [prompt](../s4-review-prompt.md) with this brief and one lens below.

## Scope

- Specification: `docs/format/manifest.md`; `docs/format/README.md`.
- Design: `docs/design/05-phase-1-decisions.md`, P1-D5, P1-A18 (Format, Choosing a copy, Both
  copies are made good at every opening, Update, Creation, Opening a database, The directory lock,
  Interface, Verification), P1-A24; the manifest rows of P1-D12.
- Format: `crates/storage/src/manifest.rs`; `Anchor::is_possible` in `crates/wal/src/scan.rs`;
  `dump-manifest` in `tools/columnitectl/src/manifest.rs` and `tools/columnitectl/src/lib.rs`;
  the fuzz target `testing/fuzz/fuzz_targets/manifest.rs`.
- The two files and opening: `crates/storage/src/manifests.rs`, its tests
  `crates/storage/src/manifests/tests.rs` and `manifests/tests/exhaustive.rs`.
- Creation: `crates/storage/src/create.rs` and `crates/storage/src/create/tests.rs`.
- Lock (`unsafe`): `open_again`, `lock`, `local_file_system`, `file_system`, `create_ring` and
  `UringRuntime::new` / `Drop for UringRuntime` in `crates/sys/src/uring/mod.rs`; `try_lock`,
  `unlock`, `close` and `Drop` in `crates/sys/src/uring/fd.rs`; `Drop for Ring` in
  `crates/sys/src/uring/ring.rs`; `Xoshiro256::from_bytes` in `crates/sys/src/rng.rs`.
- Paths (`unsafe`, P1-A24): `crates/sys/src/uring/disk.rs`, all of it: `RESOLVE`, `open_at`
  (`OpenAt2`), `directory_of`, `statx`, `create_dir`, `remove`, `rename`, `list`, `sync_dir`,
  `set_len`; `check_path` and `check_dir` in `crates/sys/src/path.rs`; `SysError::Foreign` in
  `crates/sys/src/error.rs` and where its hint is passed on (`crates/wal/src/error.rs`,
  `crates/storage/src/manifests.rs`); the link check of `columnitectl check` in
  `tools/columnitectl/src/check/overlay.rs`.
- Tests of the lock and the paths: `crates/sys/src/uring/tests.rs` (the lock tests,
  `the_lock_follows_the_directory_not_the_path`, `links_and_mounts_are_not_followed`),
  `docker/lock-test.sh`, the job `lock` in `.github/workflows/nightly.yml`.
- Checker: the scenario `testing/sim/src/manifest.rs`. What it accepts is a claim of the author too.
- Used: `crates/sys/src/io.rs`, `crates/sys/src/sim/disk.rs` (`misdirect_write`, the two kinds of
  lost write), `crates/wal/src/open.rs` (`create`), `crates/wal/src/files.rs`.

Out of scope: the log format and writer (step 3); recovery, which passes the anchor and `keep()` to
the log and calls `update` at checkpoints (step 6); `columnitectl check` beyond its link check
(step 11); the rest of the `unsafe` code in `columnite-sys` (its own [brief](../unsafe-s4.md)).

## Questions

1. Does the code write and read every field of a copy at the offset, size and byte order of
   `manifest.md`? Is every copy that no crash leaves and this version cannot use *refused*, never
   merely unusable, so that an older release never falls back and overwrites a newer manifest? Do
   the contents alone, never the file name, decide which copy is used, also when the files were
   swapped or one was copied over the other?
2. Is a copy overwritten, at opening, in an update or by `create`, only when the other file holds a
   durable copy that has all its log? Follow every path, also after a kill between any two I/Os,
   after an opening that was cut off, and after an fsync that failed. Look closely at
   `make_good` when a fallback exists: is the fallback's file ever fsynced by this opening, or is
   it only read back, possibly from the page cache of a killed process?
3. After any number of crashes and kills and at most one fault (a lost write of either kind, a
   write misdirected between the files, a read error, damage to one copy, a failed fsync), does
   the database always open, with the newest valid copy that could be read? Is `keep()` always at
   or below the redo LSN of each copy that a later opening may use?
4. Can `Manifests::open` or `create` write anything before all their checks have passed? Is there
   a state they refuse that a crash, a kill or one fault can leave, or a state they accept that
   they should refuse (another database's copy or page file, a newer format, a missing segment,
   contradicting copies, the mark beside a manifest)?
5. `create`: walk the table of P1-A18, Creation, row by row against `check_empty` and
   `check_unused`. Is the rename of the mark the only commit point? Can a creation that is started
   again over a database whose rename the device lost ever overwrite a used log or `main.db`? Is
   `is_unused` right for a segment 1 that is short, empty or of another database? Can `create`
   return `Ok` before the database is durable?
6. The lock: can two runtimes, in one process or two, use one directory at once? Can the lock be
   free while a write, fsync, allocation or rename that a runtime started can still take effect:
   clean end, panic, `kill -9` during start or shutdown, a drain that fails, the synchronous
   `ftruncate` before Linux 6.9? Can it stay held for ever after a failed start or through a child
   process?
7. P1-A24: can any `Disk` operation of `UringDisk` follow a symbolic link, a magic link or a mount
   below the data directory, or leave it? Consider every component of every path, the last
   component of `create`, `create_dir`, `remove` and `rename` (both names), `list` (which reads
   entries through `/proc/self/fd/N`), and a link or mount swapped in between the requests of one
   operation (`rename` does a `statx` and then `renameat`). Is `EXDEV` or `ELOOP` from `openat2`
   ever something else than a link or a mount, and does any other error code hide one? Is a
   dropped future before the last request really a no-op?
8. Is every `unsafe` block in scope sound? For each `io_uring` entry: does every pointer (path,
   `OpenHow`, `statx` buffer, data buffer) and every descriptor stay valid until the kernel is done
   with it, also when the future is dropped and when the kernel reads the argument later in a
   worker thread? Is `libc::statx` the size and layout the kernel writes into
   `types::statx`? Is the descriptor that is locked, unlocked, registered, `fsync`ed or
   `ftruncate`d always the right and still open one, and is each descriptor closed exactly once?
9. Is every file handle closed on every path, and every operation awaited to its end, in
   `manifests.rs` and `create.rs`? After an error or a dropped future in `update`, can a later call
   do harm (`stopped`)?
10. Are the errors right: SQLSTATE per the Interface section of P1-A18 and the table in Creation,
    the text, and a hint that never leads the operator to delete something that holds data? Does
    `SysError::Foreign` reach the operator with its hint from `create`, `open` and the log, and not
    as "the manifest is lost"?
11. Can the scenario `manifest` miss a violation of questions 2 to 5 that it claims to detect? Look
    at `World::create`, `World::open`, `World::explain`, at what it accepts once a fault has
    happened, and at what its faults never reach. Links and mounts are not simulated at all: which
    tests cover P1-A24 on Linux, and could `links_and_mounts_are_not_followed` pass if one of the
    four `RESOLVE` flags were missing?
12. Can any input make `Manifest::decode`, `dump_manifest` or the texts of the errors panic or
    overflow? Is what `dump-manifest` reads bounded?

**Blocking:** a "no" to 1, 2, 3 (first question) or 8; a "yes" to the first or third question of
5, or to the second of 4; for 3, a lost `keep()` invariant; for 6, two users at once, a lock free
while I/O can still land, or a lock held for ever; for 7, any path that follows a link or mount or
leaves the data directory; for 9, a leaked handle or an operation not awaited; for 11, a
violation the checker is meant to find and accepts, or a test that cannot fail for the property it
is named after; a panic in 12.

## How to try to break it

- Tests go in `crates/storage/src/manifests/tests.rs`, `crates/storage/src/create/tests.rs`,
  `crates/sys/src/uring/tests.rs` (Linux only) or the `tests` module of the scenario.
- Commands: `cargo test -p columnite-storage -p columnite-sim manifest` (about two minutes);
  `cargo test -p columnite-storage create` (seconds); `cargo test -p columnitectl`; many random
  runs: `cargo run -q -p columnite-sim --profile sim -- manifest --from 0 --seeds 1000000` (about
  two minutes once built). The `uring` code compiles only on Linux:
  `COLUMNITE_TARGET_VOLUME=<a name of your own> sh docker/test.sh cargo nextest run -p columnite-sys -p columnite-storage -p columnitectl`;
  the slow device for the lock: `COLUMNITE_TARGET_VOLUME=<the same name> sh docker/lock-test.sh`
  (a minute). Fuzz, nightly: `cd testing/fuzz && cargo +nightly fuzz run --fuzz-dir . manifest`.
- Ideas:
  - A fixed sequence of creations, openings and updates, cut off after every single I/O by a crash
    and by a kill, with one fault at every single write (`SimDisk::misdirect_write`, both kinds of
    lost write), not at random; your own model of the rules of P1-A18 in another language.
  - For `create`: prepare `MANIFEST.new` beside a used `wal/0000000000000001.wal` whose first block after the
    header is zero but whose later blocks are not; a `wal/` that is a link to another database's
    log; `MANIFEST.new` as a directory.
  - For P1-A24 on Linux: a bind mount or a `tmpfs` on `pages/`; a link swapped in for `wal/` by
    another thread in a loop while the runtime creates and renames segments; `rename` onto a name
    that is a link to a directory outside.
  - For the lock: `kill -9` during a slow `rename` or `fsync`, then an immediate start; a forgotten
    future (`mem::forget`) before the runtime ends.
  - A deliberate bug the tests should catch: drop `RESOLVE_NO_XDEV` from `RESOLVE`; or in
    `make_good`, skip the first `sync_and_close` of the copy in use; or in `create`, remove the
    sync of the root after creating the mark. Each must fail a test or the scenario; say which, or
    that none does.

## Lenses

**Lens A, durability and correctness.** Questions 1 to 6 and 9: whether a usable copy with its log
is always left and is the right one, whether creation can destroy anything, and whether the lock
holds while I/O can still land.

**Lens B, checker, errors, interface, security and `unsafe`.** Questions 4, 7, 8 and 10 to 12: the
kernel's guarantees for `openat2`, `RESOLVE_*`, `flock` and `io_uring`, soundness of every `unsafe`
block, what the checker and the tests miss, errors and hints, hostile files, and agreement between
`manifest.md`, P1-A18, P1-A24 and the code.
