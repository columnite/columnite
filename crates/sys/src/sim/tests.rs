// SPDX-License-Identifier: AGPL-3.0-only

#![allow(clippy::many_single_char_names, clippy::unused_async_trait_impl)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use super::*;
use crate::buf::{ALIGN, AlignedBuf};
use crate::contract;
use crate::{Disk, Listener, Net, Stream, SysError};

fn env(seed: u64) -> SimEnv {
    SimEnv::new(seed, SimConfig::default())
}

fn env_with(seed: u64, faults: DiskFaults) -> SimEnv {
    SimEnv::new(
        seed,
        SimConfig {
            disk_faults: faults,
            ..SimConfig::default()
        },
    )
}

fn sector(v: u8) -> AlignedBuf {
    AlignedBuf::from_slice(&[v; ALIGN])
}

async fn read_sector(d: &SimDisk, f: crate::FileId, s: u64) -> (usize, Vec<u8>) {
    let (r, b) = d
        .read_at(f, s * ALIGN as u64, AlignedBuf::zeroed(ALIGN))
        .await;
    let n = r.unwrap();
    (n, b[..n].to_vec())
}

// ---- contract suite on many seeds -------------------------------------------

#[test]
fn contract_suite_on_many_seeds() {
    let faults = DiskFaults {
        short_io_ppm: 300_000,
        ..DiskFaults::default()
    };
    for seed in 0..200 {
        let e = env_with(seed, faults.clone());
        let e2 = e.clone();
        e.block_on(async move {
            contract::file_roundtrip(e2.clone(), "a").await;
            contract::file_errors_and_namespace(e2.clone(), "b").await;
            contract::tcp_echo(e2.clone()).await;
            contract::stream_rules(e2.clone()).await;
            contract::timers(e2).await;
        })
        .unwrap();
    }
}

// ---- executor ---------------------------------------------------------------

#[test]
fn same_seed_same_trace_different_seed_different_trace() {
    let run = |seed| {
        let e = env(seed);
        let e2 = e.clone();
        e.block_on(async move {
            let mut hs = Vec::new();
            for i in 0..8u64 {
                let e3 = e2.clone();
                hs.push(e2.spawn(async move {
                    e3.sleep(Duration::from_micros(i * 3)).await;
                    i
                }));
            }
            let mut sum = 0;
            for h in hs {
                sum += h.await;
            }
            sum
        })
        .unwrap();
        (e.trace_hash(), e.trace_log(), e.trace_len(), e.steps())
    };
    let a = run(7);
    assert_eq!(a, run(7));
    assert_ne!(a.0, run(8).0);
    assert!(a.2 > 0 && a.3 > 0);
}

#[test]
fn interleavings_vary_with_seed() {
    let order = |seed| {
        let e = env(seed);
        let log = Rc::new(RefCell::new(Vec::new()));
        for i in 0..5 {
            let l = Rc::clone(&log);
            let e2 = e.clone();
            e.spawn(async move {
                e2.sleep(Duration::ZERO).await;
                l.borrow_mut().push(i);
            });
        }
        let e2 = e.clone();
        e.block_on(async move { e2.sleep(Duration::from_millis(1)).await })
            .unwrap();
        log.take()
    };
    let distinct: std::collections::BTreeSet<Vec<i32>> = (0..30).map(order).collect();
    assert!(
        distinct.len() > 3,
        "scheduler explores interleavings: {distinct:?}"
    );
}

#[test]
fn time_advances_while_busy_and_jumps_when_idle() {
    let e = env(1);
    let e2 = e.clone();
    e.block_on(async move {
        let t0 = e2.now();
        for _ in 0..10 {
            crate::sim::tests::yield_now().await;
        }
        assert!(e2.now() > t0, "time moves on every step");
        let t1 = e2.now();
        e2.sleep(Duration::from_secs(3600)).await;
        assert!(e2.now() - t1 >= Duration::from_secs(3600));
    })
    .unwrap();
}

/// Yields once to the scheduler.
pub(crate) async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            std::task::Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    })
    .await;
}

#[test]
fn deadlock_and_step_limit() {
    let e = env(1);
    assert_eq!(
        e.block_on(std::future::pending::<()>()),
        Err(SimError::Deadlock)
    );

    let e = SimEnv::new(
        1,
        SimConfig {
            max_steps: 50,
            ..SimConfig::default()
        },
    );
    let r = e.block_on(async {
        loop {
            yield_now().await;
        }
    });
    assert_eq!(r, Err(SimError::StepLimit(50)));
}

#[test]
fn background_tasks_outlive_block_on() {
    let e = env(3);
    let hits = Rc::new(Cell::new(0));
    let h = Rc::clone(&hits);
    let e2 = e.clone();
    let bg = e.spawn(async move {
        e2.sleep(Duration::from_millis(10)).await;
        h.set(h.get() + 1);
        5
    });
    let e3 = e.clone();
    e.block_on(async move { e3.sleep(Duration::from_millis(1)).await })
        .unwrap();
    assert_eq!(hits.get(), 0);
    assert!(!bg.is_finished());
    assert_eq!(e.block_on(bg).unwrap(), 5);
    assert_eq!(hits.get(), 1);
}

#[test]
#[should_panic(expected = "re-entered")]
fn block_on_inside_a_task_panics() {
    let e = env(1);
    let e2 = e.clone();
    let _ = e.block_on(async move {
        let _ = e2.block_on(async {});
    });
}

#[test]
fn crash_kills_tasks_and_listeners() {
    let e = env(4);
    let e2 = e.clone();
    let addr = e
        .block_on(async move {
            let l = e2.net().listen("127.0.0.1:5432").await.unwrap();
            let addr = l.local_addr();
            e2.spawn(async move {
                let _ = l.accept().await;
            });
            addr
        })
        .unwrap();
    e.crash();
    let e2 = e.clone();
    let r = e
        .block_on(async move { e2.net().connect(&addr).await.err() })
        .unwrap();
    assert_eq!(r, Some(SysError::ConnectionRefused));
}

// ---- disk: durability and crash model ----------------------------------------

#[test]
fn fsynced_data_and_synced_names_survive_crash() {
    for seed in 0..300 {
        let e = env(seed);
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let f = d.create("wal").await.unwrap();
            let (r, _) = d.write_at(f, 0, sector(1)).await;
            assert_eq!(r.unwrap(), ALIGN);
            d.fsync(f).await.unwrap();
            d.sync_dir("").await.unwrap();
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.sim_disk();
            let f = d.open("wal").await.unwrap();
            assert_eq!(d.len(f).await.unwrap(), ALIGN as u64);
            assert_eq!(read_sector(d, f, 0).await, (ALIGN, vec![1; ALIGN]));
        })
        .unwrap();
    }
}

#[test]
fn unsynced_versions_and_lengths_follow_the_model() {
    let faults = DiskFaults {
        torn_ppm: 200_000,
        ..DiskFaults::default()
    };
    let mut outcomes = std::collections::BTreeSet::new();
    let mut lengths = std::collections::BTreeSet::new();
    for seed in 0..400 {
        let e = env_with(seed, faults.clone());
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let f = d.create("f").await.unwrap();
            d.sync_dir("").await.unwrap();
            let _ = d.write_at(f, 0, sector(1)).await;
            d.fsync(f).await.unwrap();
            // Two unsynced versions of sector 0 and a new sector 1.
            let _ = d.write_at(f, 0, sector(2)).await;
            let _ = d.write_at(f, 0, sector(3)).await;
            let _ = d.write_at(f, ALIGN as u64, sector(9)).await;
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.sim_disk();
            let f = d.open("f").await.unwrap();
            let len = d.len(f).await.unwrap();
            assert!(
                (ALIGN as u64..=2 * ALIGN as u64).contains(&len),
                "len {len}"
            );
            let (n, s0) = read_sector(d, f, 0).await;
            assert_eq!(n, ALIGN);
            // Every 512-byte unit holds one of the versions 1, 2, 3.
            for unit in s0.chunks(512) {
                assert!(
                    unit.iter().all(|&b| b == unit[0]) && [1, 2, 3].contains(&unit[0]),
                    "{unit:?}"
                );
            }
            let torn = s0.chunks(512).any(|u| u[0] != s0[0]);
            let (_, s1) = read_sector(d, f, 1).await;
            for unit in s1.chunks(512) {
                assert!(
                    unit.iter().all(|&b| b == unit[0]) && [0, 9].contains(&unit[0]),
                    "{unit:?}"
                );
            }
            (if torn { 0 } else { s0[0] }, len)
        })
        .map(|(v, len)| {
            outcomes.insert(v);
            lengths.insert(len);
        })
        .unwrap();
    }
    assert_eq!(
        outcomes,
        [0, 1, 2, 3].into(),
        "every version, and torn mixes, are reachable"
    );
    assert!(
        lengths.len() >= 2,
        "length is chosen independently: {lengths:?}"
    );
}

#[test]
fn unsynced_creation_may_vanish_and_journal_prefix_is_kept() {
    let mut seen = std::collections::BTreeSet::new();
    for seed in 0..200 {
        let e = env(seed);
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            d.create_dir("dir").await.unwrap();
            let f = d.create("dir/a").await.unwrap();
            d.close(f).await.unwrap();
            d.rename("dir/a", "dir/b").await.unwrap();
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        let names = e
            .block_on(async move {
                let d = e2.disk();
                match d.list("dir").await {
                    Ok(v) => v.join(","),
                    Err(SysError::NotFound) => "-".to_owned(),
                    Err(err) => panic!("{err}"),
                }
            })
            .unwrap();
        // Ordered journal: never "b" without "dir", never both "a" and "b".
        assert!(["-", "", "a", "b"].contains(&names.as_str()), "{names}");
        seen.insert(names);
    }
    assert_eq!(seen.len(), 4, "{seen:?}");
}

#[test]
fn write_in_flight_at_crash_point_may_or_may_not_land() {
    let mut seen = std::collections::BTreeSet::new();
    for seed in 0..100 {
        let faults = DiskFaults {
            crash_after_io: Some(6),
            ..DiskFaults::default()
        };
        let e = env_with(seed, faults);
        let e2 = e.clone();
        let errs = e
            .block_on(async move {
                let d = e2.disk();
                let f = d.create("f").await.unwrap(); // io 1
                d.sync_dir("").await.unwrap(); // io 2
                let (r, _) = d.write_at(f, 0, sector(1)).await; // io 3
                r.unwrap();
                d.fsync(f).await.unwrap(); // io 4
                // The write (io 5) is usually still in flight when io 6 crashes.
                let e3 = e2.clone();
                let w =
                    e2.spawn(async move { e3.disk().write_at(f, ALIGN as u64, sector(2)).await.0 });
                yield_now().await;
                let crash = d.fsync(f).await; // io 6
                (w.await, crash)
            })
            .unwrap();
        assert!(
            errs.0.is_err() || errs.1.is_err(),
            "the crash point is reached: {errs:?}"
        );
        assert!(e.sim_disk().has_crashed());
        e.crash();
        assert!(!e.sim_disk().has_crashed());
        let e2 = e.clone();
        let s1 = e
            .block_on(async move {
                let d = e2.sim_disk();
                let f = d.open("f").await.unwrap();
                assert_eq!(read_sector(d, f, 0).await.1, vec![1; ALIGN]);
                read_sector(d, f, 1).await.1.first().copied()
            })
            .unwrap();
        seen.insert(s1);
    }
    assert!(seen.contains(&None) || seen.contains(&Some(0)));
    assert!(seen.contains(&Some(2)), "{seen:?}");
}

#[test]
fn crashed_disk_rejects_everything_until_restart() {
    let e = env_with(
        1,
        DiskFaults {
            crash_after_io: Some(1),
            ..DiskFaults::default()
        },
    );
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        assert_eq!(d.create_dir("x").await, Err(SysError::Crashed));
        assert_eq!(d.create("x").await, Err(SysError::Crashed));
        assert_eq!(d.sync_dir("").await, Err(SysError::Crashed));
        assert_eq!(d.remove("x").await, Err(SysError::Crashed));
        assert_eq!(d.rename("x", "y").await, Err(SysError::Crashed));
    })
    .unwrap();
    assert!(e.sim_disk().io_count() >= 5);
    e.crash();
    let e2 = e.clone();
    e.block_on(async move { e2.disk().create("x").await.unwrap() })
        .unwrap();
}

#[test]
fn every_op_kind_reports_the_crash() {
    // Crash at the 3rd I/O for each operation kind that counts as I/O.
    for kind in 0..6 {
        let e = env_with(
            kind,
            DiskFaults {
                crash_after_io: Some(3),
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        let r = e
            .block_on(async move {
                let d = e2.disk();
                let f = d.create("f").await.unwrap();
                let _ = d.write_at(f, 0, sector(1)).await;
                match kind {
                    0 => d
                        .read_at(f, 0, AlignedBuf::zeroed(ALIGN))
                        .await
                        .0
                        .map(|_| ()),
                    1 => d.write_at(f, 0, sector(2)).await.0.map(|_| ()),
                    2 => d.fsync(f).await,
                    3 => d.set_len(f, 0).await,
                    4 => d.allocate(f, 0, 10).await,
                    _ => d.sync_dir("").await,
                }
            })
            .unwrap();
        assert_eq!(r, Err(SysError::Crashed), "kind {kind}");
    }
}

#[test]
fn crash_during_latency_reports_crashed() {
    // Arm the crash while operations sleep in their latency window.
    for kind in 0..7u64 {
        let e = env(kind);
        let e2 = e.clone();
        let r = e
            .block_on(async move {
                let d = e2.sim_disk().clone();
                d.create_dir("d").await.unwrap();
                let f = d.create("d/f").await.unwrap();
                let _ = d.write_at(f, 0, sector(1)).await;
                let d2 = d.clone();
                let op = e2.spawn(async move {
                    match kind {
                        0 => d2
                            .read_at(f, 0, AlignedBuf::zeroed(ALIGN))
                            .await
                            .0
                            .map(|_| ()),
                        1 => d2.write_at(f, ALIGN as u64, sector(2)).await.0.map(|_| ()),
                        2 => d2.fsync(f).await,
                        3 => d2.set_len(f, 0).await,
                        4 => d2.allocate(f, 0, 10).await,
                        5 => d2.create("d/g").await.map(|_| ()),
                        _ => d2.sync_dir("d").await,
                    }
                });
                // Let the operation start, then hit the crash point.
                yield_now().await;
                d.set_faults(DiskFaults {
                    crash_after_io: Some(d.io_count() + 1),
                    ..DiskFaults::default()
                });
                let _ = d.read_at(f, 0, AlignedBuf::zeroed(ALIGN)).await;
                op.await
            })
            .unwrap();
        // Either the op finished before the crash point or it reports it.
        assert!(
            r.is_ok() || r == Err(SysError::Crashed),
            "kind {kind}: {r:?}"
        );
        e.crash();
    }
}

#[test]
fn fsync_failure_has_errseq_semantics() {
    let (mut lost, mut torn) = (0, 0);
    for seed in 0..100 {
        let e = env_with(
            seed,
            DiskFaults {
                fsync_error_ppm: 1_000_000,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.sim_disk();
            let f = d.create("f").await.unwrap();
            d.sync_dir("").await.unwrap();
            let _ = d.write_at(f, 0, sector(5)).await;
            assert_eq!(d.fsync(f).await, Err(SysError::Io));
            // Data stays readable before a crash.
            assert_eq!(read_sector(d, f, 0).await.1, vec![5; ALIGN]);
            d.set_faults(DiskFaults::default());
            // The next fsync reports success although the data may be gone.
            d.fsync(f).await.unwrap();
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        let (_, data) = e
            .block_on(async move {
                let d = e2.sim_disk();
                let f = d.open("f").await.unwrap();
                read_sector(d, f, 0).await
            })
            .unwrap();
        // The size may persist while the data does not: lost bytes read as
        // zero, in whole units of a tear.
        for unit in data.chunks(512) {
            assert!(unit.iter().all(|&b| b == 0) || unit.iter().all(|&b| b == 5));
        }
        lost += usize::from(data != vec![5; ALIGN]);
        torn += usize::from(data.contains(&0) && data.contains(&5));
    }
    assert!(lost > 0, "a failed fsync can silently lose data");
    assert!(torn > 0, "a failed fsync can tear a sector");
}

#[test]
fn injected_io_errors_and_short_ops() {
    let e = env_with(
        2,
        DiskFaults {
            io_error_ppm: 1_000_000,
            ..DiskFaults::default()
        },
    );
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let f = d.create("f").await.unwrap();
        assert_eq!(d.write_at(f, 0, sector(1)).await.0, Err(SysError::Io));
        assert_eq!(
            d.read_at(f, 0, AlignedBuf::zeroed(ALIGN)).await.0,
            Err(SysError::Io)
        );
        assert_eq!(e2.sim_disk().io_errors(), 2);
    })
    .unwrap();

    let e = env_with(
        2,
        DiskFaults {
            short_io_ppm: 1_000_000,
            ..DiskFaults::default()
        },
    );
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let f = d.create("f").await.unwrap();
        let (r, _) = d.write_at(f, 0, AlignedBuf::zeroed(8 * ALIGN)).await;
        let n = r.unwrap();
        assert!(n < 8 * ALIGN && n % ALIGN == 0 && n > 0);
        // A single-sector op is never short.
        assert_eq!(d.write_at(f, 0, sector(1)).await.0, Ok(ALIGN));
    })
    .unwrap();
}

#[test]
#[should_panic(expected = "overlapping in-flight")]
fn overlapping_in_flight_writes_panic() {
    let e = env(1);
    let e2 = e.clone();
    let _ = e.block_on(async move {
        let d = e2.sim_disk().clone();
        let f = d.create("f").await.unwrap();
        let d2 = d.clone();
        let a = e2.spawn(async move { d2.write_at(f, 0, sector(1)).await.0 });
        let _ = d.write_at(f, 0, sector(2)).await;
        let _ = a.await;
    });
}

#[test]
fn concurrent_reads_are_allowed() {
    let e = env(1);
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.sim_disk().clone();
        let f = d.create("f").await.unwrap();
        let _ = d.write_at(f, 0, sector(4)).await;
        let d2 = d.clone();
        let a = e2.spawn(async move { d2.read_at(f, 0, AlignedBuf::zeroed(ALIGN)).await.0 });
        assert_eq!(
            d.read_at(f, 0, AlignedBuf::zeroed(ALIGN)).await.0,
            Ok(ALIGN)
        );
        assert_eq!(a.await, Ok(ALIGN));
    })
    .unwrap();
}

#[test]
#[should_panic(expected = "write_at future dropped")]
fn dropping_an_in_flight_write_panics() {
    let e = env(1);
    let e2 = e.clone();
    let _ = e.block_on(async move {
        let d = e2.disk();
        let f = d.create("f").await.unwrap();
        let mut w = Box::pin(d.write_at(f, 0, sector(1)));
        // Poll once so it is in flight, then drop it.
        let waker = std::task::Waker::noop();
        let _ = w.as_mut().poll(&mut std::task::Context::from_waker(waker));
        drop(w);
    });
}

#[test]
fn crash_may_drop_in_flight_futures() {
    let e = env(1);
    let e2 = e.clone();
    let _ = e.block_on(async move {
        let d = e2.disk().clone();
        let f = d.create("f").await.unwrap();
        e2.spawn(async move {
            let _ = d.write_at(f, 0, sector(1)).await;
        });
        yield_now().await;
    });
    e.crash(); // must not panic
}

#[test]
fn handles_and_paths() {
    let e = env(1);
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        d.create_dir("d").await.unwrap();
        let f = d.create("d/f").await.unwrap();
        assert!(matches!(d.open("d").await, Err(SysError::InvalidInput(_))));
        assert!(matches!(
            d.remove("d").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.rename("d", "e").await,
            Err(SysError::InvalidInput(_))
        ));
        d.create_dir("d/sub").await.unwrap();
        assert!(matches!(
            d.rename("d/f", "d/sub").await,
            Err(SysError::InvalidInput(_))
        ));
        assert_eq!(d.rename("d/f", "nope/f").await, Err(SysError::NotFound));
        assert!(matches!(
            d.create("d/f/x").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.list("d/f").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.list("/abs").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.sync_dir("../x").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(d.create("").await, Err(SysError::InvalidInput(_))));
        assert!(matches!(
            d.create_dir("a//b").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(d.open("..").await, Err(SysError::InvalidInput(_))));
        assert!(matches!(
            d.remove("/x").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.rename("x", "/y").await,
            Err(SysError::InvalidInput(_))
        ));
        assert!(matches!(
            d.rename("/x", "y").await,
            Err(SysError::InvalidInput(_))
        ));
        assert_eq!(d.list("").await.unwrap(), vec!["d".to_owned()]);
        assert_eq!(
            d.list("d").await.unwrap(),
            vec!["f".to_owned(), "sub".to_owned()]
        );
        d.sync_dir("d").await.unwrap();
        assert!(matches!(
            d.allocate(f, u64::MAX, 2).await,
            Err(SysError::InvalidInput(_))
        ));
        d.close(f).await.unwrap();
        let bad = f;
        assert_eq!(d.len(bad).await, Err(SysError::BadHandle));
        assert_eq!(d.fsync(bad).await, Err(SysError::BadHandle));
        assert_eq!(d.set_len(bad, 0).await, Err(SysError::BadHandle));
        assert_eq!(d.allocate(bad, 0, 1).await, Err(SysError::BadHandle));
        assert_eq!(
            d.read_at(bad, 0, AlignedBuf::zeroed(ALIGN)).await.0,
            Err(SysError::BadHandle)
        );
        assert_eq!(
            d.write_at(bad, 0, sector(0)).await.0,
            Err(SysError::BadHandle)
        );
    })
    .unwrap();
}

#[test]
fn handles_do_not_survive_a_crash() {
    let e = env(1);
    let e2 = e.clone();
    let f = e
        .block_on(async move {
            let f = e2.disk().create("f").await.unwrap();
            e2.disk().sync_dir("").await.unwrap();
            f
        })
        .unwrap();
    e.crash();
    let e2 = e.clone();
    e.block_on(async move { assert_eq!(e2.disk().len(f).await, Err(SysError::BadHandle)) })
        .unwrap();
}

#[test]
fn bit_rot_helper() {
    let e = env(1);
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.sim_disk();
        let f = d.create("f").await.unwrap();
        let _ = d.write_at(f, 0, sector(0)).await;
        d.fsync(f).await.unwrap();
        assert!(d.corrupt("f", 10, 3));
        assert!(!d.corrupt("f", 10 * ALIGN as u64, 0), "no such sector");
        assert!(!d.corrupt("missing", 0, 0));
        assert_eq!(read_sector(d, f, 0).await.1[10], 8);
    })
    .unwrap();
}

#[test]
fn contents_are_what_reads_return() {
    let e = env(1);
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.sim_disk();
        let f = d.create("f").await.unwrap();
        assert_eq!(d.contents("f"), Some(Vec::new()));
        let _ = d.write_at(f, ALIGN as u64, sector(7)).await;
        d.set_len(f, ALIGN as u64 + 100).await.unwrap();
        let all = d.contents("f").unwrap();
        assert_eq!(all.len(), ALIGN + 100);
        assert!(
            all[..ALIGN].iter().all(|&b| b == 0),
            "a hole reads as zeros"
        );
        assert_eq!(&all[ALIGN..], &read_sector(d, f, 1).await.1[..100]);
        assert_eq!(d.contents("missing"), None);
        d.create_dir("dir").await.unwrap();
        assert_eq!(d.contents("dir"), None);
    })
    .unwrap();
}

// ---- network -------------------------------------------------------------------

#[test]
fn net_edge_cases() {
    let e = env(5);
    let e2 = e.clone();
    e.block_on(async move {
        let n = e2.net();
        let l = n.listen("127.0.0.1:7000").await.unwrap();
        assert_eq!(l.local_addr(), "127.0.0.1:7000");
        assert!(matches!(
            n.listen("127.0.0.1:7000").await,
            Err(SysError::AddressInUse)
        ));
        let c = n.connect("127.0.0.1:7000").await.unwrap();
        let s = l.accept().await.unwrap();
        assert_eq!(c.write(Vec::new()).await.0, Ok(0));
        drop(s);
        // Peer gone: reads see end of stream, writes are reset.
        assert_eq!(c.read(vec![0; 8]).await.0, Ok(0));
        assert_eq!(c.write(vec![1]).await.0, Err(SysError::ConnectionReset));
        assert_eq!(c.write_all(b"x").await, Err(SysError::ConnectionReset));
        drop(l);
        assert!(matches!(
            n.connect("127.0.0.1:7000").await,
            Err(SysError::ConnectionRefused)
        ));
        let l2 = n.listen("127.0.0.1:7000").await.unwrap();
        drop(l2);
    })
    .unwrap();
}

#[test]
fn reader_wakes_when_writer_closes() {
    let e = env(6);
    let e2 = e.clone();
    e.block_on(async move {
        let n = e2.net();
        let l = n.listen("127.0.0.1:0").await.unwrap();
        let c = n.connect(&l.local_addr()).await.unwrap();
        let s = l.accept().await.unwrap();
        let reader = e2.spawn(async move { s.read(vec![0; 4]).await.0 });
        yield_now().await;
        drop(c);
        assert_eq!(reader.await, Ok(0));
    })
    .unwrap();
}

#[test]
fn write_all_reports_zero_length_writes() {
    struct Zero;
    impl Stream for Zero {
        async fn read(&self, buf: Vec<u8>) -> (crate::Result<usize>, Vec<u8>) {
            (Ok(0), buf)
        }
        async fn write(&self, buf: Vec<u8>) -> (crate::Result<usize>, Vec<u8>) {
            (Ok(0), buf)
        }
    }
    let e = env(1);
    let r = e.block_on(async {
        assert_eq!(Zero.read(vec![]).await.0, Ok(0));
        Zero.write_all(b"abc").await
    });
    assert_eq!(r.unwrap(), Err(SysError::ConnectionReset));
}

#[test]
fn rng_is_the_workload_stream() {
    let a = env(11);
    let b = env(11);
    assert_eq!(a.next_u64(), b.next_u64());
    assert!(a.below(10) < 10);
    assert_eq!(SimConfig::default().max_steps, 10_000_000);
}

#[test]
fn concurrent_sync_dirs_commit_the_journal_once() {
    for seed in 0..50 {
        let e = env(seed);
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.sim_disk().clone();
            d.create_dir("d").await.unwrap();
            let syncs: Vec<_> = (0..4)
                .map(|i| {
                    let d = d.clone();
                    e2.spawn(async move {
                        let f = d.create(&format!("d/{i}")).await.unwrap();
                        d.sync_dir("d").await.unwrap();
                        f
                    })
                })
                .collect();
            for s in syncs {
                s.await;
            }
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        let names = e
            .block_on(async move { e2.disk().list("d").await.unwrap() })
            .unwrap();
        assert_eq!(names, ["0", "1", "2", "3"], "every synced name survives");
    }
}

// ---- Phase 1 faults (P1-D12) --------------------------------------------------

/// Writes `v` to sector 0 of a new synced file `f`, fsyncs, crashes and
/// returns what sector 0 holds after the restart.
fn write_sync_crash(e: &SimEnv, v: u8) -> Vec<u8> {
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let f = d.create("f").await.unwrap();
        d.fsync(f).await.unwrap();
        d.sync_dir("").await.unwrap();
        let (r, _) = d.write_at(f, 0, sector(v)).await;
        r.unwrap();
        d.fsync(f).await.unwrap();
        // Visible until the crash, whatever the device does.
        assert_eq!(read_sector(d, f, 0).await.1, vec![v; ALIGN]);
    })
    .unwrap();
    e.crash();
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let f = d.open("f").await.unwrap();
        read_sector(d, f, 0).await.1
    })
    .unwrap()
}

#[test]
fn lost_write_survives_fsync_but_not_a_crash() {
    let e = env_with(
        1,
        DiskFaults {
            lost_write_ppm: 1_000_000,
            ..DiskFaults::default()
        },
    );
    let after = write_sync_crash(&e, 7);
    // The file's durable length covers the sector, but its data never landed.
    assert_eq!(after, vec![0; ALIGN]);
    let inj = e.sim_disk().injected();
    assert_eq!(inj.len(), 1);
    assert_eq!(
        inj[0],
        InjectedFault {
            kind: FaultKind::LostWrite,
            path: Some("f".into()),
            sector: 0,
            sectors: 1,
            landed: None,
            landed_in: None,
        }
    );
}

#[test]
fn misdirected_write_lands_elsewhere() {
    let mut seen = false;
    for seed in 0..50 {
        let e = env_with(
            seed,
            DiskFaults {
                misdirected_write_ppm: 1_000_000,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        let (intended, other) = e
            .block_on(async move {
                let d = e2.disk();
                let f = d.create("f").await.unwrap();
                // Grow the file to four sectors first; the fault is armed for
                // these writes too, so look only at the last one.
                let (r, _) = d.write_at(f, 0, AlignedBuf::zeroed(4 * ALIGN)).await;
                r.unwrap();
                let before = e2.sim_disk().injected().len();
                let (r, _) = d.write_at(f, 2 * ALIGN as u64, sector(9)).await;
                r.unwrap();
                let inj = e2.sim_disk().injected();
                let mut other = None;
                if inj.len() > before {
                    for s in 0..d.len(f).await.unwrap() / ALIGN as u64 {
                        if s != 2 && read_sector(d, f, s).await.1 == vec![9; ALIGN] {
                            other = Some(s);
                        }
                    }
                }
                (read_sector(d, f, 2).await.1, other)
            })
            .unwrap();
        if let Some(s) = other {
            assert_ne!(s, 2);
            assert_ne!(intended, vec![9; ALIGN]);
            assert_eq!(
                e.sim_disk().injected().pop(),
                Some(InjectedFault {
                    kind: FaultKind::MisdirectedWrite,
                    path: Some("f".into()),
                    sector: 2,
                    sectors: 1,
                    landed: Some(s),
                    landed_in: None,
                })
            );
            seen = true;
        }
    }
    assert!(seen);
}

/// Reading back finds it, unlike a lost write.
#[test]
fn dropped_write_is_visible_at_once() {
    let e = env_with(1, DiskFaults::default());
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let f = d.create("f").await.unwrap();
        d.write_at(f, 0, sector(1)).await.0.unwrap();
        e2.sim_disk().set_faults(DiskFaults {
            dropped_write_ppm: 1_000_000,
            ..DiskFaults::default()
        });
        assert_eq!(d.write_at(f, 0, sector(2)).await.0, Ok(ALIGN));
        assert_eq!(d.write_at(f, ALIGN as u64, sector(2)).await.0, Ok(ALIGN));
        d.fsync(f).await.unwrap();
        assert_eq!(d.len(f).await, Ok(2 * ALIGN as u64));
        assert_eq!(read_sector(d, f, 0).await.1, vec![1; ALIGN]);
        assert_eq!(read_sector(d, f, 1).await.1, vec![0; ALIGN]);
    })
    .unwrap();
    let kinds: Vec<_> = e.sim_disk().injected().iter().map(|f| f.kind).collect();
    assert_eq!(kinds, [FaultKind::DroppedWrite; 2]);
}

/// The third write of `a` after arming lands in `b`. It is durable with the
/// `fsync` of `a`, and open to any fate before that.
#[test]
fn a_write_can_land_in_another_file() {
    let mut fates = std::collections::BTreeSet::new();
    for seed in 0..60 {
        let synced = seed % 2 == 0;
        let e = env_with(seed, DiskFaults::default());
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let a = d.create("a").await.unwrap();
            let b = d.create("b").await.unwrap();
            d.write_at(a, 0, sector(1)).await.0.unwrap();
            d.write_at(b, 0, sector(2)).await.0.unwrap();
            d.fsync(a).await.unwrap();
            d.fsync(b).await.unwrap();
            d.sync_dir("").await.unwrap();
            e2.sim_disk().misdirect_write("a", "b", 2);
            d.write_at(b, 0, sector(3)).await.0.unwrap();
            d.fsync(b).await.unwrap();
            d.write_at(a, 0, sector(9)).await.0.unwrap();
            d.write_at(a, 0, sector(4)).await.0.unwrap();
            // The second sector would lie beyond the end of `b`.
            let two = AlignedBuf::from_slice(&[5; 2 * ALIGN]);
            assert_eq!(d.write_at(a, 0, two).await.0, Ok(2 * ALIGN));
            assert_eq!(read_sector(d, a, 0).await.1, vec![4; ALIGN]);
            assert_eq!(read_sector(d, a, 1).await.1, vec![0; ALIGN]);
            assert_eq!(read_sector(d, b, 0).await.1, vec![5; ALIGN]);
            assert_eq!(d.len(b).await, Ok(ALIGN as u64));
            d.set_len(b, 2 * ALIGN as u64).await.unwrap();
            assert_eq!(read_sector(d, b, 1).await.1, vec![0; ALIGN]);
            if synced {
                d.fsync(a).await.unwrap();
            }
        })
        .unwrap();
        assert_eq!(
            e.sim_disk().injected(),
            [InjectedFault {
                kind: FaultKind::MisdirectedWrite,
                path: Some("a".into()),
                sector: 0,
                sectors: 2,
                landed: Some(0),
                landed_in: Some("b".into()),
            }]
        );
        e.crash();
        let e2 = e.clone();
        let (a, b) = e
            .block_on(async move {
                let d = e2.disk();
                let a = d.open("a").await.unwrap();
                let b = d.open("b").await.unwrap();
                // It happens once.
                d.write_at(a, ALIGN as u64, sector(6)).await.0.unwrap();
                assert_eq!(read_sector(d, a, 1).await.1, vec![6; ALIGN]);
                (
                    read_sector(d, a, 0).await.1[0],
                    read_sector(d, b, 0).await.1[0],
                )
            })
            .unwrap();
        if synced {
            assert_eq!((a, b), (4, 5));
        } else {
            fates.insert(b);
        }
    }
    assert_eq!(fates.into_iter().collect::<Vec<_>>(), [3, 5]);
}

/// The `fsync` of `a` makes what it put into `b` durable, and nothing else
/// of `b`: neither a write that completed meanwhile, nor one after a crash.
#[test]
fn a_stray_write_does_not_sync_the_other_file() {
    for crash_between in [false, true] {
        let mut fates = std::collections::BTreeSet::new();
        for seed in 0..100 {
            let e = env_with(seed, DiskFaults::default());
            let e2 = e.clone();
            e.block_on(async move {
                let d = e2.disk();
                let a = d.create("a").await.unwrap();
                let b = d.create("b").await.unwrap();
                for f in [a, b] {
                    d.write_at(f, 0, sector(1)).await.0.unwrap();
                    d.fsync(f).await.unwrap();
                }
                d.sync_dir("").await.unwrap();
                for byte in [2, 3] {
                    e2.sim_disk().misdirect_write("a", "b", 0);
                    d.write_at(a, 0, sector(byte)).await.0.unwrap();
                }
            })
            .unwrap();
            if crash_between {
                e.crash();
            }
            let e2 = e.clone();
            let write_first = e
                .block_on(async move {
                    let d = e2.disk();
                    let a = d.open("a").await.unwrap();
                    let b = d.open("b").await.unwrap();
                    if crash_between {
                        d.write_at(b, 0, sector(4)).await.0.unwrap();
                        d.fsync(a).await.unwrap();
                        return true;
                    }
                    let e3 = e2.clone();
                    let write = e2.spawn(async move {
                        e3.disk().write_at(b, 0, sector(4)).await.0.unwrap();
                        e3.now()
                    });
                    d.fsync(a).await.unwrap();
                    let synced = e2.now();
                    write.await < synced
                })
                .unwrap();
            e.crash();
            let e2 = e.clone();
            let b = e
                .block_on(async move {
                    let d = e2.disk();
                    let b = d.open("b").await.unwrap();
                    read_sector(d, b, 0).await.1[0]
                })
                .unwrap();
            if write_first {
                fates.insert(b);
            }
        }
        // Not durable: some crashes lose it.
        let want: &[u8] = if crash_between {
            &[1, 2, 3, 4]
        } else {
            &[3, 4]
        };
        assert_eq!(fates.into_iter().collect::<Vec<_>>(), want);
    }
}

#[test]
fn bit_rot_flips_one_durable_bit_at_a_crash() {
    let e = env_with(
        3,
        DiskFaults {
            bit_rot_ppm: 1_000_000,
            ..DiskFaults::default()
        },
    );
    let after = write_sync_crash(&e, 0);
    let flipped: u32 = after.iter().map(|b| b.count_ones()).sum();
    assert_eq!(flipped, 1);
    let inj = e.sim_disk().injected();
    assert_eq!(inj.len(), 1);
    assert_eq!(inj[0].kind, FaultKind::BitRot);
    // No durable data, no rot.
    let e = env_with(
        3,
        DiskFaults {
            bit_rot_ppm: 1_000_000,
            ..DiskFaults::default()
        },
    );
    e.crash();
    assert!(e.sim_disk().injected().is_empty());
}

#[test]
fn capacity_refuses_growth() {
    let e = env_with(
        4,
        DiskFaults {
            capacity: Some(2 * ALIGN as u64),
            ..DiskFaults::default()
        },
    );
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let f = d.create("f").await.unwrap();
        let (r, _) = d.write_at(f, 0, sector(1)).await;
        r.unwrap();
        // Overwriting inside the file needs no space.
        let (r, _) = d.write_at(f, 0, sector(2)).await;
        r.unwrap();
        let (r, _) = d.write_at(f, 2 * ALIGN as u64, sector(3)).await;
        assert_eq!(r, Err(SysError::NoSpace));
        assert_eq!(
            d.allocate(f, 0, 3 * ALIGN as u64).await,
            Err(SysError::NoSpace)
        );
        assert_eq!(d.set_len(f, 3 * ALIGN as u64).await, Err(SysError::NoSpace));
        d.allocate(f, 0, 2 * ALIGN as u64).await.unwrap();
        d.set_len(f, ALIGN as u64).await.unwrap();
        // Space counts every file.
        let g = d.create("g").await.unwrap();
        d.set_len(g, ALIGN as u64).await.unwrap();
        assert_eq!(d.set_len(g, 2 * ALIGN as u64).await, Err(SysError::NoSpace));
    })
    .unwrap();
    let inj = e.sim_disk().injected();
    assert_eq!(inj.len(), 4);
    assert!(inj.iter().all(|f| f.kind == FaultKind::DiskFull));
}

#[test]
fn slow_io_takes_longer() {
    let elapsed = |ppm| {
        let e = env_with(
            5,
            DiskFaults {
                slow_io_ppm: ppm,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let start = e2.now();
            let f = d.create("f").await.unwrap();
            for _ in 0..20 {
                let (r, _) = d.write_at(f, 0, sector(1)).await;
                r.unwrap();
            }
            e2.now().saturating_since(start)
        })
        .unwrap()
    };
    let slow = elapsed(1_000_000);
    let normal = elapsed(0);
    assert!(slow > normal * 10, "{slow:?} vs {normal:?}");
    assert!(slow >= Duration::from_millis(40));
}

#[test]
fn strict_dir_sync_commits_only_that_directory() {
    for seed in 0..100 {
        let e = env_with(
            seed,
            DiskFaults {
                strict_dir_sync: true,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            d.create_dir("wal").await.unwrap();
            d.create_dir("pages").await.unwrap();
            d.sync_dir("").await.unwrap();
            let f = d.create("wal/1").await.unwrap();
            d.close(f).await.unwrap();
            let f = d.create("pages/main").await.unwrap();
            d.close(f).await.unwrap();
            d.rename("wal/1", "wal/2").await.unwrap();
            d.sync_dir("wal").await.unwrap();
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        let (wal, pages) = e
            .block_on(async move {
                let d = e2.disk();
                (d.list("wal").await.unwrap(), d.list("pages").await.unwrap())
            })
            .unwrap();
        // `wal` was synced: its creation and rename are durable.
        assert_eq!(wal, vec!["2".to_owned()]);
        // `pages/main` was never synced and may vanish.
        assert!(pages.is_empty() || pages == vec!["main".to_owned()]);
    }
}

#[test]
fn strict_cross_directory_rename_survives_both_syncs() {
    for seed in 0..100 {
        let e = env_with(
            seed,
            DiskFaults {
                strict_dir_sync: true,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            d.create_dir("a").await.unwrap();
            d.create_dir("b").await.unwrap();
            d.sync_dir("").await.unwrap();
            let f = d.create("a/tmp").await.unwrap();
            d.close(f).await.unwrap();
            d.rename("a/tmp", "b/final").await.unwrap();
            d.sync_dir("b").await.unwrap();
            d.sync_dir("a").await.unwrap();
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        let (a, b) = e
            .block_on(async move {
                let d = e2.disk();
                (d.list("a").await.unwrap(), d.list("b").await.unwrap())
            })
            .unwrap();
        assert!(a.is_empty(), "seed {seed}: {a:?}");
        assert_eq!(b, vec!["final".to_owned()], "seed {seed}");
    }
}

#[test]
fn strict_sync_does_not_orphan_entries_of_unsynced_directories() {
    for seed in 0..100 {
        let e = env_with(
            seed,
            DiskFaults {
                strict_dir_sync: true,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            d.create_dir("d").await.unwrap();
            let f = d.create("d/f").await.unwrap();
            d.close(f).await.unwrap();
            d.sync_dir("d").await.unwrap(); // the parent "" is never synced
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let root = d.list("").await.unwrap();
            if d.open("d/f").await.is_ok() {
                assert_eq!(root, vec!["d".to_owned()], "seed {seed}");
            }
        })
        .unwrap();
    }
}

#[test]
fn removed_files_free_space_and_in_flight_writes_hold_it() {
    let faults = DiskFaults {
        capacity: Some(2 * ALIGN as u64),
        ..DiskFaults::default()
    };
    let e = env_with(6, faults.clone());
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let a = d.create("a").await.unwrap();
        let (r, _) = d.write_at(a, 0, AlignedBuf::zeroed(2 * ALIGN)).await;
        r.unwrap();
        d.close(a).await.unwrap();
        d.remove("a").await.unwrap();
        let b = d.create("b").await.unwrap();
        let (r, _) = d.write_at(b, 0, sector(1)).await;
        r.unwrap();
    })
    .unwrap();
    // Two concurrent writes that each fit alone cannot both succeed.
    for seed in 0..20 {
        let e = env_with(seed, faults.clone());
        let e2 = e.clone();
        let ok = e
            .block_on(async move {
                let d = e2.sim_disk().clone();
                let x = d.create("x").await.unwrap();
                let y = d.create("y").await.unwrap();
                let d2 = d.clone();
                let h = e2.spawn(async move {
                    d2.write_at(x, 0, AlignedBuf::zeroed(2 * ALIGN))
                        .await
                        .0
                        .is_ok()
                });
                let mine = d
                    .write_at(y, 0, AlignedBuf::zeroed(2 * ALIGN))
                    .await
                    .0
                    .is_ok();
                usize::from(mine) + usize::from(h.await)
            })
            .unwrap();
        assert_eq!(ok, 1, "seed {seed}");
    }
}

#[test]
fn misdirected_write_keeps_the_intended_length_and_stays_inside_the_file() {
    for seed in 0..50 {
        let e = env_with(
            seed,
            DiskFaults {
                misdirected_write_ppm: 1_000_000,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let f = d.create("f").await.unwrap();
            let (r, _) = d.write_at(f, 5 * ALIGN as u64, sector(3)).await;
            assert_eq!(r.unwrap(), ALIGN);
            assert_eq!(d.len(f).await.unwrap(), 6 * ALIGN as u64, "seed {seed}");
        })
        .unwrap();
    }
}

#[test]
fn bit_rot_stays_inside_the_file_and_uses_restart_names() {
    for seed in 0..30 {
        let e = env_with(
            seed,
            DiskFaults {
                bit_rot_ppm: 1_000_000,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let f = d.create("f").await.unwrap();
            let (r, _) = d.write_at(f, 0, sector(0)).await;
            r.unwrap();
            d.set_len(f, 100).await.unwrap();
            d.fsync(f).await.unwrap();
            d.sync_dir("").await.unwrap();
            d.rename("f", "g").await.unwrap(); // never synced
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        let (name, tail) = e
            .block_on(async move {
                let d = e2.disk();
                // The unsynced rename may or may not have survived.
                let name = d.list("").await.unwrap().remove(0);
                let f = d.open(&name).await.unwrap();
                d.set_len(f, ALIGN as u64).await.unwrap();
                (name, read_sector(d, f, 0).await.1)
            })
            .unwrap();
        assert!(tail[100..].iter().all(|&b| b == 0), "seed {seed}");
        assert_eq!(tail[..100].iter().map(|b| b.count_ones()).sum::<u32>(), 1);
        assert_eq!(e.sim_disk().injected()[0].path, Some(name));
    }
}

#[test]
fn journal_sequence_numbers_follow_non_strict_syncs() {
    let e = env(8);
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.sim_disk().clone();
        for i in 0..5 {
            let f = d.create(&format!("f{i}")).await.unwrap();
            d.close(f).await.unwrap();
            d.sync_dir("").await.unwrap();
        }
        // Switching to strict mode without a crash: a change made after the
        // sync is submitted must not be committed by it.
        d.set_faults(DiskFaults {
            strict_dir_sync: true,
            ..DiskFaults::default()
        });
        let late = d.clone();
        let h = e2.spawn(async move { late.sync_dir("").await });
        let f = d.create("late").await.unwrap();
        d.close(f).await.unwrap();
        // The journal invariant is a debug assertion in every change; the
        // creations above would trip it if a sync left stale numbers.
        h.await.unwrap();
    })
    .unwrap();
}

#[test]
fn zero_length_writes_are_never_misdirected() {
    let e = env_with(
        9,
        DiskFaults {
            misdirected_write_ppm: 1_000_000,
            ..DiskFaults::default()
        },
    );
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let f = d.create("f").await.unwrap();
        let (r, _) = d.write_at(f, 0, AlignedBuf::zeroed(0)).await;
        assert_eq!(r.unwrap(), 0);
    })
    .unwrap();
    assert!(e.sim_disk().injected().is_empty());
}

// ---- process kill -------------------------------------------------------------

/// Completed but unsynced data and names survive a kill; a later crash may
/// still lose them.
#[test]
fn kill_keeps_the_page_cache() {
    let mut lost = (false, false);
    for seed in 0..60 {
        let e = env(seed);
        let e2 = e.clone();
        let old = e
            .block_on(async move {
                let d = e2.disk();
                let f = d.create("f").await.unwrap();
                d.sync_dir("").await.unwrap();
                d.write_at(f, 0, sector(1)).await.0.unwrap();
                d.fsync(f).await.unwrap();
                d.write_at(f, 0, sector(2)).await.0.unwrap();
                d.create("g").await.unwrap();
                f
            })
            .unwrap();
        e.kill();
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            assert_eq!(d.len(old).await, Err(SysError::BadHandle));
            assert_eq!(d.list("").await.unwrap(), ["f", "g"]);
            let f = d.open("f").await.unwrap();
            assert_eq!(read_sector(d, f, 0).await.1, vec![2; ALIGN]);
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        let (data, names) = e
            .block_on(async move {
                let d = e2.disk();
                let f = d.open("f").await.unwrap();
                (
                    read_sector(d, f, 0).await.1[0],
                    d.list("").await.unwrap().len(),
                )
            })
            .unwrap();
        assert!(data == 1 || data == 2);
        lost.0 |= data == 1;
        lost.1 |= names == 1;
    }
    assert_eq!(lost, (true, true));
}

/// A fsync after the kill makes the surviving data durable: what the
/// opening of the log relies on.
#[test]
fn fsync_after_a_kill_covers_the_dead_process_writes() {
    for seed in 0..60 {
        let e = env(seed);
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let f = d.create("f").await.unwrap();
            d.write_at(f, 0, sector(3)).await.0.unwrap();
        })
        .unwrap();
        e.kill();
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let f = d.open("f").await.unwrap();
            d.fsync(f).await.unwrap();
            d.sync_dir("").await.unwrap();
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let f = d.open("f").await.unwrap();
            assert_eq!(read_sector(d, f, 0).await.1, vec![3; ALIGN]);
        })
        .unwrap();
    }
}

/// Runs `op` in its own task, stops the machine while it is in flight, and
/// applies `end`.
fn cut_off<F, Fut>(e: &SimEnv, end: fn(&SimEnv), op: F)
where
    F: FnOnce(SimEnv) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let e2 = e.clone();
    e.block_on(async move {
        let before = e2.sim_disk().io_count();
        let op = e2.spawn(op(e2.clone()));
        while e2.sim_disk().io_count() == before {
            e2.sleep(Duration::from_nanos(1)).await;
        }
        assert!(!op.is_finished(), "the operation must still be in flight");
        std::mem::forget(op);
    })
    .unwrap();
    end(e);
}

#[test]
fn kill_applies_any_part_of_a_write_in_flight() {
    let mut seen = std::collections::BTreeSet::new();
    for seed in 0..200 {
        let e = env(seed);
        let e2 = e.clone();
        e.block_on(async move {
            e2.disk().create("f").await.unwrap();
        })
        .unwrap();
        cut_off(&e, SimEnv::kill, |e| async move {
            let f = e.disk().open("f").await.unwrap();
            let buf = AlignedBuf::from_slice(&[5; 2 * ALIGN]);
            let _ = e.disk().write_at(f, 0, buf).await;
        });
        let e2 = e.clone();
        let state = e
            .block_on(async move {
                let d = e2.disk();
                let f = d.open("f").await.unwrap();
                let len = d.len(f).await.unwrap();
                let first = |b: Vec<u8>| b.first().copied();
                // No operation is in flight any more: this must not panic
                // for an overlap.
                let state = (
                    first(read_sector(d, f, 0).await.1),
                    first(read_sector(d, f, 1).await.1),
                );
                assert_eq!(
                    len,
                    ALIGN as u64 * (u64::from(state.0.is_some()) + u64::from(state.1.is_some()))
                );
                d.write_at(f, 0, sector(6)).await.0.unwrap();
                state
            })
            .unwrap();
        seen.insert(state);
    }
    // Nothing, the first sector, the second (the first is then a hole), both.
    assert_eq!(
        seen.into_iter().collect::<Vec<_>>(),
        [
            (None, None),
            (Some(0), Some(5)),
            (Some(5), None),
            (Some(5), Some(5))
        ]
    );
}

#[test]
fn name_changes_in_flight_are_applied_or_not() {
    for end in [SimEnv::kill, SimEnv::crash] {
        let mut seen = std::collections::BTreeSet::new();
        for seed in 0..300 {
            let e = env(seed);
            let e2 = e.clone();
            e.block_on(async move {
                let d = e2.disk();
                d.create("a").await.unwrap();
                d.create("b").await.unwrap();
                d.sync_dir("").await.unwrap();
            })
            .unwrap();
            cut_off(&e, end, move |e| async move {
                let _ = match seed % 3 {
                    0 => e.disk().create("c").await.map(|_| ()),
                    1 => e.disk().remove("a").await,
                    _ => e.disk().rename("a", "b").await,
                };
            });
            let e2 = e.clone();
            let names = e
                .block_on(async move { e2.disk().list("").await.unwrap().concat() })
                .unwrap();
            seen.insert((seed % 3, names));
        }
        let seen: Vec<_> = seen.iter().map(|(k, n)| (*k, n.as_str())).collect();
        assert_eq!(
            seen,
            [
                (0, "ab"),
                (0, "abc"),
                (1, "ab"),
                (1, "b"),
                (2, "ab"),
                (2, "b")
            ]
        );
    }
}

/// A name change whose future was dropped, or that has completed, is not
/// applied again by a kill.
#[test]
fn finished_and_cancelled_name_changes_are_settled() {
    for seed in 0..50 {
        let e = env(seed);
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            d.create("a").await.unwrap();
            d.rename("a", "b").await.unwrap();
            d.create("a").await.unwrap();
            let mut cancelled = Box::pin(d.remove("a"));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        })
        .unwrap();
        e.kill();
        let e2 = e.clone();
        e.block_on(async move {
            assert_eq!(e2.disk().list("").await.unwrap(), ["a", "b"]);
        })
        .unwrap();
    }
}

/// A kill uses up a crash point that was reached, and keeps one that was not.
#[test]
fn kill_clears_only_a_reached_crash_point() {
    let faults = DiskFaults {
        crash_after_io: Some(2),
        ..DiskFaults::default()
    };
    let e = env_with(1, faults.clone());
    e.kill();
    assert_eq!(e.sim_disk().faults(), faults);
    let e2 = e.clone();
    e.block_on(async move {
        e2.disk().create("a").await.unwrap();
        assert_eq!(e2.disk().create("b").await, Err(SysError::Crashed));
    })
    .unwrap();
    assert!(e.sim_disk().has_crashed());
    e.kill();
    assert!(!e.sim_disk().has_crashed());
    let e2 = e.clone();
    e.block_on(async move {
        assert_eq!(e2.disk().list("").await.unwrap(), ["a"]);
        e2.disk().create("b").await.unwrap();
    })
    .unwrap();
}

// Tests from the review of step 1 (lens A, 1A).

/// `fsync(a)` after a stray write from `a` into `b` must make the stray
/// durable, not `b`'s own unsynced write completed after the stray.
#[test]
fn a_stray_covers_only_itself() {
    let mut fates = std::collections::BTreeSet::new();
    for seed in 0..60 {
        let e = env_with(seed, DiskFaults::default());
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let a = d.create("a").await.unwrap();
            let b = d.create("b").await.unwrap();
            for f in [a, b] {
                d.write_at(f, 0, sector(1)).await.0.unwrap();
                d.fsync(f).await.unwrap();
            }
            d.sync_dir("").await.unwrap();
            e2.sim_disk().misdirect_write("a", "b", 0);
            d.write_at(a, 0, sector(2)).await.0.unwrap();
            // `b` completes its own unsynced write before `fsync(a)` starts;
            // `fsync(b)` is never called.
            d.write_at(b, 0, sector(4)).await.0.unwrap();
            d.fsync(a).await.unwrap();
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        let after = e
            .block_on(async move {
                let b = e2.disk().open("b").await.unwrap();
                read_sector(e2.disk(), b, 0).await.1[0]
            })
            .unwrap();
        fates.insert(after);
    }
    assert!(
        fates.contains(&2),
        "fsync(a) made b's own unsynced write 4 durable on every seed: {fates:?}"
    );
}

/// If `fsync(a)` is cut off in flight by `kill()`, a subsequent completed
/// `fsync(a)` must still make `a`'s earlier stray write into `b` durable.
#[test]
fn a_killed_fsync_keeps_the_strays() {
    for seed in 0..60 {
        let e = env_with(
            seed,
            DiskFaults {
                slow_io_ppm: 1_000_000,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let a = d.create("a").await.unwrap();
            let b = d.create("b").await.unwrap();
            for f in [a, b] {
                d.write_at(f, 0, sector(1)).await.0.unwrap();
                d.fsync(f).await.unwrap();
            }
            d.sync_dir("").await.unwrap();
            e2.sim_disk().misdirect_write("a", "b", 0);
            d.write_at(a, 0, sector(5)).await.0.unwrap();
        })
        .unwrap();
        cut_off(&e, SimEnv::kill, |e| async move {
            let a = e.disk().open("a").await.unwrap();
            let _ = e.disk().fsync(a).await;
        });
        let e2 = e.clone();
        e.block_on(async move {
            let a = e2.disk().open("a").await.unwrap();
            e2.disk().fsync(a).await.unwrap();
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        let b0 = e
            .block_on(async move {
                let b = e2.disk().open("b").await.unwrap();
                read_sector(e2.disk(), b, 0).await.1[0]
            })
            .unwrap();
        assert_eq!(
            b0, 5,
            "seed {seed}: completed fsync(a) after killed fsync(a) did not make stray durable"
        );
    }
}

/// A removed file does not exist on disk and must not suffer or record bit rot.
#[test]
fn bit_rot_spares_removed_files() {
    let e = env_with(
        1,
        DiskFaults {
            bit_rot_ppm: 1_000_000,
            bit_rot_in: "",
            ..DiskFaults::default()
        },
    );
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let f = d.create("gone").await.unwrap();
        d.write_at(f, 0, sector(7)).await.0.unwrap();
        d.fsync(f).await.unwrap();
        d.close(f).await.unwrap();
        d.remove("gone").await.unwrap();
        d.sync_dir("").await.unwrap();
    })
    .unwrap();
    e.crash();
    assert!(
        e.sim_disk().injected().is_empty(),
        "bit rot fired on a deleted file: {:?}",
        e.sim_disk().injected()
    );
}

/// A write misdirected inside its file may overlap its own range, as with a
/// write that is off by a sector: the sectors it landed on hold its data,
/// and the other requested sectors keep their old contents.
#[test]
fn a_misdirected_write_lands_whole_where_it_lands() {
    let mut overlapped = false;
    for seed in 0..40 {
        let e = env_with(seed, DiskFaults::default());
        let e2 = e.clone();
        overlapped |= e
            .block_on(async move {
                let d = e2.disk();
                let f = d.create("f").await.unwrap();
                let six = AlignedBuf::from_slice(&vec![1; 6 * ALIGN]);
                d.write_at(f, 0, six).await.0.unwrap();
                e2.sim_disk().set_faults(DiskFaults {
                    misdirected_write_ppm: 1_000_000,
                    ..DiskFaults::default()
                });
                let four = AlignedBuf::from_slice(&vec![9; 4 * ALIGN]);
                d.write_at(f, ALIGN as u64, four).await.0.unwrap();
                let Some(landed) = e2.sim_disk().injected().first().and_then(|f| f.landed) else {
                    return false;
                };
                for s in 0..6 {
                    let want = if (landed..landed + 4).contains(&s) {
                        9
                    } else {
                        1
                    };
                    assert_eq!(
                        read_sector(d, f, s).await.1,
                        vec![want; ALIGN],
                        "seed {seed}"
                    );
                }
                landed.abs_diff(1) < 4
            })
            .unwrap();
    }
    assert!(overlapped, "no misdirected write overlapped its own range");
}

/// Zero-length writes inject no faults, and a completed dropped write counts
/// toward `skip` of an armed `misdirect_write`.
#[test]
fn dropped_writes_count_and_empty_writes_are_safe() {
    let e = env_with(1, DiskFaults::default());
    let e2 = e.clone();
    let (zero_faults, target_byte) = e
        .block_on(async move {
            let d = e2.disk();
            let a = d.create("a").await.unwrap();
            let b = d.create("b").await.unwrap();
            d.write_at(b, 0, sector(1)).await.0.unwrap();
            e2.sim_disk().set_faults(DiskFaults {
                lost_write_ppm: 1_000_000,
                ..DiskFaults::default()
            });
            assert_eq!(d.write_at(a, 0, AlignedBuf::zeroed(0)).await.0, Ok(0));
            let zero_faults = e2.sim_disk().injected();

            e2.sim_disk().misdirect_write("a", "b", 1);
            e2.sim_disk().set_faults(DiskFaults {
                dropped_write_ppm: 1_000_000,
                ..DiskFaults::default()
            });
            // First completed write of `a` (dropped): should satisfy `skip = 1`.
            d.write_at(a, 0, sector(2)).await.0.unwrap();
            e2.sim_disk().set_faults(DiskFaults::default());
            // Second completed write of `a`: should now be misdirected into `b`.
            d.write_at(a, 0, sector(3)).await.0.unwrap();
            (zero_faults, read_sector(d, b, 0).await.1[0])
        })
        .unwrap();
    assert!(
        zero_faults.is_empty() && target_byte == 3,
        "zero_write_faults={zero_faults:?}, target_byte_after_dropped_skip={target_byte} (expected 3)"
    );
}

/// Overwriting existing bytes or shrinking a file does not grow it, so
/// `capacity` must not refuse either with `NoSpace`.
#[test]
fn a_full_device_lets_files_shrink_and_be_overwritten() {
    let e = env_with(1, DiskFaults::default());
    let e2 = e.clone();
    let (overwrite, shrink) = e
        .block_on(async move {
            let d = e2.disk();
            let f = d.create("f").await.unwrap();
            d.write_at(f, 0, AlignedBuf::from_slice(&[1; 2 * ALIGN]))
                .await
                .0
                .unwrap();
            e2.sim_disk().set_faults(DiskFaults {
                capacity: Some(ALIGN as u64),
                ..DiskFaults::default()
            });
            (
                d.write_at(f, 0, sector(7)).await.0,
                d.set_len(f, ALIGN as u64).await,
            )
        })
        .unwrap();
    assert_eq!(
        (overwrite, shrink),
        (Ok(ALIGN), Ok(())),
        "non-growing overwrite or shrinking set_len refused when used() > capacity"
    );
}

/// Every injected fault must enter the canonical trace hash (decision D4), so a
/// `DiskFull` refusal cannot share its trace with a succeeding operation.
#[test]
fn a_full_disk_is_in_the_trace() {
    let trace_for = |capacity| {
        let e = env_with(
            11,
            DiskFaults {
                capacity,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        let res = e
            .block_on(async move {
                let f = e2.disk().create("f").await.unwrap();
                e2.disk().set_len(f, 2 * ALIGN as u64).await
            })
            .unwrap();
        (
            res,
            e.sim_disk().injected().len(),
            e.trace_hash(),
            e.trace_len(),
        )
    };
    let ok = trace_for(None);
    let full = trace_for(Some(ALIGN as u64));
    assert_eq!((ok.0, ok.1), (Ok(()), 0));
    assert_eq!((full.0, full.1), (Err(SysError::NoSpace), 1));
    assert_ne!(
        (ok.2, ok.3),
        (full.2, full.3),
        "DiskFull refusal left trace hash and event count unchanged"
    );
}

/// Bit rot updates `durable` (not just `current`) so it survives a second
/// crash; a lost write stays visible across `kill()` and vanishes behind a
/// later pending write at `crash()`; and an unlinked file keeps its space
/// until its open handle is closed.
#[test]
fn rot_lasts_and_open_removed_files_hold_space() {
    // 1. Bit rot must persist in `durable` across a second crash without rot.
    let e = env_with(
        3,
        DiskFaults {
            bit_rot_ppm: 1_000_000,
            ..DiskFaults::default()
        },
    );
    let after_first = write_sync_crash(&e, 0);
    assert_eq!(after_first.iter().map(|b| b.count_ones()).sum::<u32>(), 1);
    e.sim_disk().set_faults(DiskFaults::default());
    e.crash();
    let e2 = e.clone();
    let after_second = e
        .block_on(async move {
            let f = e2.disk().open("f").await.unwrap();
            read_sector(e2.disk(), f, 0).await.1
        })
        .unwrap();
    assert!(
        after_second == after_first,
        "bit rot vanished after a second crash: durable map was not flipped"
    );

    // 2. Lost write stays visible across `kill()`, is not synced by `fsync`,
    // and never appears (even in a torn sector) when a later write is pending.
    for seed in 0..80 {
        let e = env_with(seed, DiskFaults::default());
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let f = d.create("f").await.unwrap();
            d.write_at(f, 0, sector(1)).await.0.unwrap();
            d.fsync(f).await.unwrap();
            d.sync_dir("").await.unwrap();
            e2.sim_disk().set_faults(DiskFaults {
                lost_write_ppm: 1_000_000,
                ..DiskFaults::default()
            });
            d.write_at(f, 0, sector(2)).await.0.unwrap();
            d.fsync(f).await.unwrap();
        })
        .unwrap();
        e.kill();
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let f = d.open("f").await.unwrap();
            assert_eq!(read_sector(d, f, 0).await.1, vec![2; ALIGN]);
            e2.sim_disk().set_faults(DiskFaults {
                torn_ppm: 500_000,
                ..DiskFaults::default()
            });
            d.write_at(f, 0, sector(3)).await.0.unwrap();
        })
        .unwrap();
        e.crash();
        let e2 = e.clone();
        let s0 = e
            .block_on(async move {
                let f = e2.disk().open("f").await.unwrap();
                read_sector(e2.disk(), f, 0).await.1
            })
            .unwrap();
        for unit in s0.chunks(512) {
            assert!(
                [1, 3].contains(&unit[0]) && unit.iter().all(|&b| b == unit[0]),
                "lost write 2 survived crash: {:?}",
                &unit[..8]
            );
        }
    }

    // 3. An unlinked file that is still open holds its space until closed.
    let e = env_with(
        9,
        DiskFaults {
            capacity: Some(2 * ALIGN as u64),
            ..DiskFaults::default()
        },
    );
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let a = d.create("a").await.unwrap();
        d.write_at(a, 0, AlignedBuf::zeroed(2 * ALIGN))
            .await
            .0
            .unwrap();
        d.remove("a").await.unwrap();
        let b = d.create("b").await.unwrap();
        assert_eq!(
            d.write_at(b, 0, sector(1)).await.0,
            Err(SysError::NoSpace),
            "open unlinked file freed space prematurely"
        );
        d.close(a).await.unwrap();
        assert_eq!(d.write_at(b, 0, sector(1)).await.0, Ok(ALIGN));
    })
    .unwrap();
}

fn read_all_sectors(e: &SimEnv, path: &'static str) -> (u64, Vec<Vec<u8>>) {
    let e2 = e.clone();
    e.block_on(async move {
        let d = e2.disk();
        let f = d.open(path).await.unwrap();
        let len = d.len(f).await.unwrap();
        let count = usize::try_from(len / ALIGN as u64).unwrap_or(0);
        let mut out = Vec::with_capacity(count);
        for s in 0..count {
            out.push(read_sector(d, f, s as u64).await.1);
        }
        d.close(f).await.unwrap();
        (len, out)
    })
    .unwrap()
}

struct RefModel<const N: usize> {
    current: [u8; N],
    current_len: usize,
    durable: [std::collections::BTreeSet<u8>; N],
    pending: [Vec<u8>; N],
    min_durable_len: usize,
    max_written_len: usize,
    stamp: u8,
}

impl<const N: usize> RefModel<N> {
    fn new() -> Self {
        Self {
            current: [0u8; N],
            current_len: 0,
            durable: std::array::from_fn(|_| std::collections::BTreeSet::from([0u8])),
            pending: std::array::from_fn(|_| Vec::new()),
            min_durable_len: 0,
            max_written_len: 0,
            stamp: 1,
        }
    }

    fn next_stamp(&mut self) -> u8 {
        let v = self.stamp;
        self.stamp = if self.stamp == 250 { 1 } else { self.stamp + 1 };
        v
    }

    fn run_step(&mut self, e: &SimEnv, seed: u64, round: u64, step: u64) {
        let pick = (seed
            .wrapping_mul(31)
            .wrapping_add(round * 7)
            .wrapping_add(step))
            % 5;
        if pick < 3 {
            let first = usize::try_from((seed + round + step) % N as u64).unwrap_or(0);
            let rem = (N - first) as u64;
            let cnt = 1 + usize::try_from(((seed >> 2) + step) % rem).unwrap_or(0);
            let v = self.next_stamp();
            let before_inj = e.sim_disk().injected().len();
            let e2 = e.clone();
            let n = e
                .block_on(async move {
                    let d = e2.disk();
                    let f = d.open("f").await.unwrap();
                    let buf = AlignedBuf::from_slice(&vec![v; cnt * ALIGN]);
                    let n = d.write_at(f, (first * ALIGN) as u64, buf).await.0.unwrap();
                    d.close(f).await.unwrap();
                    n
                })
                .unwrap();
            let written = n / ALIGN;
            let inj = e.sim_disk().injected();
            let new_faults = &inj[before_inj..];
            let dropped = new_faults.iter().any(|x| x.kind == FaultKind::DroppedWrite);
            let lost = new_faults.iter().any(|x| x.kind == FaultKind::LostWrite);
            self.current_len = self.current_len.max(first + written);
            self.max_written_len = self.max_written_len.max(self.current_len);
            if !dropped {
                for i in 0..written {
                    self.current[first + i] = v;
                    if !lost {
                        self.pending[first + i].push(v);
                    }
                }
            }
        } else {
            let e2 = e.clone();
            let res = e
                .block_on(async move {
                    let d = e2.disk();
                    let f = d.open("f").await.unwrap();
                    let r = d.fsync(f).await;
                    d.close(f).await.unwrap();
                    r
                })
                .unwrap();
            match res {
                Ok(()) => {
                    for s in 0..N {
                        if let Some(&last) = self.pending[s].last() {
                            self.durable[s] = std::collections::BTreeSet::from([last]);
                        }
                        self.pending[s].clear();
                    }
                    self.min_durable_len = self.current_len;
                    self.max_written_len = self.current_len;
                }
                Err(SysError::Io) => {
                    for s in 0..N {
                        if let Some(&last) = self.pending[s].last() {
                            self.durable[s].insert(last);
                        }
                        self.pending[s].clear();
                    }
                }
                Err(other) => panic!("unexpected fsync error: {other:?}"),
            }
        }
        let (disk_len, sectors_now) = read_all_sectors(e, "f");
        assert_eq!(disk_len, (self.current_len * ALIGN) as u64);
        for (s, bytes) in sectors_now.iter().enumerate() {
            assert_eq!(
                bytes,
                &vec![self.current[s]; ALIGN],
                "seed {seed} sector {s}"
            );
        }
    }

    fn verify_post_crash(&mut self, e: &SimEnv, seed: u64, kill_landed: [Option<u8>; N]) -> bool {
        let (crash_len, post_crash) = read_all_sectors(e, "f");
        assert_eq!(crash_len % ALIGN as u64, 0);
        let actual_sectors = usize::try_from(crash_len / ALIGN as u64).unwrap_or(0);
        assert!(
            (self.min_durable_len..=self.max_written_len).contains(&actual_sectors),
            "seed {seed}: post-crash sectors {actual_sectors} outside [{}, {}]",
            self.min_durable_len,
            self.max_written_len
        );
        let mut lost_kill = false;
        for (s, landed_kill) in kill_landed.into_iter().enumerate() {
            let mut candidates = self.durable[s].clone();
            candidates.extend(self.pending[s].iter().copied());
            self.pending[s].clear();
            if s < actual_sectors {
                let mut unit_versions = std::collections::BTreeSet::new();
                for unit in post_crash[s].chunks(512) {
                    assert!(unit.iter().all(|&b| b == unit[0]));
                    assert!(
                        candidates.contains(&unit[0]),
                        "seed {seed} sector {s}: unit version {} not in {candidates:?}",
                        unit[0]
                    );
                    unit_versions.insert(unit[0]);
                }
                if let Some(kv) = landed_kill
                    && !unit_versions.contains(&kv)
                {
                    lost_kill = true;
                }
                if unit_versions.len() == 1 {
                    let only = *unit_versions.iter().next().unwrap();
                    self.durable[s] = std::collections::BTreeSet::from([only]);
                    self.current[s] = only;
                } else {
                    let heal = self.next_stamp();
                    let e2 = e.clone();
                    e.block_on(async move {
                        let d = e2.disk();
                        let f = d.open("f").await.unwrap();
                        d.write_at(f, (s * ALIGN) as u64, sector(heal))
                            .await
                            .0
                            .unwrap();
                        d.fsync(f).await.unwrap();
                        d.close(f).await.unwrap();
                    })
                    .unwrap();
                    self.durable[s] = std::collections::BTreeSet::from([heal]);
                    self.current[s] = heal;
                }
            } else {
                lost_kill |= landed_kill.is_some();
                self.durable[s] = std::collections::BTreeSet::from([0]);
                self.current[s] = 0;
            }
        }
        self.current_len = actual_sectors;
        self.min_durable_len = actual_sectors;
        self.max_written_len = actual_sectors;
        lost_kill
    }
}

/// Differential check: drives `SimDisk` alongside an independent external
/// sector-level D5 reference model across random writes, short I/O, lost and
/// dropped writes, fsync errors, process kills and torn crashes.
#[test]
fn the_disk_matches_a_reference_model() {
    const SECTORS: usize = 5;
    let mut kill_sector_lost_on_later_crash = false;
    for seed in 0..60 {
        let e = env(seed);
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let f = d.create("f").await.unwrap();
            d.close(f).await.unwrap();
            d.sync_dir("").await.unwrap();
        })
        .unwrap();
        let mut m = RefModel::<SECTORS>::new();
        for round in 0..4u64 {
            e.sim_disk().set_faults(DiskFaults {
                short_io_ppm: 250_000,
                lost_write_ppm: 150_000,
                dropped_write_ppm: 150_000,
                fsync_error_ppm: if round == 0 { 0 } else { 150_000 },
                torn_ppm: 400_000,
                ..DiskFaults::default()
            });
            for step in 0..6u64 {
                m.run_step(&e, seed, round, step);
            }
            if round == 0 {
                e.sim_disk().set_faults(DiskFaults::default());
                let base = m.next_stamp();
                let e2 = e.clone();
                e.block_on(async move {
                    let d = e2.disk();
                    let f = d.open("f").await.unwrap();
                    let buf = AlignedBuf::from_slice(&[base; 2 * ALIGN]);
                    d.write_at(f, 0, buf).await.0.unwrap();
                    d.fsync(f).await.unwrap();
                    d.close(f).await.unwrap();
                })
                .unwrap();
                for s in 0..SECTORS {
                    if let Some(&last) = m.pending[s].last() {
                        m.durable[s] = std::collections::BTreeSet::from([last]);
                    }
                    m.pending[s].clear();
                }
                for s in 0..2 {
                    m.current[s] = base;
                    m.durable[s] = std::collections::BTreeSet::from([base]);
                }
                m.current_len = m.current_len.max(2);
                m.min_durable_len = m.current_len;
                m.max_written_len = m.current_len;
            }
            let mut kill_landed = [None; SECTORS];
            if (seed + round).is_multiple_of(2) {
                let v = m.next_stamp();
                let first = if round == 0 {
                    0
                } else {
                    usize::try_from(round % (SECTORS - 1) as u64).unwrap_or(0)
                };
                e.sim_disk().set_faults(DiskFaults {
                    slow_io_ppm: 1_000_000,
                    ..DiskFaults::default()
                });
                cut_off(&e, SimEnv::kill, move |e| async move {
                    let f = e.disk().open("f").await.unwrap();
                    let buf = AlignedBuf::from_slice(&[v; 2 * ALIGN]);
                    let _ = e.disk().write_at(f, (first * ALIGN) as u64, buf).await;
                });
                let (disk_len, after_kill) = read_all_sectors(&e, "f");
                for i in 0..2 {
                    let s = first + i;
                    if s < after_kill.len() && after_kill[s] == vec![v; ALIGN] {
                        m.current[s] = v;
                        m.pending[s].push(v);
                        if round == 0 {
                            kill_landed[s] = Some(v);
                        }
                        m.current_len = m.current_len.max(s + 1);
                        m.max_written_len = m.max_written_len.max(m.current_len);
                    } else if s < after_kill.len() {
                        assert_eq!(after_kill[s], vec![m.current[s]; ALIGN]);
                    }
                }
                assert_eq!(disk_len, (m.current_len * ALIGN) as u64);
            }
            e.sim_disk().set_faults(DiskFaults {
                torn_ppm: 400_000,
                ..DiskFaults::default()
            });
            e.crash();
            e.sim_disk().set_faults(DiskFaults::default());
            kill_sector_lost_on_later_crash |= m.verify_post_crash(&e, seed, kill_landed);
        }
    }
    assert!(
        kill_sector_lost_on_later_crash,
        "sectors landed during kill() were never lost by a subsequent crash()"
    );
}

#[test]
fn a_stray_supersedes_earlier_writes_and_not_later_ones() {
    let mut fates = std::collections::BTreeSet::new();
    for seed in 0..60 {
        let e = env_with(seed, DiskFaults::default());
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let a = d.create("a").await.unwrap();
            let b = d.create("b").await.unwrap();
            d.write_at(a, 0, sector(9)).await.0.unwrap();
            d.write_at(b, 0, sector(1)).await.0.unwrap();
            d.fsync(a).await.unwrap();
            d.fsync(b).await.unwrap();
            d.sync_dir("").await.unwrap();

            // Earlier unsynced write on `b`, superseded when `a`'s stray lands.
            d.write_at(b, 0, sector(2)).await.0.unwrap();
            e2.sim_disk().misdirect_write("a", "b", 0);
            // 2-sector write on `a`: sector 1 lies past `b`'s 1-sector end and is dropped.
            let two = AlignedBuf::from_slice(&[3; 2 * ALIGN]);
            assert_eq!(d.write_at(a, 0, two).await.0, Ok(2 * ALIGN));
            assert_eq!(d.len(b).await, Ok(ALIGN as u64));

            // Later unsynced write on `b`, completed before `fsync(a)`: must stay pending.
            d.write_at(b, 0, sector(4)).await.0.unwrap();
            d.fsync(a).await.unwrap();
        })
        .unwrap();
        assert_eq!(
            e.sim_disk().injected(),
            [InjectedFault {
                kind: FaultKind::MisdirectedWrite,
                path: Some("a".into()),
                sector: 0,
                sectors: 2,
                landed: Some(0),
                landed_in: Some("b".into()),
            }]
        );
        e.crash();
        let e2 = e.clone();
        let b0 = e
            .block_on(async move {
                let b = e2.disk().open("b").await.unwrap();
                read_sector(e2.disk(), b, 0).await.1[0]
            })
            .unwrap();
        fates.insert(b0);
    }
    assert_eq!(fates.into_iter().collect::<Vec<_>>(), [3, 4]);
}

/// A stray write lands where it was meant to and as a copy inside the file
/// it strays into, never at its own place there; the copy is durable when
/// the file written to is synced (broad review A2).
#[test]
fn a_stray_write_lands_twice() {
    use crate::sim::FaultKind;
    let mut landed = 0;
    for (seed, into) in (0..40).map(|s| (s, if s % 2 == 0 { "t" } else { "f" })) {
        let e = env_with(
            seed,
            DiskFaults {
                stray_write_ppm: 1_000_000,
                stray_into: into,
                ..DiskFaults::default()
            },
        );
        let e2 = e.clone();
        e.block_on(async move {
            let d = e2.disk();
            let t = d.create("t").await.unwrap();
            let (r, _) = d.write_at(t, 0, AlignedBuf::zeroed(8 * ALIGN)).await;
            assert_eq!(r.unwrap(), 8 * ALIGN);
            let f = d.create("f").await.unwrap();
            let (r, _) = d.write_at(f, 0, AlignedBuf::zeroed(8 * ALIGN)).await;
            assert_eq!(r.unwrap(), 8 * ALIGN);
            let (r, _) = d.write_at(f, 0, sector(9)).await;
            assert_eq!(r.unwrap(), ALIGN);
            d.fsync(f).await.unwrap();
            d.fsync(t).await.unwrap();
            d.sync_dir("").await.unwrap();
        })
        .unwrap();
        let faults = e.sim_disk().injected();
        // The zeros stray too. Into `f`, the nine may draw its own place:
        // then it does not stray.
        let nine = faults
            .iter()
            .rfind(|f| f.path.as_deref() == Some("f") && f.sectors == 1);
        let Some(stray) = nine else {
            assert_eq!(into, "f", "seed {seed}");
            continue;
        };
        landed += 1;
        assert_eq!(stray.kind, FaultKind::StrayWrite);
        assert_eq!(stray.landed_in.as_deref(), Some(into));
        let at = stray.landed.unwrap();
        e.crash();
        let e3 = e.clone();
        e.block_on(async move {
            let d = e3.disk();
            for (path, offset) in [("f", 0), (into, at * ALIGN as u64)] {
                let file = d.open(path).await.unwrap();
                let (r, buf) = d.read_at(file, offset, AlignedBuf::zeroed(ALIGN)).await;
                assert_eq!(r.unwrap(), ALIGN);
                assert_eq!(buf[0], 9, "seed {seed}: {path} at {offset}");
            }
        })
        .unwrap();
    }
    assert!(landed >= 30, "{landed}");
}
