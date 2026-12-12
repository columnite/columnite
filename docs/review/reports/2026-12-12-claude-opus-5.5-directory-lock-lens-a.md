# S4 review of the directory lock, lens A (the program)

- **Reviewed commit:** `604bf89`, in its own worktree, started with the prompt and nothing else

Environment: Linux 7.0.12 aarch64 (Docker), ext4 volume. Line numbers refer to the unmodified checkout. My tests are still uncommitted in the working tree of `rev-lock-a`, every mutation is reverted, and nothing was committed or pushed.

## 1. Verdict: `approve with findings`

I found no way for two runtimes to own a directory, for the lock to be free while a request can still act, or for an old handle to change a file.

Two of my tests **fail on the unchanged code**. In both, the lock stays held until the process exits although nobody uses the directory (findings 1 and 2).

The brief lists "a lock that stays held for ever" as blocking. I do not class these two as blocking because:
- both fail in the safe direction;
- both end when the process ends;
- one needs a broken ring, the other needs a waker that breaks a documented rule.

If the maintainer reads "for ever" as "for the life of the process", finding 1 is blocking and the verdict becomes `reject`.

## 2. Findings

### 1. Low to medium: after a failed drain with a path request in flight, the process can never lock the directory again
- **Location:** `ring.rs:583-587`, `ring.rs:676`, `disk.rs:62-64`; claims at `ring.rs:223-225` and `mod.rs:533`.
- **Scenario:** `io_uring_enter` fails for good during shutdown while an open, mkdir, rename, unlink, `statx` on the root or root sync is in flight. `drain` leaks the slots, and such a slot holds an `Rc` of the root descriptor. That descriptor is never closed, so the lock outlives the runtime, all handles and the ring.
- **Related:** any live `UringEnv` also keeps the lock after a failed drain, through `Runtime::root`.
- **The comments are wrong here.** `ring.rs:223` says the kernel keeps the lock "until the last request is done". `UringRuntime::new` says it is released "when the runtime is dropped".
- **Evidence:** `lens_a_a_failed_drain_with_a_path_request_gives_the_lock_back_in_the_end` fails on the unchanged code, after a 3 s wait with everything dropped.
- **Fix:** document that a process whose ring failed must exit. Alternatively, let the leaked slots drop their root reference: the registration already keeps the lock, but then the descriptor number must not be reused under an unsubmitted entry.

### 2. Low: a runtime dropped inside a waker is never shut down, and its lock stays
- **Location:** `mod.rs:685-686`.
- **Scenario:** safe code drops `UringRuntime` from a `Wake` implementation while the ring is borrowed. `ring.borrow_mut()` panics after `closed` was set. The ring is not taken and the tasks are not destroyed. If any task holds a `UringEnv`, an `Rc` cycle keeps the ring and the lock until the process exits.
- **Limits of the damage:** the lock is still held while the ring runs (asserted by the test), so nothing is corrupted.
- **Evidence:** `lens_a_a_runtime_dropped_by_a_waker_gives_the_lock_back` fails on the unchanged code. Without the task that holds a handle it passes, which confirms the cycle.
- **Contract:** the rule that a waker must not touch the runtime is written only in the private module `ring.rs:19-21`.
- **Fix:** state the rule on `UringRuntime`, or use `try_borrow_mut` and abort with a message.

### 3. Medium (test gap): no test guards the condition that protects the lock after a failed drain
- **Location:** `ring.rs:676`, `in_flight == 0`.
- **Evidence:** with the condition removed, all of the author's tests pass. The runtime then unlocks while requests are still in the kernel, which would be a "yes" to question 2. `the_ring_holds_the_lock_without_the_descriptor` goes around the condition with `forget_lock`.
- **Fix:** adopt `lens_a_a_failed_drain_keeps_the_lock`, which fails under this mutation.

### 4. Low to medium (test gap): `bytes_are_the_whole_state` does not prove its name
- **Location:** `rng.rs:147-154`, `mod.rs:588`.
- **Evidence:** two mutations pass all of the author's tests:
  - ignoring bytes 16 to 31 in `from_bytes`;
  - seeding the runtime from **one byte** of the 32 (`Xoshiro256::seed(u64::from(seed[0]))`).
- The second would give the cluster ID 8 random bits without anything noticing. The shipped code is correct.
- **Fix:** adopt `lens_a_every_bit_is_in_the_state`, and test the wiring in `new`, for example through a small function from `[u8; 32]` to the generator. My tests do not catch the second mutation either.

### 5. Low: any local user who can open the directory can block the server
- **Location:** `mod.rs:546`, `fd.rs:39-41`.
- **Scenario:** `flock(LOCK_EX)` needs only a read-only descriptor. With mode 0755, an unprivileged `flock -x <dir> sleep inf` makes every start fail after 10 s with "already in use".
- **Evidence:** in a container, uid 65534 held the lock of a root-owned 0755 directory, and root's `flock -xn` exited 1.
- **Fix:** require or create mode 0700, and document it.

### 6. Low: limits of `the_lock_outlives_a_delayed_write`
- **Location:** `tests.rs:345-371`.
- **It can fail.** Without the registration it does. It then reports "the device is not slow", although the true cause is an early lock, because the time is checked before the content. With the time check removed, the content check also fails (`first byte missing: Some(0)`).
- **It has a blind spot.** The lock is polled every 50 ms (`mod.rs:143`) and the content is read afterwards. A kernel that releases the lock up to about 50 ms too early can pass. The margins quoted in the design are 22 to 30 ms, which is inside that window. This is reasoning, not a measurement.
- **Fix:** check the content first, and poll faster in the test.

### 7. Trivial
- The branch for file systems that cannot lock (`mod.rs:151-156`) has no test: replacing its error codes passes everything. An `O_PATH` descriptor should give `EBADF` and would exercise it.
- `ENOLCK` can also mean that the kernel is out of lock memory; the message would then be misleading.
- The message does not name the directory.

## 3. Answers

- **Q1: no** — every runtime opens its own file description and must get `LOCK_EX` before it creates a ring (`mod.rs:543-559`, `fd.rs:39-41`). 8 threads with 10 starts each never overlapped; that test is within one process. Not covered by the lock: a data directory nested in another, or a symbolic link shared by two.
- **Q2: no** (program side) —
  - *Clean end:* unlock happens only at `in_flight == 0` (`ring.rs:676-680`). The count rises only after a successful push (`ring.rs:433-448`) and falls only with a completion (`ring.rs:373`, `379`).
  - *Panic:* the drain is resumed until it finishes (`ring.rs:663-673`).
  - *Failed drain:* no unlock; tested.
  - *Kill during the start:* no file request exists before the directory is registered (`mod.rs:217-240`).
  - *Kill during the shutdown:* after the unlock nothing is left to run.
  - *Kill during a slow write or fsync:* tested. The kernel's side is lens B's.
- **Q3: no** — `closed` is set before the drain (`mod.rs:685`). The ring is gone for every later submission (`mod.rs:390-392`) and every older future (`mod.rs:455-459`). The one call that bypasses the ring checks `closed` (`disk.rs:287-289`). Tested with handles, a half-done rename, a forgotten read and a task destructor that runs after the unlock.
- **Q5: yes, until the process exits** — findings 1 and 2; finding 5 for strangers. Not after a failed start (`mod.rs:574-578`), and not through a child program: both descriptors are close-on-exec, tested. A leaked runtime or handle keeps the lock only while the ring lives or after a failed drain.
- **Q6: yes** — `flock` uses a descriptor the value owns (`fd.rs:52-59`). `locked`, `root` and the registered descriptor are the same `Rc<Fd>` (`mod.rs:220`, `239`, `590`), so it is open at the unlock. `getrandom` gets a valid buffer of the right length (`mod.rs:562-564`).
- **Q7: yes** — 50 ms pause, 10 s limit on a monotonic clock, one last attempt at the limit, other errors end it at once (`mod.rs:134-160`). It blocks the thread, as documented. Called on the thread that already owns the directory, it waits the full 10 s in vain. Remarks on messages are in finding 7.
- **Q10: yes** — all 32 bytes are required (`mod.rs:568`) and used (`rng.rs:110-112`). All-zero becomes the state of seed 0 (`rng.rs:113-115`), which is not zero because SplitMix64 gives different values for its four counters. Tests are weak: finding 4. The generator is not cryptographic, so it must not produce secrets.
- **Q11: mostly yes, with gaps** — findings 3, 4 and 6. Each lock test I mutated can fail for its property (table below). `a_killed_process_can_be_replaced_at_once` proves that a restart succeeds, not that a write was in flight: on a fast disk it has probably ended before the kill (`tests.rs:322-326`).
- **Q4, Q8, Q9** are outside this lens. **Q4: unsure** beyond one observation. For an fsync, which runs in a worker thread, the *process itself* took 3.96 s to disappear, and the lock came after that even **without** the registration. So the registration matters for the direct write. The design's "process gone ≤ 1 ms" holds for the direct write only. **Q8: unsure**, not examined. **Q9: yes for callers** — a search found no caller that matches the old `Os` values; whether the mapping is complete is lens B's question.

## 4. Tests

Unchanged code, author's tests only: `134 tests run: 134 passed, 2 skipped`, exit 0, plus ten repeats with the same result.

Unchanged code with my tests:
```
FAIL lens_a_a_failed_drain_with_a_path_request_gives_the_lock_back_in_the_end
FAIL lens_a_a_runtime_dropped_by_a_waker_gives_the_lock_back
Summary [3.086s] 141 tests run: 139 passed, 2 failed, 4 skipped      exit 100
```

**Mutations, run one at a time.** All exit 100. The two tests above fail on the unchanged code too, so they are left out of the table.

| Mutation | Author's tests that fail | My tests that fail |
| --- | --- | --- |
| m1 drop `in_flight == 0` (`ring.rs:676`) | **none** | `failed_drain_keeps_the_lock` |
| m2 `closed` check off (`disk.rs:287`) | `no_file_changes_after_…` | `nothing_left_over_…` |
| m3 no registration (`mod.rs:220`) | `the_ring_holds_the_lock_…` | `failed_drain_keeps_the_lock` |
| m4 no unlock (`ring.rs:679`) | `a_directory_has_one_…`, `a_failed_start_…` | `nothing_left_over_…` |
| m5 no unlock after a failed start (`mod.rs:577`) | `a_failed_start_…` | none |
| m6 `lock` never locks (`mod.rs:138`) | `a_directory_has_one_…`, `the_ring_holds_…`, `a_held_lock_…` | `failed_drain_…`, `parallel_starts_…` |
| m7 `LOCK_WAIT` = 0 (`mod.rs:80`) | `a_killed_process_…`, `a_held_lock_…`, `the_ring_holds_…` | `failed_drain_…` |
| m8 clear close-on-exec in `new` | **none** | `child_program_does_not_inherit_…` |
| m9 `from_bytes` uses 2 of 4 words | **none** | `every_bit_is_in_the_state` |
| m10 seed from one byte (`mod.rs:588`) | **none** | **none** |
| m11 no mapping of `EBADF` etc. (`mod.rs:151`) | **none** | **none** |

**Failure output**
- m1: `tests.rs:182: called Result::unwrap_err() on an Ok value: UringRuntime { .. }`
- m2: `assertion left == right failed: a task's destructor truncated, left: 0`
- m6, `parallel_starts`: a thread panicked (`tests.rs:2271`, at the `join`).
- m8: `left: Err("cannot start: lock data directory: it is already in use, …")`
- m9: `assertion left == right failed: bit 128`
- Finding 1, unchanged code: `tests.rs:2160: cannot start: lock data directory: it is already in use, or a process that was killed still has writes in flight`. Under m1 this test **passes**, so it can pass.
- Finding 2, unchanged code: `mod.rs:686: RefCell already borrowed` (`mod.rs:680` without my test accessor is not affected: the line is in `mod.rs`, which I did not change), then `already in use`. It passes without the task (`1 passed`, exit 0). In the m1 run it stopped earlier, at its own set-up check "the waker ran": a timing weakness of my test, not an effect of m1. It failed as described in 6 of 6 repeats.

**Slow device (1 MB/s)**
```
the_lock_outlives_a_delayed_write
  unchanged: waited 4.04 s, 4.06 s, 4.07 s; first byte missing: None       ok, exit 0
  m3:        waited 98 µs, first byte missing: Some(0)
             panicked: the device is not slow                              exit 1
  m3, time check removed: panicked: the lock came before the last byte     exit 1

lens_a_the_lock_outlives_a_slow_fsync
  unchanged: process gone after 3.958 s, lock after 4.007 s                ok, exit 0
  m3:        process gone after 3.958 s, lock after 3.980 s                ok, exit 0
  m6:        lock after 625 µs; free during the fsync                      exit 1
```
My first version of the fsync test started its clock after `child.wait()` and failed on the unchanged code. That was an error in the test, not in the lock: the wait itself lasted until the fsync was done. The fsync test needs `docker/lock-test.sh` with its `test=` line changed.

**Source**
```diff
diff --git a/crates/sys/src/rng.rs b/crates/sys/src/rng.rs
index 8628b26..243db89 100644
--- a/crates/sys/src/rng.rs
+++ b/crates/sys/src/rng.rs
@@ -153,6 +153,17 @@ mod tests {
         assert_eq!(zero.s.get(), Xoshiro256::seed(0).s.get());
     }
 
+    #[test]
+    fn lens_a_every_bit_is_in_the_state() {
+        for bit in 0..256 {
+            let mut bytes = [0; 32];
+            bytes[bit / 8] = 1 << (bit % 8);
+            let mut want = [0; 4];
+            want[bit / 64] = 1 << (bit % 64);
+            assert_eq!(Xoshiro256::from_bytes(&bytes).s.get(), want, "bit {bit}");
+        }
+    }
+
     #[test]
     fn splitmix_reference_values() {
         // Reference output of SplitMix64 for seed 1234567 (from the
diff --git a/crates/sys/src/uring/ring.rs b/crates/sys/src/uring/ring.rs
index cdb427d..436ec69 100644
--- a/crates/sys/src/uring/ring.rs
+++ b/crates/sys/src/uring/ring.rs
@@ -254,6 +254,12 @@ impl Ring {
         self.locked.take()
     }
 
+    /// The ring's descriptor (lens A tests).
+    #[cfg(test)]
+    pub(crate) fn uring_fd(&self) -> i32 {
+        std::os::fd::AsRawFd::as_raw_fd(&self.uring)
+    }
+
     /// Number of operations submitted and not yet completed.
     pub(crate) fn in_flight(&self) -> usize {
         self.in_flight
diff --git a/crates/sys/src/uring/tests.rs b/crates/sys/src/uring/tests.rs
index 099d70a..9e876e6 100644
--- a/crates/sys/src/uring/tests.rs
+++ b/crates/sys/src/uring/tests.rs
@@ -2104,3 +2104,290 @@ fn panicking_task_destructors_after_a_drain_panic_do_not_abort() {
     drop(read);
     drop((s, peer, env, bomb, d));
 }
+
+// ---- S4 directory lock (lens A) -------------------------------------------------
+
+/// Puts `/dev/null` in place of the ring's descriptor, so that every later
+/// `io_uring_enter` fails, and returns a second descriptor of the real ring.
+fn break_ring(ring: &Ring) -> Fd {
+    use std::os::fd::AsRawFd as _;
+    let raw = ring.uring_fd();
+    let null = std::fs::File::open("/dev/null").unwrap();
+    // SAFETY: plain system calls on open descriptors of this test.
+    unsafe {
+        let kept = libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0);
+        assert!(kept >= 0);
+        assert!(libc::dup3(null.as_raw_fd(), raw, libc::O_CLOEXEC) >= 0);
+        Fd::new(kept)
+    }
+}
+
+/// A drain that fails while a request is in flight must not unlock.
+#[test]
+fn lens_a_a_failed_drain_keeps_the_lock() {
+    let (rt, d) = runtime();
+    let (a, _peer) = unix_pair();
+    // SAFETY: the entry points into the owned vector; the slot holds the fd.
+    let op = unsafe { rt.rt.submit(recv_sub(&a, Abandon::Free), true) }
+        .ok()
+        .unwrap();
+    rt.rt.ring.borrow_mut().as_mut().unwrap().poll().unwrap();
+    let kept = break_ring(rt.rt.ring.borrow().as_ref().unwrap());
+    drop(rt);
+    lock_wait(Duration::ZERO);
+    assert_in_use(&d.0);
+    // The real ring goes away: now the kernel gives the lock back.
+    drop((op, kept));
+    lock_wait(LOCK_WAIT);
+    drop(UringRuntime::new(&d.0).unwrap());
+}
+
+/// The same with a request for a name in flight, and then everything gone:
+/// the runtime, its handles and the ring.
+#[test]
+fn lens_a_a_failed_drain_with_a_path_request_gives_the_lock_back_in_the_end() {
+    let (rt, d) = runtime();
+    let env = rt.env();
+    {
+        let mut make = pin!(env.disk().create_dir("sub"));
+        assert!(poll_once(make.as_mut()).is_pending());
+        let kept = break_ring(rt.rt.ring.borrow().as_ref().unwrap());
+        drop(rt);
+        drop(kept);
+    }
+    drop(env);
+    lock_wait(Duration::from_secs(3));
+    drop(UringRuntime::new(&d.0).unwrap_or_else(|e| panic!("{e}")));
+}
+
+fn snapshot(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
+    let mut all: Vec<_> = std::fs::read_dir(dir)
+        .unwrap()
+        .map(|e| {
+            let e = e.unwrap();
+            let bytes = std::fs::read(e.path()).unwrap_or_default();
+            (e.file_name().into_string().unwrap(), bytes)
+        })
+        .collect();
+    all.sort();
+    all
+}
+
+/// Calls `set_len` when it is destroyed.
+struct TruncateOnDrop(UringEnv, crate::env::FileId);
+
+impl Drop for TruncateOnDrop {
+    fn drop(&mut self) {
+        let _ = poll_once(pin!(self.0.disk().set_len(self.1, 0)));
+    }
+}
+
+/// Every call that changes something, begun before the end or after it, by a
+/// handle, a future or the destructor of a task, while a new runtime owns
+/// the directory.
+#[test]
+fn lens_a_nothing_left_over_changes_a_file() {
+    for through_ring in [true, false] {
+        let (rt, dir) = runtime();
+        rt.rt.ring_ftruncate.set(through_ring);
+        let env = rt.env();
+        let e2 = env.clone();
+        let f = rt
+            .block_on(async move {
+                let d = e2.disk();
+                let f = d.create("f").await.unwrap();
+                let (n, _) = d.write_at(f, 0, AlignedBuf::zeroed(2 * ALIGN)).await;
+                assert_eq!(n, Ok(2 * ALIGN));
+                d.close(d.create("g").await.unwrap()).await.unwrap();
+                f
+            })
+            .unwrap();
+        // A task that never ends, with a destructor that truncates.
+        let bomb = TruncateOnDrop(env.clone(), f);
+        env.spawn(async move {
+            let _bomb = bomb;
+            std::future::pending::<()>().await;
+        });
+        rt.block_on(yield_now()).unwrap();
+        let d = env.disk();
+        // Begun (waiting for its `statx`), forgotten, or never polled.
+        let mut rename = Box::pin(d.rename("g", "h"));
+        assert!(poll_once(rename.as_mut()).is_pending());
+        let mut read = Box::pin(d.read_at(f, 0, AlignedBuf::zeroed(ALIGN)));
+        assert!(poll_once(read.as_mut()).is_pending());
+        std::mem::forget(read);
+        let mut late_len = Box::pin(d.set_len(f, 0));
+        drop(rt);
+
+        lock_wait(Duration::ZERO);
+        let next = UringRuntime::new(&dir.0).unwrap();
+        let before = snapshot(&dir.0);
+        assert_eq!(before.len(), 2);
+        assert_eq!(before[0].1.len(), 2 * ALIGN, "a task's destructor truncated");
+        assert!(matches!(poll_once(rename.as_mut()), Poll::Ready(Err(_))));
+        let mut ones = AlignedBuf::zeroed(ALIGN);
+        ones.fill(1);
+        assert!(matches!(poll_once(late_len.as_mut()), Poll::Ready(Err(_))));
+        assert!(matches!(poll_once(pin!(d.write_at(f, 0, ones))), Poll::Ready((Err(_), _))));
+        assert!(matches!(poll_once(pin!(d.allocate(f, 0, 1 << 20))), Poll::Ready(Err(_))));
+        assert!(matches!(poll_once(pin!(d.fsync(f))), Poll::Ready(Err(_))));
+        assert!(matches!(poll_once(pin!(d.remove("g"))), Poll::Ready(Err(_))));
+        assert!(matches!(poll_once(pin!(d.rename("g", "x"))), Poll::Ready(Err(_))));
+        assert!(matches!(poll_once(pin!(d.create("x"))), Poll::Ready(Err(_))));
+        assert!(matches!(poll_once(pin!(d.create_dir("x"))), Poll::Ready(Err(_))));
+        std::thread::sleep(Duration::from_millis(5));
+        assert!(snapshot(&dir.0) == before, "the directory changed");
+        drop(next);
+    }
+}
+
+/// Many starts in parallel: never two owners, and everybody gets a turn.
+#[test]
+fn lens_a_parallel_starts_never_overlap() {
+    let d = TestDir::new();
+    let owners = std::sync::Arc::new(AtomicU32::new(0));
+    let threads: Vec<_> = (0..8)
+        .map(|_| {
+            let (dir, owners) = (d.0.clone(), std::sync::Arc::clone(&owners));
+            std::thread::spawn(move || {
+                lock_wait(Duration::from_secs(60));
+                for _ in 0..10 {
+                    let rt = UringRuntime::new(&dir).unwrap();
+                    assert_eq!(owners.fetch_add(1, Ordering::SeqCst), 0, "two owners");
+                    let env = rt.env();
+                    rt.block_on(async move {
+                        let f = env.disk().create("only").await.unwrap();
+                        env.disk().close(f).await.unwrap();
+                        env.disk().remove("only").await.unwrap();
+                    })
+                    .unwrap();
+                    owners.fetch_sub(1, Ordering::SeqCst);
+                    drop(rt);
+                }
+            })
+        })
+        .collect();
+    for t in threads {
+        t.join().unwrap();
+    }
+}
+
+/// A program started by the server does not inherit the lock, neither
+/// through the directory nor through the ring.
+#[test]
+fn lens_a_a_child_program_does_not_inherit_the_lock() {
+    let (rt, d) = runtime();
+    let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
+    // As after `kill -9`: nobody unlocks.
+    drop(rt.rt.ring.borrow_mut().as_mut().unwrap().forget_lock());
+    drop(rt);
+    lock_wait(Duration::from_secs(3));
+    let next = UringRuntime::new(&d.0).map(drop).map_err(|e| e.to_string());
+    let running = child.try_wait().unwrap().is_none();
+    child.kill().unwrap();
+    child.wait().unwrap();
+    assert!(running);
+    assert_eq!(next, Ok(()));
+}
+
+thread_local! {
+    static VICTIM: RefCell<Option<UringRuntime>> = const { RefCell::new(None) };
+}
+
+/// Drops the runtime from inside a completion. Safe code.
+struct DropRuntimeWake;
+
+impl std::task::Wake for DropRuntimeWake {
+    fn wake(self: std::sync::Arc<Self>) {
+        let rt = VICTIM.with(|v| v.borrow_mut().take());
+        drop(rt);
+    }
+}
+
+/// The runtime is dropped by a waker, while the ring is borrowed: the lock
+/// must still be held as long as the ring runs, and free when all is gone.
+#[test]
+fn lens_a_a_runtime_dropped_by_a_waker_gives_the_lock_back() {
+    let (rt, d) = runtime();
+    let env = rt.env();
+    let e2 = env.clone();
+    // Any task that holds a handle, such as every server task.
+    env.spawn(async move {
+        let _env = e2;
+        std::future::pending::<()>().await;
+    });
+    VICTIM.with(|v| *v.borrow_mut() = Some(rt));
+    let waker = Waker::from(std::sync::Arc::new(DropRuntimeWake));
+    let mut first = Box::pin(env.disk().create("a"));
+    assert!(first.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
+    let mut more = Vec::new();
+    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
+        for _ in 0..4 * ENTRIES {
+            let mut op = Box::pin(env.disk().sync_dir(""));
+            let _ = poll_once(op.as_mut());
+            more.push(op);
+        }
+    }));
+    assert!(VICTIM.with(|v| v.borrow().is_none()), "the waker ran");
+    println!("panicked: {}", panic.is_err());
+    lock_wait(Duration::ZERO);
+    assert_in_use(&d.0);
+    drop((first, more));
+    drop(env);
+    lock_wait(Duration::from_secs(3));
+    drop(UringRuntime::new(&d.0).unwrap_or_else(|e| panic!("{e}")));
+}
+
+/// Like `lock_child`, but what is slow is an `fsync` of 4 MiB that were
+/// written through the page cache.
+#[test]
+#[ignore = "helper process of the lock tests"]
+fn lens_a_fsync_child() {
+    let dir = PathBuf::from(std::env::var_os("COLUMNITE_LOCK_CHILD").unwrap());
+    let rt = UringRuntime::new(&dir).unwrap();
+    let env = rt.env();
+    rt.block_on(async move {
+        let f = env.disk().open("data").await.unwrap();
+        std::fs::write(dir.join("data"), vec![0xAB; LOCK_WRITE]).unwrap();
+        let begun = std::time::Instant::now();
+        let mut sync = pin!(env.disk().fsync(f));
+        assert!(poll_once(sync.as_mut()).is_pending());
+        env.sleep(Duration::from_millis(50)).await;
+        std::fs::write(dir.join("ready"), b"").unwrap();
+        let r = sync.await;
+        eprintln!("child: fsync {r:?} after {:?}", begun.elapsed());
+        std::fs::write(dir.join("synced"), b"").unwrap();
+        std::future::pending::<()>().await;
+    })
+    .unwrap();
+}
+
+#[test]
+#[ignore = "needs a throttled device"]
+fn lens_a_the_lock_outlives_a_slow_fsync() {
+    let d = TestDir::new();
+    std::fs::write(d.0.join("data"), b"").unwrap();
+    std::thread::sleep(Duration::from_secs(6));
+    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
+        .args(["--exact", "uring::tests::lens_a_fsync_child", "--ignored"])
+        .env("COLUMNITE_LOCK_CHILD", &d.0)
+        .spawn()
+        .unwrap();
+    while !d.0.join("ready").exists() {
+        assert!(child.try_wait().unwrap().is_none(), "the helper failed");
+        std::thread::sleep(Duration::from_millis(1));
+    }
+    assert!(!d.0.join("synced").exists(), "the fsync was not slow");
+    let killed = std::time::Instant::now();
+    child.kill().unwrap();
+    // Reaped elsewhere, so that the lock is asked for at once.
+    let reaper = std::thread::spawn(move || {
+        child.wait().unwrap();
+        killed.elapsed()
+    });
+    drop(UringRuntime::new(&d.0).unwrap());
+    let waited = killed.elapsed();
+    let gone = reaper.join().unwrap();
+    println!("fsync: process gone after {gone:?}, lock after {waited:?}");
+    assert!(waited > Duration::from_secs(1), "free during the fsync: {waited:?}");
+}
```

## 5. Limits

- One kernel, one architecture, one file system. I ran nothing on 6.1 to 6.8, where `ftruncate` really bypasses the ring; I only forced that path on 7.0.12.
- Kills during the start and the shutdown were judged by code trace only. I ran no randomised kill loop, and did not test slow renames or allocations.
- The failed drain was forced by replacing the ring's descriptor with `/dev/null`. I do not know of a natural cause on a healthy kernel.
- The path request in finding 1 was queued but never reached the kernel. The leak does not depend on that (`ring.rs:586` leaks every slot).
- The 50 ms blind spot in finding 6 and the NFS path were not tested.
- I ran neither clippy, formatting nor the coverage gate on my tests; they are evidence, not ready to merge.

**Rule 1: one breach, by accident.** My first command, issued together with reading the prompt, included `git log --oneline` and showed five commit titles (the brief, the nightly job, the lock, the design, and #17), along with branch names. I knew no more than those titles and used none of them. Later I ran `git show HEAD:crates/sys/src/uring/ring.rs` only to get original line numbers; it printed file content, no message or diff. I did not open `docs/review/reports/` or `docs/review/audits/`. The P1-A18 text I read ends with a short "Review record" of the design reviews.

The Docker volume `columnite-target-lock-a` still exists; no container of mine is running.
