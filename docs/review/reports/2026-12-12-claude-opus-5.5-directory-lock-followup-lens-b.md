# S4 follow-up review, lens B (Linux and the kernel): lock of the data directory, `604bf89..11abe70`

- **Reviewer:** Claude Opus 5.5 (agent, fresh context)
- **Author model:** Claude Opus 5.5
- **Reviewed diff:** `604bf89..11abe70`

## 1. Verdict

**Approve with findings.** I found no defect in the brief's blocking class. The separate lock descriptor is correct and its tests can fail.

The new file system check has three defects. Each one is shown by a run on the unchanged code:
- It accepts ext2 and ext3, where the WAL cannot create a segment.
- It refuses to start because of an unrelated mount.
- It refuses a plain `chroot` on ext4.

The slow-`fsync` test also passes when the lock is free in the middle of the `fsync`. I rate this follow-up rather than blocking, because the test does fail when the lock is released at once. The caller should check that reading of "cannot fail for the property it is named after".

Environment: Linux 7.0.12-linuxkit, aarch64, Docker.

## 2. Findings

### F1 (medium): ext2 and ext3 are accepted, but `fallocate` does not work there
- **Location:** `crates/sys/src/uring/mod.rs:142`
- **Scenario:** The operator uses an ext3 data directory. The start succeeds. `Disk::allocate` (`disk.rs:300-311`) then returns `Os(95)` (`EOPNOTSUPP`). `crates/wal/src/files.rs:150` allocates every new segment, so the WAL cannot create one.
- **Evidence:** I ran the existing `contract_file_roundtrip` on loop-mounted images. ext2 and ext3 both panic at `contract.rs:67:46` with `Os(95)`. ext4, XFS, Btrfs, tmpfs and overlay pass.
- **Also:** This breaks the design's own rule that an entry needs a file system "on which the tests of the backend have passed" (`05-phase-1-decisions.md:986`).
- **Fix:** Remove `ext2` and `ext3` from the list and the design text, or add a fallback for `allocate`.

### F2 (medium): `the_lock_outlives_a_slow_fsync` passes when the lock is free during the `fsync`
- **Location:** `crates/sys/src/uring/tests.rs:2339-2368`
- **Scenario:** The only check is `waited > 1 s`. The end of the `fsync` is never compared with the lock; `gone` is printed but not asserted.
- **Evidence:** I made a process that survives the kill release the lock 2 s after the start. The test passed with `process gone after 4.014277794s, lock after 1.94583171s`. The lock was free about 2 s too early.
- **Also:** The test passes with the lock not registered in the ring. There the dying process keeps its own descriptor until the `fsync` ends. The design note says this (lines 1000-1002), but the test's name and comment do not. It is therefore no evidence for the registration.
- **Fix:** Assert that `waited` is not shorter than `gone`, minus a few milliseconds. State in the comment that this covers process exit, not the registration.

### F3 (low to medium): one mount path that is not UTF-8 stops the server
- **Location:** `mod.rs:163`
- **Scenario:** `read_to_string` needs the whole mount table to be UTF-8, and the kernel does not escape such bytes. A mount such as `/media/caf\xe9` anywhere in the namespace stops every start, although the data directory is on ext4.
- **Evidence:** `review_a_mount_path_that_is_not_utf8_does_not_stop_the_start` fails on the unchanged code: `cannot start: data directory's file system: …: stream did not contain valid UTF-8`.
- **Fix:** Use `std::fs::read` with `String::from_utf8_lossy`. I tried this and the test passed; I then reverted it.

### F4 (low): a plain `chroot` on ext4 is refused
- **Location:** `mod.rs:161-171`
- **Scenario:** The root of the `chroot` is an ordinary directory, not a mount point. The kernel leaves mounts that cannot be reached from the process's root out of `mountinfo`, so the lookup finds nothing.
- **Evidence:** `review_a_plain_chroot_on_a_local_file_system_can_start` fails with `its mount is not in /proc/self/mountinfo, so its file system is unknown`. The same directory works before the `chroot`.
- **Impact:** It fails on the safe side, but the message gives no way out, and the design says "there is no switch".
- **Fix:** Name the cause and the remedy in the message (bind-mount the new root onto itself, or mount the data directory inside it), and document it.

### F5 (low): without `/proc` the message blames the data directory
- **Location:** `mod.rs:162`, `mod.rs:188`
- **Evidence:** After `umount -l /proc`, an existing directory gives `cannot start: data directory's file system: /target/columnite-uring-289-0: No such file or directory (os error 2)`.
- **Fix:** Add "cannot read /proc/self/…" to errors from the two reads.

### F6 (note): tmpfs on kernels before 6.6
From memory, tmpfs accepts `O_DIRECT` only from Linux 6.6, while the product claims 6.1. On 6.1 to 6.5 the check would accept tmpfs and the first `create` would then fail. I could not test this.

## 3. Answers (changed files only)

- **Q1: no.** The lock is taken before the ring exists (`mod.rs:652-657`), on an open file description of its own (`mod.rs:196-204`). Another path to the same directory meets the same lock, also when the path is swapped between the two opens (my test 1). Network file systems are refused by mount type (`mod.rs:141-154`). Two hosts on one block device and shared overlay upper directories remain; the design excludes both (line 1014).
- **Q2: no, for what I could trace or measure.**
  - Clean end: it unlocks only when `in_flight == 0` (`ring.rs:685-688`).
  - Failed drain: the descriptor is only closed, and the registration keeps the lock (`ring.rs:595`, `mod.rs:296`).
  - Kill during a write: measured three times, 4.0 to 4.4 s, no byte missing.
  - Kill during the start: no request on a file exists before `mod.rs:677`.
  - `fallocate` and rename on a slow device were not measured.
- **Q4: unsure for "every operation".** A direct write is shown by test: without the registration the lock was free after 0.6 ms with the data missing. `fsync` is protected by process exit as well. From my knowledge of the source, the ring's exit work waits for all request references before it frees the registered files. I did not read the source of 6.1 or 7.0 for this review.
- **Q5: no new way that lasts for ever.**
  - A failed start unlocks (`mod.rs:672-676`); a `getrandom` failure closes the only descriptor.
  - `O_CLOEXEC` covers child programs (`mod.rs:197`).
  - A leaked slot for a name no longer holds the lock (`tests.rs:2435`).
  - Dropping the runtime inside a waker and forking without `exec` still hold it until the process ends; both are now documented (`mod.rs:614-616`).
- **Q8: no harmful change to the ring found.** Registration still comes before the restrictions (`mod.rs:293-315`), and no submission flags are allowed, so fixed files cannot be used. The suite passes under the `docker/` seccomp profile. What changed is the start itself, which now needs a readable `/proc` (F3 to F5). Kernels 6.1 to 6.8: unsure, not run.
- **Q9: yes.** `EBADF` and `ENOLCK` from `flock` are no longer rewritten (`mod.rs:214-236`). `name` keeps the error kind but drops the raw number (`mod.rs:188`); I found no user of `SetupError` outside `uring/`. The diff does not change the `SysError::Io` mapping (`mod.rs:556`).
- **Q11: no, for one test.** `the_lock_outlives_a_slow_fsync` does not prove its name (F2). `the_lock_outlives_a_delayed_write` does: it failed for a lock released at once, after 2 s, and for a missing registration. As the design says (lines 1003-1005), it cannot see a release between the device's start and end of a request.

## 4. Tests

**Unchanged code**
- `cargo nextest run -p columnite-sys`: `145 tests run: 145 passed, 5 skipped`. With my tests, after all reverts: `146 passed, 7 skipped`.
- `docker/lock-test.sh`: `test result: ok. 2 passed`. Delayed write: 4.04, 4.04 and 4.35 s, `first byte missing: None`. `fsync`: process gone after 3.963 s, lock after 3.977 s.
- The `uring::` tests on XFS and on Btrfs (loop devices): `65 passed; 0 failed; 7 ignored` each. My first run there showed four failures, because the script had picked the binary of the last mutation. I rebuilt and repeated it; only the repeat counts.

**My tests**

| Test | What it tries | Result |
| --- | --- | --- |
| `review_the_lock_is_the_same_directory_but_its_own_open_file` | Swap the path between the two opens; share the lock | passes; fails with mutation M1 |
| `review_a_mount_path_that_is_not_utf8_does_not_stop_the_start` | F3 | **fails on unchanged code**, exit 101 |
| `review_a_plain_chroot_on_a_local_file_system_can_start` | F4 | **fails on unchanged code**, exit 101 |

Last lines of both failing runs: `test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 152 filtered out` / `EXIT 101`.

**Mutations**, one at a time, each reverted

| | Change | Tests that failed | Last line, exit code |
| --- | --- | --- | --- |
| M1 | `dup` instead of `openat` in `open_again` | my test 1; `a_failed_drain_with_a_path_request_gives_the_lock_back` | 144 passed, 2 failed; 100 |
| M2 | no `O_CLOEXEC` in `open_again` | `a_child_program_does_not_inherit_the_lock` | 145 passed, 1 failed; 100 |
| M3 | unlock without `in_flight == 0` | `a_failed_drain_keeps_the_lock`; `a_failed_drain_with_a_path_request_…` | 144 passed, 2 failed; 100 |
| M4 | result of the file system check ignored | `only_known_local_file_systems_are_accepted` | 145 passed, 1 failed; 100 |
| M5 | `register_files(&[-1])` | both failed-drain tests; `the_ring_holds_the_lock_without_the_descriptor`; `sigkill_during_inflight_iowq_…` | 142 passed, 4 failed; 100 |
| M5, slow device | same | delayed write fails (`waited 610.166µs … Some(0)`); **slow `fsync` passes** | 1 passed, 1 failed; 1 |
| M6 | a forked process unlocks after 2 s | delayed write fails (`waited 2.00206271s … Some(1048576)`); **slow `fsync` passes** | 1 passed, 1 failed; 1 |
| M7 | the same, at once | both slow tests fail | 0 passed, 2 failed; 1 |

A first version of M6 used a thread. The kill ended the thread too, so that run proves nothing and is not counted.

The two ignored tests need a privileged container. I ran each with `docker run --privileged`, the same volumes, and `cargo test --locked -p columnite-sys --lib -- --ignored --test-threads 1 <name>`.

**Test diff** (left uncommitted in the checkout)

```diff
diff --git a/crates/sys/src/uring/tests.rs b/crates/sys/src/uring/tests.rs
index 30fc30a..6eb8ed2 100644
--- a/crates/sys/src/uring/tests.rs
+++ b/crates/sys/src/uring/tests.rs
@@ -2656,3 +2656,79 @@ fn sigkill_during_inflight_iowq_fsync_fallocate_and_rename_settles_before_unlock
         reaper.join().unwrap();
     }
 }
+
+// ---- lens B follow-up review ---------------------------------------------------
+
+/// The lock's descriptor is the directory that was opened, whatever happens to
+/// the path, and an open file description of its own.
+#[test]
+fn review_the_lock_is_the_same_directory_but_its_own_open_file() {
+    use std::os::fd::IntoRawFd as _;
+    let d = TestDir::new();
+    let path = d.0.join("data");
+    std::fs::create_dir(&path).unwrap();
+    let root = Fd::new(std::fs::File::open(&path).unwrap().into_raw_fd());
+    // Somebody swaps the directory between the two opens.
+    let moved = d.0.join("moved");
+    std::fs::rename(&path, &moved).unwrap();
+    std::fs::create_dir(&path).unwrap();
+    let own = open_again(&root).unwrap();
+    lock(&own, Duration::ZERO).unwrap();
+    lock_wait(Duration::ZERO);
+    assert_in_use(&moved);
+    drop(UringRuntime::new(&path).unwrap());
+    let shared = root.try_lock().map_err(|e| e.raw_os_error());
+    assert_eq!(shared, Err(Some(libc::EWOULDBLOCK)), "shares the lock");
+}
+
+fn review_mount(kind: &std::ffi::CStr, at: &std::path::Path) {
+    use std::os::unix::ffi::OsStrExt as _;
+    let at = std::ffi::CString::new(at.as_os_str().as_bytes()).unwrap();
+    // SAFETY: every pointer is a C string that outlives the call, or null.
+    let r = unsafe {
+        libc::mount(
+            kind.as_ptr(),
+            at.as_ptr(),
+            kind.as_ptr(),
+            0,
+            std::ptr::null(),
+        )
+    };
+    assert_eq!(r, 0, "mount: {}", std::io::Error::last_os_error());
+}
+
+/// An unrelated mount whose path is not UTF-8 must not matter.
+#[test]
+#[ignore = "needs CAP_SYS_ADMIN"]
+fn review_a_mount_path_that_is_not_utf8_does_not_stop_the_start() {
+    use std::os::unix::ffi::OsStrExt as _;
+    let d = TestDir::new();
+    drop(UringRuntime::new(&d.0).unwrap());
+    let other = TestDir::new();
+    let at = other.0.join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
+    std::fs::create_dir(&at).unwrap();
+    review_mount(c"tmpfs", &at);
+    let r = UringRuntime::new(&d.0).map(drop).map_err(|e| e.to_string());
+    let c = std::ffi::CString::new(at.as_os_str().as_bytes()).unwrap();
+    // SAFETY: a C string that outlives the call.
+    assert_eq!(unsafe { libc::umount(c.as_ptr()) }, 0);
+    assert_eq!(r, Ok(()));
+}
+
+/// A `chroot` whose root is not a mount point: the kernel leaves the mount
+/// out of `/proc/self/mountinfo`.
+#[test]
+#[ignore = "needs CAP_SYS_ADMIN and a process of its own"]
+fn review_a_plain_chroot_on_a_local_file_system_can_start() {
+    let d = std::mem::ManuallyDrop::new(TestDir::new());
+    std::fs::create_dir(d.0.join("proc")).unwrap();
+    std::fs::create_dir(d.0.join("data")).unwrap();
+    drop(UringRuntime::new(&d.0.join("data")).unwrap());
+    review_mount(c"proc", &d.0.join("proc"));
+    std::os::unix::fs::chroot(&d.0).unwrap();
+    std::env::set_current_dir("/").unwrap();
+    let r = UringRuntime::new("/data".as_ref())
+        .map(drop)
+        .map_err(|e| e.to_string());
+    assert_eq!(r, Ok(()));
+}
```

## 5. Limits

- **One kernel, one architecture.** Nothing was run on 6.1 to 6.12 or on x86-64. Statements about kernel internals come from memory, not from reading the source.
- **The slow device was ext4 only.** On XFS and Btrfs I ran the fast tests, not the throttled ones. A slow rename or `fallocate` was not measured.
- **NFS, SMB and 9p were not mounted.** That their directory locks are local to one machine is the author's claim; I checked only that their names are refused.
- **Links and mounts below the root** (`wal/`, `pages/`) are still followed (`disk.rs:6-8`). The design leaves this to a later pull request.
- **Rule 1 was not followed completely.** At the start I ran `git log --oneline`, limited to five lines, and saw those commit subjects, including "docs: record the lens A review of the directory lock". I opened no commit body, report or audit, and the subjects contained no findings. The diff I read was restricted to the allowed paths, but its tests and design text mention changes that came from the earlier reviews.
- **State left behind:** the code under review is unchanged, and only `tests.rs` is modified. Nothing was committed or pushed. The Docker volume `columnite-target-lock-fb` still exists.
