# S4 review of the directory lock, lens B (Linux and the kernel)

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer
- **Author model:** Claude Opus 5.5
- **Reviewed commit:** `604bf89`, in its own worktree

The report follows as pasted from the terminal, which wrapped its lines.

````text
1. Verdict

  reject
  ──────
  2. Findings
  F1 (Blocking — Q5): Failed Ring::drain permanently leaks the locked root descriptor in user space, holding the directory lock forever
  • Location: crates/sys/src/uring/ring.rs:584-588, crates/sys/src/uring/ring.rs:676-680, crates/sys/src/uring/disk.rs:61-64, crates/sys/src/uring/mod.rs:281
  • Severity: Blocking (brief: "a lock that stays held for ever in 5").
  • Scenario: Ring::drop skips dir.unlock() whenever self.in_flight != 0 after drain() fails (ring.rs:676), assuming closing IoUring releases the flock once the kernel finishes in-flight requests (ring.rs:674-675, 05-phase-1-decisions.md:987-988). On Linux, flock
  belongs to the open file description (struct file) and is released in __fput (locks_remove_file) only when file->f_count reaches zero. Because one root: Rc<Fd> is shared between flock/register_files (mod.rs:220,554,559), Runtime.root (mod.rs:281,590), and slot.fds
  of every *at operation (open, create, create_dir, remove, rename, list, sync_dir("") via disk.rs:61-64,115,205,331,375), two paths keep file->f_count >= 1 forever after the kernel ring exits:
      1. Zero handles left: If any *at operation is in a slot when enter(1, None) fails, std::mem::forget(std::mem::take(&mut self.slots)) (ring.rs:586) leaks its Rc<Fd> clone of root. Even after UringRuntime, every UringEnv, and the kernel io_ring_ctx are gone,
      root's fd never closes and the directory stays locked for the rest of the OS process's life.
      2. Inert surviving handle: Even if no *at slot was in flight, any surviving UringEnv, UringDisk, UringStream, or Sleep retains Rc<Runtime> and therefore Runtime.root: Rc<Fd>, keeping the un-unlocked flock held indefinitely after the ring has closed.
  • Evidence: Adversarial test failed_drain_with_in_flight_path_op_does_not_hold_lock_forever fails on the unchanged code (Section 4).
  • Suggested fix: Open a second directory descriptor lock_fd: Fd in UringRuntime::new used solely for flock and submitter.register_files(&[lock_fd.raw()]), stored as Ring.locked: Option<Fd> (never placed in Runtime or slot.fds). On clean drain (in_flight == 0),
  Ring::drop calls lock_fd.unlock() and drops lock_fd. On failed drain (in_flight > 0), Ring::drop skips unlock() and still drops lock_fd (close(lock_fd)): self.slots safely leaks Runtime.root to prevent fd-number reuse under io-wq, while lock_fd's sole remaining
  reference lives in ctx->file_table and automatically releases flock in __fput the instant io_ring_ctx_free completes.
  F2 (Blocking — Q1, Q7): Linux vfs_flock silently grants a client-local lock (0) on NFS/network directories instead of failing, and lock() misclassifies EBADF
  • Location: crates/sys/src/uring/mod.rs:131-133, crates/sys/src/uring/mod.rs:150-155, crates/sys/src/uring/fd.rs:37-38
  • Severity: Blocking (brief: "a 'yes' to 1"; P1-A18 and lock() claim NFS is refused, but two runtimes can lock and corrupt the same directory).
  • Scenario: lock() matches Some(libc::EBADF | libc::ENOLCK | libc::EOPNOTSUPP) to refuse filesystems that cannot lock a directory (explicitly naming NFS at mod.rs:132-133 and 05-phase-1-decisions.md:992). In Linux fs/nfs/dir.c, neither nfs_dir_operations
  (NFSv2/v3) nor nfs4_dir_operations (NFSv4) defines .flock (only nfs_file_operations on regular files sets .flock = nfs_flock; cifs_dir_ops, v9fs_dir_operations, and ovl_dir_operations also leave .flock = NULL). When filp->f_op->flock == NULL, vfs_flock()
  (fs/locks.c) does not return EOPNOTSUPP, ENOLCK, or EBADF — it falls back to locks_lock_file_wait() on the client's in-core struct inode and returns 0 (Ok(())). Because Linux NFS supports O_DIRECT on regular files (CONFIG_NFS_DIRECTIO), UringRuntime::new and
  UringDisk succeed on NFS: two runtimes across two NFS clients — or on one Linux machine across two -o nosharecache NFS mounts, a host+VM shared mount (virtiofs/fakeowner), or an overlayfs mount and its raw upperdir (Linux 6.6+ supports O_DIRECT on overlayfs,
  confirmed on this 7.0.12 kernel) — acquire independent VFS locks and use the directory concurrently. Conversely, unlike fcntl(F_SETLK, F_WRLCK) on an O_RDONLY fd, sys_flock never checks FMODE_WRITE and returns EBADF only when fd is invalid/closed (and ENOLCK on
  local filesystems when kernel file_lock slab allocation fails), so mod.rs:150 misreports a bad descriptor as "the file system cannot lock a directory; use a local one".
  • Evidence: Linux VFS trace (fs/locks.c, fs/nfs/dir.c); empirical cross-mount check on /work where host and Linux container held flock(LOCK_EX | LOCK_NB) on /work/docker simultaneously (rc = 0); and ebadf_from_flock_is_not_reported_as_an_unsupported_filesystem,
  which fails on the unchanged code (Section 4).
  • Suggested fix: Check libc::fstatfs(root.raw(), &mut st) in UringRuntime::new and allowlist known local filesystems with VFS inode locking and O_DIRECT (EXT4_SUPER_MAGIC, XFS_SUPER_MAGIC, BTRFS_SUPER_MAGIC, F2FS_SUPER_MAGIC, TMPFS_MAGIC) — or explicitly reject
  network/shared f_type magics (NFS_SUPER_MAGIC, SMB_SUPER_MAGIC, SMB2_MAGIC_NUMBER, CIFS_MAGIC_NUMBER, V9FS_MAGIC, CEPH_SUPER_MAGIC, AFS_SUPER_MAGIC, FUSE_SUPER_MAGIC, 0x6a656a63) with ErrorKind::Unsupported. In lock() (mod.rs:150), map only EOPNOTSUPP to
  ErrorKind::Unsupported and return EBADF and ENOLCK unchanged.
  F3 (Medium — Q11): the_lock_outlives_a_delayed_write has a ≥50 ms early-release blind window, throttles BIO admission rather than DMA completion, and fails falsely if writes punt to io-wq

  • Location: crates/sys/src/uring/tests.rs:302-303, crates/sys/src/uring/tests.rs:326-327, crates/sys/src/uring/tests.rs:353-370, docker/lock-test.sh:28
  • Severity: Medium (non-blocking: the test does fail when register_files is removed, so it is not un-failable, but it can pass on a kernel that releases the lock ~50 ms too early).
  • Scenario:
      1. the_lock_outlives_a_delayed_write detects lock release via UringRuntime::new(&d.0) (tests.rs:355), which sleeps LOCK_RETRY = 50 ms per retry (mod.rs:75,143) — wider than the 22–30 ms safety margin measured in P1-A18 (05-phase-1-decisions.md:978) — plus
      getrandom, 7 io_uring setup calls, and async open("data") before read_at. A kernel releasing flock 40 ms before the last byte landed would still satisfy waited > 1s (tests.rs:368) and finish writing before read_at ran (missing == None, tests.rs:369).
      2. --device-write-bps (docker/lock-test.sh:28) throttles blk-throtl BIO queue admission in 1 MiB chunks (BIO_MAX_VECS = 256 × 4 KiB) above a fast SSD; once blk-throtl releases the 4th 1 MiB BIO at ~4 s, /dev/vda finishes DMA in < 1 ms, so a kernel releasing
      the lock upon BIO dispatch rather than bio_endio would still pass.
      3. kill_while_writing calls child.wait() (tests.rs:327) before killed = Instant::now() (tests.rs:354). On any filesystem/device where IOCB_NOWAIT O_DIRECT returns -EAGAIN and punts IORING_OP_WRITE to io-wq (e.g. btrfs, ext4 unwritten extents, non-NOWAIT dm),
      do_exit() waits synchronously inside io_uring_files_cancel() for the 4 s write before child.wait() returns, making waited < 1s and falsely panicking "the device is not slow" (tests.rs:368). Also, lock_child sleeps 1 ms before creating "ready" (tests.rs:302),
      so in unthrottled a_killed_process_can_be_replaced_at_once (tests.rs:330-338) the 4 MiB NVMe write often finishes before child.kill().
  • Evidence: Code trace of tests.rs:289-371 and lock-test.sh:28 (waited ≈ 4.10s measured in container run).
  • Suggested fix: Pre-open "data" (O_RDONLY | O_DIRECT) and a probe fd on d.0 before child.kill(), record Instant::now() before child.kill() (reaping child on a helper thread), poll flock(LOCK_EX | LOCK_NB) every 100 µs, and pread "data" immediately upon lock
  acquisition.
  F4 (Minor): UringRuntime::new opens data_dir without O_DIRECTORY, hanging indefinitely on a FIFO path
  • Location: crates/sys/src/uring/mod.rs:546-551
  • Severity: Minor (non-blocking).
  • Scenario: std::fs::File::open(data_dir) calls openat(..., O_RDONLY | O_CLOEXEC) without O_DIRECTORY and checks f.metadata()?.is_dir() only after openat returns (unlike UringDisk::list at disk.rs:353 and sync_dir at disk.rs:378). If data_dir points to a FIFO
  (mkfifo) or blocking character device, openat blocks indefinitely in fifo_open waiting for a writer instead of failing immediately with ENOTDIR.
  • Evidence: Adversarial test opening_a_fifo_as_data_dir_does_not_block fails on the unchanged code (Section 4).
  • Suggested fix: Open data_dir with std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(data_dir) (removing the extra f.metadata()?.is_dir() syscall).
  ──────
  3. Answers
  • Q1: yes — on a single local mount (ext4/XFS/Btrfs/tmpfs) separate open file descriptions serialize on flock(LOCK_EX | LOCK_NB), but Linux nfs_dir_operations/cifs_dir_ops/ovl_dir_operations omit .flock so vfs_flock silently returns 0 locally instead of failing,
  letting two runtimes on NFS (or overlayfs + raw upperdir on Linux 6.6+) use the directory concurrently (crates/sys/src/uring/mod.rs:150-155, crates/sys/src/uring/mod.rs:546-559, crates/sys/src/uring/fd.rs:39-41).
  • Q2: no — on local filesystems where the lock holds, clean drop and panicking wakers/destructors loop Ring::drain until in_flight == 0 before unlock, failed drains skip unlock, and on SIGKILL ctx->file_table retains the registered directory until
  io_ring_exit_work sees ctx->refs == 0 after all BIOs (bio_endio) and io-wq VFS calls complete (crates/sys/src/uring/mod.rs:220, crates/sys/src/uring/mod.rs:685-688, crates/sys/src/uring/ring.rs:568-589, crates/sys/src/uring/ring.rs:663-680).
  • Q3: no — explicit unlock runs only on startup error before handles exist or in Ring::drop after UringRuntime::drop sets closed = true and takes ring = None, which makes every ring-backed Disk op fail in Runtime::submit and makes the pre-6.9 ftruncate fallback
  fail in set_len (crates/sys/src/uring/mod.rs:389-392, crates/sys/src/uring/mod.rs:574-578, crates/sys/src/uring/mod.rs:685-688, crates/sys/src/uring/ring.rs:676-680, crates/sys/src/uring/disk.rs:287-291).
  • Q4: yes — verified by kernel source trace and Linux 7.0.12 ext4 tests (assuming no stable-backport divergence on untested 6.1–6.12 kernels or XFS/Btrfs): restrictions forbid unregistering files, every io_kiocb across all 15 allowed opcodes (including io-wq
  worker ops fsync/fallocate/openat/statx/unlinkat/renameat/mkdirat/ftruncate) pins ctx->refs until completion, and io_ring_exit_work calls io_ring_ctx_free -> io_sqe_files_unregister -> fput only after io_wq_put_and_exit and ctx->refs == 0
  (crates/sys/src/uring/mod.rs:217-238, crates/sys/src/uring/ring.rs:46-68).
  • Q5: yes — when Ring::drain fails with any *at op in a slot (or while any UringEnv/Stream/Sleep handle survives), mem::forget(self.slots) and Runtime.root leak user-space Rc<Fd> clones of root while Ring::drop skips unlock, holding the lock forever until process
  exit; fork without exec (forbidden at mod.rs:536-537) would also retain it if the parent dies without drop, whereas failed start, panics, and fork+exec (O_CLOEXEC) release it (crates/sys/src/uring/ring.rs:584-588, crates/sys/src/uring/ring.rs:676-680,
  crates/sys/src/uring/disk.rs:61-64, crates/sys/src/uring/mod.rs:574-578).
  • Q6: yes — Fd uniquely owns its raw fd (closed once in Fd::close via mem::forget or Fd::drop), Rc<Fd> keeps root open and unrecycled across lock, register_files, and both unlock sites, getrandom writes 32 initialized stack bytes, and set_len checks len <=
  i64::MAX before ftruncate on a cloned Rc<Fd> (crates/sys/src/uring/fd.rs:52-82, crates/sys/src/uring/mod.rs:220, crates/sys/src/uring/mod.rs:554-578, crates/sys/src/uring/ring.rs:676-680, crates/sys/src/uring/disk.rs:278-296).
  • Q7: no — the 10 s limit and 50 ms retry pause fit supervisor restarts, but matching EBADF | ENOLCK as "the file system cannot lock a directory" misdiagnoses invalid fds and kernel lock-slab OOM while missing NFS, and synchronous std::thread::sleep blocks the
  calling thread for up to 10 s if UringRuntime::new is ever called on an active executor thread (crates/sys/src/uring/mod.rs:75-80, crates/sys/src/uring/mod.rs:134-160).
  • Q8: yes — register_files allocates a 1-slot fixed-file table (~4 KiB against RLIMIT_MEMLOCK, pinning the mount while the ring lives), works on Linux 6.1+ while R_DISABLED before register_restrictions, cannot be used or mutated later because restrictions leave
  register_op and sqe_flags_allowed (blocking IOSQE_FIXED_FILE with -EACCES) empty and no SQE sets file_index, and is allowed by docker/seccomp-columnite.json (crates/sys/src/uring/mod.rs:204-238, docker/seccomp-columnite.json:126, docker/seccomp-columnite.
  json:1251-1258).
  • Q9: yes — Linux O_DIRECT (iomap_dio_bio_end_io -> blk_status_to_errno) maps BLK_STS_IOERR, BLK_STS_MEDIUM, BLK_STS_PROTECTION, and BLK_STS_TARGET directly to EIO, ENODATA, EILSEQ, and EREMOTEIO; no workspace caller depended on SysError::Os for those codes (note
  Display loses the specific errno and BLK_STS_TIMEOUT/ETIMEDOUT stays SysError::Os to avoid conflating TCP timeouts in shared errno) (crates/sys/src/uring/mod.rs:480-499, crates/sys/src/error.rs:24-81).
  • Q10: yes — UringRuntime::new requires getrandom to return all 32 bytes (256 bits) and Xoshiro256::from_bytes loads all four u64 words while replacing [0; 4] with the non-zero SplitMix64 state of seed(0), which xoshiro256**'s period-(2^256 - 1) transition can
  never leave for [0; 4] (crates/sys/src/uring/mod.rs:562-573, crates/sys/src/uring/mod.rs:588, crates/sys/src/rng.rs:88-139).
  • Q11: no — every lock test can fail when its mechanism is removed, but the_lock_outlives_a_delayed_write can pass if a kernel releases the lock ~50 ms early (LOCK_RETRY = 50 ms + setup delay) or on BIO dispatch before DMA completion (blk-throtl throttles 1 MiB
  admission), falsely fails if writes punt to io-wq (timing starts after child.wait()), and existing tests omit io-wq kills, failed drains, getrandom start failure, and flock EBADF/NFS behavior (crates/sys/src/uring/tests.rs:239-371, docker/lock-test.sh:28).
  ──────
  4. Tests
  All commands were run via COLUMNITE_TARGET_VOLUME=columnite-target-review-lock-b sh docker/test.sh cargo nextest run -p columnite-sys ... (and baseline slow-device test via COLUMNITE_TARGET_VOLUME=columnite-target-review-lock-b sh docker/lock-test.sh, exit code 0,
  waited 4.101s / 4.114s / 4.105s, first byte missing: None).

  1. uring::tests::failed_drain_with_in_flight_path_op_does_not_hold_lock_forever
      • Tries: Queues one *at operation (disk().create(...), which stores Rc<Fd> of root in slot.fds), forgets its future, faults ring_fd via dup2(/dev/null) (closing the kernel [io_uring] file immediately), drops env and rt, and tries UringRuntime::new(&d.0).
      • Mutation: None — fails on the unchanged code (proves F1).
      • Unchanged code output (exit code 100):
        thread 'uring::tests::failed_drain_with_in_flight_path_op_does_not_hold_lock_forever' (542) panicked at crates/sys/src/uring/tests.rs:2241:5:
        directory lock stayed held forever after ring and all handles were gone: Some(SetupError { step: "lock data directory", io_uring: false, source: Custom { kind: WouldBlock, error: "it is already in use, or a process that was killed still has writes in flight"
        } })
        FAIL [   0.219s] columnite-sys uring::tests::failed_drain_with_in_flight_path_op_does_not_hold_lock_forever

  2. uring::tests::ebadf_from_flock_is_not_reported_as_an_unsupported_filesystem
      • Tries: Calls lock(&Fd::new(-1), Duration::ZERO) (forgetting Fd(-1) afterwards) and checks that kernel EBADF is preserved rather than rewritten into ErrorKind::Unsupported ("the file system cannot lock a directory").
      • Mutation: None — fails on the unchanged code (proves F2).
      • Unchanged code output (exit code 100):
        thread 'uring::tests::ebadf_from_flock_is_not_reported_as_an_unsupported_filesystem' (537) panicked at crates/sys/src/uring/tests.rs:2120:5:
        assertion `left == right` failed: EBADF from flock was misclassified as Custom { kind: Unsupported, error: "the file system cannot lock a directory; use a local one" } (the file system cannot lock a directory; use a local one)
          left: None
     right: Some(9)
    FAIL [   0.003s] columnite-sys uring::tests::ebadf_from_flock_is_not_reported_as_an_unsupported_filesystem

  3. uring::tests::opening_a_fifo_as_data_dir_does_not_block
      • Tries: Creates a FIFO (libc::mkfifo) and calls UringRuntime::new(&fifo) on a thread with a 250 ms timeout (unblocking fifo_open on timeout so the thread exits cleanly).
      • Mutation: None — fails on the unchanged code (proves F4).
      • Unchanged code output (exit code 100):
        thread 'uring::tests::opening_a_fifo_as_data_dir_does_not_block' (541) panicked at crates/sys/src/uring/tests.rs:2162:9:
    UringRuntime::new blocked in open(2) on a FIFO instead of failing with ENOTDIR
      FAIL [   0.257s] columnite-sys uring::tests::opening_a_fifo_as_data_dir_does_not_block

  4. uring::tests::failed_drain_keeps_ring_lock_rejects_fixed_file_sqe_and_isolates_old_handles
      • Tries: (a) Submits Fsync with IOSQE_FIXED_FILE on slot 0 and verifies -EACCES; (b) faults Ring::drain with a forgotten socket read while keeping a dup of ring_fd alive and checks the lock stays held until saved_ring_fd closes; (c) verifies an old UringEnv
      cannot mutate files (set_len ring/fallback, write_at, rename, remove) after a new runtime starts.
      • Unchanged code output (exit code 0):
                PASS [   0.105s] (2/3) columnite-sys uring::tests::failed_drain_keeps_ring_lock_rejects_fixed_file_sqe_and_isolates_old_handles
           Summary [   0.490s] 3 tests run: 3 passed, 141 skipped
      • Mutation (crates/sys/src/uring/ring.rs:676): if self.in_flight == 0 → if true (reverted after run).
      • Mutated output (exit code 100):
        thread 'uring::tests::failed_drain_keeps_ring_lock_rejects_fixed_file_sqe_and_isolates_old_handles' (532) panicked at crates/sys/src/uring/tests.rs:182:36:
        called `Result::unwrap_err()` on an `Ok` value: UringRuntime { .. }
             Summary [   0.003s] 1 test run: 0 passed, 1 failed, 143 skipped
  5. uring::tests::parallel_starts_getrandom_failure_and_cloexec_across_killed_parent
      • Tries: (a) Injects "getrandom" failure after lock and re-acquires with Duration::ZERO; (b) races 16 threads in UringRuntime::new behind a barrier asserting (1, 15) (winners, losers); (c) SIGKILLs a lock-holding parent while its Command::spawn grandchild
      (sleep 30) stays alive and checks immediate lock re-acquisition (O_CLOEXEC).
      • Unchanged code output (exit code 0):
                PASS [   0.056s] (1/3) columnite-sys uring::tests::parallel_starts_getrandom_failure_and_cloexec_across_killed_parent
             Summary [   0.490s] 3 tests run: 3 passed, 141 skipped

      • Mutation (crates/sys/src/uring/fd.rs:40): self.flock(libc::LOCK_EX | libc::LOCK_NB) → self.flock(libc::LOCK_SH | libc::LOCK_NB) (reverted after run).
      • Mutated output (exit code 100):
        thread 'uring::tests::parallel_starts_getrandom_failure_and_cloexec_across_killed_parent' (532) panicked at crates/sys/src/uring/tests.rs:2462:5:
        assertion `left == right` failed: exactly one thread must acquire the directory lock
        left: (16, 0)
       right: (1, 15)
         Summary [   0.003s] 1 test run: 0 passed, 1 failed, 143 skipped
  6. uring::tests::sigkill_during_inflight_iowq_fsync_fallocate_and_rename_settles_before_unlock
      • Tries: (a) Submits an io-wq Fsync on a ring whose user-space root fd was dropped and verifies the ring still holds the lock; (b) across 5 rounds, SIGKILLs a child mid-storm of write_at + io-wq (allocate, fsync, rename, sync_dir), polls flock every 100 µs,
      and verifies a full directory byte/name snapshot is unchanged 60 ms after lock acquisition.
      • Unchanged code output (exit code 0):
                PASS [   0.489s] (3/3) columnite-sys uring::tests::sigkill_during_inflight_iowq_fsync_fallocate_and_rename_settles_before_unlock
             Summary [   0.490s] 3 tests run: 3 passed, 141 skipped
      • Mutation (crates/sys/src/uring/mod.rs:220): submitter.register_files(&[root.raw()]), → Ok(()), (reverted after run).
      • Mutated output (exit code 100):
        thread 'uring::tests::sigkill_during_inflight_iowq_fsync_fallocate_and_rename_settles_before_unlock' (532) panicked at crates/sys/src/uring/tests.rs:182:36:
        called `Result::unwrap_err()` on an `Ok` value: UringRuntime { .. }
             Summary [   0.023s] 1 test run: 0 passed, 1 failed, 143 skipped
  Full test git diff

    diff --git a/crates/sys/src/uring/tests.rs b/crates/sys/src/uring/tests.rs
    index 099d70a..ac4429c 100644
    --- a/crates/sys/src/uring/tests.rs
    +++ b/crates/sys/src/uring/tests.rs
    @@ -2104,3 +2104,564 @@ fn panicking_task_destructors_after_a_drain_panic_do_not_abort() {
         drop(read);
         drop((s, peer, env, bomb, d));
     }
    +
    +// ---- S4 directory-lock adversarial review (lens B: Linux & kernel) ----------
    +
    +/// Adversarial (Finding 2): `flock(-1, LOCK_EX | LOCK_NB)` returns `EBADF`
    +/// because `-1` is not an open file descriptor, never because a filesystem
    +/// lacks directory locking. `lock()` must not rewrite `EBADF` into
    +/// `ErrorKind::Unsupported` ("the file system cannot lock a directory").
    +#[test]
    +fn ebadf_from_flock_is_not_reported_as_an_unsupported_filesystem() {
    +    let invalid = Fd::new(-1);
    +    let err = lock(&invalid, Duration::ZERO).unwrap_err();
    +    // `-1` is not an owned descriptor; do not run `Fd::drop` (`close(-1)`).
    +    std::mem::forget(invalid);
    +    assert_eq!(
    +        err.raw_os_error(),
    +        Some(libc::EBADF),
    +        "EBADF from flock was misclassified as {err:?} ({err})"
    +    );
    +}
    +
    +/// Adversarial (Finding 3): passing a named pipe (FIFO) as `data_dir` must
    +/// fail immediately at `"open data directory"` with `ENOTDIR` (as `O_DIRECTORY`
    +/// guarantees in `do_filp_open`), rather than blocking indefinitely inside
    +/// `fifo_open` waiting for a pipe writer before `metadata().is_dir()` runs.
    +#[test]
    +fn opening_a_fifo_as_data_dir_does_not_block() {
    +    use std::ffi::CString;
    +    use std::os::unix::ffi::OsStrExt as _;
    +
    +    let d = TestDir::new();
    +    let fifo = d.0.join("not-a-dir.fifo");
    +    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    +    // SAFETY: `c_fifo` is a valid NUL-terminated path owned by this frame.
    +    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    +    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
    +
    +    let (tx, rx) = std::sync::mpsc::channel();
    +    let fifo_for_thread = fifo.clone();
    +    let opener = std::thread::spawn(move || {
    +        let res = UringRuntime::new(&fifo_for_thread)
    +            .map(drop)
    +            .map_err(|e| (e.step, e.source.raw_os_error()));
    +        let _ = tx.send(res);
    +    });
    +
    +    let outcome = rx.recv_timeout(Duration::from_millis(250));
    +    if outcome.is_err() {
    +        // Unblock `fifo_open(O_RDONLY)` so the helper thread terminates cleanly.
    +        // SAFETY: `c_fifo` is a valid NUL-terminated path.
    +        let wake_fd = unsafe { libc::open(c_fifo.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
    +        if wake_fd >= 0 {
    +            // SAFETY: `wake_fd` is a valid open descriptor returned by `open`.
    +            unsafe { libc::close(wake_fd) };
    +        }
    +        let _ = opener.join();
    +        panic!("UringRuntime::new blocked in open(2) on a FIFO instead of failing with ENOTDIR");
    +    }
    +    opener.join().unwrap();
    +    assert_eq!(
    +        outcome.unwrap().unwrap_err(),
    +        ("open data directory", Some(libc::ENOTDIR))
    +    );
    +}
    +
    +/// Finds the `[io_uring]` descriptor owned by this process that was opened
    +/// after `existing` (used to fault `io_uring_enter` during `Ring::drain`).
    +fn find_new_ring_fd(existing: &[i32]) -> i32 {
    +    for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
    +        let Ok(entry) = entry else { continue };
    +        let Ok(target) = std::fs::read_link(entry.path()) else {
    +            continue;
    +        };
    +        if target.to_string_lossy().contains("[io_uring]") {
    +            let raw: i32 = entry.file_name().to_str().unwrap().parse().unwrap();
    +            if !existing.contains(&raw) {
    +                return raw;
    +            }
    +        }
    +    }
    +    panic!("no new [io_uring] descriptor found in /proc/self/fd");
    +}
    +
    +/// Lists all `[io_uring]` descriptors currently open in this process.
    +fn current_ring_fds() -> Vec<i32> {
    +    std::fs::read_dir("/proc/self/fd")
    +        .unwrap()
    +        .filter_map(|e| {
    +            let e = e.ok()?;
    +            let target = std::fs::read_link(e.path()).ok()?;
    +            target
    +                .to_string_lossy()
    +                .contains("[io_uring]")
    +                .then(|| e.file_name().to_str()?.parse().ok())?
    +        })
    +        .collect()
    +}
    +
    +/// Adversarial (Finding 1, Q5 blocking): when `Ring::drain` fails while any
    +/// `*at` operation (`open`, `create`, `remove`, `rename`, `create_dir`,
    +/// `sync_dir("")`) is in a slot, `std::mem::forget(std::mem::take(&mut self.slots))`
    +/// (`ring.rs:586`) permanently leaks the slot's `Rc<Fd>` clone of `root` while
    +/// `Ring::drop` skips `dir.unlock()` (`ring.rs:676`). Even after `UringRuntime`,
    +/// every `UringEnv` handle, and the kernel `io_ring_ctx` itself are completely
    +/// gone, the leaked user-space `root` descriptor keeps the `flock` held forever.
    +#[test]
    +fn failed_drain_with_in_flight_path_op_does_not_hold_lock_forever() {
    +    let pre_rings = current_ring_fds();
    +    let (rt, d) = runtime();
    +    let ring_fd = find_new_ring_fd(&pre_rings);
    +    let env = rt.env();
    +
    +    // Queue one `*at` operation (`open` -> `OpenAt` holding `root_ref()` in `slot.fds`)
    +    // in user space without entering the kernel, then forget its future.
    +    let mut open_fut = Box::pin(env.disk().create("never-submitted"));
    +    assert!(poll_once(open_fut.as_mut()).is_pending());
    +    assert_eq!(rt.rt.ring.borrow().as_ref().unwrap().in_flight(), 1);
    +    std::mem::forget(open_fut);
    +
    +    // Drop `env` before `rt`, and replace `ring_fd` with `/dev/null` (closing
    +    // the real kernel `[io_uring]` file immediately in `dup2`!).
    +    drop(env);
    +    let devnull = std::fs::File::open("/dev/null").unwrap();
    +    // SAFETY: `devnull` and `ring_fd` are valid open descriptors; `dup2` atomically
    +    // closes the underlying `[io_uring]` descriptor and makes `Ring::drain` fail.
    +    let dup_rc = unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&devnull), ring_fd) };
    +    assert_eq!(dup_rc, ring_fd);
    +    drop(devnull);
    +
    +    // Every runtime handle AND the kernel `io_ring_ctx` are now completely destroyed.
    +    drop(rt);
    +
    +    // Nobody uses `&d.0` any more; a new runtime must be able to acquire the lock.
    +    lock_wait(Duration::from_millis(200));
    +    let reopened = UringRuntime::new(&d.0);
    +    assert!(
    +        reopened.is_ok(),
    +        "directory lock stayed held forever after ring and all handles were gone: {:?}",
    +        reopened.err()
    +    );
    +}
    +
    +/// Adversarial (Q2, Q3, Q8):
    +/// 1. Verifies that `IOSQE_FIXED_FILE` targeting registered slot 0 (`root`) is
    +///    refused with `-EACCES` by `IORING_REGISTER_RESTRICTIONS` (`sqe_flags_allowed == 0`).
    +/// 2. Leaks a pending socket `read` via `mem::forget`, then corrupts `ring_fd`
    +///    via `dup2(/dev/null)` (while keeping a `dup`'d reference to the kernel ring
    +///    alive) so `Ring::drain`'s `enter(1, None)` fails. `Ring::drop` must NOT
    +///    call `dir.unlock()` when `in_flight > 0`;once all user handles drop, the
    +///    kernel ring alone keeps holding the directory lock until closed.
    +/// 3. Once a second runtime starts on the directory, every mutating operation on
    +///    an old runtime's `UringEnv` (including both ring and fallback `set_len`)
    +///    must fail without touching the file.
    +#[test]
    +fn failed_drain_keeps_ring_lock_rejects_fixed_file_sqe_and_isolates_old_handles() {
    +    let pre_rings = current_ring_fds();
    +    let (rt1, d) = runtime();
    +    let ring_fd = find_new_ring_fd(&pre_rings);
    +    let env1 = rt1.env();
    +    let inner1 = Rc::clone(&rt1.rt);
    +
    +    // 1. Fixed-file SQE targeting registered slot 0 must be refused with -EACCES.
    +    let inner_fixed = Rc::clone(&inner1);
    +    let fixed_res = rt1
    +        .block_on(async move {
    +            let entry = io_uring::opcode::Fsync::new(io_uring::types::Fixed(0))
    +                .build()
    +                .flags(io_uring::squeue::Flags::FIXED_FILE);
    +            let sub = Submission {
    +                entry,
    +                owned: Owned::None,
    +                fds: [None, None],
    +                on_abandon: Abandon::Free,
    +            };
    +            // SAFETY: `Fsync` on fixed slot 0 holds no user pointers.
    +            let op = unsafe { inner_fixed.submit(sub, false) }
    +                .map_err(|(e, _)| e)
    +                .unwrap();
    +            op.await.0
    +        })
    +        .unwrap();
    +    assert_eq!(
    +        fixed_res,
    +        -libc::EACCES,
    +        "IOSQE_FIXED_FILE must be blocked by ring restrictions"
    +    );
    +
    +    // Arm + forget one in-flight socket read (`in_flight == 1`; slot holds socket fd, not `root`).
    +    let e_setup = env1.clone();
    +    let (stream, _peer) = rt1.block_on(async move { pair(&e_setup).await }).unwrap();
    +
    +    let mut forgotten_read = Box::pin(stream.read(vec![0; 16]));
    +    assert!(poll_once(forgotten_read.as_mut()).is_pending());
    +    rt1.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
    +    assert_eq!(rt1.rt.ring.borrow().as_ref().unwrap().in_flight(), 1);
    +    std::mem::forget(forgotten_read);
    +    drop((stream, env1, inner1));
    +
    +    // Duplicate `ring_fd` so the kernel `io_ring_ctx` (and its registered `root`
    +    // file) stays alive, then replace `ring_fd` with `/dev/null` so `Ring::drain`
    +    // fails `io_uring_enter` on drop.
    +    // SAFETY: `ring_fd` is a live descriptor discovered in `/proc/self/fd`.
    +    let saved_ring_fd = unsafe { libc::dup(ring_fd) };
    +    assert!(saved_ring_fd >= 0);
    +    let devnull = std::fs::File::open("/dev/null").unwrap();
    +    // SAFETY: `devnull` and `ring_fd` are live descriptors; replacing `ring_fd`
    +    // makes `io_uring_enter` fail cleanly with an errno without closing `saved_ring_fd`.
    +    let dup_rc = unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&devnull), ring_fd) };
    +    assert_eq!(dup_rc, ring_fd);
    +    drop(devnull);
    +
    +    // 2. `drop(rt1)` hits a failed drain (`in_flight == 1`); it must NOT call `unlock()`,
    +    // so `saved_ring_fd` in the kernel still holds the lock after `rt1` and `root` dropped.
    +    drop(rt1);
    +    lock_wait(Duration::ZERO);
    +    assert_in_use(&d.0);
    +
    +    // Closing the surviving kernel ring reference releases the registered directory lock.
    +    // SAFETY: `saved_ring_fd` is owned solely here and closed once.
    +    assert_eq!(unsafe { libc::close(saved_ring_fd) }, 0);
    +    lock_wait(LOCK_WAIT);
    +    let rt_clean = UringRuntime::new(&d.0).unwrap();
    +
    +    // 3. After clean shutdown of `rt_clean`, its old `UringEnv` cannot mutate files
    +    // while a third runtime `rt2` owns the directory.
    +    let env_old = rt_clean.env();
    +    let inner_old = Rc::clone(&rt_clean.rt);
    +    let e_create = env_old.clone();
    +    let victim = rt_clean
    +        .block_on(async move {
    +            let f = e_create.disk().create("victim").await.unwrap();
    +            let mut buf = AlignedBuf::zeroed(ALIGN);
    +            buf.fill(0x55);
    +            let (w, _) = e_create.disk().write_at(f, 0, buf).await;
    +            assert_eq!(w, Ok(ALIGN));
    +            f
    +        })
    +        .unwrap();
    +    drop(rt_clean);
    +
    +    let rt2 = UringRuntime::new(&d.0).unwrap();
    +    for through_ring in [true, false] {
    +        inner_old.ring_ftruncate.set(through_ring);
    +        assert!(matches!(
    +            poll_once(pin!(env_old.disk().set_len(victim, 2 * ALIGN as u64))),
    +            Poll::Ready(Err(_))
    +        ));
    +    }
    +    assert!(matches!(
    +        poll_once(pin!(env_old.disk().write_at(
    +            victim,
    +            0,
    +            AlignedBuf::zeroed(ALIGN)
    +        ))),
    +        Poll::Ready((Err(_), _))
    +    ));
    +    assert!(matches!(
    +        poll_once(pin!(env_old.disk().rename("victim", "stolen"))),
    +        Poll::Ready(Err(_))
    +    ));
    +    assert!(matches!(
    +        poll_once(pin!(env_old.disk().remove("victim"))),
    +        Poll::Ready(Err(_))
    +    ));
    +
    +    let env2 = rt2.env();
    +    rt2.block_on(async move {
    +        let f = env2.disk().open("victim").await.unwrap();
    +        assert_eq!(env2.disk().len(f).await.unwrap(), ALIGN as u64);
    +        let (n, buf) = env2.disk().read_at(f, 0, AlignedBuf::zeroed(ALIGN)).await;
    +        assert_eq!(n, Ok(ALIGN));
    +        assert!(buf.iter().all(|&b| b == 0x55));
    +    })
    +    .unwrap();
    +    drop((rt2, env_old, inner_old));
    +}
    +
    +/// Helper process for `O_CLOEXEC` verification: holds `UringRuntime` and an
    +/// open `UringDisk` file, spawns a `sleep 30` grandchild, prints the grandchild
    +/// PID, and parks until killed with `SIGKILL`.
    +#[test]
    +#[ignore = "helper process of cloexec lock test"]
    +fn lock_cloexec_parent_helper() {
    +    let dir = std::env::var_os("COLUMNITE_LOCK_CHILD").unwrap();
    +    let rt = UringRuntime::new(std::path::Path::new(&dir)).unwrap();
    +    let env = rt.env();
    +    let mut grandchild = rt
    +        .block_on(async move {
    +            let _f = env.disk().create("held").await.unwrap();
    +            std::process::Command::new("sleep")
    +                .arg("30")
    +                .stdin(std::process::Stdio::null())
    +                .stdout(std::process::Stdio::null())
    +                .stderr(std::process::Stdio::null())
    +                .spawn()
    +                .unwrap()
    +        })
    +        .unwrap();
    +    println!("{}", grandchild.id());
    +    std::io::stdout().flush().unwrap();
    +    let _ = grandchild.wait();
    +}
    +
    +/// Adversarial (Q1, Q5):
    +/// 1. Failed startup at `"getrandom"` (after `lock`, before `create_ring`)
    +///    immediately releases the lock.
    +/// 2. 16 parallel threads racing `UringRuntime::new` with zero wait elect
    +///    exactly one winner and 15 `WouldBlock` losers.
    +/// 3. Killing a lock-holding parent with `SIGKILL` while its `Command::spawn`
    +///    grandchild stays alive does not leak the lock (`O_CLOEXEC` on `root` and `ring_fd`).
    +#[test]
    +fn parallel_starts_getrandom_failure_and_cloexec_across_killed_parent() {
    +    use std::io::BufRead as _;
    +
    +    let d = TestDir::new();
    +
    +    // 1. Failed start at `getrandom` releases the lock synchronously on `Fd::drop`.
    +    lock_wait(Duration::ZERO);
    +    FAIL_STEP.with(|f| f.set(Some("getrandom")));
    +    assert_eq!(UringRuntime::new(&d.0).unwrap_err().step, "getrandom");
    +    FAIL_STEP.with(|f| f.set(None));
    +    drop(UringRuntime::new(&d.0).unwrap());
    +
    +    // 2. 16 threads racing `UringRuntime::new` simultaneously with zero wait.
    +    let n_threads = 16usize;
    +    let start_barrier = std::sync::Arc::new(std::sync::Barrier::new(n_threads));
    +    let hold_barrier = std::sync::Arc::new(std::sync::Barrier::new(n_threads));
    +    let mut handles = Vec::with_capacity(n_threads);
    +    for _ in 0..n_threads {
    +        let dir = d.0.clone();
    +        let sb = std::sync::Arc::clone(&start_barrier);
    +        let hb = std::sync::Arc::clone(&hold_barrier);
    +        handles.push(std::thread::spawn(move || {
    +            lock_wait(Duration::ZERO);
    +            sb.wait();
    +            let res = UringRuntime::new(&dir);
    +            // Keep the winner's runtime alive until every contender has tried.
    +            hb.wait();
    +            match res {
    +                Ok(rt) => {
    +                    drop(rt);
    +                    Ok(())
    +                }
    +                Err(e) => Err((e.step, e.source.kind())),
    +            }
    +        }));
    +    }
    +    let mut winners = 0;
    +    let mut losers = 0;
    +    for h in handles {
    +        match h.join().unwrap() {
    +            Ok(()) => winners += 1,
    +            Err(("lock data directory", std::io::ErrorKind::WouldBlock)) => losers += 1,
    +            Err(other) => panic!("unexpected parallel startup error: {other:?}"),
    +        }
    +    }
    +    assert_eq!(
    +        (winners, losers),
    +        (1, n_threads - 1),
    +        "exactly one thread must acquire the directory lock"
    +    );
    +
    +    // 3. `O_CLOEXEC` across `fork` + `exec` when the lock-holding parent dies via `SIGKILL`.
    +    let mut parent = std::process::Command::new(std::env::current_exe().unwrap())
    +        .args([
    +            "--exact",
    +            "uring::tests::lock_cloexec_parent_helper",
    +            "--ignored",
    +            "--nocapture",
    +        ])
    +        .env("COLUMNITE_LOCK_CHILD", &d.0)
    +        .stdout(std::process::Stdio::piped())
    +        .spawn()
    +        .unwrap();
    +    let mut reader = std::io::BufReader::new(parent.stdout.take().unwrap());
    +    let mut pid_line = String::new();
    +    while pid_line.trim().parse::<i32>().is_err() {
    +        pid_line.clear();
    +        assert!(
    +            reader.read_line(&mut pid_line).unwrap() > 0,
    +            "helper exited early"
    +        );
    +    }
    +    let grandchild_pid: i32 = pid_line.trim().parse().unwrap();
    +
    +    lock_wait(Duration::ZERO);
    +    assert_in_use(&d.0);
    +
    +    parent.kill().unwrap();
    +    parent.wait().unwrap();
    +
    +    // Grandchild (`sleep 30`) is still alive, yet must hold neither `root` nor `ring_fd`.
    +    // SAFETY: signal 0 only checks process existence for `grandchild_pid`.
    +    assert_eq!(unsafe { libc::kill(grandchild_pid, 0) }, 0);
    +    lock_wait(LOCK_WAIT);
    +    let rt_after = UringRuntime::new(&d.0);
    +    // Clean up `sleep 30` regardless of assertion outcome.
    +    // SAFETY: sends `SIGKILL` to the `sleep 30` grandchild spawned for this test.
    +    unsafe { libc::kill(grandchild_pid, libc::SIGKILL) };
    +    let rt_after = rt_after.expect("surviving exec'd grandchild kept the directory lock");
    +    drop(rt_after);
    +}
    +
    +/// Helper process: submits concurrent `O_DIRECT` writes alongside `io-wq`
    +/// operations (`allocate`, `fsync`, `rename`, `sync_dir`) and signals stdout
    +/// immediately so the parent can `SIGKILL` it while worker threads are active.
    +#[test]
    +#[ignore = "helper process of io-wq sigkill lock test"]
    +fn lock_iowq_storm_helper() {
    +    let dir = std::env::var_os("COLUMNITE_LOCK_CHILD").unwrap();
    +    let rt = UringRuntime::new(std::path::Path::new(&dir)).unwrap();
    +    let env = rt.env();
    +    rt.block_on(async move {
    +        let mut files = Vec::new();
    +        for i in 0..8 {
    +            let name = format!("seg-{i}.tmp");
    +            let f = env.disk().create(&name).await.unwrap();
    +            files.push((i, name, f));
    +        }
    +        for (i, name, f) in files {
    +            let e1 = env.clone();
    +            env.spawn(async move {
    +                let _ = e1.disk().allocate(f, 0, 512 * 1024).await;
    +                let mut buf = AlignedBuf::zeroed(512 * 1024);
    +                buf.fill(u8::try_from(0xA0 + i).unwrap());
    +                let _ = e1.disk().write_at(f, 0, buf).await;
    +                let _ = e1.disk().fsync(f).await;
    +            });
    +            let e2 = env.clone();
    +            let dst = format!("seg-{i}.wal");
    +            env.spawn(async move {
    +                let _ = e2.disk().rename(&name, &dst).await;
    +                let _ = e2.disk().sync_dir("").await;
    +            });
    +        }
    +        // Poll every spawned task once and flush all SQEs into the kernel / `io-wq`.
    +        yield_now().await;
    +        env.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
    +        std::io::stdout().write_all(b"R\n").unwrap();
    +        std::io::stdout().flush().unwrap();
    +        std::future::pending::<()>().await;
    +    })
    +    .unwrap();
    +}
    +
    +/// Snapshots every regular file's name, size and byte contents in `dir`.
    +fn snapshot_dir(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    +    let mut items = Vec::new();
    +    for entry in std::fs::read_dir(dir).unwrap() {
    +        let entry = entry.unwrap();
    +        let name = entry.file_name().into_string().unwrap();
    +        let bytes = std::fs::read(entry.path()).unwrap();
    +        items.push((name, bytes));
    +    }
    +    items.sort_by(|a, b| a.0.cmp(&b.0));
    +    items
    +}
    +
    +/// Adversarial (Q2, Q4, Q11):
    +/// 1. Kills a child mid-storm of `write_at` + `io-wq` (`allocate`, `fsync`,
    +///    `rename`, `sync_dir`) and probes `flock(LOCK_EX | LOCK_NB)` every 100 µs
    +///    (500x tighter than `LOCK_RETRY = 50 ms`). The instant `flock` succeeds,
    +///    snapshots the entire directory, sleeps 60 ms, and verifies not a single
    +///    byte or file name changed after lock acquisition.
    +/// 2. Also checks in-process that an active ring with an in-flight `io-wq`
    +///    `fsync` keeps the directory locked even after user space drops `root`.
    +#[test]
    +fn sigkill_during_inflight_iowq_fsync_fallocate_and_rename_settles_before_unlock() {
    +    use std::io::BufRead as _;
    +
    +    // Part A: in-process ring with an unpolled in-flight `io-wq` `fsync` keeps
    +    // the lock after `root` fd is closed (fails if `register_files` is omitted).
    +    {
    +        let d = TestDir::new();
    +        let target = std::fs::OpenOptions::new()
    +            .create(true)
    +            .truncate(true)
    +            .read(true)
    +            .write(true)
    +            .open(d.0.join("sync-target"))
    +            .unwrap();
    +        target.sync_all().unwrap();
    +        let target_fd = Rc::new(Fd::new(std::os::fd::IntoRawFd::into_raw_fd(target)));
    +
    +        let dir_file = std::fs::File::open(&d.0).unwrap();
    +        let root = Rc::new(Fd::new(std::os::fd::IntoRawFd::into_raw_fd(dir_file)));
    +        lock(&root, Duration::ZERO).unwrap();
    +        let (mut ring, _) = create_ring(&root).unwrap();
    +        drop(ring.forget_lock());
    +        drop(root);
    +
    +        let entry = io_uring::opcode::Fsync::new(io_uring::types::Fd(target_fd.raw())).build();
    +        let sub = Submission {
    +            entry,
    +            owned: Owned::None,
    +            fds: [Some(Rc::clone(&target_fd)), None],
    +            on_abandon: Abandon::Free,
    +        };
    +        // SAFETY: `Fsync` holds no pointers and `sub.fds` keeps `target_fd` open.
    +        let _key = unsafe { ring.submit(sub) }.ok().unwrap();
    +        ring.poll().unwrap();
    +
    +        lock_wait(Duration::ZERO);
    +        assert_in_use(&d.0);
    +        drop((ring, target_fd));
    +        lock_wait(LOCK_WAIT);
    +        drop(UringRuntime::new(&d.0).unwrap());
    +    }
    +
    +    // Part B: 5 rounds of `SIGKILL` mid-`io-wq` storm + 100 µs `flock` probe.
    +    for _ in 0..5 {
    +        let d = TestDir::new();
    +        let probe_file = std::fs::File::open(&d.0).unwrap();
    +        let probe_fd = Fd::new(std::os::fd::IntoRawFd::into_raw_fd(probe_file));
    +
    +        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
    +            .args([
    +                "--exact",
    +                "uring::tests::lock_iowq_storm_helper",
    +                "--ignored",
    +                "--nocapture",
    +            ])
    +            .env("COLUMNITE_LOCK_CHILD", &d.0)
    +            .stdout(std::process::Stdio::piped())
    +            .spawn()
    +            .unwrap();
    +        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    +        let mut line = String::new();
    +        while !line.starts_with('R') {
    +            line.clear();
    +            assert!(out.read_line(&mut line).unwrap() > 0, "storm helper failed");
    +        }
    +
    +        child.kill().unwrap();
    +        let reaper = std::thread::spawn(move || child.wait().unwrap());
    +
    +        let deadline = std::time::Instant::now() + Duration::from_secs(10);
    +        loop {
    +            match probe_fd.try_lock() {
    +                Ok(()) => break,
    +                Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => {
    +                    assert!(
    +                        std::time::Instant::now() < deadline,
    +                        "timed out waiting for killed storm helper lock"
    +                    );
    +                    std::thread::sleep(Duration::from_micros(100));
    +                }
    +                Err(e) => panic!("unexpected flock error: {e}"),
    +            }
    +        }
    +
    +        let at_acquire = snapshot_dir(&d.0);
    +        std::thread::sleep(Duration::from_millis(60));
    +        let after_settle = snapshot_dir(&d.0);
    +        assert_eq!(
    +            at_acquire, after_settle,
    +            "file bytes or directory names changed AFTER flock became free!"
    +        );
    +        probe_fd.unlock().unwrap();
    +        reaper.join().unwrap();
    +    }
    +}
  ──────
  5. Limits

  • Kernel versions, architectures, and filesystems: All runtime tests executed inside Docker on Linux 7.0.12-linuxkit aarch64 over ext4 (/dev/vda1) and overlayfs (/). I could not run live tests on older kernels between the 6.1 floor and 6.12, on x86_64, or on
  XFS/Btrfs/F2FS; statements for those rest on upstream Linux 6.1–7.0 io_uring, VFS, and iomap code structure.
  • Unprivileged container mount/device limits: docker/seccomp-columnite.json restricts mount and unshare to CAP_SYS_ADMIN (lines 1023, 1036), and /lib/modules is absent in the VM container, so I could not mount a live loopback NFSv3/v4 export with
  CONFIG_NFS_DIRECTIO or create a dm-delay block device (which delays bio_endio rather than blk-throtl admission). Cross-mount silent local flock success was verified empirically between the macOS host and the Linux container over /work (fakeowner/virtiofs)
  alongside the fs/nfs/dir.c + fs/locks.c trace.
  • Rule 1 confirmation: Confirmed. Before and while writing these findings, I read only the code, docs/review/directory-lock-s4.md, and the documents it names (docs/review/s4-review-prompt.md, docs/review/unsafe-s4.md, docs/adr/0015-s4-independent-agent-reviews.md,
  docs/design/05-phase-1-decisions.md, and D6 invariants up to line 255 of docs/design/04-phase-0-decisions.md:145-255, excluding "Unsafe audit"). I did not read docs/review/reports/, docs/review/audits/, commit messages, or commit history (git log, git show). No
  production code was modified and nothing was committed.
````
