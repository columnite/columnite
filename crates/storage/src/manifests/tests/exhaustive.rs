// SPDX-License-Identifier: AGPL-3.0-only

//! The real [`Manifests`] on a small disk of its own, cut off at every single
//! I/O by a crash and by a kill, with at most one fault at every single I/O
//! and every outcome of a crash, over several rounds. Written by the reviewer
//! of lens A (`docs/review/manifest-files-s4.md`).

#![allow(clippy::many_single_char_names, clippy::unused_async_trait_impl)]

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use columnite_sys::rng::Rng;
use columnite_sys::time::Instant;
use columnite_sys::{JoinHandle, Result as SysResult};

use super::*;

type Bytes = Rc<Vec<u8>>;

#[derive(Clone, PartialEq, Eq, Hash)]
struct File {
    /// What reads return; `None`: no such name.
    seen: Option<Bytes>,
    durable: Option<Bytes>,
    /// Written and not yet durable, oldest first.
    pending: Vec<Bytes>,
    /// Its fsync also covers the pending versions of the other file.
    stray: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Fault {
    Dropped,
    Misdirected,
    WriteError,
    FsyncKept,
    FsyncGone,
    Unreadable,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct State {
    files: [File; 2],
    /// The lowest segment: durable, and as the directory shows it.
    floor: (u64, u64),
    /// Segment of the last acknowledged checkpoint and its number.
    acked: (u64, u64),
    faulted: bool,
}

struct World {
    s: State,
    ops: u64,
    stop_at: u64,
    stopped: bool,
    in_flight: Option<(usize, Bytes)>,
    fault: Option<(Fault, u64)>,
    fired: bool,
    read_errors: u32,
    open: i32,
}

#[derive(Clone)]
struct Tiny {
    w: Rc<RefCell<World>>,
    sim: SimEnv,
    ids: [FileId; 3],
}

impl Rng for Tiny {
    fn next_u64(&self) -> u64 {
        0
    }
}
impl Env for Tiny {
    type Disk = Self;
    type Net = <SimEnv as Env>::Net;
    fn disk(&self) -> &Self {
        self
    }
    fn net(&self) -> &Self::Net {
        self.sim.net()
    }
    fn now(&self) -> Instant {
        self.sim.now()
    }
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + 'static {
        self.sim.sleep(d)
    }
    fn spawn<F>(&self, f: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        self.sim.spawn(f)
    }
}

impl Tiny {
    /// Counts an I/O. `Ok(Some)`: the fault to apply to it.
    fn step(&self) -> SysResult<Option<Fault>> {
        let mut w = self.w.borrow_mut();
        if w.stopped {
            return Err(SysError::Crashed);
        }
        w.ops += 1;
        if w.ops == w.stop_at {
            w.stopped = true;
            return Err(SysError::Crashed);
        }
        Ok(w.fault.filter(|f| f.1 == w.ops).map(|f| f.0))
    }
    fn at(&self, f: FileId) -> usize {
        self.ids.iter().position(|i| *i == f).unwrap()
    }
    fn fire(&self) {
        let mut w = self.w.borrow_mut();
        assert!(!w.s.faulted, "two faults");
        w.s.faulted = true;
        w.fired = true;
    }
}

impl Disk for Tiny {
    async fn create_dir(&self, _: &str) -> SysResult<()> {
        unreachable!()
    }
    async fn create(&self, path: &str) -> SysResult<FileId> {
        self.step()?;
        let at = FILES.iter().position(|f| *f == path).unwrap();
        let mut w = self.w.borrow_mut();
        assert!(w.s.files[at].seen.is_none());
        w.s.files[at].seen = Some(Rc::default());
        w.open += 1;
        Ok(self.ids[at])
    }
    async fn open(&self, path: &str) -> SysResult<FileId> {
        let mut w = self.w.borrow_mut();
        let at = if path == PAGE_FILE {
            2
        } else {
            let at = FILES.iter().position(|f| *f == path).unwrap();
            if w.s.files[at].seen.is_none() {
                return Err(SysError::NotFound);
            }
            at
        };
        w.open += 1;
        Ok(self.ids[at])
    }
    async fn close(&self, _: FileId) -> SysResult<()> {
        self.w.borrow_mut().open -= 1;
        Ok(())
    }
    async fn read_at(
        &self,
        file: FileId,
        offset: u64,
        mut buf: AlignedBuf,
    ) -> (SysResult<usize>, AlignedBuf) {
        assert_eq!(offset, 0);
        let at = self.at(file);
        if at == 2 {
            let page = FileHeader { cluster_id: ID }.encode();
            buf[..PAGE_SIZE].copy_from_slice(&page);
            return (Ok(PAGE_SIZE), buf);
        }
        if self.w.borrow().read_errors > 0 {
            self.w.borrow_mut().read_errors -= 1;
            return (Err(SysError::Io), buf);
        }
        match self.step() {
            Err(e) => return (Err(e), buf),
            Ok(Some(Fault::Unreadable)) => {
                self.fire();
                self.w.borrow_mut().read_errors = 1;
                return (Err(SysError::Io), buf);
            }
            Ok(_) => {}
        }
        let w = self.w.borrow();
        let seen = w.s.files[at].seen.clone().unwrap();
        buf[..seen.len()].copy_from_slice(&seen);
        (Ok(seen.len()), buf)
    }
    async fn write_at(
        &self,
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    ) -> (SysResult<usize>, AlignedBuf) {
        assert_eq!((offset, buf.len()), (0, MANIFEST_SIZE));
        let (at, bytes) = (self.at(file), Rc::new(buf.to_vec()));
        let fault = match self.step() {
            Ok(fault) => fault,
            Err(e) => {
                let mut w = self.w.borrow_mut();
                if w.ops == w.stop_at && w.in_flight.is_none() {
                    w.in_flight = Some((at, bytes));
                }
                return (Err(e), buf);
            }
        };
        let n = buf.len();
        match fault {
            Some(Fault::Dropped) => {
                self.fire();
                let f = &mut self.w.borrow_mut().s.files[at];
                if f.seen.as_ref().is_some_and(|b| b.is_empty()) {
                    f.seen = Some(Rc::new(vec![0; MANIFEST_SIZE]));
                }
            }
            Some(Fault::WriteError) => {
                self.fire();
                return (Err(SysError::Io), buf);
            }
            Some(Fault::Misdirected) if self.w.borrow().s.files[1 - at].seen.is_some() => {
                self.fire();
                let files = &mut self.w.borrow_mut().s.files;
                files[1 - at].seen = Some(Rc::clone(&bytes));
                files[1 - at].pending.push(bytes);
                files[at].stray = true;
            }
            _ => {
                let f = &mut self.w.borrow_mut().s.files[at];
                f.seen = Some(Rc::clone(&bytes));
                f.pending.push(bytes);
            }
        }
        (Ok(n), buf)
    }
    async fn fsync(&self, file: FileId) -> SysResult<()> {
        let at = self.at(file);
        let fault = self.step()?;
        let kept = match fault {
            Some(Fault::FsyncKept) => true,
            Some(Fault::FsyncGone) => false,
            _ => {
                self.settle(at, true);
                return Ok(());
            }
        };
        self.fire();
        self.settle(at, kept);
        Err(SysError::Io)
    }
    async fn set_len(&self, _: FileId, _: u64) -> SysResult<()> {
        unreachable!("no file is too long here")
    }
    async fn allocate(&self, _: FileId, _: u64, _: u64) -> SysResult<()> {
        unreachable!()
    }
    async fn len(&self, file: FileId) -> SysResult<u64> {
        let at = self.at(file);
        if at == 2 {
            return Ok(PAGE_SIZE as u64);
        }
        Ok(self.w.borrow().s.files[at].seen.as_ref().unwrap().len() as u64)
    }
    async fn remove(&self, _: &str) -> SysResult<()> {
        self.step()?;
        self.w.borrow_mut().s.floor.1 += 1;
        Ok(())
    }
    async fn rename(&self, _: &str, _: &str) -> SysResult<()> {
        unreachable!()
    }
    async fn list(&self, dir: &str) -> SysResult<Vec<String>> {
        let w = self.w.borrow();
        if w.stopped {
            return Err(SysError::Crashed);
        }
        if dir == segment::DIRECTORY {
            return Ok((w.s.floor.1..40).map(segment::file_name).collect());
        }
        let mut names = vec![segment::DIRECTORY.to_owned(), PAGES.to_owned()];
        for (name, f) in FILES.iter().zip(&w.s.files) {
            if f.seen.is_some() {
                names.push((*name).to_owned());
            }
        }
        Ok(names)
    }
    async fn sync_dir(&self, _: &str) -> SysResult<()> {
        self.step()?;
        // One journal for all directories, as ext4 and XFS have.
        let s = &mut self.w.borrow_mut().s;
        s.floor.0 = s.floor.1;
        for f in &mut s.files {
            if f.seen.is_some() && f.durable.is_none() {
                f.durable = Some(Rc::default());
            }
        }
        Ok(())
    }
}

impl Tiny {
    fn settle(&self, at: usize, kept: bool) {
        let files = &mut self.w.borrow_mut().s.files;
        let stray = std::mem::take(&mut files[at].stray);
        for i in [Some(at), stray.then_some(1 - at)].into_iter().flatten() {
            let last = std::mem::take(&mut files[i].pending).pop();
            if let Some(last) = last
                && kept
            {
                files[i].durable = Some(last);
            }
        }
    }
}

/// The device after a power failure: every outcome.
fn crashes(s: &State, in_flight: Option<&(usize, Bytes)>) -> Vec<State> {
    let outcomes = |at: usize| {
        let f = &s.files[at];
        let mut all = vec![f.durable.clone()];
        let mut versions = vec![f.durable.clone().unwrap_or_default()];
        versions.extend(f.pending.iter().cloned());
        versions.extend(in_flight.filter(|w| w.0 == at).map(|w| Rc::clone(&w.1)));
        if versions.len() > 1 || (f.seen.is_some() && f.durable.is_none()) {
            all.extend(versions.iter().cloned().map(Some));
            for a in &versions {
                for b in &versions {
                    // Torn after the first 512 bytes.
                    let mut mix = b.to_vec();
                    mix.resize(MANIFEST_SIZE, 0);
                    let n = a.len().min(512);
                    mix[..512].fill(0);
                    mix[..n].copy_from_slice(&a[..n]);
                    all.push(Some(Rc::new(mix)));
                }
            }
        }
        let mut seen = HashSet::new();
        all.retain(|v| seen.insert(v.clone()));
        all
    };
    let file = |v: Option<Bytes>| File {
        seen: v.clone(),
        durable: v,
        pending: vec![],
        stray: false,
    };
    let mut all = Vec::new();
    for a in outcomes(0) {
        for b in outcomes(1) {
            for floor in s.floor.0..=s.floor.1 {
                let files = [file(a.clone()), file(b.clone())];
                let floor = (floor, floor);
                all.push(State {
                    files,
                    floor,
                    ..s.clone()
                });
            }
        }
    }
    all
}

fn kills(s: &State, in_flight: Option<&(usize, Bytes)>) -> Vec<State> {
    let mut all = vec![s.clone()];
    if let Some((at, bytes)) = in_flight {
        let mut landed = s.clone();
        landed.files[*at].seen = Some(Rc::clone(bytes));
        landed.files[*at].pending.push(Rc::clone(bytes));
        all.push(landed);
    }
    all
}

fn decode(f: &File) -> Option<Manifest> {
    Manifest::decode(f.seen.as_ref()?).ok()
}

fn has_log(s: &State, m: &Manifest) -> bool {
    G.locate(m.anchor.redo).0 >= s.floor.1
}

fn show(s: &State) -> String {
    let name = |b: &Option<Bytes>| match b.as_ref().map(|b| Manifest::decode(b)) {
        None => "-".to_owned(),
        Some(Err(_)) => "bad".to_owned(),
        Some(Ok(m)) => format!("{}@{}", m.sequence, G.locate(m.anchor.redo).0),
    };
    let files = s.files.each_ref().map(|f| {
        let pending: Vec<_> = f
            .pending
            .iter()
            .map(|b| name(&Some(Rc::clone(b))))
            .collect();
        format!("{}/{}{pending:?}", name(&f.seen), name(&f.durable))
    });
    format!(
        "{files:?} floor {:?} acked {:?} faulted {}",
        s.floor, s.acked, s.faulted
    )
}

struct Run {
    after: State,
    in_flight: Option<(usize, Bytes)>,
    ops: u64,
    cut: bool,
    fired: bool,
    opened: Result<(), ManifestError>,
}

/// An opening, then updates, each followed by the removal of the log.
fn session(
    tiny: &Tiny,
    s: &State,
    (updates, stride, round): (u32, u64, u32),
    stop_at: u64,
    fault: Option<(Fault, u64)>,
) -> Run {
    *tiny.w.borrow_mut() = World {
        s: s.clone(),
        ops: 0,
        stop_at,
        stopped: false,
        in_flight: None,
        fault,
        fired: false,
        read_errors: 0,
        open: 0,
    };
    let before = s.clone();
    let t = tiny.clone();
    let work = async move {
        let mut m = Manifests::open(t.clone(), G).await?;
        assert_eq!(t.w.borrow().open, 0, "a handle is left open");
        {
            let mut w = t.w.borrow_mut();
            let unreadable = matches!(m.repaired(), Some((_, Problem::Unreadable)));
            let copies: Vec<_> = before.files.iter().filter_map(decode).collect();
            let newest = copies.iter().max_by_key(|c| c.sequence).unwrap();
            let used = m.anchor();
            assert!(
                used == newest.anchor || unreadable,
                "not the newest: {}",
                show(&before)
            );
            assert!(has_log(&before, newest) || unreadable);
            let now = (G.locate(used.redo).0, used.end.get());
            assert!(
                now.1 >= w.s.acked.1 || w.s.faulted,
                "lost: {}",
                show(&before)
            );
            w.s.acked = now;
            // Both files hold durable copies, with their log above `keep`.
            for f in &w.s.files {
                let c = decode(f).expect("not made good");
                assert!(m.keep() <= c.anchor.redo && has_log(&w.s, &c));
                assert!(f.durable == f.seen || w.s.faulted, "{}", show(&w.s));
            }
        }
        let gone = G.locate(m.keep()).0;
        while t.w.borrow().s.floor.1 < gone {
            if t.remove("").await.is_err() {
                return Ok(());
            }
        }
        for i in 0..updates {
            let last = m.anchor();
            let redo = if stride == 0 {
                last.end
            } else {
                G.segment_start(G.locate(last.redo).0 + stride).unwrap()
            };
            let next = Anchor {
                undo_from: redo,
                redo,
                end: Lsn::new(redo.get() + 64),
                crc: 100 * (round + 1) + i,
            };
            if m.update(next).await.is_err() {
                break;
            }
            assert_eq!(t.w.borrow().open, 0, "a handle is left open");
            t.w.borrow_mut().s.acked = (G.locate(redo).0, next.end.get());
            let gone = G.locate(m.keep()).0;
            while t.w.borrow().s.floor.1 < gone {
                if t.remove("").await.is_err() {
                    return Ok(());
                }
            }
            let _ = t.sync_dir(segment::DIRECTORY).await;
        }
        Ok(())
    };
    let mut work = pin!(work);
    let Poll::Ready(opened) = work.as_mut().poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("pending")
    };
    let w = tiny.w.borrow();
    assert_eq!(w.open, 0, "a handle is left open");
    Run {
        after: w.s.clone(),
        in_flight: w.in_flight.clone(),
        ops: w.ops,
        cut: w.stopped,
        fired: w.fired,
        opened,
    }
}

const FAULTS: [Fault; 6] = [
    Fault::Dropped,
    Fault::Misdirected,
    Fault::WriteError,
    Fault::FsyncKept,
    Fault::FsyncGone,
    Fault::Unreadable,
];

fn tiny() -> Tiny {
    let sim = SimEnv::new(1, SimConfig::default());
    let ids = run(&sim, |e| async move {
        let d = e.disk();
        [
            d.create("x").await,
            d.create("y").await,
            d.create("z").await,
        ]
        .map(Result::unwrap)
    });
    let s = State {
        files: [const { None }, None].map(|seen: Option<Bytes>| File {
            seen,
            durable: None,
            pending: vec![],
            stray: false,
        }),
        floor: (1, 1),
        acked: (1, 0),
        faulted: false,
    };
    let w = World {
        s,
        ops: 0,
        stop_at: 0,
        stopped: false,
        in_flight: None,
        fault: None,
        fired: false,
        read_errors: 0,
        open: 0,
    };
    Tiny {
        w: Rc::new(RefCell::new(w)),
        sim,
        ids,
    }
}

/// The database as its creation leaves it: one copy.
fn created(t: &Tiny) -> State {
    let mut s = t.w.borrow().s.clone();
    let bytes = Some(Rc::new(copy(1).encode()));
    s.files[0].seen = bytes.clone();
    s.files[0].durable = bytes;
    s
}

/// Walks every state that `rounds` sessions can reach.
///
/// # Returns
/// States, sessions, and the states that do not open with how often.
fn explore(
    faults: &[Fault],
    rounds: u32,
    rest: &dyn Fn(&State) -> Vec<State>,
) -> (usize, usize, BTreeMap<String, usize>) {
    let t = tiny();
    let mut states: HashSet<State> = HashSet::from([created(&t)]);
    let (mut total, mut sessions) = (0, 0);
    let mut stuck = BTreeMap::new();
    for round in 0..=rounds {
        for s in states
            .iter()
            .filter(|s| !s.faulted)
            .cloned()
            .collect::<Vec<_>>()
        {
            states.extend(rest(&s));
        }
        total += states.len();
        let mut next = HashSet::new();
        for s in &states {
            // Nothing goes wrong any more: it opens at the first attempt.
            let calm = session(&t, s, (2, 1, round), u64::MAX, None);
            sessions += 1;
            if let Err(e) = calm.opened {
                *stuck.entry(format!("{e}; {}", show(s))).or_default() += 1;
                continue;
            }
            assert!(!calm.cut);
            if round == rounds {
                continue;
            }
            for stride in [0, 1] {
                let plan = (2, stride, round);
                let mut plans = vec![None];
                if !s.faulted {
                    for op in 1..=calm.ops + 4 {
                        plans.extend(faults.iter().map(|f| Some((*f, op))));
                    }
                }
                for fault in plans {
                    for stop_at in 1.. {
                        let r = session(&t, s, plan, stop_at, fault);
                        sessions += 1;
                        if fault.is_none() || r.fired {
                            next.extend(crashes(&r.after, r.in_flight.as_ref()));
                            next.extend(kills(&r.after, r.in_flight.as_ref()));
                        }
                        if !r.cut {
                            break;
                        }
                    }
                }
            }
        }
        states = next;
    }
    (total, sessions, stuck)
}

/// Sessions one after the other. With 4 it takes minutes, ten million
/// sessions, and a release build.
const ROUNDS: u32 = 2;

#[test]
fn one_fault_anywhere_and_any_crashes() {
    let (states, sessions, stuck) = explore(&FAULTS, ROUNDS, &|_| vec![]);
    println!("{states} states, {sessions} sessions");
    for (what, n) in stuck.iter().take(10) {
        println!("{n}: {what}");
    }
    assert!(stuck.is_empty(), "{} states do not open", stuck.len());
}

/// One copy is damaged between two sessions.
fn damage(s: &State, only_good: bool) -> Vec<State> {
    let good = |f: &File| f.seen == f.durable && decode(f).is_some_and(|m| has_log(s, &m));
    if only_good && !s.files.iter().all(good) {
        return vec![];
    }
    let mut all = Vec::new();
    for at in 0..2 {
        for gone in [false, true] {
            let mut d = s.clone();
            let bad = (!gone).then(|| Rc::new(vec![9; MANIFEST_SIZE]));
            d.files[at] = File {
                seen: bad.clone(),
                durable: bad,
                pending: vec![],
                stray: false,
            };
            d.faulted = true;
            if d.files.iter().any(|f| f.seen.is_some()) {
                all.push(d);
            }
        }
    }
    all
}

#[test]
fn damage_to_one_of_two_good_copies() {
    let (states, sessions, stuck) = explore(&[], ROUNDS, &|s| damage(s, true));
    println!("{states} states, {sessions} sessions");
    assert!(stuck.is_empty(), "{stuck:#?}");
}
