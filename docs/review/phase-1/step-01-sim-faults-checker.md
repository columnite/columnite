# Review brief: Phase 1 step 1, simulator faults and the checker skeleton

Step 1 of the order of work in `docs/design/05-phase-1-decisions.md` gives the simulated disk the
faults that Phase 1 must survive or detect, and gives `testing/sim` the parts every later scenario
leans on: the reference model, the fault oracle and shrinking. Every later checker trusts this
code. If a fault does something other than what its documentation says, or the oracle excuses too
much, later scenarios pass while they test nothing. The governing notes are P1-D12 (the fault
oracle, the checker and shrinking), the P1-A17 amendments on the process kill and on the oracle for
the WAL, the P1-A18 part on the simulator (the second kind of lost write, and misdirection between
files), and Phase 0 decision D5 (the crash model) with amendment A4 (shrinking) in
`docs/design/04-phase-0-decisions.md`. Reviewers get the [prompt](../s4-review-prompt.md) with
this brief and one lens below.

## Scope

- Design: `docs/design/05-phase-1-decisions.md`: the opening constraints (rules S5 and T4),
  P1-D12, P1-A17 (the simulator's process kill and "Fault oracle" under the scenario `wal`),
  P1-A18 (the paragraphs on the simulator); `docs/design/04-phase-0-decisions.md`: D5 and A4.
- Simulator: `crates/sys/src/sim/disk.rs` (`DiskFaults`, `FaultKind`, `InjectedFault`,
  `write_at`, `fsync`, `crash`, `kill`, `misdirect_write`, `corrupt`, capacity),
  `crates/sys/src/sim/mod.rs` (`SimEnv::crash`, `SimEnv::kill`),
  `crates/sys/src/sim/runtime.rs` (task teardown and the trace), `crates/sys/src/rng.rs` (the
  three random streams). Tests: `crates/sys/src/sim/tests.rs`.
- Checker skeleton: `testing/sim/src/oracle.rs` (`History`, `expect`, `file_class`),
  `testing/sim/src/shrink.rs`, `testing/sim/src/lib.rs` (`run_seeds`, `run_named`,
  regressions), `testing/sim/src/cli.rs`, `testing/sim/src/durability.rs`,
  `testing/sim/src/determinism.rs`, `testing/sim/regressions.txt`. What the checker accepts is a
  claim of the author too.

Out of scope: the scenarios that use these parts. They are reviewed with their steps: `wal` (step
3), `manifest` (step 4), `pages` (steps 5 and 6), `tree` (step 8), `table` and `storage` (steps 10
and 11). Read them only to see how `expect` and `InjectedFault` are used. `SimNet` is Phase 0.
The `unsafe` code of `columnite-sys` has its own [prompt](../unsafe-review-prompt.md).

## Questions

1. A lost write (`lost_write_ppm`): is it visible to reads until the next crash, also after a
   `kill`? Is it never made durable by any `fsync`, its own file's or that of a file whose write
   strayed onto it? Does it vanish at a crash, also when a later write to the same sector is
   pending?
2. A dropped write (`dropped_write_ppm`): do reads return the old contents at once, and does only
   the length change? Can a dropped write still reach the disk through a kill or a torn sector at a
   crash? Does a dropped write use up, or delay, a misdirection armed with `misdirect_write`?
3. A misdirected write in a file: do the intended sectors keep their old contents, both in reads
   and after a crash? Is the data at `landed` recorded with the right `sector`, `sectors` and
   `landed`, also for a short write? Can it land on sector 0, or past the end of the file? Can it
   land on a range with an operation in flight without the overlap assertion firing, and does
   that matter?
4. A write that lands in another file (`misdirect_write`): sectors beyond the end of the target
   are dropped, but is `InjectedFault::sectors` still the full count? An `fsync` of the source
   makes the stray durable. Does it also make the target's own unsynced versions of those sectors
   durable (look at `strays` and the `cut` vector in `fsync`)? Could a real device do that? Does it
   weaken a scenario that relies on the target's state?
5. Bit rot: does it flip only durable bytes inside the file length, only at a crash, and record
   the name the file has after the restart? Are `durable` and `current` flipped alike? Is the
   recorded sector enough for a checker to name the page slot?
6. Disk full: does the space count (named files, open handles, writes in flight) match what a
   real file system refuses? Do `write_at`, `set_len` and `allocate` refuse growth without leaving
   partial state, and do reads go on? Does a removed file that is still open keep its space until
   it is closed?
7. Process kill: do names and completed writes stay, does each sector of a write in flight land or
   not, and is a crash point cleared only once it has been reached? Can a later `crash` still lose
   what was not synced? None of the silent faults apply to a write cut short by a kill. Is that a
   gap that the WAL or manifest checks depend on?
8. Determinism: does every new fault draw only from the fault stream? Does a fault that is off
   draw nothing (`roll` against direct calls of `chance_ppm`)? Does any iteration over an
   `FxHashMap` feed the generator or the trace? Are the disk-full refusals and the kill in the trace
   hash, and does `determinism::trace` exercise the kill and `misdirect_write`?
9. Does `expect` implement the table of P1-D12 as amended by P1-A17 and P1-A23? It classifies a
   fault by `path` alone. Check `landed_in`; `MANIFEST.new`, which `trim_end_matches(".tmp")`
   does not fold into a copy; `path: None`; and faults gathered over several rounds. Find a
   combination that makes it stricter than the design (false failures) or weaker (missed bugs).
10. `History::check`: does it find a prefix whenever one exists, including an operation that
    writes a key back to the value it had? Does its complexity claim hold? Which scenarios use
    `History`, and which use `shrink`? Is shrinking reachable from the command line? Is `ops` in
    `regressions.txt` replayed, and what does a panicking seed record? Are P1-D12 ("Shrinking of
    failing seeds") and Phase 0 A4 met?
11. `durability`: after an fsync error (a "tainted" file), is the allowed set of versions and
    lengths exactly what D5 permits? Can a sector hold a version that the checker would wrongly
    allow or wrongly refuse?
12. `run_seeds` and the command line: is every panic caught and reported? Are failures appended
    to the record file without losing lines? Can `--from` near `u64::MAX` panic? Are the exit codes
    the documented ones?

**Blocking:** for 1 to 7, a fault that does something other than what `disk.rs` documents, or a
durable byte that changes with no fault recorded; for 8, any source of nondeterminism; for 9, an
outcome that the design forbids and `expect` accepts; for 10, a design claim that no code meets
and no amendment defers; for 11, a version or length that D5 forbids and the checker accepts.

## How to try to break it

- Tests go in `crates/sys/src/sim/tests.rs`, or in the `tests` module of the file in
  `testing/sim/src/`.
- Commands: `cargo test -p columnite-sys sim` (under a second);
  `cargo test -p columnite-sim --lib -- oracle shrink cli durability determinism regression run_seeds run_named`
  (about 10 s with the build); many random runs:
  `cargo run -q -p columnite-sim --profile sim -- crash-durability --seeds 1000000` (about 10 s)
  and `cargo run -q -p columnite-sim --profile sim -- determinism --seeds 100000 --cross-process 1000`
  (under a minute); Linux:
  `sh docker/test.sh cargo nextest run -p columnite-sys -p columnite-sim`.
- Ideas:
  - Write your own sector-level model of D5 and the new faults, outside `disk.rs`. Drive it and
    `SimDisk` with the same random operations, crashes and kills, and compare every read.
  - For each `FaultKind`, a fixed sequence of write, `fsync`, `kill`, `crash` and read, one fault
    at every single write, not at random. Check `injected()` field by field.
  - Feed `expect` the combinations from question 9 and compare the result with the table of
    P1-D12, row by row.
  - A deliberate bug: in `write_at`, push the lost write into `pending` anyway (drop the
    `if !lost`), or let bit rot flip only `current`. Which test notices it? If none does, the
    simulator tests have a gap. Do the same for `expect` by mapping WAL faults to
    `StateCheck::Exact`.

## Lenses

**Lens A, durability and correctness of the model.** Questions 1 to 8 and 11: whether each fault
and the kill do exactly what the documentation and D5 say, and whether the same seed always does
the same thing.

**Lens B, checker, interface and performance.** Questions 4, 7 and 9 to 12: what the oracle and the
reference model accept, whether shrinking and regressions work as P1-D12 and A4 claim, the command
line, and costs (`space` walks every inode on each growth; `crash` copies every map).
