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
