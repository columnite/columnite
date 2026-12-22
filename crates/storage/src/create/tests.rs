// SPDX-License-Identifier: AGPL-3.0-only

use std::future::Future;

use columnite_base::memory::Limit;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{DiskFaults, SimConfig, SimEnv};
use columnite_wal::segment::SegmentHeader;

use super::*;
use crate::manifests::Problem;

const G: Geometry = match Geometry::new(128 << 10) {
    Some(g) => g,
    None => unreachable!(),
};

fn run<F: Future<Output = T> + 'static, T: 'static>(
    env: &SimEnv,
    f: impl FnOnce(SimEnv) -> F,
) -> T {
    env.block_on(f(env.clone())).unwrap()
}

fn fresh(seed: u64) -> SimEnv {
    SimEnv::new(seed, SimConfig::default())
}

fn try_create(env: &SimEnv) -> Result<LogId, CreateError> {
    run(env, |e| async move {
        let budget = MemoryBudget::root("test", Limit::Bytes(64 << 20));
        create(e, G, &budget).await
    })
}

fn open(env: &SimEnv) -> Result<LogId, ManifestError> {
    run(env, |e| async move {
        let m = Manifests::open(e, G).await?;
        assert_eq!(m.anchor(), Anchor::new_log(G.segment_start(1).unwrap()));
        Ok(m.log())
    })
}

async fn put(e: &SimEnv, path: &str, at: u64, bytes: &[u8]) {
    let d = e.disk();
    let file = match d.open(path).await {
        Ok(file) => file,
        Err(_) => d.create(path).await.unwrap(),
    };
    if !bytes.is_empty() {
        let buf = AlignedBuf::from_slice(bytes);
        d.write_at(file, at, buf).await.0.unwrap();
    }
    d.fsync(file).await.unwrap();
    d.close(file).await.unwrap();
}

/// A whole creation that stopped just before the rename.
fn almost(seed: u64) -> SimEnv {
    let env = fresh(seed);
    let log = try_create(&env).unwrap();
    run(&env, |e| async move {
        let d = e.disk();
        d.rename(FILES[0], MARK).await.unwrap();
        d.remove(FILES[1]).await.unwrap();
        d.sync_dir("").await.unwrap();
        assert_eq!(log.timeline, TIMELINE);
    });
    env
}

#[test]
fn a_new_database_survives_a_power_failure() {
    let env = fresh(1);
    let log = try_create(&env).unwrap();
    assert_ne!(log.cluster_id, [0; 16]);
    env.crash();
    assert_eq!(open(&env), Ok(log));
    let mut names = run(&env, |e| async move { e.disk().list("").await.unwrap() });
    names.sort();
    assert_eq!(names, [FILES[0], FILES[1], PAGES, segment::DIRECTORY]);
    assert_eq!(try_create(&env), Err(CreateError::Exists));
    assert_eq!(open(&env), Ok(log));
    assert_ne!(try_create(&fresh(2)).unwrap().cluster_id, log.cluster_id);
}

/// What the table in P1-A18 says about every content of the directory.
#[test]
fn what_is_in_the_directory() {
    let lost = || CreateError::Files(ManifestError::Lost("the manifest"));
    let empty = |name: &str| CreateError::NotEmpty(name.to_owned());
    for (dirs, files, expected) in [
        (&["lost+found"][..], &[][..], None),
        (&[], &[MARK], None),
        (&["lost+found"], &[MARK], None),
        (&["wal"], &[MARK], None),
        (&["wal", PAGES], &[MARK, "wal/0000000000000001.tmp"], None),
        (&["wal", PAGES], &[MARK, PAGE_FILE], None),
        (&[], &[FILES[1]], Some(CreateError::Exists)),
        (
            &[],
            &[MARK, FILES[0]],
            Some(CreateError::Files(ManifestError::MarkBesideManifest)),
        ),
        (&["wal"], &[], Some(lost())),
        (&[PAGES], &[], Some(lost())),
        (&[], &["notes"], Some(empty("notes"))),
        (&[], &[MARK, "notes"], Some(empty("notes"))),
        (&["wal"], &[MARK, "wal/x"], Some(empty("wal/x"))),
        (&[PAGES], &[MARK, "pages/x"], Some(empty("pages/x"))),
        (
            &["wal"],
            &[MARK, "wal/0000000000000002.wal"],
            Some(CreateError::Used("wal/0000000000000002.wal".into())),
        ),
    ] {
        let env = fresh(1);
        run(&env, move |e| async move {
            for dir in dirs {
                e.disk().create_dir(dir).await.unwrap();
            }
            for file in files {
                put(&e, file, 0, &[]).await;
            }
        });
        let all = |env: &SimEnv| {
            run(env, |e| async move {
                let mut all = Vec::new();
                for dir in ["", segment::DIRECTORY, PAGES] {
                    all.push(e.disk().list(dir).await);
                }
                all
            })
        };
        let before = all(&env);
        let created = try_create(&env);
        assert_eq!(created.as_ref().err(), expected.as_ref(), "{files:?}");
        if let Ok(log) = created {
            assert_eq!(open(&env), Ok(log));
        } else {
            assert_eq!(all(&env), before, "{files:?}");
        }
    }
}

#[test]
fn a_database_that_was_in_use_is_not_overwritten() {
    let first = "wal/0000000000000001.wal";
    let env = almost(1);
    run(&env, |e| async move {
        let mut block = vec![0; 4096];
        block[4095] = 1;
        put(&e, first, SEGMENT_HEADER as u64, &block).await;
    });
    let error = try_create(&env).unwrap_err();
    assert_eq!(error, CreateError::Used(first.into()));
    assert_eq!(error.sqlstate(), SqlState::DATA_CORRUPTED);
    // The log is untouched.
    run(&env, |e| async move {
        assert!(!is_unused(e.disk(), first).await.unwrap());
    });
    // Without a record it is only an unfinished creation.
    let env = almost(1);
    let log = try_create(&env).unwrap();
    assert_eq!(open(&env), Ok(log));
}

/// Cut off at every I/O, by a power failure or a kill, also twice, also with
/// torn writes: the directory is empty, unfinished or a database, and a
/// second attempt succeeds.
#[test]
fn cut_off_at_every_io() {
    let env = fresh(0);
    let before = env.sim_disk().io_count();
    try_create(&env).unwrap();
    let ios = env.sim_disk().io_count() - before;
    assert!(ios > 20, "{ios}");
    let mut found = [0; 3];
    for at in 1..=ios {
        for seed in 0..60 {
            let env = fresh(seed);
            for attempt in 0..=seed % 3 {
                let at = if attempt == 0 {
                    at
                } else {
                    1 + env.next_u64() % ios
                };
                env.sim_disk().set_faults(DiskFaults {
                    torn_ppm: 500_000,
                    // A sync makes only the names in its directory durable.
                    strict_dir_sync: seed % 2 == 0,
                    crash_after_io: Some(env.sim_disk().io_count() + at),
                    ..DiskFaults::default()
                });
                match try_create(&env) {
                    // A power failure before may have let it finish.
                    Ok(_) | Err(CreateError::Exists) => {}
                    Err(e) => assert!(e.to_string().contains("crash"), "{e}"),
                }
                if env.next_u64().is_multiple_of(2) {
                    env.crash();
                } else {
                    env.kill();
                }
                env.sim_disk().set_faults(DiskFaults::default());
            }
            let log = match open(&env) {
                Ok(log) => {
                    found[0] += 1;
                    assert_eq!(try_create(&env), Err(CreateError::Exists));
                    log
                }
                Err(e) => {
                    found[if e == ManifestError::NoDatabase { 1 } else { 2 }] += 1;
                    assert!(
                        matches!(e, ManifestError::NoDatabase | ManifestError::Unfinished),
                        "I/O {at}, seed {seed}: {e}"
                    );
                    try_create(&env).unwrap_or_else(|e| panic!("I/O {at}, seed {seed}: {e}"))
                }
            };
            env.crash();
            assert_eq!(open(&env), Ok(log), "I/O {at}, seed {seed}");
        }
    }
    assert!(found.iter().all(|&n| n > 20), "{found:?}");
}

/// An error of any I/O is reported, and the next attempt succeeds.
#[test]
fn errors_of_the_device() {
    let mut incomplete = 0;
    for seed in 0..3000 {
        let env = fresh(seed);
        env.sim_disk().set_faults(DiskFaults {
            io_error_ppm: 20_000,
            fsync_error_ppm: 30_000,
            ..DiskFaults::default()
        });
        let created = try_create(&env);
        env.sim_disk().set_faults(DiskFaults::default());
        if seed % 2 == 0 {
            env.crash();
        }
        match created {
            Ok(log) => assert_eq!(open(&env), Ok(log)),
            Err(CreateError::Incomplete(e)) => {
                incomplete += 1;
                assert_eq!(e.sqlstate(), SqlState::IO_ERROR, "{e}");
                if open(&env).is_err() {
                    try_create(&env).unwrap();
                }
            }
            Err(e) => {
                assert_eq!(e.sqlstate(), SqlState::IO_ERROR, "{e}");
                let log = try_create(&env).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
                env.crash();
                assert_eq!(open(&env), Ok(log));
            }
        }
    }
    assert!(incomplete > 100, "{incomplete}");
}

/// A lost write of the first manifest is found before the rename.
#[test]
fn a_dropped_manifest_is_noticed() {
    let mut noticed = 0;
    for seed in 0..300 {
        let env = fresh(seed);
        env.sim_disk().set_faults(DiskFaults {
            dropped_write_ppm: 200_000,
            ..DiskFaults::default()
        });
        let created = try_create(&env);
        env.sim_disk().set_faults(DiskFaults::default());
        if created == Err(CreateError::Files(ManifestError::NotWritten(MARK))) {
            noticed += 1;
            assert_eq!(open(&env), Err(ManifestError::Unfinished));
            try_create(&env).unwrap();
        }
    }
    assert!(noticed > 20, "{noticed}");
}

#[test]
fn a_full_disk() {
    let env = fresh(1);
    env.sim_disk().set_faults(DiskFaults {
        capacity: Some(64 << 10),
        ..DiskFaults::default()
    });
    let error = try_create(&env).unwrap_err();
    assert_eq!(error, CreateError::Log(WalError::DiskFull));
    assert_eq!(error.sqlstate(), SqlState::DISK_FULL);
    assert_eq!(open(&env), Err(ManifestError::Unfinished));
}

#[test]
fn segment_1_is_as_the_log_made_it() {
    let env = fresh(1);
    let log = try_create(&env).unwrap();
    run(&env, move |e| async move {
        let d = e.disk();
        let file = d.open("wal/0000000000000001.wal").await.unwrap();
        assert_eq!(d.len(file).await, Ok(128 << 10));
        let (n, buf) = d.read_at(file, 0, AlignedBuf::zeroed(4096)).await;
        assert_eq!(n, Ok(4096));
        let header = SegmentHeader::decode(&buf).unwrap();
        assert_eq!((header.log, header.number), (log, 1));
    });
}

#[test]
fn texts_hints_and_sources() {
    use std::error::Error as _;
    let io = ManifestError::Io {
        operation: "fsync",
        file: MARK,
        cause: SysError::Io,
    };
    let prerequisite = SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;
    for (error, text, state, source) in [
        (CreateError::Exists, "already holds", prerequisite, false),
        (
            CreateError::NotEmpty("x".into()),
            "not empty: it holds x",
            prerequisite,
            false,
        ),
        (
            CreateError::Used("wal/y".into()),
            "in use",
            SqlState::DATA_CORRUPTED,
            false,
        ),
        (io.clone().into(), "fsync of", SqlState::IO_ERROR, true),
        (
            CreateError::Log(WalError::DiskFull),
            "space",
            SqlState::DISK_FULL,
            true,
        ),
        (
            CreateError::Incomplete(io),
            "was created",
            SqlState::IO_ERROR,
            true,
        ),
    ] {
        assert!(error.to_string().contains(text), "{error}");
        assert_eq!(error.sqlstate(), state, "{error}");
        assert!(error.hint().is_some(), "{error}");
        assert_eq!(error.source().is_some(), source, "{error}");
    }
    assert!(Problem::Missing.to_string().contains("not exist"));
}

#[test]
fn a_used_first_segment_is_not_replaced() {
    let first = "wal/0000000000000001.wal";
    let env = almost(1);
    run(&env, |e| async move {
        let mut block = vec![0; 4096];
        block[0] = 0x20;
        put(&e, first, (SEGMENT_HEADER + 4096) as u64, &block).await;
    });
    assert!(
        try_create(&env).is_err(),
        "create overwrote a used segment 1 whose records lay after offset 8192"
    );
}

#[test]
fn a_first_segment_is_replaced_only_if_it_can_hold_nothing() {
    let first = "wal/0000000000000001.wal";
    let other_g = Geometry::new(256 << 10).unwrap();
    let other_log = LogId {
        cluster_id: [9; 16],
        timeline: TIMELINE,
        geometry: other_g,
    };
    let mut other_seg = SegmentHeader::new(other_log, 1).unwrap().encode();
    other_seg.resize(other_g.segment_size(), 0);
    let mut newer_seg = SegmentHeader::new(
        LogId {
            geometry: G,
            ..other_log
        },
        1,
    )
    .unwrap()
    .encode();
    newer_seg[8..12].copy_from_slice(&(segment::FORMAT + 1).to_le_bytes());
    let crc = columnite_base::crc32c::crc32c(&newer_seg[..56]);
    newer_seg[56..60].copy_from_slice(&crc.to_le_bytes());
    newer_seg.resize(G.segment_size(), 0);

    // Files that can hold no record are replaced: nothing is lost. A header
    // of a newer format, or another segment's, is not ours to replace.
    let mut misjudged = Vec::new();
    let mut numbered = SegmentHeader::new(
        LogId {
            geometry: G,
            ..other_log
        },
        2,
    )
    .unwrap()
    .encode();
    numbered.resize(G.segment_size(), 0);
    for (label, raw, replaced) in [
        ("empty", vec![], true),
        ("all-zero", vec![0; G.segment_size()], true),
        ("other-geometry", other_seg, true),
        ("short-4k", newer_seg[..SEGMENT_HEADER].to_vec(), false),
        ("newer-format", newer_seg, false),
        ("segment-2", numbered, false),
    ] {
        let env = fresh(7);
        run(&env, |e| async move {
            e.disk().create_dir(segment::DIRECTORY).await.unwrap();
            put(&e, MARK, 0, &[]).await;
            let f = e.disk().create(first).await.unwrap();
            if !raw.is_empty() {
                let buf = AlignedBuf::from_slice(&raw);
                e.disk().write_at(f, 0, buf).await.0.unwrap();
            }
            e.disk().fsync(f).await.unwrap();
            e.disk().close(f).await.unwrap();
        });
        if try_create(&env).is_ok() != replaced {
            misjudged.push(label);
        }
    }
    assert!(misjudged.is_empty(), "misjudged: {misjudged:?}");
}

#[test]
fn a_used_page_file_is_not_replaced() {
    let env = almost(2);
    run(&env, |e| async move {
        e.disk().remove("wal/0000000000000001.wal").await.unwrap();
        // Grow `pages/main.db` beyond the 3-slot initial file with user data.
        let user_page = vec![0xCD; 16 * 1024];
        put(&e, PAGE_FILE, 3 * 16 * 1024, &user_page).await;
    });
    assert!(
        try_create(&env).is_err(),
        "create deleted and overwrote a used pages/main.db"
    );
}

#[test]
fn a_mark_that_is_a_directory_changes_nothing() {
    let env = fresh(3);
    run(&env, |e| async move {
        e.disk().create_dir(MARK).await.unwrap();
    });
    assert!(try_create(&env).is_err());
    let left = run(&env, |e| async move { e.disk().list("").await.unwrap() });
    assert_eq!(
        left,
        vec![MARK.to_owned()],
        "create wrote directories and data files before checking MANIFEST.new: {left:?}"
    );
}

#[derive(Clone)]
struct ForeignMark(SimEnv);

impl Rng for ForeignMark {
    fn next_u64(&self) -> u64 {
        self.0.next_u64()
    }
}

impl Env for ForeignMark {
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
impl Disk for ForeignMark {
    async fn create_dir(&self, p: &str) -> columnite_sys::Result<()> {
        self.0.disk().create_dir(p).await
    }
    async fn create(&self, p: &str) -> columnite_sys::Result<columnite_sys::FileId> {
        self.0.disk().create(p).await
    }
    async fn open(&self, p: &str) -> columnite_sys::Result<columnite_sys::FileId> {
        if p == MARK {
            return Err(SysError::Foreign);
        }
        self.0.disk().open(p).await
    }
    async fn close(&self, f: columnite_sys::FileId) -> columnite_sys::Result<()> {
        self.0.disk().close(f).await
    }
    async fn read_at(
        &self,
        f: columnite_sys::FileId,
        off: u64,
        buf: AlignedBuf,
    ) -> (columnite_sys::Result<usize>, AlignedBuf) {
        self.0.disk().read_at(f, off, buf).await
    }
    async fn write_at(
        &self,
        f: columnite_sys::FileId,
        off: u64,
        buf: AlignedBuf,
    ) -> (columnite_sys::Result<usize>, AlignedBuf) {
        self.0.disk().write_at(f, off, buf).await
    }
    async fn fsync(&self, f: columnite_sys::FileId) -> columnite_sys::Result<()> {
        self.0.disk().fsync(f).await
    }
    async fn set_len(&self, f: columnite_sys::FileId, len: u64) -> columnite_sys::Result<()> {
        self.0.disk().set_len(f, len).await
    }
    async fn allocate(
        &self,
        f: columnite_sys::FileId,
        off: u64,
        len: u64,
    ) -> columnite_sys::Result<()> {
        self.0.disk().allocate(f, off, len).await
    }
    async fn len(&self, f: columnite_sys::FileId) -> columnite_sys::Result<u64> {
        self.0.disk().len(f).await
    }
    async fn remove(&self, p: &str) -> columnite_sys::Result<()> {
        self.0.disk().remove(p).await
    }
    async fn rename(&self, from: &str, to: &str) -> columnite_sys::Result<()> {
        self.0.disk().rename(from, to).await
    }
    async fn list(&self, dir: &str) -> columnite_sys::Result<Vec<String>> {
        self.0.disk().list(dir).await
    }
    async fn sync_dir(&self, dir: &str) -> columnite_sys::Result<()> {
        self.0.disk().sync_dir(dir).await
    }
}

#[test]
fn an_unfinished_creation_keeps_what_it_did_not_write() {
    let mut bugs = Vec::new();

    // 1. `wal/0000000000000001.tmp` is a directory beside `MANIFEST.new` (with no
    // `pages/` directory yet). `create` must refuse it as `NotEmpty` (`55000`)
    // BEFORE creating `pages/` on disk.
    {
        let env = fresh(10);
        run(&env, |e| async move {
            put(&e, MARK, 0, &[]).await;
            e.disk().create_dir(segment::DIRECTORY).await.unwrap();
            e.disk()
                .create_dir("wal/0000000000000001.tmp")
                .await
                .unwrap();
        });
        let before = run(&env, |e| async move { e.disk().list("").await.unwrap() });
        let res = try_create(&env);
        let after = run(&env, |e| async move { e.disk().list("").await.unwrap() });
        if after != before {
            bugs.push(format!(
                "create wrote to the data directory before refusing directory wal/0000000000000001.tmp: before={before:?}, after={after:?}"
            ));
        }
        if res != Err(CreateError::NotEmpty("wal/0000000000000001.tmp".into())) {
            bugs.push(format!(
                "directory wal/0000000000000001.tmp returned {res:?} instead of NotEmpty"
            ));
        }
    }

    // 1b. `wal/0000000000000001.tmp` holds a newer-format WAL segment header (left by an
    // interrupted creation of a newer Columnite release). `create` must not silently
    // delete it and overwrite the directory with a Format 1 database.
    {
        let mut newer_tmp = SegmentHeader::new(
            LogId {
                cluster_id: [0x22; 16],
                timeline: TIMELINE,
                geometry: G,
            },
            1,
        )
        .unwrap()
        .encode();
        newer_tmp[8..12].copy_from_slice(&(segment::FORMAT + 1).to_le_bytes());
        let crc = columnite_base::crc32c::crc32c(&newer_tmp[..56]);
        newer_tmp[56..60].copy_from_slice(&crc.to_le_bytes());
        newer_tmp.resize(G.segment_size(), 0);

        let env = fresh(13);
        run(&env, |e| async move {
            put(&e, MARK, 0, &[]).await;
            e.disk().create_dir(segment::DIRECTORY).await.unwrap();
            put(&e, "wal/0000000000000001.tmp", 0, &newer_tmp).await;
        });
        if try_create(&env).is_ok() {
            bugs.push(
                "create deleted newer-format wal/0000000000000001.tmp and overwrote directory"
                    .into(),
            );
        }
    }

    // 2. `pages/main.db` (`<= 3 * PAGE_SIZE`) holds an intact Format 1 header with
    // an unsupported 8192-byte page size (`PageError::PageSize(8192)`, `0A000`) or
    // a foreign non-Columnite file (`SQLite format 3\0`). `create` must not
    // delete and overwrite it when `MANIFEST.new` is present.
    {
        let mut unsupported_hdr = FileHeader {
            cluster_id: [0x55; 16],
        }
        .encode();
        unsupported_hdr[12..16].copy_from_slice(&8192u32.to_le_bytes());
        let crc = columnite_base::crc32c::crc32c(&unsupported_hdr[..32]);
        unsupported_hdr[32..36].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(
            FileHeader::decode(&unsupported_hdr),
            Err(PageError::PageSize(8192))
        );

        let mut foreign_sqlite = vec![0u8; PAGE_SIZE];
        foreign_sqlite[..16].copy_from_slice(b"SQLite format 3\0");

        for (label, payload) in [
            ("unsupported-8k-page-size", unsupported_hdr),
            ("foreign-sqlite-main-db", foreign_sqlite),
        ] {
            let env = fresh(11);
            run(&env, |e| async move {
                put(&e, MARK, 0, &[]).await;
                e.disk().create_dir(PAGES).await.unwrap();
                put(&e, PAGE_FILE, 0, &payload).await;
            });
            if try_create(&env).is_ok() {
                bugs.push(format!(
                    "create deleted and overwrote pages/main.db ({label})"
                ));
            }
        }
    }

    // 3. `MANIFEST.new` is a symbolic link or mount (`open(MARK)` returns
    // `SysError::Foreign`). `create` must pass on `SysError::Foreign` and its hint
    // rather than swallowing it into `CreateError::NotEmpty` ("choose an empty directory").
    {
        let env = fresh(12);
        let err = run(&env, |e| async move {
            put(&e, MARK, 0, &[]).await;
            let foreign = ForeignMark(e);
            let budget = MemoryBudget::root("test", Limit::Bytes(64 << 20));
            create(foreign, G, &budget).await.unwrap_err()
        });
        if err.hint() != SysError::Foreign.hint() {
            bugs.push(format!(
                "SysError::Foreign on MANIFEST.new lost its hint: got err={err:?}, hint={:?}",
                err.hint()
            ));
        }
    }

    assert!(bugs.is_empty(), "{bugs:#?}");
}
