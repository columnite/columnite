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
    let mut lost = 0;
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
        // The size may persist while the data does not: lost bytes read as zero.
        assert!(data.iter().all(|&b| b == 0) || data == vec![5; ALIGN]);
        lost += usize::from(data != vec![5; ALIGN]);
    }
    assert!(lost > 0, "a failed fsync can silently lose data");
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
