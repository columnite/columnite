# Review brief: the lock of the data directory

The brief for the S4 reviews of the first part of Phase 1's step 4 (ADR 0015 item 2; design note
P1-A18, "The directory lock"). Reviewers get the [prompt](s4-review-prompt.md) with this brief and
one lens below. The rest of the `unsafe` code in `columnite-sys` was reviewed before
([brief](unsafe-s4.md)); it is in scope where the lock relies on it or changes it.

## Scope

- Design: `docs/design/05-phase-1-decisions.md`, P1-A18, section "The directory lock". The rest of
  P1-A18 (the manifest, creation) is not implemented yet and is not part of this review.
- New code: `lock`, `open_again`, the check of the file system and the steps that use them in `UringRuntime::new` and `create_ring`
  (`crates/sys/src/uring/mod.rs`); `try_lock` and `unlock` (`uring/fd.rs`); the field `lock` and
  `Drop for Ring` (`uring/ring.rs`); the check in `set_len` (`uring/disk.rs`); the device errors in
  `errno`; `Xoshiro256::from_bytes` (`crates/sys/src/rng.rs`).
- Relied on: `Ring::drain` and the slots in `uring/ring.rs`, `Drop for UringRuntime`.
- Tests: the section "lock of the data directory" in `uring/tests.rs`, `docker/lock-test.sh` and the
  job `lock` in `.github/workflows/nightly.yml`. What they prove is a claim of the author too.

## Questions

1. Can two runtimes, in one process or in two, use the same directory at the same time?
2. Can the lock be free while a write, an fsync, an allocation or a change of a name that a runtime
   started can still take effect? Consider a clean end, a panic, `kill -9` at any moment (also
   during the start and during the shutdown), and a drain that fails.
3. After the explicit unlock, can anything that still exists (a handle, a future, a task, a
   descriptor) change a file?
4. Does the kernel keep the registered directory until the last request has completed, for every
   operation the ring may run, also those that run in its worker threads? Say what you know from
   the kernel's source or from a test, and what you assume.
5. Can the lock stay held although nobody uses the directory any more: after a failed start, after a
   panic, through a child process, through a leaked handle?
6. Is every `unsafe` block sound, and is the descriptor that is locked, unlocked and registered always
   the right and still open one?
7. Is the waiting right: its limit, its pause, the errors that end it at once, and the messages? Can
   it block something that must not be blocked?
8. Does registering the directory change anything else: the restrictions, fixed files, older kernels
   from 6.1 on, containers with the seccomp profile in `docker/`?
9. Are the errors that became `SysError::Io` right, and does any caller depend on the old values?
10. Does the generator get 256 random bits, and is the all-zero state impossible?
11. Do the tests prove what their names and the design note say? Could `the_lock_outlives_a_delayed_write`
    pass on a kernel that releases the lock too early?

**Blocking:** a "yes" to 1, 2 or 3; a "no" to 6; a lock that stays held for ever in 5; a test in 11
that cannot fail for the property it is named after.

## How to try to break it

- Tests go in `crates/sys/src/uring/tests.rs`. They run only on Linux:
  `COLUMNITE_TARGET_VOLUME=<a name of your own> sh docker/test.sh cargo nextest run -p columnite-sys`;
  the slow device: `COLUMNITE_TARGET_VOLUME=<the same name> sh docker/lock-test.sh` (a minute).
- Ideas: a kill during a slow fsync or rename instead of a write; a kill while the ring is being set
  up; an operation forgotten with `mem::forget` before the runtime ends; a drain that cannot finish; many
  starts in parallel; a child process that inherits descriptors; an old handle used after a new runtime has
  started.

## Lenses

**Lens A, the program.** Questions 1 to 3, 5 to 7, 10 and 11: every path through start, use and
shutdown, what safe code can do to the invariants, and the tests.

**Lens B, Linux and the kernel.** Questions 1, 2, 4, 5, 8, 9 and 11: what `flock`, `io_uring`, process
exit and the block layer really guarantee, on which versions and file systems.
