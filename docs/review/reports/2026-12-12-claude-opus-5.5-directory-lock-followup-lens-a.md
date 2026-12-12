# S4 follow-up review: directory lock, lens A (the program), `604bf89..11abe70`

- **Reviewer:** Claude Opus 5.5 (agent, fresh context)
- **Author model:** Claude Opus 5.5
- **Reviewed diff:** `604bf89..11abe70`

## 1. Verdict: **approve with findings**

I found no defect in the brief's blocking class. One test fails on the unchanged code: a mount anywhere on the machine whose path is not UTF-8 stops the server from starting (F1). The lock's own descriptor does what it is meant to do. Every mutation I made to the lock was caught by at least one test.

Environment: Docker, Linux 7.0.12-linuxkit, target volume `columnite-target-lock-fa`.

## 2. Findings

### F1. A foreign mount with a non-UTF-8 path stops every start (medium, not blocking)
- **Location:** `crates/sys/src/uring/mod.rs:163`
- **Scenario:** `file_system` reads the whole of `/proc/self/mountinfo` with `read_to_string`. If any line is not valid UTF-8, the read fails, even when that line has nothing to do with the data directory. An example is a share or USB disk mounted at a Latin-1 path. The server then refuses a good ext4 directory with:
  `cannot start: data directory's file system: /target/…: stream did not contain valid UTF-8`
  The message blames the data directory and does not mention the mount table.
- **Evidence:** `review_a_foreign_mount_does_not_stop_the_start` fails on the unchanged code. The same directory starts in the same test just before the mount.
- **Fix:** read bytes and convert with `String::from_utf8_lossy`. The ID and the type are ASCII, so nothing needed is lost. With that one-line change the test passes.

### F2. Without `/proc`, the message says the data directory does not exist (low)
- **Location:** `mod.rs:162-163`, wrapped at `mod.rs:646-648`
- **Scenario:** in a chroot or container without `/proc`, the error is `data directory's file system: /target/…/columnite-uring-12-0: No such file or directory`. The directory exists; `/proc/self/fdinfo/N` does not. The doc comment at `mod.rs:159` promises `Unsupported` "if `/proc` does not tell", which does not cover this case clearly.
- **Evidence:** I ran `contract_timers` with a tmpfs over `/proc` and got this text.
- **Fix:** name the `/proc` file in the error.

### F3. `sigkill_during_inflight_iowq_…` does not test the registration where its name suggests (low)
- **Location:** `uring/tests.rs`, Part A and Part B of that test
- **Evidence:**
  - With the lock not registered in the ring (M4), the test fails only in Part A. With Part A switched off, Part B (the real `SIGKILL`) **passes 40 of 40** runs.
  - With no lock taken at all (M7), Part B fails 40 of 40. So it can fail for the property it is named after, and is not blocking.
- **Reading:** the likely reason is that the dying process waits for its worker threads before it closes its files, so worker operations are covered without the registration. The slow `fsync` run supports this (F4).
- Part A's "in-flight" `fsync` is on an empty file that was already synced, and nothing checks that it is still running. In effect it repeats `the_ring_holds_the_lock_without_the_descriptor`.
- **Fix:** say in the comment that Part B checks the whole guarantee, not the registration.

### F4. `the_lock_outlives_a_slow_fsync` has a loose bound (low)
- **Location:** `uring/tests.rs:2364`
- **Scenario:** it asserts only `waited > 1 s`, while the `fsync` takes about 3.96 s. A lock released after 1.5 s would pass. It also passes without the registration (M4: process gone after 3.9527 s, lock after 3.9529 s). The design note says the process itself stays, so this is a limit of the test, not a false claim.
- **Fix:** compare with the expected time (4 MiB at 1 MB/s), for example `waited > 3 s`.

### F5. Small points (nits)
- `mod.rs:614-616` says "Two mistakes keep the lock until the process ends". `mem::forget(runtime)`, which is safe code, is a third.
- `mod.rs:271`: the re-edited doc comment is one very long line.
- `snapshot` and `snapshot_dir` in `tests.rs` do nearly the same thing.
- `every_setup_step_reports_its_failure` does not cover the new step "open data directory again".

## 3. Answers (for the changed files)

- **Q1: no** — every start locks a fresh open file description of the directory it uses (`mod.rs:652-657`), opened from `root` by descriptor (`mod.rs:199`), so a renamed path cannot separate the two. File systems not known to be local are refused first (`mod.rs:643-649`). Tested with parallel starts, a moved directory and an overlayfs copy-up. Excluded by design: shared block devices and an overlay's upper directory.
- **Q2: no, with limits** —
  - *Clean end or panic:* the unlock needs `in_flight == 0` after the drain (`ring.rs:685-689`), and the count falls only on a completion (`ring.rs:382`, `388`). A panic resumes the drain (`ring.rs:672-682`).
  - *Failed drain:* `drain` returns with `in_flight > 0` (`ring.rs:592-596`), so the descriptor is only closed and the registration (`mod.rs:296`) keeps the lock.
  - *Kill during start:* no file request exists before `new` returns.
  - *Kill during use:* measured for a direct write and an `fsync`. For `fallocate` and renames I have only the fast storm test.
- **Q3: no** — after shutdown the ring is `None`, so every submission is refused (`mod.rs:466-467`). The one path around the ring checks `closed` (`disk.rs:287`), which is set before the ring is dropped (`mod.rs:784-785`). `close` changes no contents. This also holds after a failed drain (new test).
- **Q5: no for ever-held locks, outside the documented mistakes** —
  - *Failed start:* unlocked explicitly (`mod.rs:672-676`), or closed as the only descriptor if `getrandom` fails.
  - *Failed drain:* leaked slots hold `root` (`disk.rs:62-64`), never the lock (`ring.rs:227`).
  - *Child program:* `O_CLOEXEC` (`mod.rs:197`).
  - *Leaked handle:* it holds `Runtime`, whose ring was taken (`mod.rs:785`).
  - Remaining: `fork` without `exec`, dropping from a waker, and `mem::forget` of the runtime.
- **Q6: yes** — `openat` gets an open descriptor and a static C string, and its result is checked (`mod.rs:199-203`). One `Fd` is locked (`mod.rs:656`), registered (`mod.rs:296`), then moved into the ring (`mod.rs:677`) and unlocked there (`ring.rs:686-688`) before its field is dropped. No request uses it, and `Fd` closes once (`fd.rs:78-82`).
- **Q7: yes for the waiting, no for two messages** — the limit and pause are right (`mod.rs:222`), `EINTR` retries (`mod.rs:233`), and other errors end it at once and unchanged (`mod.rs:234`). The file system is checked before the wait, and `O_DIRECTORY` stops a FIFO from blocking (`mod.rs:634`). It blocks only the starting thread, as documented. The messages in F1 and F2 mislead. Tests use a 1 ms pause instead of 50 ms (`mod.rs:77`), so the production value is never run.
- **Q10: yes** — 32 bytes from `getrandom`, with the count checked (`mod.rs:660-671`), become the whole state, and all-zero is replaced (`rng.rs`, `from_bytes`). Both properties have tests that fail when broken.
- **Q11: mostly yes** — every lock test I mutated can fail; F3 and F4 limit what two of them show. `the_lock_outlives_a_delayed_write` could still pass if the lock came early by less than its 100 µs probe interval plus the start of the read, or between the device's start and end of a request. The design note states the second limit. It does catch a missing registration (M4: first byte missing at 0).

Q4, Q8 and Q9 belong to lens B.

## 4. Tests

**Full suite, unchanged code plus my tests:** `147 tests run: 147 passed, 7 skipped`, exit 0.
**Slow device, unchanged code:** `waited 4.03 s … missing: None` three times; `fsync: process gone after 3.964 s, lock after 3.979 s`; `2 passed`, exit 0.

### My tests

| Test | What it tries | Unchanged code | Mutation that makes it fail |
|---|---|---|---|
| `review_after_a_failed_drain_old_handles_change_nothing` | Ring breaks with one write in the kernel, one create queued and one `set_len` not begun; then old handles are used beside a new runtime | pass | M2, M3, M4, M6 |
| `review_the_lock_follows_the_directory_not_the_path` | Rename the directory in use and put a new one at its path | pass | M1 |
| `review_the_lock_survives_a_copy_up` (ignored; run with `/srv`) | overlayfs copies the locked directory up | pass, exit 0 | M7 |
| `review_a_foreign_mount_does_not_stop_the_start` (ignored; needs `CAP_SYS_ADMIN`) | F1 | **FAIL, exit 101** | not needed; passes with the fix |

**A correction to my own test.** The first version of the failed-drain test also required the write to be complete when the lock came. That failed once under load. I then ran 1,920 rounds in 24 parallel loops: the file had its full 1 MiB in 1,781 and length 0 in 139. Nothing changed after the lock came in any round. Ring exit may cancel a write, which is allowed, so I removed that assertion. It was an error in my test, not a defect.

### Mutations (one at a time, all reverted)

| | Change | Result |
|---|---|---|
| M1 | `open_again`: `c"."` → `c".."` | `review_the_lock_follows…` FAIL: `already in use … (waited 0 s)`; exit 100 |
| M2 | `ring.rs:685`: `in_flight == 0` → `true` | both `a_failed_drain_…` tests and `review_after…` FAIL: `unwrap_err() on an Ok value`; `0 passed, 3 failed`; exit 100 |
| M3 | `disk.rs:287`: `closed.get()` → `false` | `nothing_left_over…` (`a task's destructor truncated`) and `review_after…` FAIL; `0 passed, 2 failed`; exit 100 |
| M4 | register `-1` instead of the lock | 5 of 5 selected tests FAIL, exit 100. Slow device: delayed write FAILS (`waited 346 µs … missing: Some(0)`), slow `fsync` passes; exit 1 |
| M5 | no `O_CLOEXEC` in `open_again` | `a_child_program…` FAIL; exit 100 |
| M6 | leak the lock together with the slots | both `a_failed_drain_…` tests and `review_after…` FAIL: `waited 10 s`; exit 100 |
| M7 | never take the lock in `new` | `parallel_starts…` (`two owners`) and `sigkill…` FAIL, exit 100; copy-up test FAILS; both slow tests FAIL (`free during the fsync: 809 µs`), exit 1 |
| M8 | suggested fix for F1 | `review_a_foreign_mount…` passes |
| M9 | no `O_DIRECTORY` | `opening_a_fifo…` FAIL; exit 100 |
| M10 | skip `local_file_system` | `only_known_local…` FAIL; exit 100 |
| RNG | little to big endian; zero check off | `every_bit_is_in_the_state` and `bytes_are_the_whole_state` FAIL; the latter FAILS |

### Test source

```diff
diff --git a/crates/sys/src/uring/tests.rs b/crates/sys/src/uring/tests.rs
index 30fc30a..4f01808 100644
--- a/crates/sys/src/uring/tests.rs
+++ b/crates/sys/src/uring/tests.rs
@@ -2656,3 +2656,109 @@ fn sigkill_during_inflight_iowq_fsync_fallocate_and_rename_settles_before_unlock
         reaper.join().unwrap();
     }
 }
+
+// ---- lock of the data directory, follow-up review, lens A ---------------------
+
+/// After a drain that failed, the lock comes back while the slots of the old
+/// runtime are leaked. Nothing of the old runtime may change a file then.
+#[test]
+fn review_after_a_failed_drain_old_handles_change_nothing() {
+    for through_ring in [true, false] {
+        let (rt, dir) = runtime();
+        rt.rt.ring_ftruncate.set(through_ring);
+        let env = rt.env();
+        let e2 = env.clone();
+        let f = rt
+            .block_on(async move { e2.disk().create("f").await.unwrap() })
+            .unwrap();
+        let d = env.disk();
+        let mut ones = AlignedBuf::zeroed(256 * ALIGN);
+        ones.fill(1);
+        // One request in the kernel, one only queued, one before its first poll.
+        let mut write = Box::pin(d.write_at(f, 0, ones));
+        assert!(poll_once(write.as_mut()).is_pending());
+        rt.rt.ring.borrow_mut().as_mut().unwrap().enter(0, None).unwrap();
+        let mut create = Box::pin(d.create("queued"));
+        assert!(poll_once(create.as_mut()).is_pending());
+        let mut late = Box::pin(d.set_len(f, 0));
+        let kept = break_ring(rt.rt.ring.borrow().as_ref().unwrap());
+        drop(rt);
+        lock_wait(Duration::ZERO);
+        assert_in_use(&dir.0);
+        drop(kept);
+        lock_wait(LOCK_WAIT);
+        let next = UringRuntime::new(&dir.0).unwrap();
+        let before = snapshot(&dir.0);
+        assert_eq!(before.len(), 1, "the queued create ran");
+        // The exit of the ring may cancel the write, but not leave it running.
+        println!("length when the lock came: {}", before[0].1.len());
+        assert!(matches!(poll_once(late.as_mut()), Poll::Ready(Err(_))));
+        assert!(matches!(poll_once(write.as_mut()), Poll::Ready((Err(_), _))));
+        assert!(matches!(poll_once(create.as_mut()), Poll::Ready(Err(_))));
+        assert!(matches!(poll_once(pin!(d.remove("f"))), Poll::Ready(Err(_))));
+        std::thread::sleep(Duration::from_millis(20));
+        assert!(snapshot(&dir.0) == before, "the directory changed");
+        drop(next);
+    }
+}
+
+/// The lock is on the directory that the runtime uses, whatever happens to
+/// the path.
+#[test]
+fn review_the_lock_follows_the_directory_not_the_path() {
+    let base = TestDir::new();
+    let (path, moved) = (base.0.join("data"), base.0.join("moved"));
+    std::fs::create_dir(&path).unwrap();
+    let rt = UringRuntime::new(&path).unwrap();
+    std::fs::rename(&path, &moved).unwrap();
+    std::fs::create_dir(&path).unwrap();
+    lock_wait(Duration::ZERO);
+    let other = UringRuntime::new(&path).map_err(|e| e.to_string()).unwrap();
+    assert_in_use(&moved);
+    drop(rt);
+    drop(UringRuntime::new(&moved).unwrap());
+    assert_in_use(&path);
+    drop(other);
+}
+
+/// A mount somewhere else whose path is not UTF-8 says nothing about the
+/// data directory. Needs `CAP_SYS_ADMIN`.
+#[test]
+#[ignore = "mounts a file system"]
+fn review_a_foreign_mount_does_not_stop_the_start() {
+    use std::os::unix::ffi::OsStrExt as _;
+    let d = TestDir::new();
+    drop(UringRuntime::new(&d.0).unwrap());
+    let at = std::path::Path::new("/mnt").join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
+    std::fs::create_dir(&at).unwrap();
+    let mount = |cmd: &str| {
+        let mut c = std::process::Command::new(cmd);
+        if cmd == "mount" {
+            c.args(["-t", "tmpfs", "none"]);
+        }
+        assert!(c.arg(&at).status().unwrap().success());
+    };
+    mount("mount");
+    let r = UringRuntime::new(&d.0).map(drop).map_err(|e| e.to_string());
+    mount("umount");
+    std::fs::remove_dir(&at).unwrap();
+    assert_eq!(r, Ok(()));
+}
+
+/// On overlayfs, the first change copies a directory of a lower layer up.
+/// The lock must stay valid. `COLUMNITE_LOWER_DIR`: a directory of the image.
+#[test]
+#[ignore = "needs a directory in a lower layer"]
+fn review_the_lock_survives_a_copy_up() {
+    let dir = PathBuf::from(std::env::var_os("COLUMNITE_LOWER_DIR").unwrap());
+    lock_wait(Duration::ZERO);
+    let rt = UringRuntime::new(&dir).unwrap();
+    assert_in_use(&dir);
+    let env = rt.env();
+    rt.block_on(async move { env.disk().create("up").await.unwrap() })
+        .unwrap();
+    assert_in_use(&dir);
+    drop(rt);
+    drop(UringRuntime::new(&dir).unwrap());
+    std::fs::remove_file(dir.join("up")).unwrap();
+}
```

To run the two ignored tests: `docker run` with the repo's seccomp profile and volumes, adding `--cap-add SYS_ADMIN` for the mount test or `-e COLUMNITE_LOWER_DIR=/srv` for the copy-up test, then `cargo test -p columnite-sys --lib -- --ignored <name>`.

## 5. Limits

- **Rule 1 was not followed completely.** My first command printed the prompt and also ran `git log --oneline | head -5`, so I saw five commit subjects before I had read the rule. Three name this work: the lock's own descriptor with local file systems only, the record of a lens A review, and a test of what keeps the lock after a failed drain. The first told me what the fix was before I read the code. I ran no `git log` or `git show` of commits after that. I did not open `docs/review/reports/` or `docs/review/audits/`. The permitted diff of `docs/design` includes the author's short review record of P1-A18.
- One kernel, one architecture (aarch64) and the Docker volume's file system, plus overlayfs. XFS, Btrfs, x86-64, kernels 6.1 to 6.8, and real NFS, SMB or 9p mounts were not tried. The `ftruncate` path of older kernels was tested only by switching the flag.
- The kernel's order at process exit (F3) is inferred from measurements; I did not read its source.
- I did not run `cargo xtask ci`, clippy, rustfmt or the coverage gate.
- The checkout holds only my uncommitted changes to `tests.rs`. Nothing was committed or pushed. The Docker volume `columnite-target-lock-fa` is still there.
