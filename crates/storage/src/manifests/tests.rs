// SPDX-License-Identifier: AGPL-3.0-only

use std::future::Future;

use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};

use super::*;
use crate::manifest::TIMELINE;

mod exhaustive;

const G: Geometry = match Geometry::new(128 << 10) {
    Some(g) => g,
    None => unreachable!(),
};
const ID: [u8; 16] = [0xA5; 16];

/// Copy `n`, whose checkpoint is in segment `n`.
fn copy(n: u64) -> Manifest {
    let start = G.segment_start(n).unwrap();
    Manifest {
        log: LogId {
            cluster_id: ID,
            timeline: TIMELINE,
            geometry: G,
        },
        sequence: n,
        anchor: if n == 1 {
            Anchor::new_log(start)
        } else {
            anchor(n)
        },
    }
}

fn anchor(n: u64) -> Anchor {
    let redo = G.segment_start(n).unwrap();
    Anchor {
        undo_from: redo,
        redo,
        end: Lsn::new(redo.get() + 64),
        crc: 7,
    }
}

fn run<F: Future<Output = T> + 'static, T: 'static>(
    env: &SimEnv,
    f: impl FnOnce(SimEnv) -> F,
) -> T {
    env.block_on(f(env.clone())).unwrap()
}

async fn put(e: &SimEnv, path: &str, bytes: &[u8]) {
    let d = e.disk();
    let file = match d.open(path).await {
        Ok(file) => file,
        Err(_) => d.create(path).await.unwrap(),
    };
    if !bytes.is_empty() {
        let mut whole = bytes.to_vec();
        whole.resize(bytes.len().next_multiple_of(4096), 0);
        let buf = AlignedBuf::from_slice(&whole);
        d.write_at(file, 0, buf).await.0.unwrap();
    }
    d.set_len(file, bytes.len() as u64).await.unwrap();
    d.fsync(file).await.unwrap();
    d.close(file).await.unwrap();
}

async fn sync_names(e: &SimEnv) {
    for dir in ["", segment::DIRECTORY, PAGES] {
        e.disk().sync_dir(dir).await.unwrap();
    }
}

/// A database with segments 1 to 9 and these two files.
fn database(seed: u64, a: Option<Vec<u8>>, b: Option<Vec<u8>>) -> SimEnv {
    let env = SimEnv::new(seed, SimConfig::default());
    run(&env, |e| async move {
        e.disk().create_dir(segment::DIRECTORY).await.unwrap();
        e.disk().create_dir(PAGES).await.unwrap();
        for n in 1..10 {
            put(&e, &segment_path(n), &[]).await;
        }
        put(&e, PAGE_FILE, &FileHeader { cluster_id: ID }.encode()).await;
        for (name, bytes) in FILES.iter().zip([a, b]) {
            if let Some(bytes) = bytes {
                put(&e, name, &bytes).await;
            }
        }
        sync_names(&e).await;
    });
    env
}

fn pair(seed: u64, a: u64, b: u64) -> SimEnv {
    database(seed, Some(copy(a).encode()), Some(copy(b).encode()))
}

fn segment_path(n: u64) -> String {
    format!("{}/{}", segment::DIRECTORY, segment::file_name(n))
}

/// Removes the segments that the log would remove, and makes that durable.
/// Ends early if the process crashes.
async fn remove_below(e: &SimEnv, keep: Lsn) {
    for n in segments(e.disk()).await.unwrap_or_default() {
        if n < G.locate(keep).0 {
            let _ = e.disk().remove(&segment_path(n)).await;
        }
    }
    let _ = e.disk().sync_dir(segment::DIRECTORY).await;
}

/// The sequence numbers in the two files; `None` without a valid copy.
async fn on_disk(e: &SimEnv) -> [Option<u64>; 2] {
    let mut found = [None; 2];
    for (at, n) in found.iter_mut().enumerate() {
        *n = read_copy(e.disk(), at)
            .await
            .unwrap()
            .ok()
            .map(|m| m.sequence);
    }
    found
}

async fn open(e: &SimEnv) -> Result<Manifests<SimEnv>, ManifestError> {
    Manifests::open(e.clone(), G).await
}

/// Opens it, which must fail without a change to any file.
async fn refused(e: &SimEnv) -> ManifestError {
    let mut before = Vec::new();
    for name in FILES {
        before.push(read_file(e.disk(), name).await);
    }
    let error = open(e).await.err().expect("opened");
    for (name, bytes) in FILES.iter().zip(before) {
        assert_eq!(read_file(e.disk(), name).await, bytes, "{name}: {error}");
    }
    error
}

#[test]
fn what_is_in_the_directory() {
    let marked = "a manifest and also MANIFEST.new";
    for (names, code, text) in [
        (&[][..], "55000", "no database"),
        (&["lost+found/"], "55000", "no database"),
        (&["notes"], "55000", "no database"),
        (&["MANIFEST.new"], "55000", "did not finish"),
        (
            &["MANIFEST.new", "wal/", "pages/"],
            "55000",
            "did not finish",
        ),
        (
            &["MANIFEST.new", "MANIFEST.b", "wal/", "pages/"],
            "XX001",
            marked,
        ),
        (&["wal/"], "XX001", "the manifest is missing"),
        (&["pages/"], "XX001", "the manifest is missing"),
        (&["MANIFEST.a", "pages/"], "XX001", "wal is missing"),
        (&["MANIFEST.b", "wal/"], "XX001", "pages is missing"),
    ] {
        let env = SimEnv::new(1, SimConfig::default());
        let error = run(&env, |e| async move {
            for name in names {
                match name.strip_suffix('/') {
                    Some(dir) => e.disk().create_dir(dir).await.unwrap(),
                    None => put(&e, name, &copy(1).encode()).await,
                }
            }
            refused(&e).await
        });
        assert_eq!(error.sqlstate().as_str(), code, "{names:?}");
        assert!(error.to_string().contains(text), "{names:?}: {error}");
    }
}

#[test]
fn every_kind_of_damage_to_one_copy_is_repaired() {
    let good = copy(5).encode();
    let mut rotten = copy(4).encode();
    rotten[3000] ^= 1;
    let mut long = copy(4).encode();
    long.resize(3 * 4096 + 7, 1);
    let invalid = |e| Problem::Invalid(e);
    for (other, problem) in [
        (None, Some(Problem::Missing)),
        (Some(vec![]), Some(invalid(CopyError::WrongLength(0)))),
        (Some(vec![0; 100]), Some(invalid(CopyError::BadMagic))),
        (Some(rotten), None),
        (Some(long), Some(invalid(CopyError::WrongLength(4097)))),
        (Some(good.clone()), None),
    ] {
        for at in 0..2 {
            let same = other.as_ref() == Some(&good);
            let mut files = [Some(good.clone()), other.clone()];
            files.rotate_left(at);
            let [a, b] = files;
            let env = database(3, a, b);
            let found = run(&env, |e| async move {
                let m = open(&e).await.unwrap();
                assert_eq!((m.anchor(), m.log()), (anchor(5), copy(5).log));
                assert_eq!(m.keep(), anchor(5).redo);
                assert_eq!(on_disk(&e).await, [Some(5); 2]);
                m.repaired().map(|(file, p)| (file, p.clone()))
            });
            if same {
                assert_eq!(found, None);
            } else {
                let (file, found) = found.unwrap();
                assert_eq!(file, FILES[1 - at]);
                match &problem {
                    Some(problem) => assert_eq!(&found, problem),
                    None => assert!(matches!(
                        found,
                        Problem::Invalid(CopyError::Checksum { .. })
                    )),
                }
            }
            // Durable, names included, and nothing is left to repair.
            env.crash();
            run(&env, |e| async move {
                assert_eq!(on_disk(&e).await, [Some(5); 2]);
                assert_eq!(open(&e).await.unwrap().repaired(), None);
            });
        }
    }
}

#[test]
fn updates_take_turns_wherever_the_copies_are() {
    for (a, b) in [(4, 5), (5, 4), (5, 5), (3, 5), (5, 3)] {
        run(&pair(1, a, b), |e| async move {
            let mut m = open(&e).await.unwrap();
            assert_eq!(m.anchor(), anchor(5), "{a} {b}");
            assert_eq!(m.keep(), anchor(a.min(b)).redo);
            let gap = (FILES[usize::from(a > b)], &Problem::Gap(3));
            assert_eq!(m.repaired(), (a.min(b) == 3).then_some(gap));
            let turn = usize::from(a >= b);
            for n in 6..9 {
                m.update(anchor(n)).await.unwrap();
                assert_eq!((m.anchor(), m.keep()), (anchor(n), anchor(n - 1).redo));
                let mut want = [Some(n), Some(n - 1)];
                want.rotate_left((turn + usize::from(n % 2 == 1)) % 2);
                assert_eq!(on_disk(&e).await, want, "{a} {b} {n}");
            }
        });
    }
}

/// A transaction that stays open holds the log, whatever the redo LSN does.
#[test]
fn the_log_is_kept_and_needed_from_undo_from_on() {
    let held = |n: u64| Anchor {
        undo_from: anchor(5).redo,
        ..anchor(n)
    };
    let env = pair(1, 4, 5);
    run(&env, move |e| async move {
        let mut m = open(&e).await.unwrap();
        for n in 6..9 {
            m.update(held(n)).await.unwrap();
        }
        assert_eq!((m.anchor(), m.keep()), (held(8), anchor(5).redo));
        remove_below(&e, m.keep()).await;
        let m = open(&e).await.unwrap();
        assert_eq!((m.anchor(), m.keep()), (held(8), anchor(5).redo));
        assert_eq!(m.repaired(), None);
        // The segment of the redo LSN alone is not enough.
        remove_below(&e, anchor(6).redo).await;
        let error = refused(&e).await;
        assert!(
            matches!(error, ManifestError::SegmentMissing { segment: 5, .. }),
            "{error}"
        );
    });
    // Copies whose `undo_from` goes down contradict each other.
    let mut newer = copy(6);
    newer.anchor.undo_from = anchor(4).redo;
    let env = database(1, Some(newer.encode()), Some(copy(5).encode()));
    run(&env, |e| async move {
        let error = refused(&e).await;
        assert!(matches!(error, ManifestError::Contradiction(_)), "{error}");
        assert!(error.to_string().contains("undo from LSN"), "{error}");
    });
}

#[test]
fn an_older_copy_without_its_log_is_replaced() {
    for (a, b) in [(4, 5), (3, 5), (5, 2)] {
        run(&pair(1, a, b), |e| async move {
            remove_below(&e, anchor(5).redo).await;
            let m = open(&e).await.unwrap();
            assert_eq!(m.keep(), anchor(5).redo);
            let (_, problem) = m.repaired().unwrap();
            assert_eq!(problem, &Problem::LogGone(a.min(b)));
            assert_eq!(on_disk(&e).await, [Some(5); 2]);
        });
    }
}

#[test]
fn copies_that_cannot_be_used_stop_the_opening() {
    let seal = |b: &mut Vec<u8>| {
        for at in [32, 4092] {
            let crc = columnite_base::crc32c::crc32c(&b[..at]);
            b[at..at + 4].copy_from_slice(&crc.to_le_bytes());
        }
    };
    let mut newer = copy(4).encode();
    newer[8] = 3;
    seal(&mut newer);
    newer.truncate(512);
    let mut older = copy(4).encode();
    older[8] = 1;
    seal(&mut older);
    let mut zero = copy(4).encode();
    zero[8] = 0;
    seal(&mut zero);
    let changed = |f: &dyn Fn(&mut Manifest)| {
        let mut m = copy(5);
        f(&mut m);
        m.encode()
    };
    let five = copy(5).encode();
    let junk = vec![1; 4096];
    let larger = Geometry::DEFAULT;
    let other_size = Manifest {
        log: LogId {
            geometry: larger,
            ..copy(5).log
        },
        sequence: 5,
        anchor: Anchor::new_log(larger.segment_start(1).unwrap()),
    }
    .encode();
    for (a, b, code, text) in [
        (&newer, &five, "0A000", ": manifest format 3"),
        (&older, &five, "0A000", ": manifest format 1"),
        (&zero, &five, "XX001", ": impossible manifest"),
        (&junk, &vec![], "XX001", ": wrong length"),
        (&other_size, &junk, "0A000", "size 67108864"),
        // Of another database, size, or order.
        (
            &changed(&|m| m.log.cluster_id[0] = 1),
            &five,
            "XX001",
            "cluster 01a5a5",
        ),
        (&other_size, &five, "XX001", "contradict"),
        (
            &changed(&|m| m.sequence = 4),
            &copy(4).encode(),
            "XX001",
            "contradict",
        ),
        (
            &changed(&|m| m.anchor.crc = 1),
            &five,
            "XX001",
            "contradict",
        ),
        (&changed(&|m| m.sequence = 6), &copy(7).encode(), "", ""),
        (
            &changed(&|m| m.sequence = 8),
            &copy(7).encode(),
            "XX001",
            "sequence 8",
        ),
    ] {
        for (a, b) in [(a, b), (b, a)] {
            let env = database(1, Some(a.clone()), Some(b.clone()));
            run(&env, |e| async move {
                if code.is_empty() {
                    open(&e).await.unwrap();
                    return;
                }
                let error = refused(&e).await;
                assert_eq!(error.sqlstate().as_str(), code, "{error}");
                assert!(error.to_string().contains(text), "{error}: {text}");
                assert!(error.hint().is_some());
            });
        }
    }
}

#[test]
fn a_missing_segment_stops_the_opening_before_any_write() {
    for (a, other) in [
        (copy(4).encode(), None),
        (copy(5).encode(), None),
        (vec![], Some(Problem::Invalid(CopyError::WrongLength(0)))),
    ] {
        let env = database(1, Some(a), Some(copy(5).encode()));
        run(&env, |e| async move {
            let at = usize::from(on_disk(&e).await[0] != Some(5));
            e.disk().remove(&segment_path(5)).await.unwrap();
            let error = refused(&e).await;
            assert!(error.to_string().contains("0005.wal is missing"), "{error}");
            let want = ManifestError::SegmentMissing {
                file: FILES[at],
                sequence: 5,
                segment: 5,
                other,
            };
            assert_eq!(error, want);
        });
    }
}

#[test]
fn the_page_file_must_belong_to_the_manifest() {
    let header = FileHeader { cluster_id: ID }.encode();
    let mut damaged = header.clone();
    damaged[20] ^= 1;
    let mut newer = header.clone();
    newer[8] = 3;
    let crc = columnite_base::crc32c::crc32c(&newer[..32]);
    newer[32..36].copy_from_slice(&crc.to_le_bytes());
    let other = FileHeader {
        cluster_id: [1; 16],
    };
    for (file, code, text) in [
        (None, "XX001", "main.db is missing"),
        (Some(header[..5000].to_vec()), "XX001", "main.db: "),
        (Some(vec![0; PAGE_SIZE]), "XX001", "main.db: "),
        (Some(damaged), "XX001", "main.db: "),
        (Some(newer), "0A000", "main.db: "),
        (Some(other.encode()), "XX001", "another database"),
    ] {
        run(&pair(1, 4, 5), |e| async move {
            match file {
                Some(bytes) => put(&e, PAGE_FILE, &bytes).await,
                None => e.disk().remove(PAGE_FILE).await.unwrap(),
            }
            let error = refused(&e).await;
            assert_eq!(error.sqlstate().as_str(), code, "{error}");
            assert!(error.to_string().contains(text), "{error}");
        });
    }
}

#[test]
fn updates_that_are_refused() {
    run(&pair(1, 4, 5), |e| async move {
        let mut m = open(&e).await.unwrap();
        let before = e.sim_disk().io_count();
        let mut odd = anchor(6);
        odd.end = Lsn::new(odd.end.get() + 1);
        let lower_end = Anchor {
            end: Lsn::new(anchor(5).end.get() - 8),
            ..anchor(5)
        };
        let lower_undo = Anchor {
            undo_from: Lsn::new(anchor(5).undo_from.get() - 32),
            ..anchor(6)
        };
        let undo_above_redo = Anchor {
            undo_from: Lsn::new(anchor(6).redo.get() + 8),
            ..anchor(6)
        };
        for bad in [anchor(4), odd, lower_end, lower_undo, undo_above_redo] {
            let error = m.update(bad).await.unwrap_err();
            assert_eq!(error, ManifestError::Backwards(bad));
            assert_eq!(error.sqlstate().as_str(), "XX000");
        }
        assert_eq!(e.sim_disk().io_count(), before);
        // None of that stops it; an I/O error does.
        m.update(anchor(6)).await.unwrap();
        let faults = DiskFaults {
            io_error_ppm: 1_000_000,
            ..DiskFaults::default()
        };
        e.sim_disk().set_faults(faults);
        let error = m.update(anchor(7)).await.unwrap_err();
        assert_eq!(error.sqlstate().as_str(), "58030");
        assert!(error.to_string().contains("input/output error"), "{error}");
        e.sim_disk().set_faults(DiskFaults::default());
        assert_eq!(m.update(anchor(7)).await, Err(ManifestError::Stopped));
        assert_eq!((m.anchor(), m.keep()), (anchor(6), anchor(5).redo));
    });
    let mut last = copy(5);
    last.sequence = u64::MAX;
    let env = database(1, Some(last.encode()), None);
    run(&env, |e| async move {
        let mut m = open(&e).await.unwrap();
        assert_eq!(m.update(anchor(6)).await, Err(ManifestError::Exhausted));
    });
}

/// The device loses or misplaces an update. The next one finds out, writes
/// it again and goes on.
#[test]
fn a_bad_update_is_made_good_by_the_next() {
    for dropped in [false, true] {
        run(&pair(1, 4, 3), |e| async move {
            let mut m = open(&e).await.unwrap();
            if dropped {
                e.sim_disk().set_faults(DiskFaults {
                    dropped_write_ppm: 1_000_000,
                    ..DiskFaults::default()
                });
            } else {
                e.sim_disk().misdirect_write(FILES[1], FILES[0], 0);
            }
            m.update(anchor(5)).await.unwrap();
            e.sim_disk().set_faults(DiskFaults::default());
            let there = if dropped { Some(4) } else { Some(5) };
            assert_eq!(on_disk(&e).await, [there, Some(3)]);
            m.update(anchor(6)).await.unwrap();
            assert_eq!(on_disk(&e).await, [Some(6), Some(5)]);
        });
    }
}

/// Only two errors in a row count.
#[test]
fn a_read_is_tried_twice() {
    run(&pair(1, 4, 5), |e| async move {
        e.sim_disk().set_faults(DiskFaults {
            io_error_ppm: 300_000,
            ..DiskFaults::default()
        });
        let mut failed = 0;
        for _ in 0..2000 {
            let copy = read_copy(e.disk(), 0).await.unwrap();
            failed += u32::from(copy == Err(Problem::Unreadable));
        }
        assert!((100..280).contains(&failed), "{failed} of 2000");
    });
}

/// The process that made the names was killed before it synced them, or a
/// repair made one. They survive a power failure once the database is open.
#[test]
fn opening_makes_the_names_durable() {
    for seed in 0..40 {
        let env = SimEnv::new(seed, SimConfig::default());
        env.sim_disk().set_faults(DiskFaults {
            strict_dir_sync: true,
            ..DiskFaults::default()
        });
        run(&env, |e| async move {
            e.disk().create_dir(segment::DIRECTORY).await.unwrap();
            e.disk().create_dir(PAGES).await.unwrap();
            put(&e, &segment_path(5), &[]).await;
            e.disk().sync_dir(segment::DIRECTORY).await.unwrap();
            put(&e, PAGE_FILE, &FileHeader { cluster_id: ID }.encode()).await;
            put(&e, FILES[0], &copy(5).encode()).await;
        });
        env.kill();
        run(&env, |e| async move {
            open(&e).await.unwrap();
            // Opening the log does that.
            e.disk().sync_dir(segment::DIRECTORY).await.unwrap();
        });
        env.crash();
        run(&env, |e| async move {
            assert_eq!(on_disk(&e).await, [Some(5); 2]);
            assert_eq!(open(&e).await.unwrap().repaired(), None);
        });
    }
}

#[test]
fn a_full_disk() {
    run(&database(1, Some(copy(5).encode()), None), |e| async move {
        let full = DiskFaults {
            capacity: Some(PAGE_SIZE as u64 + 4096),
            ..DiskFaults::default()
        };
        e.sim_disk().set_faults(full);
        let error = open(&e).await.err().unwrap();
        assert_eq!(error.sqlstate().as_str(), "53100", "{error}");
        assert!(error.hint().unwrap().contains("free space"));
        e.sim_disk().set_faults(DiskFaults::default());
        let mut m = open(&e).await.unwrap();
        // An update needs no space.
        e.sim_disk().set_faults(DiskFaults {
            capacity: Some(PAGE_SIZE as u64 + 2 * 4096),
            ..DiskFaults::default()
        });
        m.update(anchor(6)).await.unwrap();
    });
}

/// `.a` cannot be read and holds copy 6. The repair of it from copy 5 lands
/// on `.b`, time and again; then `.a` can be read.
#[test]
fn a_misdirected_repair_changes_nothing() {
    run(&pair(1, 6, 5), |e| async move {
        let choice = || Choice {
            current: copy(5),
            at: 1,
            fallback: None,
            problem: Some(Problem::Unreadable),
        };
        for _ in 0..3 {
            e.sim_disk().misdirect_write(FILES[0], FILES[1], 0);
            let error = make_good(e.disk(), &choice()).await.unwrap_err();
            assert_eq!(error, ManifestError::NotWritten(FILES[0]));
            assert_eq!(error.sqlstate().as_str(), "58030");
            assert!(error.hint().unwrap().contains("the other copy is valid"));
            assert_eq!(on_disk(&e).await, [Some(6), Some(5)]);
        }
        assert_eq!(open(&e).await.unwrap().anchor(), anchor(6));
        // A repair that lands gives the newer copy up for good.
        assert_eq!(make_good(e.disk(), &choice()).await, Ok(anchor(5).redo));
        assert_eq!(on_disk(&e).await, [Some(5); 2]);
    });
}

/// The rewrite of the copy in use lands on the fallback.
#[test]
fn a_misdirected_rewrite_is_noticed() {
    run(&pair(1, 4, 5), |e| async move {
        e.sim_disk().misdirect_write(FILES[1], FILES[0], 0);
        let error = open(&e).await.err().unwrap();
        assert_eq!(error, ManifestError::NotWritten(FILES[0]));
        let m = open(&e).await.unwrap();
        assert_eq!((m.anchor(), m.keep()), (anchor(5), anchor(5).redo));
    });
}

/// The process is killed between the write and the fsync of copy 5, the next
/// opening's rewrite is misdirected, and the power fails at any point of it.
#[test]
fn a_kill_then_a_misdirected_rewrite_then_a_power_failure() {
    for seed in 0..400 {
        let env = pair(seed, 4, 3);
        run(&env, |e| async move {
            let d = e.disk();
            let file = d.open(FILES[1]).await.unwrap();
            let buf = AlignedBuf::from_slice(&copy(5).encode());
            d.write_at(file, 0, buf).await.0.unwrap();
        });
        env.kill();
        env.sim_disk().misdirect_write(FILES[1], FILES[0], 0);
        env.sim_disk().set_faults(DiskFaults {
            torn_ppm: 800_000,
            crash_after_io: Some(env.sim_disk().io_count() + 6 + seed % 5),
            ..DiskFaults::default()
        });
        run(&env, |e| async move {
            let _ = open(&e).await;
        });
        env.crash();
        env.sim_disk().set_faults(DiskFaults::default());
        run(&env, |e| async move {
            let mut found = open(&e).await.map(|m| m.anchor());
            if matches!(found, Err(ManifestError::NotWritten(_))) {
                // The power failed before the misdirected write.
                found = open(&e).await.map(|m| m.anchor());
            }
            assert!(
                found == Ok(anchor(5)) || found == Ok(anchor(4)),
                "seed {seed}: {found:?}"
            );
        });
    }
}

/// Update 5 is dropped or lands on the only other copy, the log is removed up
/// to the position that it allows, and the power fails during update 6.
#[test]
fn a_bad_update_then_a_power_failure_in_the_next() {
    for seed in 0..600 {
        let env = pair(seed, 4, 3);
        let dropped = seed % 2 == 0;
        run(&env, |e| async move {
            let mut m = open(&e).await.unwrap();
            if dropped {
                e.sim_disk().set_faults(DiskFaults {
                    dropped_write_ppm: 1_000_000,
                    ..DiskFaults::default()
                });
            } else {
                e.sim_disk().misdirect_write(FILES[1], FILES[0], 0);
            }
            m.update(anchor(5)).await.unwrap();
            assert_eq!(e.sim_disk().injected().len(), 1);
            remove_below(&e, m.keep()).await;
            e.sim_disk().set_faults(DiskFaults {
                torn_ppm: 800_000,
                crash_after_io: Some(e.sim_disk().io_count() + 1 + seed / 2 % 7),
                ..DiskFaults::default()
            });
            let _ = m.update(anchor(6)).await;
        });
        env.crash();
        env.sim_disk().set_faults(DiskFaults::default());
        run(&env, |e| async move {
            let m = open(&e)
                .await
                .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
            assert!(m.anchor().redo >= anchor(4).redo, "seed {seed}");
        });
    }
}

/// The fsync of a repair fails; the next opening may take the copy that is
/// not durable for its own. No power failure may lose both.
#[test]
fn a_repair_whose_fsync_failed() {
    for seed in 0..400 {
        let env = database(seed, Some(vec![0; 4096]), Some(copy(5).encode()));
        env.sim_disk().set_faults(DiskFaults {
            fsync_error_ppm: 400_000,
            ..DiskFaults::default()
        });
        run(&env, |e| async move {
            let _ = open(&e).await;
        });
        env.kill();
        env.sim_disk().set_faults(DiskFaults {
            torn_ppm: 800_000,
            crash_after_io: Some(env.sim_disk().io_count() + 5 + seed % 25),
            ..DiskFaults::default()
        });
        run(&env, |e| async move {
            if let Ok(mut m) = open(&e).await
                && m.update(anchor(6)).await.is_ok()
            {
                remove_below(&e, m.keep()).await;
            }
        });
        env.crash();
        env.sim_disk().set_faults(DiskFaults::default());
        run(&env, |e| async move {
            let m = open(&e)
                .await
                .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
            assert!(m.anchor().redo >= anchor(5).redo);
        });
    }
}

#[test]
fn texts_hints_and_sources() {
    use std::error::Error as _;
    let io = |cause| failed("write", FILES[0])(cause);
    let unreadable = ManifestError::NoCopy([Problem::Unreadable, Problem::LogGone(3)]);
    for (error, code, text, source) in [
        (unreadable, "58030", "MANIFEST.a: the device cannot", false),
        (io(SysError::Os(13)), "58030", "write of MANIFEST.a", true),
        (io(SysError::NoSpace), "53100", "no space", true),
        (
            failed("sync", "")(SysError::Io),
            "58030",
            "the data directory",
            true,
        ),
        (ManifestError::Stopped, "58030", "earlier update", false),
        (ManifestError::Exhausted, "XX001", "largest sequence", false),
        // The slot is named: a page's error alone does not tell it (the
        // 1-million-seed gate run of Phase 1).
        (
            ManifestError::PageFile(PageError::NeverWritten),
            "XX001",
            "pages/main.db: the file header (slot 0): page was never written",
            true,
        ),
        (
            ManifestError::Refused {
                file: FILES[1],
                error: CopyError::Sequence,
            },
            "XX001",
            "MANIFEST.b: impossible",
            true,
        ),
    ] {
        assert_eq!(error.sqlstate().as_str(), code, "{error}");
        assert!(error.to_string().contains(text), "{error}");
        assert_eq!(error.source().is_some(), source, "{error}");
        assert!(error.hint().is_some(), "{error}");
    }
    let back = ManifestError::Backwards(anchor(2));
    assert_eq!(back.hint(), None);
    // An error that is not the device's says nothing about the copy.
    let denied = ManifestError::Io {
        operation: "open",
        file: FILES[0],
        cause: SysError::Os(13),
    };
    assert!(!denied.hint().unwrap().contains("move"));
    let foreign = ManifestError::Io {
        operation: "list",
        file: PAGES,
        cause: SysError::Foreign,
    };
    assert_eq!(foreign.hint(), SysError::Foreign.hint());
    assert!(back.to_string().contains("redo LSN"));
    assert!(Problem::Missing.to_string().contains("not exist"));
    assert!(Problem::Gap(3).to_string().contains("copy 3"));
}

/// The device drops an update and also the attempt to repair it.
/// The only good copy must not be touched.
#[test]
fn a_device_that_goes_on_dropping_writes() {
    run(&pair(1, 4, 3), |e| async move {
        let mut m = open(&e).await.unwrap();
        e.sim_disk().set_faults(DiskFaults {
            dropped_write_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        m.update(anchor(5)).await.unwrap();
        let error = m.update(anchor(6)).await.unwrap_err();
        assert_eq!(error, ManifestError::NotWritten(FILES[1]));
        assert_eq!(m.update(anchor(6)).await, Err(ManifestError::Stopped));
        assert_eq!(m.keep(), anchor(4).redo);
        assert_eq!(on_disk(&e).await, [Some(4), Some(3)]);
    });
}

/// `update` never lets the checkpoint end go down, so a newer copy
/// with a lower one contradicts the older.
#[test]
fn a_newer_copy_with_a_lower_checkpoint_end() {
    let mut older = copy(4);
    older.anchor.end = Lsn::new(older.anchor.redo.get() + 800);
    let mut newer = copy(4);
    newer.sequence = 5;
    let env = database(1, Some(older.encode()), Some(newer.encode()));
    let error = run(&env, |e| async move { open(&e).await.map(|m| m.anchor()) });
    assert!(error.is_err(), "opened with {error:?}");
}

#[derive(Clone)]
struct ForeignSubdir(SimEnv);

impl columnite_sys::rng::Rng for ForeignSubdir {
    fn next_u64(&self) -> u64 {
        self.0.next_u64()
    }
}

impl Env for ForeignSubdir {
    type Disk = Self;
    type Net = <SimEnv as Env>::Net;
    fn disk(&self) -> &Self {
        self
    }
    fn net(&self) -> &Self::Net {
        self.0.net()
    }
    fn now(&self) -> columnite_sys::time::Instant {
        self.0.now()
    }
    fn sleep(&self, d: std::time::Duration) -> impl Future<Output = ()> + 'static {
        self.0.sleep(d)
    }
    fn spawn<F>(&self, f: F) -> columnite_sys::JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        self.0.spawn(f)
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl Disk for ForeignSubdir {
    async fn create_dir(&self, p: &str) -> columnite_sys::Result<()> {
        self.0.disk().create_dir(p).await
    }
    async fn create(&self, p: &str) -> columnite_sys::Result<FileId> {
        self.0.disk().create(p).await
    }
    async fn open(&self, p: &str) -> columnite_sys::Result<FileId> {
        self.0.disk().open(p).await
    }
    async fn close(&self, f: FileId) -> columnite_sys::Result<()> {
        self.0.disk().close(f).await
    }
    async fn read_at(
        &self,
        f: FileId,
        off: u64,
        buf: AlignedBuf,
    ) -> (columnite_sys::Result<usize>, AlignedBuf) {
        self.0.disk().read_at(f, off, buf).await
    }
    async fn write_at(
        &self,
        f: FileId,
        off: u64,
        buf: AlignedBuf,
    ) -> (columnite_sys::Result<usize>, AlignedBuf) {
        self.0.disk().write_at(f, off, buf).await
    }
    async fn fsync(&self, f: FileId) -> columnite_sys::Result<()> {
        self.0.disk().fsync(f).await
    }
    async fn set_len(&self, f: FileId, len: u64) -> columnite_sys::Result<()> {
        self.0.disk().set_len(f, len).await
    }
    async fn allocate(&self, f: FileId, off: u64, len: u64) -> columnite_sys::Result<()> {
        self.0.disk().allocate(f, off, len).await
    }
    async fn len(&self, f: FileId) -> columnite_sys::Result<u64> {
        self.0.disk().len(f).await
    }
    async fn remove(&self, p: &str) -> columnite_sys::Result<()> {
        self.0.disk().remove(p).await
    }
    async fn rename(&self, from: &str, to: &str) -> columnite_sys::Result<()> {
        self.0.disk().rename(from, to).await
    }
    async fn list(&self, dir: &str) -> columnite_sys::Result<Vec<String>> {
        if dir == segment::DIRECTORY {
            return Err(SysError::Foreign);
        }
        self.0.disk().list(dir).await
    }
    async fn sync_dir(&self, dir: &str) -> columnite_sys::Result<()> {
        if dir == segment::DIRECTORY {
            return Err(SysError::Foreign);
        }
        self.0.disk().sync_dir(dir).await
    }
}

/// An empty directory where an operator prepared `wal` (or `pages`) as a
/// symbolic link or separate mount has `wal` in `list("")` while opening or
/// listing `wal` fails with `SysError::Foreign` (P1-A24). `Manifests::open`
/// must report `SysError::Foreign` with its hint, not "the manifest is missing".
#[test]
fn a_prepared_link_is_named_at_opening() {
    let env = SimEnv::new(1, SimConfig::default());
    let err = run(&env, |e| async move {
        e.disk().create_dir(segment::DIRECTORY).await.unwrap();
        let foreign = ForeignSubdir(e);
        let budget = columnite_base::memory::MemoryBudget::root(
            "t",
            columnite_base::memory::Limit::Unlimited,
        );
        let c_err = crate::create::create(foreign.clone(), G, &budget)
            .await
            .unwrap_err();
        assert_eq!(c_err.hint(), SysError::Foreign.hint(), "{c_err}");
        Manifests::open(foreign, G).await.err().unwrap()
    });
    assert_eq!(
        err.hint(),
        SysError::Foreign.hint(),
        "open reported {err:?} instead of SysError::Foreign"
    );
}

#[test]
fn the_fallback_is_made_durable_and_a_lost_write_survived() {
    // Part 1 (Q2): fallback copy 4 sits unsynced in the page cache of a killed
    // process over torn durable bytes while copy 5 is durable in `.b`. After
    // `Manifests::open` returns `Ok`, BOTH files must be durable on disk so
    // a power failure followed by bit rot in `.b` still opens from `.a`.
    for seed in 0..20 {
        let env = database(seed, Some(vec![0; MANIFEST_SIZE]), Some(copy(5).encode()));
        run(&env, |e| async move {
            let f = e.disk().open(FILES[0]).await.unwrap();
            let buf = AlignedBuf::from_slice(&copy(4).encode());
            e.disk().write_at(f, 0, buf).await.0.unwrap();
            e.disk().close(f).await.unwrap();
        });
        env.kill();
        run(&env, |e| async move {
            let m = open(&e).await.unwrap();
            assert_eq!((m.anchor(), m.keep()), (anchor(5), anchor(4).redo));
        });
        env.crash();
        assert!(env.sim_disk().corrupt(FILES[1], 100, 0));
        run(&env, |e| async move {
            let m = open(&e)
                .await
                .expect("fallback in MANIFEST.a was not fsynced");
            assert_eq!(m.anchor(), anchor(4));
        });
    }

    // Part 2 (Q3): a silent `LostWrite` on update 4 (visible to reads until
    // power failure), followed by durable update 5, segment removal below
    // `keep`, a clean reopen that sees copy 4 as fallback, and a power failure
    // that reverts `.a` to copy 2 (whose segment 2 is gone): `.b` holds durable
    // copy 5 and the database opens cleanly.
    let env = pair(7, 2, 3);
    run(&env, |e| async move {
        let mut m = open(&e).await.unwrap();
        e.sim_disk().set_faults(DiskFaults {
            lost_write_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        m.update(anchor(4)).await.unwrap();
        e.sim_disk().set_faults(DiskFaults::default());
        remove_below(&e, m.keep()).await;
        m.update(anchor(5)).await.unwrap();
        remove_below(&e, m.keep()).await;
    });
    env.kill();
    run(&env, |e| async move {
        let m = open(&e).await.unwrap();
        assert_eq!((m.anchor(), m.keep()), (anchor(5), anchor(4).redo));
        remove_below(&e, m.keep()).await;
    });
    env.crash();
    run(&env, |e| async move {
        let m = open(&e).await.unwrap();
        assert_eq!((m.anchor(), m.keep()), (anchor(5), anchor(5).redo));
        assert_eq!(m.repaired(), Some((FILES[0], &Problem::LogGone(2))));
    });
}
