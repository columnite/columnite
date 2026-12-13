# S4 review, manifest files, Lens A (durability and correctness)

Reviewer: Claude Opus 5.5, fresh agent. Reviewed commit: `d49efa5`. Brief: [manifest-files-s4.md](../manifest-files-s4.md).

## 1. Verdict: `reject`, by the letter of the brief

Two answers fall in the brief's blocking class: a "no" to Q2 that the design does not disclose, and a "yes" to Q6. Both fixes are small: one sentence in the design and one condition in `choose`.

**The core algorithm held up.** I ran the real `Manifests` code exhaustively on a small disk of my own:

- Every I/O was cut off by a crash and by a kill. At most one fault was placed at any I/O, and the crash outcomes of my model were enumerated.
- Over 4 rounds that was 52,599 states and 10,001,139 sessions. Every state opened at the first fault-free attempt, with the right copy.
- The faults covered were dropped, misdirected and failed writes, failed fsyncs and unreadable files.

If the maintainer rules that F1 is only a wording gap and F2 is unreachable, nothing I found in the code blocks on its own.

## 2. Findings

### F1. One damaged copy after a torn update leaves no database, and the design says "tolerated"

- **Severity:** blocking by the brief's definition (Q2). In substance it is a documentation gap that no code change here can close.
- **Location:** `docs/design/05-phase-1-decisions.md:377`; `manifests.rs:384` and `:502`; `testing/sim/src/manifest.rs:619-624`.
- **Scenario:**
  1. `.a` holds copy 4. `update` writes copy 5 over `.b`, and the power fails, so `.b` is torn.
  2. Before the next opening finishes, one bit of `.a` rots, or `.a` becomes permanently unreadable.
  3. Opening returns `NoCopy`, for good.
- **What the design says:** the P1-D12 row says bit rot or a read error of one copy is "tolerated: the other copy". Its only stated exception about crashes is the hidden lost write followed by a torn one.
- **What the checker does:** `World::arm` injects damage only if power failed and both copies are good. Its comment says "Only then can one damaged copy be survived". So the author's checker knows the limit and the design does not state it.
- **Evidence:**
  - `a_torn_update_then_rot_in_the_other_copy` fails on the unchanged code: 74 of 400 databases do not open.
  - `damage_to_one_copy_at_any_time` fails too: 144 distinct states do not open.
  - With damage restricted to two good, durable copies, everything opens (34,506 states, 4 rounds).
- **Suggested fix:** add to the out-of-scope list in P1-D12: "damage to one copy between a power failure or kill during a write of the other and the end of the next successful opening". Two copies cannot do better.

### F2. A newer copy with a lower checkpoint end is accepted

- **Severity:** blocking by the letter (Q6, contradicting copies). Practical severity is low, because no crash and no single fault reaches this state. It needs a file put back by hand or a bug elsewhere.
- **Location:** `manifests.rs:512`.
- **Scenario:** copy 4 has end = R + 800 and copy 5 has the same R and end = R + 64. `open` uses copy 5 without an error.
- **Why it is a contradiction:** `update` refuses exactly this (`manifests.rs:361-366`; design line 935, "Neither *R* nor *M* may go down"). No legal history contains it. The older copy shows that the log was durable further than the newer one claims. The design's rule for choosing (line 858) names only *R*, so code and design agree with each other but not with the update rule. I did not trace what the log does with the weaker *M*.
- **Evidence:** `a_newer_copy_with_a_lower_checkpoint_end` fails on the unchanged code.
- **Suggested fix:** add `|| new.anchor.end < old.anchor.end` at line 512 and say so in the design. I tried it. The new test passes and no other test in the `manifest` filter changes its result.

### F3. Two read-backs can be deleted without any existing test noticing

- **Severity:** medium (test gap).
- **`verify` after the rewrite in `update` (`manifests.rs:382`):** removing it passed all the author's `manifests` unit tests and my single-fault model. I did not run the author's scenario with this mutation. It matters when a device keeps dropping writes: without it, `update` goes on to overwrite the only good copy. My test `a_device_that_goes_on_dropping_writes` covers it. It passes on the unchanged code and fails with the line removed. Please adopt it.
- **`verify(own)` at opening (`manifests.rs:597`):** removing it also passes everything. I found no single-fault state where it decides the outcome, because the copy was just read and fsynced. Either add a test or say that it is a precaution.

### F4. The hint can point at the only good copy

- **Severity:** low (Lens B territory; code trace only).
- **Location:** `manifests.rs:249-252`, with the step 1 fsync at `:586-587`.
- **Scenario:** `.b` is garbage and the fsync of `.a` fails in step 1, before `.b` is repaired. The error names `.a`, and the hint says that if only this copy cannot be written, it should be moved out. Doing so leaves `NoCopy`. The same hint is given for a `read` that fails with `EACCES` or `EMFILE`, which says nothing about the copy. Moving the file back undoes the damage.
- **Suggested fix:** give the "move it out" advice only when the other copy is known to be good, and never for reads.

### F5. "Needs no space" may not hold on Btrfs

- **Severity:** low, unsure; not tested.
- The design accepts Btrfs (P1-A18, directory lock). Btrfs normally writes an overwrite to new blocks, so `update` could meet `ENOSPC` on a full disk (doc comment at `manifests.rs:348`). That is an error and a stop, not a loss.

## 3. Answers

- **Q1: yes** — Opening fsyncs the copy in use before any write (`:586-587`). It writes the other file only if that is no fallback (`:588-594`), then rewrites its own (`:596`). `update` first proves its own copy (`:380-383`), then writes the other (`:384`). `keep` moves only after that fsync (`:385`). Checked exhaustively; mutations M1 to M5, M7, M8 and M9 are all caught. The exception is the hidden lost write that the design puts out of scope.
- **Q2: no** — See F1 (`:502`). It holds for dropped, misdirected and failed writes, failed fsyncs, a read error that goes away, and damage to one of two good copies. For a hidden lost write, every stuck state I printed was the disclosed case (older copy without its log, other copy torn). The design does not disclose F1.
- **Q3: yes; second question: no** — The higher sequence wins (`:506-510`), and an older copy is used only if the newer is `Unreadable` twice (`:432-434`, `:465`) or invalid. Without a fault, no acknowledged update was lost in any explored state.
- **Q4: yes** — At opening it is the lower R (`:599-600`). After an update it is the previous R (`:385`), and a failed update leaves it unchanged (`:375`, `:384`). M4 and M7 are caught.
- **Q5: first question, no** — All checks (`:305-313`) come before `make_good` (`:314`). Only `sync_dir` runs earlier (`:308-310`), and it changes no contents. **Second question: yes, only F1** — `NoCopy` after a torn update plus damage.
- **Q6: yes** — Only F2 (`:512`). Refused correctly: another cluster, size or timeline (`:512`), equal numbers with different bytes (`:512`), newer formats (`:491-500`), a missing first segment (`:535-542`), and a foreign page file (`:569-573`). Later missing segments are left to the log's opening, as designed.
- **Q7: yes; second question: no** — It reads its own file first (`:380`). `stopped` is set before the first I/O (`:375`) and cleared only on success (`:388`), so later calls return `Stopped` (`:357-359`).
- **Q8: yes** — Handles are closed on error paths (`:449-451`, `:564-565`, `:612-615`, `:645-648`), and everything is awaited. My model asserts zero open handles after every session, including those cut off.
- **Q9: unsure** — See F4 (`:249-252`). I did not review every text.
- **Q10: unsure** — `explain` and `open` look sound for what they reach. The checker never injects F1 (`testing/sim/src/manifest.rs:622`), and its drop fault fires only once, so it cannot need the check at `manifests.rs:382`.
- **Q11: unsure** — Lens B. I saw that `keep()` stays valid after a failed update (`:385`). The `repaired()` report can be ignored without any notice.

## 4. Tests

**On the unchanged code:**

| Test | What it tries | Result |
| --- | --- | --- |
| `exhaustive::one_fault_anywhere_and_any_crashes` | one fault at any I/O, cut off at any I/O | pass; `ROUNDS=4`: `52599 states, 10001139 sessions`, `test result: ok. 1 passed`, exit 0 |
| `exhaustive::damage_to_one_of_two_good_copies` | rot or removal of one of two good copies | pass; `ROUNDS=4`: `34506 states, 329694 sessions`, `ok. 1 passed` |
| `exhaustive::a_hidden_loss` | prints what a hidden lost write breaks; **asserts nothing about stuck states** | 8 stuck at `ROUNDS=2`, 56 at `ROUNDS=3` |
| `exhaustive::damage_to_one_copy_at_any_time` | F1 | **FAILED**: `144 states do not open` |
| `a_torn_update_then_rot_in_the_other_copy` | F1 on `SimDisk` | **FAILED**: `of 400 databases do not open any more, left: 74, right: 0`, exit 101 |
| `a_newer_copy_with_a_lower_checkpoint_end` | F2 | **FAILED**: `opened with Ok(Anchor { redo: Lsn(507904), end: Lsn(507968), crc: 7 })`, exit 101 |
| `a_device_that_goes_on_dropping_writes` | F3 | pass |

The author's 32 tests matching `manifest` in `columnite-storage` pass, and so does the scenario: `manifest: 1000000 seeds from 5000000, 0 failed`.

**Mutations of `manifests.rs`,** one at a time, each reverted. They ran at `ROUNDS=2` against the `manifests` tests, before the three directed tests existed and with `damage_to_one_copy_at_any_time` skipped. "Model" is `one_fault_anywhere_and_any_crashes`.

| Mutation | Exit | Model | Author's tests |
| --- | --- | --- | --- |
| M1 no fsync before the first write | 101 | `16 states do not open` | 1 fails |
| M2 no rewrite of own at opening | 101 | `4 states do not open` | 1 fails |
| M3 no read-back in `update` | 101 | `16 states do not open` | 2 fail |
| M4 `keep` = new R | 101 | `54 states do not open` | 3 fail |
| M5 no `verify(other)` at opening | 101 | `not made good` | 2 fail |
| M6 no `verify(own)` at opening | **0** | passes | pass |
| M7 `keep` = current R at opening | 101 | fails | 1 fails |
| M8 update overwrites the copy in use | 101 | fails | 3 fail |
| M9 fallback without the log check | 101 | fails | 1 fails |
| M10 a single read attempt | 101 | passes | 1 fails |
| M11 bad copy not repaired | 101 | `1 states do not open` | 6 fail |
| M12 no `verify` after the rewrite in `update` | **0** | passes | pass |

`damage_to_one_of_two_good_copies` fails with M7, M8 and M11. With M12, the directed test added later gives:

```
thread '...a_device_that_goes_on_dropping_writes' panicked at tests.rs:1422:47:
called `Result::unwrap_err()` on an `Ok` value: ()
test result: FAILED. 0 passed; 1 failed; ... exit 101
```

M1, run again alone, ends with:

```
16 states do not open
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 38 filtered out; finished in 3.35s
exit 101
```

**Test source.** It is also saved at `/private/tmp/claude-501/s/926675888846/scratchpad/mv-a-tests.diff`, which is the authoritative copy, and is still uncommitted in the checkout. Run it with `ROUNDS=3 cargo test --release -p columnite-storage exhaustive -- --nocapture`.

```diff
diff --git a/crates/storage/src/manifests/tests.rs b/crates/storage/src/manifests/tests.rs
index 98df1e0..b16b481 100644
--- a/crates/storage/src/manifests/tests.rs
+++ b/crates/storage/src/manifests/tests.rs
@@ -732,3 +732,740 @@ fn texts_hints_and_sources() {
     assert!(Problem::Missing.to_string().contains("not exist"));
     assert!(Problem::Gap(3).to_string().contains("copy 3"));
 }
+
+/// Reviewer's exhaustive model: the real `Manifests` on a small disk of its
+/// own, cut off at every single I/O by a crash and by a kill, with at most one
+/// fault at every single I/O, every outcome of a crash, over several rounds.
+mod exhaustive {
+    use std::cell::RefCell;
+    use std::collections::{BTreeMap, HashSet};
+    use std::pin::pin;
+    use std::rc::Rc;
+    use std::task::{Context, Poll, Waker};
+    use std::time::Duration;
+
+    use columnite_sys::rng::Rng;
+    use columnite_sys::time::Instant;
+    use columnite_sys::{JoinHandle, Result as SysResult};
+
+    use super::*;
+
+    type Bytes = Rc<Vec<u8>>;
+
+    #[derive(Clone, PartialEq, Eq, Hash)]
+    struct File {
+        /// What reads return; `None`: no such name.
+        seen: Option<Bytes>,
+        durable: Option<Bytes>,
+        /// Written and not yet durable, oldest first.
+        pending: Vec<Bytes>,
+        /// Its fsync also covers the pending versions of the other file.
+        stray: bool,
+    }
+
+    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
+    enum Fault {
+        Dropped,
+        Misdirected,
+        Lost,
+        WriteError,
+        FsyncKept,
+        FsyncGone,
+        Unreadable,
+    }
+
+    #[derive(Clone, PartialEq, Eq, Hash)]
+    struct State {
+        files: [File; 2],
+        /// The lowest segment: durable, and as the directory shows it.
+        floor: (u64, u64),
+        /// Segment of the last acknowledged checkpoint and its number.
+        acked: (u64, u64),
+        faulted: bool,
+    }
+
+    struct World {
+        s: State,
+        ops: u64,
+        stop_at: u64,
+        stopped: bool,
+        in_flight: Option<(usize, Bytes)>,
+        fault: Option<(Fault, u64)>,
+        fired: bool,
+        read_errors: u32,
+        open: i32,
+    }
+
+    #[derive(Clone)]
+    struct Tiny {
+        w: Rc<RefCell<World>>,
+        sim: SimEnv,
+        ids: [FileId; 3],
+    }
+
+    impl Rng for Tiny {
+        fn next_u64(&self) -> u64 {
+            0
+        }
+    }
+    impl Env for Tiny {
+        type Disk = Self;
+        type Net = <SimEnv as Env>::Net;
+        fn disk(&self) -> &Self {
+            self
+        }
+        fn net(&self) -> &Self::Net {
+            self.sim.net()
+        }
+        fn now(&self) -> Instant {
+            self.sim.now()
+        }
+        fn sleep(&self, d: Duration) -> impl Future<Output = ()> + 'static {
+            self.sim.sleep(d)
+        }
+        fn spawn<F>(&self, f: F) -> JoinHandle<F::Output>
+        where
+            F: Future + 'static,
+            F::Output: 'static,
+        {
+            self.sim.spawn(f)
+        }
+    }
+
+    impl Tiny {
+        /// Counts an I/O. `Ok(Some)`: the fault to apply to it.
+        fn step(&self) -> SysResult<Option<Fault>> {
+            let mut w = self.w.borrow_mut();
+            if w.stopped {
+                return Err(SysError::Crashed);
+            }
+            w.ops += 1;
+            if w.ops == w.stop_at {
+                w.stopped = true;
+                return Err(SysError::Crashed);
+            }
+            Ok(w.fault.filter(|f| f.1 == w.ops).map(|f| f.0))
+        }
+        fn at(&self, f: FileId) -> usize {
+            self.ids.iter().position(|i| *i == f).unwrap()
+        }
+        fn fire(&self) {
+            let mut w = self.w.borrow_mut();
+            assert!(!w.s.faulted, "two faults");
+            w.s.faulted = true;
+            w.fired = true;
+        }
+    }
+
+    impl Disk for Tiny {
+        async fn create_dir(&self, _: &str) -> SysResult<()> {
+            unreachable!()
+        }
+        async fn create(&self, path: &str) -> SysResult<FileId> {
+            self.step()?;
+            let at = FILES.iter().position(|f| *f == path).unwrap();
+            let mut w = self.w.borrow_mut();
+            assert!(w.s.files[at].seen.is_none());
+            w.s.files[at].seen = Some(Rc::default());
+            w.open += 1;
+            Ok(self.ids[at])
+        }
+        async fn open(&self, path: &str) -> SysResult<FileId> {
+            let mut w = self.w.borrow_mut();
+            let at = if path == PAGE_FILE {
+                2
+            } else {
+                let at = FILES.iter().position(|f| *f == path).unwrap();
+                if w.s.files[at].seen.is_none() {
+                    return Err(SysError::NotFound);
+                }
+                at
+            };
+            w.open += 1;
+            Ok(self.ids[at])
+        }
+        async fn close(&self, _: FileId) -> SysResult<()> {
+            self.w.borrow_mut().open -= 1;
+            Ok(())
+        }
+        async fn read_at(
+            &self,
+            file: FileId,
+            offset: u64,
+            mut buf: AlignedBuf,
+        ) -> (SysResult<usize>, AlignedBuf) {
+            assert_eq!(offset, 0);
+            let at = self.at(file);
+            if at == 2 {
+                let page = FileHeader { cluster_id: ID }.encode();
+                buf[..PAGE_SIZE].copy_from_slice(&page);
+                return (Ok(PAGE_SIZE), buf);
+            }
+            if self.w.borrow().read_errors > 0 {
+                self.w.borrow_mut().read_errors -= 1;
+                return (Err(SysError::Io), buf);
+            }
+            match self.step() {
+                Err(e) => return (Err(e), buf),
+                Ok(Some(Fault::Unreadable)) => {
+                    self.fire();
+                    self.w.borrow_mut().read_errors = 1;
+                    return (Err(SysError::Io), buf);
+                }
+                Ok(_) => {}
+            }
+            let w = self.w.borrow();
+            let seen = w.s.files[at].seen.clone().unwrap();
+            buf[..seen.len()].copy_from_slice(&seen);
+            (Ok(seen.len()), buf)
+        }
+        async fn write_at(
+            &self,
+            file: FileId,
+            offset: u64,
+            buf: AlignedBuf,
+        ) -> (SysResult<usize>, AlignedBuf) {
+            assert_eq!((offset, buf.len()), (0, MANIFEST_SIZE));
+            let (at, bytes) = (self.at(file), Rc::new(buf.to_vec()));
+            let fault = match self.step() {
+                Ok(fault) => fault,
+                Err(e) => {
+                    let mut w = self.w.borrow_mut();
+                    if w.ops == w.stop_at && w.in_flight.is_none() {
+                        w.in_flight = Some((at, bytes));
+                    }
+                    return (Err(e), buf);
+                }
+            };
+            let n = buf.len();
+            match fault {
+                Some(Fault::Dropped) => {
+                    self.fire();
+                    let f = &mut self.w.borrow_mut().s.files[at];
+                    if f.seen.as_ref().is_some_and(|b| b.is_empty()) {
+                        f.seen = Some(Rc::new(vec![0; MANIFEST_SIZE]));
+                    }
+                }
+                Some(Fault::WriteError) => {
+                    self.fire();
+                    return (Err(SysError::Io), buf);
+                }
+                Some(Fault::Lost) => {
+                    self.fire();
+                    self.w.borrow_mut().s.files[at].seen = Some(bytes);
+                }
+                Some(Fault::Misdirected) if self.w.borrow().s.files[1 - at].seen.is_some() => {
+                    self.fire();
+                    let files = &mut self.w.borrow_mut().s.files;
+                    files[1 - at].seen = Some(Rc::clone(&bytes));
+                    files[1 - at].pending.push(bytes);
+                    files[at].stray = true;
+                }
+                _ => {
+                    let f = &mut self.w.borrow_mut().s.files[at];
+                    f.seen = Some(Rc::clone(&bytes));
+                    f.pending.push(bytes);
+                }
+            }
+            (Ok(n), buf)
+        }
+        async fn fsync(&self, file: FileId) -> SysResult<()> {
+            let at = self.at(file);
+            let fault = self.step()?;
+            let kept = match fault {
+                Some(Fault::FsyncKept) => true,
+                Some(Fault::FsyncGone) => false,
+                _ => {
+                    self.settle(at, true);
+                    return Ok(());
+                }
+            };
+            self.fire();
+            self.settle(at, kept);
+            Err(SysError::Io)
+        }
+        async fn set_len(&self, _: FileId, _: u64) -> SysResult<()> {
+            unreachable!("no file is too long here")
+        }
+        async fn allocate(&self, _: FileId, _: u64, _: u64) -> SysResult<()> {
+            unreachable!()
+        }
+        async fn len(&self, file: FileId) -> SysResult<u64> {
+            let at = self.at(file);
+            if at == 2 {
+                return Ok(PAGE_SIZE as u64);
+            }
+            Ok(self.w.borrow().s.files[at].seen.as_ref().unwrap().len() as u64)
+        }
+        async fn remove(&self, _: &str) -> SysResult<()> {
+            self.step()?;
+            self.w.borrow_mut().s.floor.1 += 1;
+            Ok(())
+        }
+        async fn rename(&self, _: &str, _: &str) -> SysResult<()> {
+            unreachable!()
+        }
+        async fn list(&self, dir: &str) -> SysResult<Vec<String>> {
+            let w = self.w.borrow();
+            if w.stopped {
+                return Err(SysError::Crashed);
+            }
+            if dir == segment::DIRECTORY {
+                return Ok((w.s.floor.1..40).map(segment::file_name).collect());
+            }
+            let mut names = vec![segment::DIRECTORY.to_owned(), PAGES.to_owned()];
+            for (name, f) in FILES.iter().zip(&w.s.files) {
+                if f.seen.is_some() {
+                    names.push((*name).to_owned());
+                }
+            }
+            Ok(names)
+        }
+        async fn sync_dir(&self, _: &str) -> SysResult<()> {
+            self.step()?;
+            // One journal for all directories, as ext4 and XFS have.
+            let s = &mut self.w.borrow_mut().s;
+            s.floor.0 = s.floor.1;
+            for f in &mut s.files {
+                if f.seen.is_some() && f.durable.is_none() {
+                    f.durable = Some(Rc::default());
+                }
+            }
+            Ok(())
+        }
+    }
+
+    impl Tiny {
+        fn settle(&self, at: usize, kept: bool) {
+            let files = &mut self.w.borrow_mut().s.files;
+            let stray = std::mem::take(&mut files[at].stray);
+            for i in [Some(at), stray.then_some(1 - at)].into_iter().flatten() {
+                let last = std::mem::take(&mut files[i].pending).pop();
+                if let Some(last) = last
+                    && kept
+                {
+                    files[i].durable = Some(last);
+                }
+            }
+        }
+    }
+
+    /// The device after a power failure: every outcome.
+    fn crashes(s: &State, in_flight: Option<&(usize, Bytes)>) -> Vec<State> {
+        let outcomes = |at: usize| {
+            let f = &s.files[at];
+            let mut all = vec![f.durable.clone()];
+            let mut versions = vec![f.durable.clone().unwrap_or_default()];
+            versions.extend(f.pending.iter().cloned());
+            versions.extend(in_flight.filter(|w| w.0 == at).map(|w| Rc::clone(&w.1)));
+            if versions.len() > 1 || (f.seen.is_some() && f.durable.is_none()) {
+                all.extend(versions.iter().cloned().map(Some));
+                for a in &versions {
+                    for b in &versions {
+                        // Torn after the first 512 bytes.
+                        let mut mix = b.to_vec();
+                        mix.resize(MANIFEST_SIZE, 0);
+                        let n = a.len().min(512);
+                        mix[..512].fill(0);
+                        mix[..n].copy_from_slice(&a[..n]);
+                        all.push(Some(Rc::new(mix)));
+                    }
+                }
+            }
+            let mut seen = HashSet::new();
+            all.retain(|v| seen.insert(v.clone()));
+            all
+        };
+        let file = |v: Option<Bytes>| File {
+            seen: v.clone(),
+            durable: v,
+            pending: vec![],
+            stray: false,
+        };
+        let mut all = Vec::new();
+        for a in outcomes(0) {
+            for b in outcomes(1) {
+                for floor in s.floor.0..=s.floor.1 {
+                    let files = [file(a.clone()), file(b.clone())];
+                    let floor = (floor, floor);
+                    all.push(State { files, floor, ..s.clone() });
+                }
+            }
+        }
+        all
+    }
+
+    fn kills(s: &State, in_flight: Option<&(usize, Bytes)>) -> Vec<State> {
+        let mut all = vec![s.clone()];
+        if let Some((at, bytes)) = in_flight {
+            let mut landed = s.clone();
+            landed.files[*at].seen = Some(Rc::clone(bytes));
+            landed.files[*at].pending.push(Rc::clone(bytes));
+            all.push(landed);
+        }
+        all
+    }
+
+    fn decode(f: &File) -> Option<Manifest> {
+        Manifest::decode(f.seen.as_ref()?).ok()
+    }
+
+    fn has_log(s: &State, m: &Manifest) -> bool {
+        G.locate(m.anchor.redo).0 >= s.floor.1
+    }
+
+    fn show(s: &State) -> String {
+        let name = |b: &Option<Bytes>| match b.as_ref().map(|b| Manifest::decode(b)) {
+            None => "-".to_owned(),
+            Some(Err(_)) => "bad".to_owned(),
+            Some(Ok(m)) => format!("{}@{}", m.sequence, G.locate(m.anchor.redo).0),
+        };
+        let files = s.files.each_ref().map(|f| {
+            let pending: Vec<_> = f.pending.iter().map(|b| name(&Some(Rc::clone(b)))).collect();
+            format!("{}/{}{pending:?}", name(&f.seen), name(&f.durable))
+        });
+        format!("{files:?} floor {:?} acked {:?} faulted {}", s.floor, s.acked, s.faulted)
+    }
+
+    struct Run {
+        after: State,
+        in_flight: Option<(usize, Bytes)>,
+        ops: u64,
+        cut: bool,
+        fired: bool,
+        opened: Result<(), ManifestError>,
+    }
+
+    /// An opening, then updates, each followed by the removal of the log.
+    fn session(
+        tiny: &Tiny,
+        s: &State,
+        (updates, stride, round): (u32, u64, u32),
+        stop_at: u64,
+        fault: Option<(Fault, u64)>,
+    ) -> Run {
+        *tiny.w.borrow_mut() = World {
+            s: s.clone(),
+            ops: 0,
+            stop_at,
+            stopped: false,
+            in_flight: None,
+            fault,
+            fired: false,
+            read_errors: 0,
+            open: 0,
+        };
+        let before = s.clone();
+        let t = tiny.clone();
+        let work = async move {
+            let mut m = Manifests::open(t.clone(), G).await?;
+            assert_eq!(t.w.borrow().open, 0, "a handle is left open");
+            {
+                let mut w = t.w.borrow_mut();
+                let unreadable = matches!(m.repaired(), Some((_, Problem::Unreadable)));
+                let copies: Vec<_> = before.files.iter().filter_map(decode).collect();
+                let newest = copies.iter().max_by_key(|c| c.sequence).unwrap();
+                let used = m.anchor();
+                assert!(used == newest.anchor || unreadable, "not the newest: {}", show(&before));
+                assert!(has_log(&before, newest) || unreadable);
+                let now = (G.locate(used.redo).0, used.end.get());
+                assert!(now.1 >= w.s.acked.1 || w.s.faulted, "lost: {}", show(&before));
+                w.s.acked = now;
+                // Both files hold durable copies, with their log above `keep`.
+                for f in &w.s.files {
+                    let c = decode(f).expect("not made good");
+                    assert!(m.keep() <= c.anchor.redo && has_log(&w.s, &c));
+                    assert!(f.durable == f.seen || w.s.faulted, "{}", show(&w.s));
+                }
+            }
+            let gone = G.locate(m.keep()).0;
+            while t.w.borrow().s.floor.1 < gone {
+                if t.remove("").await.is_err() {
+                    return Ok(());
+                }
+            }
+            for i in 0..updates {
+                let last = m.anchor();
+                let redo = if stride == 0 {
+                    last.end
+                } else {
+                    G.segment_start(G.locate(last.redo).0 + stride).unwrap()
+                };
+                let next = Anchor {
+                    redo,
+                    end: Lsn::new(redo.get() + 64),
+                    crc: 100 * (round + 1) + i,
+                };
+                if m.update(next).await.is_err() {
+                    break;
+                }
+                assert_eq!(t.w.borrow().open, 0, "a handle is left open");
+                t.w.borrow_mut().s.acked = (G.locate(redo).0, next.end.get());
+                let gone = G.locate(m.keep()).0;
+                while t.w.borrow().s.floor.1 < gone {
+                    if t.remove("").await.is_err() {
+                        return Ok(());
+                    }
+                }
+                let _ = t.sync_dir(segment::DIRECTORY).await;
+            }
+            Ok(())
+        };
+        let mut work = pin!(work);
+        let Poll::Ready(opened) = work.as_mut().poll(&mut Context::from_waker(Waker::noop()))
+        else {
+            panic!("pending")
+        };
+        let w = tiny.w.borrow();
+        assert_eq!(w.open, 0, "a handle is left open");
+        Run {
+            after: w.s.clone(),
+            in_flight: w.in_flight.clone(),
+            ops: w.ops,
+            cut: w.stopped,
+            fired: w.fired,
+            opened,
+        }
+    }
+
+    const FAULTS: [Fault; 6] = [
+        Fault::Dropped,
+        Fault::Misdirected,
+        Fault::WriteError,
+        Fault::FsyncKept,
+        Fault::FsyncGone,
+        Fault::Unreadable,
+    ];
+
+    fn tiny() -> Tiny {
+        let sim = SimEnv::new(1, SimConfig::default());
+        let ids = run(&sim, |e| async move {
+            let d = e.disk();
+            [d.create("x").await, d.create("y").await, d.create("z").await].map(Result::unwrap)
+        });
+        let s = State {
+            files: [const { None }, None].map(|seen: Option<Bytes>| File {
+                seen,
+                durable: None,
+                pending: vec![],
+                stray: false,
+            }),
+            floor: (1, 1),
+            acked: (1, 0),
+            faulted: false,
+        };
+        let w = World {
+            s,
+            ops: 0,
+            stop_at: 0,
+            stopped: false,
+            in_flight: None,
+            fault: None,
+            fired: false,
+            read_errors: 0,
+            open: 0,
+        };
+        Tiny { w: Rc::new(RefCell::new(w)), sim, ids }
+    }
+
+    /// The database as its creation leaves it: one copy.
+    fn created(t: &Tiny) -> State {
+        let mut s = t.w.borrow().s.clone();
+        let bytes = Some(Rc::new(copy(1).encode()));
+        s.files[0].seen = bytes.clone();
+        s.files[0].durable = bytes;
+        s
+    }
+
+    /// Walks every state that `rounds` sessions can reach.
+    ///
+    /// # Returns
+    /// States, sessions, and the states that do not open with how often.
+    fn explore(
+        faults: &[Fault],
+        rounds: u32,
+        rest: &dyn Fn(&State) -> Vec<State>,
+    ) -> (usize, usize, BTreeMap<String, usize>) {
+        let t = tiny();
+        let mut states: HashSet<State> = HashSet::from([created(&t)]);
+        let (mut total, mut sessions) = (0, 0);
+        let mut stuck = BTreeMap::new();
+        for round in 0..=rounds {
+            for s in states.iter().filter(|s| !s.faulted).cloned().collect::<Vec<_>>() {
+                states.extend(rest(&s));
+            }
+            total += states.len();
+            let mut next = HashSet::new();
+            for s in &states {
+                // Nothing goes wrong any more: it opens at the first attempt.
+                let calm = session(&t, s, (2, 1, round), u64::MAX, None);
+                sessions += 1;
+                if let Err(e) = calm.opened {
+                    *stuck.entry(format!("{e}; {}", show(s))).or_default() += 1;
+                    continue;
+                }
+                assert!(!calm.cut);
+                if round == rounds {
+                    continue;
+                }
+                for stride in [0, 1] {
+                    let plan = (2, stride, round);
+                    let mut plans = vec![None];
+                    if !s.faulted {
+                        for op in 1..=calm.ops + 4 {
+                            plans.extend(faults.iter().map(|f| Some((*f, op))));
+                        }
+                    }
+                    for fault in plans {
+                        for stop_at in 1.. {
+                            let r = session(&t, s, plan, stop_at, fault);
+                            sessions += 1;
+                            if fault.is_none() || r.fired {
+                                next.extend(crashes(&r.after, r.in_flight.as_ref()));
+                                next.extend(kills(&r.after, r.in_flight.as_ref()));
+                            }
+                            if !r.cut {
+                                break;
+                            }
+                        }
+                    }
+                }
+            }
+            states = next;
+        }
+        (total, sessions, stuck)
+    }
+
+    fn rounds(default: u32) -> u32 {
+        std::env::var("ROUNDS").map_or(default, |n| n.parse().unwrap())
+    }
+
+    #[test]
+    fn one_fault_anywhere_and_any_crashes() {
+        let (states, sessions, stuck) = explore(&FAULTS, rounds(2), &|_| vec![]);
+        println!("{states} states, {sessions} sessions");
+        for (what, n) in stuck.iter().take(10) {
+            println!("{n}: {what}");
+        }
+        assert!(stuck.is_empty(), "{} states do not open", stuck.len());
+    }
+
+    /// A write that is lost while reads hide it: what exactly is out of scope?
+    #[test]
+    fn a_hidden_loss() {
+        let (states, sessions, stuck) = explore(&[Fault::Lost], rounds(2), &|_| vec![]);
+        println!("{states} states, {sessions} sessions, {} stuck", stuck.len());
+        for (what, n) in stuck.iter().take(10) {
+            println!("{n}: {what}");
+        }
+    }
+
+    /// One copy is damaged between two sessions.
+    fn damage(s: &State, only_good: bool) -> Vec<State> {
+        let good = |f: &File| f.seen == f.durable && decode(f).is_some_and(|m| has_log(s, &m));
+        if only_good && !s.files.iter().all(good) {
+            return vec![];
+        }
+        let mut all = Vec::new();
+        for at in 0..2 {
+            for gone in [false, true] {
+                let mut d = s.clone();
+                let bad = (!gone).then(|| Rc::new(vec![9; MANIFEST_SIZE]));
+                d.files[at] = File {
+                    seen: bad.clone(),
+                    durable: bad,
+                    pending: vec![],
+                    stray: false,
+                };
+                d.faulted = true;
+                if d.files.iter().any(|f| f.seen.is_some()) {
+                    all.push(d);
+                }
+            }
+        }
+        all
+    }
+
+    #[test]
+    fn damage_to_one_of_two_good_copies() {
+        let (states, sessions, stuck) = explore(&[], rounds(2), &|s| damage(s, true));
+        println!("{states} states, {sessions} sessions");
+        assert!(stuck.is_empty(), "{stuck:#?}");
+    }
+
+    /// The same, also right after a crash that tore the other copy.
+    #[test]
+    fn damage_to_one_copy_at_any_time() {
+        let (states, sessions, stuck) = explore(&[], rounds(2), &|s| {
+            // Not before the first opening: creation is out of scope.
+            if s.acked.1 == 0 { vec![] } else { damage(s, false) }
+        });
+        println!("{states} states, {sessions} sessions");
+        for (what, n) in stuck.iter().take(12) {
+            println!("{n}: {what}");
+        }
+        assert!(stuck.is_empty(), "{} states do not open", stuck.len());
+    }
+}
+
+/// Reviewer: the device drops an update and also the attempt to repair it.
+/// The only good copy must not be touched.
+#[test]
+fn a_device_that_goes_on_dropping_writes() {
+    run(&pair(1, 4, 3), |e| async move {
+        let mut m = open(&e).await.unwrap();
+        e.sim_disk().set_faults(DiskFaults {
+            dropped_write_ppm: 1_000_000,
+            ..DiskFaults::default()
+        });
+        m.update(anchor(5)).await.unwrap();
+        let error = m.update(anchor(6)).await.unwrap_err();
+        assert_eq!(error, ManifestError::NotWritten(FILES[1]));
+        assert_eq!(m.update(anchor(6)).await, Err(ManifestError::Stopped));
+        assert_eq!(m.keep(), anchor(4).redo);
+        assert_eq!(on_disk(&e).await, [Some(4), Some(3)]);
+    });
+}
+
+/// Reviewer: the power fails during an update, and before the next opening
+/// one bit of the other copy rots: one fault in all.
+#[test]
+fn a_torn_update_then_rot_in_the_other_copy() {
+    let mut lost = 0;
+    for seed in 0..400 {
+        let env = pair(seed, 4, 3);
+        run(&env, |e| async move {
+            let mut m = open(&e).await.unwrap();
+            e.sim_disk().set_faults(DiskFaults {
+                torn_ppm: 800_000,
+                // The read, the write, the fsync.
+                crash_after_io: Some(e.sim_disk().io_count() + 3),
+                ..DiskFaults::default()
+            });
+            m.update(anchor(5)).await.unwrap_err();
+        });
+        env.crash();
+        env.sim_disk().set_faults(DiskFaults::default());
+        assert!(env.sim_disk().corrupt(FILES[0], 70, 3));
+        run(&env, |e| async move { open(&e).await.map(|_| ()) })
+            .map_err(|e| {
+                assert!(matches!(e, ManifestError::NoCopy(_)), "{e}");
+                lost += 1;
+            })
+            .ok();
+    }
+    assert_eq!(lost, 0, "of 400 databases do not open any more");
+}
+
+/// Reviewer: `update` never lets the checkpoint end go down, so a newer copy
+/// with a lower one contradicts the older.
+#[test]
+fn a_newer_copy_with_a_lower_checkpoint_end() {
+    let mut older = copy(4);
+    older.anchor.end = Lsn::new(older.anchor.redo.get() + 800);
+    let mut newer = copy(4);
+    newer.sequence = 5;
+    let env = database(1, Some(older.encode()), Some(newer.encode()));
+    let error = run(&env, |e| async move { open(&e).await.map(|m| m.anchor()) });
+    assert!(error.is_err(), "opened with {error:?}");
+}
```

## 5. Limits

- **Bounds of the model:** at most 4 rounds (2 for the hidden loss with stuck states fully listed, 3 for the larger run), two updates per session, and one tear pattern per pair of versions (first 512 bytes against the rest). It starts from a database with one copy, as creation would leave it.
- **What the model leaves out:** files that are too long, short I/O, `NoSpace`, futures dropped midway, and directory syncs that fail. All name changes share one journal. A misdirected write becomes durable with the fsync of the intended file, as in `SimDisk`.
- **Two or more faults** were not explored, except for the directed test of F3.
- **No Docker or Linux run.** Nothing here touched the real `uring` backend, so how real devices report errors is untested.
- **The log's opening** (`crates/wal/src/open.rs`) was read only in part, to see how it uses `keep` and the anchor.
- **Lens B questions** (Q9 to Q11) got only a partial look.
- **Rule 1:** I did not read `docs/review/reports/`, `docs/review/audits/`, commit messages or diffs of the code. Three things to disclose:
  - My session context listed the titles of five recent commits before I started.
  - A search in the design document showed a few lines of P1-A18's own "Review record".
  - After the findings were settled, I used `git show HEAD:` on `manifests.rs` once, only to confirm that the file is unchanged.
- **State of the checkout:** `manifests.rs` is identical to `HEAD`. The only change is the test file above. Nothing was committed or pushed, and no containers were started.
