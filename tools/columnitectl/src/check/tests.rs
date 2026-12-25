// SPDX-License-Identifier: AGPL-3.0-only

#![expect(
    clippy::disallowed_methods,
    reason = "a tool, not the engine (rule M2 scope)"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};

use columnite_buffer::page::{PAGE_SIZE, PageCodec};
use columnite_hot::page::Column;
use columnite_storage::create::create;
use columnite_storage::manifests::PAGE_FILE;
use columnite_storage::table::{IndexSchema, Schema};
use columnite_sys::buf::{ALIGN, AlignedBuf};
use columnite_sys::io::read_all;
use columnite_sys::rng::Rng;
use columnite_sys::sim::{SimConfig, SimEnv};
use columnite_sys::{Disk, Env, SysError};
use columnite_types::{DataType, Datum};
use columnite_wal::segment::Geometry;

use super::*;
use columnite_storage::database::MIN_VERSIONS;

/// A directory that goes away with it.
struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("columnitectl-{}-{number}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    /// All files with their contents.
    fn contents(&self) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        for directory in ["", "wal", "pages"] {
            for file in std::fs::read_dir(self.0.join(directory)).unwrap() {
                let path = file.unwrap().path();
                if path.is_file() {
                    let name = path.strip_prefix(&self.0).unwrap().display().to_string();
                    files.insert(name, std::fs::read(&path).unwrap());
                }
            }
        }
        files
    }

    /// Changes a file.
    fn edit(&self, file: &str, f: impl FnOnce(&mut Vec<u8>)) {
        let path = self.0.join(file);
        let mut bytes = std::fs::read(&path).unwrap();
        f(&mut bytes);
        std::fs::write(path, bytes).unwrap();
    }

    /// Checks it as the command does, and that nothing has changed; with
    /// the segment size of the tests' databases.
    fn check(&self) -> (String, ExitCode) {
        crate::check::GEOMETRY.with(|g| g.set(Geometry::new(1 << 20).unwrap()));
        let found = self.check_as_server();
        crate::check::GEOMETRY.with(|g| g.set(Geometry::DEFAULT));
        found
    }

    /// Checks it as the command does, with the server's segment size.
    fn check_as_server(&self) -> (String, ExitCode) {
        let before = self.contents();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let read = |_: &str, _: Option<(u64, usize)>| unreachable!();
        let args = ["check", self.0.to_str().unwrap()];
        let code = crate::run_with(args, &read, &mut out, &mut err);
        assert!(self.contents() == before, "the check changed a file");
        out.extend(err);
        (String::from_utf8(out).unwrap(), code)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config() -> Config {
    Config {
        geometry: Geometry::new(1 << 20).unwrap(),
        log_buffer: MIN_LOG_BUFFER,
        versions: MIN_VERSIONS,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: 64,
        grow_by: 1 << 18,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::DEFAULT,
        free_trees: true,
    }
}

/// Makes a database in the simulator, and puts its files into a real
/// directory.
///
/// # Arguments
/// * `crash` - whether the power fails before the last rows are in the pages.
fn database(crash: bool) -> Directory {
    let env = SimEnv::new(7, SimConfig::default());
    let e = env.clone();
    let made = env.block_on(async move {
        let c = config();
        create(e.clone(), c.geometry, &c.budget).await.unwrap();
        let db = Database::open(e, c).await.unwrap();
        let schema = Schema {
            version: 1,
            columns: vec![Column {
                id: 1,
                data_type: DataType::Int8,
                nullable: false,
            }],
            indexes: vec![IndexSchema {
                columns: vec![(0, false)],
                unique: true,
            }],
        };
        let table = db.create_table(schema).await.unwrap();
        for n in 0..4000 {
            if n == 1000 {
                db.checkpoint().await.unwrap();
            }
            let row = table.insert(&[Datum::Int8(n)]).await.unwrap();
            if n == 3999 {
                table.confirm(row).await.unwrap();
            }
        }
        if !crash {
            db.checkpoint().await.unwrap();
            db.close().await.unwrap();
        }
    });
    made.unwrap();
    if crash {
        env.crash();
    }
    let directory = Directory::new();
    let (e, root) = (env.clone(), directory.0.clone());
    let copied = env.block_on(async move {
        let disk = e.disk();
        for part in ["", "wal", "pages"] {
            for name in disk.list(part).await.unwrap() {
                let path = [part, &name].join("/");
                let path = path.trim_start_matches('/');
                if matches!(path, "wal" | "pages") {
                    std::fs::create_dir(root.join(path)).unwrap();
                    continue;
                }
                let file = disk.open(path).await.unwrap();
                let len = usize::try_from(disk.len(file).await.unwrap()).unwrap();
                let (mut io, mut bytes) = (AlignedBuf::zeroed(1 << 16), Vec::new());
                let read = read_all(disk, file, 0, len, &mut io, &mut bytes).await;
                read.unwrap();
                std::fs::write(root.join(path), bytes).unwrap();
            }
        }
    });
    copied.unwrap();
    directory
}

#[test]
fn good_databases() {
    for crash in [false, true] {
        let (out, code) = database(crash).check();
        assert_eq!(code, ExitCode::SUCCESS, "{out}");
        for line in [
            "tables: 1\n",
            "indexes: 1\n",
            "rows: 4000\n",
            "stale_index_entries: 0\n",
            "free_pages: 0\n",
            "status: ok\n",
        ] {
            assert!(out.contains(line), "{out}");
        }
    }
}

#[test]
fn damaged_databases() {
    let damaged = ExitCode::from(3);
    // A copy of the manifest, as a crash can leave it.
    let directory = database(false);
    directory.edit("MANIFEST.a", |bytes| bytes[100] ^= 1);
    let (out, code) = directory.check();
    assert_eq!(code, ExitCode::SUCCESS, "{out}");
    assert!(out.contains("\nnote: MANIFEST.a: "), "{out}");
    // Both: damaged, as the server says (review 11A).
    directory.edit("MANIFEST.b", |bytes| bytes.truncate(10));
    let (out, code) = directory.check();
    assert_eq!(code, damaged, "{out}");
    assert!(out.contains("no valid manifest"), "{out}");

    // A flipped bit anywhere in the pages.
    for slot in 1..9 {
        let directory = database(false);
        directory.edit(PAGE_FILE, |bytes| bytes[slot * PAGE_SIZE + 5000] ^= 4);
        let (out, code) = directory.check();
        assert_eq!(code, damaged, "{out}");
        assert!(out.ends_with("status: damaged\n"), "{out}");
    }
    // A page of the index with a right checksum and one entry too few.
    let directory = database(false);
    let id = Manifest::decode(&std::fs::read(directory.0.join(FILES[0])).unwrap());
    let codec = PageCodec::new(id.unwrap().log.cluster_id);
    let mut changed = false;
    directory.edit(PAGE_FILE, |bytes| {
        for (slot, page) in (0..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(3) {
            let count = u16::from_le_bytes([page[28], page[29]]);
            // A leaf of an index.
            if page[4] == 4 && page[27] == 0x80 && !changed {
                page[28..30].copy_from_slice(&(count - 1).to_le_bytes());
                codec.seal(columnite_base::id::Slot::new(slot).unwrap(), page);
                changed = true;
            }
        }
    });
    let (out, code) = directory.check();
    assert_eq!(code, damaged, "{out}");
    assert!(out.contains("the sizes do not add up"), "{out}");
}

#[test]
fn what_cannot_be_checked() {
    let unable = ExitCode::from(1);
    let directory = Directory(std::env::temp_dir().join("columnitectl-none"));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let read = |_: &str, _: Option<(u64, usize)>| unreachable!();
    let args = ["check", directory.0.to_str().unwrap()];
    assert_eq!(crate::run_with(args, &read, &mut out, &mut err), unable);

    let directory = Directory::new();
    let none = check(directory.0.to_str().unwrap()).unwrap_err();
    assert!(matches!(none, CheckError::Unable(_)), "{none:?}");

    let directory = database(true);
    // Too little memory for what the recovery changes.
    crate::check::GEOMETRY.with(|g| g.set(Geometry::new(1 << 20).unwrap()));
    let found = check_with(&directory.0, 1 << 16);
    crate::check::GEOMETRY.with(|g| g.set(Geometry::DEFAULT));
    let Err(CheckError::Unable(e)) = found else {
        panic!("64 KiB are enough");
    };
    assert!(e.contains("the limit of this check"), "{e}");
    // Somebody else has it.
    let lock = File::open(&directory.0).unwrap();
    lock.lock().unwrap();
    let (out, code) = directory.check();
    assert_eq!(code, unable);
    assert!(out.contains("a server or another check uses it"), "{out}");
    drop(lock);
    assert_eq!(directory.check().1, ExitCode::SUCCESS);

    #[cfg(unix)]
    {
        let wal = directory.0.join("wal");
        let moved = Directory::new();
        std::fs::rename(&wal, moved.0.join("wal")).unwrap();
        std::os::unix::fs::symlink(moved.0.join("wal"), &wal).unwrap();
        let (out, code) = directory.check();
        assert_eq!(code, unable);
        assert!(out.contains("neither file nor directory"), "{out}");
    }
}

/// The overlay behaves like the simulator's disk, whatever is done.
#[test]
fn the_overlay_is_a_disk() {
    for seed in 0..60 {
        let directory = Directory::new();
        let rng = SimEnv::new(seed, SimConfig::default());
        // Files that exist: their lengths are no multiples of a block.
        for (name, len) in [("a", 10_000), ("b", 4096), ("c", 0)] {
            let bytes: Vec<u8> = (0..len).map(|_| rng.next_u64().to_le_bytes()[0]).collect();
            std::fs::write(directory.0.join(name), &bytes).unwrap();
        }
        std::fs::create_dir(directory.0.join("wal")).unwrap();
        let before = std::fs::read(directory.0.join("a")).unwrap();
        let overlay = OverlayEnv::new(&directory.0, 1 << 30).unwrap();
        let root = directory.0.clone();
        let o = overlay.clone();
        let compared = overlay.run(async move {
            // The model is in a directory of the simulator's own disk, which
            // has the handles of the overlay as well.
            let (a, b) = (o.sim.disk(), o.disk());
            a.create_dir("m").await.unwrap();
            b.sync_dir("").await.unwrap();
            // The model starts with the same files.
            a.create_dir("m/wal").await.unwrap();
            for name in ["a", "b", "c"] {
                let bytes = std::fs::read(root.join(name)).unwrap();
                copy(a, &format!("m/{name}"), &bytes).await;
            }
            for _ in 0..300 {
                step(&rng, a, b).await;
            }
        });
        compared.unwrap();
        let after = std::fs::read(directory.0.join("a")).unwrap();
        assert!(after.iter().eq(&before));
    }
}

/// Blocks of files that are gone leave the count of what is in memory, and
/// a name of a directory is not taken over (review 11A).
#[test]
fn the_overlay_forgets_what_is_gone() {
    let directory = Directory::new();
    std::fs::create_dir(directory.0.join("wal")).unwrap();
    let overlay = OverlayEnv::new(&directory.0, 4 * ALIGN as u64).unwrap();
    let o = overlay.clone();
    let done = overlay.run(async move {
        let disk = o.disk();
        let block = || AlignedBuf::from_slice(&[7; 2 * ALIGN]);
        for round in 0..10 {
            // Removed while open, renamed over, and cut off.
            let (x, y) = (
                disk.create("x").await.unwrap(),
                disk.create("y").await.unwrap(),
            );
            assert_eq!(
                disk.write_at(x, 0, block()).await.0,
                Ok(2 * ALIGN),
                "{round}"
            );
            assert_eq!(
                disk.write_at(y, 0, block()).await.0,
                Ok(2 * ALIGN),
                "{round}"
            );
            disk.remove("x").await.unwrap();
            disk.close(x).await.unwrap();
            disk.close(y).await.unwrap();
            let z = disk.create("z").await.unwrap();
            disk.close(z).await.unwrap();
            disk.rename("y", "z").await.unwrap();
            disk.remove("z").await.unwrap();
        }
        assert_eq!(
            disk.rename("wal", "wal").await,
            Err(SysError::AlreadyExists)
        );
        let w = disk.create("w").await.unwrap();
        disk.close(w).await.unwrap();
        assert_eq!(disk.rename("w", "wal").await, Err(SysError::AlreadyExists));
    });
    done.unwrap();
}

async fn copy<D: Disk>(disk: &D, name: &str, bytes: &[u8]) {
    let file = disk.create(name).await.unwrap();
    let mut padded = bytes.to_vec();
    padded.resize(bytes.len().next_multiple_of(ALIGN), 0);
    if !padded.is_empty() {
        let (written, _) = disk
            .write_at(file, 0, AlignedBuf::from_slice(&padded))
            .await;
        assert_eq!(written, Ok(padded.len()));
    }
    disk.set_len(file, bytes.len() as u64).await.unwrap();
    disk.close(file).await.unwrap();
}

/// Does the same on both, and compares. The files of `a` are in `m`.
async fn step<A: Disk, B: Disk>(rng: &SimEnv, a: &A, b: &B) {
    const NAMES: [&str; 6] = ["a", "b", "c", "wal/x", "wal/y", "none/z"];
    let name = || NAMES[usize::try_from(rng.below(6)).unwrap()];
    let (from, to) = (name(), name());
    let (a_from, a_to) = (&format!("m/{from}"), &format!("m/{to}"));
    match rng.below(9) {
        0 => {
            let (x, y) = (a.create(a_from).await, b.create(from).await);
            assert_eq!(x.is_ok(), y.is_ok(), "create {from}");
            if let (Ok(x), Ok(y)) = (x, y) {
                a.close(x).await.unwrap();
                b.close(y).await.unwrap();
            }
        }
        1 => assert_eq!(a.remove(a_from).await.is_ok(), b.remove(from).await.is_ok()),
        2 if from != to => {
            let (x, y) = (a.rename(a_from, a_to).await, b.rename(from, to).await);
            assert_eq!(x.is_ok(), y.is_ok(), "rename {from} {to}");
        }
        3 => {
            for directory in ["", "wal", "none"] {
                let model = format!("m/{directory}");
                let x = a.list(model.trim_end_matches('/')).await;
                assert_eq!(x.ok(), b.list(directory).await.ok());
            }
        }
        _ => {
            let (x, y) = (a.open(a_from).await, b.open(from).await);
            assert_eq!(x.is_ok(), y.is_ok(), "open {from}");
            let (Ok(x), Ok(y)) = (x, y) else {
                return;
            };
            // Both have it open while its name may go.
            let gone = rng.below(6) == 0;
            if gone {
                a.remove(a_from).await.unwrap();
                b.remove(from).await.unwrap();
            }
            for _ in 0..4 {
                change(rng, a, x, b, y).await;
            }
            assert!(contents(a, x).await == contents(b, y).await, "{from}");
            a.close(x).await.unwrap();
            b.close(y).await.unwrap();
            assert_eq!(b.len(y).await, Err(SysError::BadHandle));
        }
    }
}

async fn change<A: Disk, B: Disk>(
    rng: &SimEnv,
    a: &A,
    x: columnite_sys::FileId,
    b: &B,
    y: columnite_sys::FileId,
) {
    let offset = rng.below(6) * ALIGN as u64;
    match rng.below(4) {
        0 | 1 => {
            let len = usize::try_from(1 + rng.below(3)).unwrap() * ALIGN;
            let mut bytes = vec![0; len];
            if rng.below(4) != 0 {
                rng.fill(&mut bytes);
            }
            for (done, _) in [
                a.write_at(x, offset, AlignedBuf::from_slice(&bytes)).await,
                b.write_at(y, offset, AlignedBuf::from_slice(&bytes)).await,
            ] {
                assert_eq!(done, Ok(len));
            }
        }
        2 => {
            let len = rng.below(30_000);
            a.set_len(x, len).await.unwrap();
            b.set_len(y, len).await.unwrap();
        }
        _ => {
            a.allocate(x, offset, 5000).await.unwrap();
            b.allocate(y, offset, 5000).await.unwrap();
            b.fsync(y).await.unwrap();
            let odd = b.read_at(y, 1, AlignedBuf::zeroed(ALIGN)).await.0;
            assert!(odd.is_err());
        }
    }
}

async fn contents<D: Disk>(disk: &D, file: columnite_sys::FileId) -> Vec<u8> {
    let len = usize::try_from(disk.len(file).await.unwrap()).unwrap();
    let (mut io, mut bytes) = (AlignedBuf::zeroed(3 * ALIGN), Vec::new());
    let read = read_all(disk, file, 0, len, &mut io, &mut bytes).await;
    read.unwrap();
    bytes
}

#[test]
fn readonly_files_unchanged_and_flock_excludes_concurrent_holder() {
    let directory = database(true);
    let snapshot = || {
        let mut meta = BTreeMap::new();
        for sub in ["", "wal", "pages"] {
            for entry in std::fs::read_dir(directory.0.join(sub)).unwrap() {
                let path = entry.unwrap().path();
                if path.is_file() {
                    let rel = path
                        .strip_prefix(&directory.0)
                        .unwrap()
                        .display()
                        .to_string();
                    let m = std::fs::metadata(&path).unwrap();
                    meta.insert(
                        rel,
                        (m.len(), m.modified().ok(), std::fs::read(&path).unwrap()),
                    );
                }
            }
        }
        meta
    };
    let before = snapshot();
    // Make every real file 0o444 read-only so the OS itself forbids any write open.
    for rel in before.keys() {
        let path = directory.0.join(rel);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).unwrap();
    }
    let (out, code) = directory.check();
    let after = snapshot();
    // Restore write permissions before assertions so Drop can clean up.
    for rel in before.keys() {
        let path = directory.0.join(rel);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(&path, perms);
    }
    assert_eq!(code, ExitCode::SUCCESS, "{out}");
    assert_eq!(before, after, "check modified file metadata or contents");

    // While an exclusive flock is held on the directory, check must refuse with exit 1.
    let lock = File::open(&directory.0).unwrap();
    lock.try_lock().unwrap();
    let (locked_out, locked_code) = directory.check();
    assert_eq!(locked_code, ExitCode::from(1), "{locked_out}");
    assert!(
        locked_out.contains("a server or another check uses it"),
        "{locked_out}"
    );
    drop(lock);

    // On Linux, also prove mutual exclusion against the server's real `UringRuntime` lock.
    #[cfg(target_os = "linux")]
    {
        let rt = columnite_sys::uring::UringRuntime::new(&directory.0).unwrap();
        let (rt_out, rt_code) = directory.check();
        assert_eq!(rt_code, ExitCode::from(1), "{rt_out}");
        assert!(
            rt_out.contains("a server or another check uses it"),
            "{rt_out}"
        );
        drop(rt);
        assert_eq!(directory.check().1, ExitCode::SUCCESS);
    }
}

#[test]
fn page_ahead_of_log_refused_by_server_but_passed_by_check() {
    use columnite_storage::table::FIRST_ROW;

    let directory = database(false);
    let manifest = super::manifest(&directory.0).unwrap().0.unwrap();
    let codec = PageCodec::new(manifest.log.cluster_id);

    // Measure the exact WAL insert position right after `Database::open` (as on a starting server).
    let probe_env = OverlayEnv::new(&directory.0, MAX_OVERLAY).unwrap();
    let probe_cfg = Config {
        geometry: manifest.log.geometry,
        log_buffer: MIN_LOG_BUFFER,
        versions: MIN_VERSIONS,
        budget: MemoryBudget::root("probe", Limit::Unlimited),
        max_frames: FRAMES,
        grow_by: 1 << 20,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::OFF,
        free_trees: true,
    };
    let server_open_end = probe_env
        .run({
            let e = probe_env.clone();
            async move {
                let db = Database::open(e, probe_cfg).await.unwrap();
                let pos = db.store().wal().insert_position();
                db.close().await.unwrap();
                pos
            }
        })
        .unwrap();

    // Stamp a hot-row page (`type == 5`) with `page_lsn = server_open_end + 8` and reseal it.
    let future_lsn = server_open_end.get() + 8;
    let mut patched = false;
    directory.edit(PAGE_FILE, |bytes| {
        for (slot, page) in (0u64..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(3) {
            if page[4] == 5 && !patched {
                page[8..16].copy_from_slice(&future_lsn.to_le_bytes());
                codec.seal(columnite_base::id::Slot::new(slot).unwrap(), page);
                patched = true;
            }
        }
    });
    assert!(patched, "expected at least one hot-row page");

    // 1. The engine itself (`Database::open` + `table.scan`) refuses this page with `XX001`.
    let srv_env = OverlayEnv::new(&directory.0, MAX_OVERLAY).unwrap();
    let srv_cfg = Config {
        geometry: manifest.log.geometry,
        log_buffer: MIN_LOG_BUFFER,
        versions: MIN_VERSIONS,
        budget: MemoryBudget::root("srv", Limit::Unlimited),
        max_frames: FRAMES,
        grow_by: 1 << 20,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::DEFAULT,
        free_trees: true,
    };
    let schema = Schema {
        version: 1,
        columns: vec![Column {
            id: 1,
            data_type: DataType::Int8,
            nullable: false,
        }],
        indexes: vec![IndexSchema {
            columns: vec![(0, false)],
            unique: true,
        }],
    };
    let srv_state = srv_env
        .run({
            let e = srv_env.clone();
            async move {
                let db = Database::open(e, srv_cfg).await.unwrap();
                let roots = db.tables().await.unwrap().remove(0);
                let table = db.table(roots.table, &schema, &roots.index_ids()).await?;
                let mut from = Some(FIRST_ROW);
                while let Some(next) = from {
                    let batch = table.scan(next).await?;
                    from = batch.peek().next;
                }
                Ok::<_, columnite_storage::table::TableError>(())
            }
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(
        srv_state.sqlstate(),
        SqlState::DATA_CORRUPTED,
        "{srv_state}"
    );

    // 2. `columnitectl check` must therefore also report the database as damaged (exit 3).
    let (out, code) = directory.check();
    assert_eq!(
        code,
        ExitCode::from(3),
        "server refused database with XX001 ({srv_state}), yet check returned {code:?}:\n{out}"
    );
}

#[test]
fn both_manifests_corrupt_must_exit_damaged_like_engine() {
    let directory = database(false);
    let manifest = super::manifest(&directory.0).unwrap().0.unwrap();
    directory.edit("MANIFEST.a", |bytes| bytes[100] ^= 1);
    directory.edit("MANIFEST.b", |bytes| bytes[100] ^= 2);

    // Engine classifies two corrupt (readable) manifests as `XX001` (`DATA_CORRUPTED`).
    let env = OverlayEnv::new(&directory.0, MAX_OVERLAY).unwrap();
    let cfg = Config {
        geometry: manifest.log.geometry,
        log_buffer: MIN_LOG_BUFFER,
        versions: MIN_VERSIONS,
        budget: MemoryBudget::root("m", Limit::Unlimited),
        max_frames: FRAMES,
        grow_by: 1 << 20,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::OFF,
        free_trees: true,
    };
    let err = env
        .run({
            let e = env.clone();
            async move { Database::open(e, cfg).await.err().unwrap() }
        })
        .unwrap();
    assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "{err}");

    let (out, code) = directory.check();
    assert_eq!(
        code,
        ExitCode::from(3),
        "engine opening failed with XX001 ({err}), yet check exited {code:?}:\n{out}"
    );
}

#[test]
fn overlay_remove_must_reclaim_used_blocks_below_limit() {
    let directory = Directory::new();
    std::fs::create_dir(directory.0.join("wal")).unwrap();
    // 64 KiB limit (16 blocks); each iteration keeps at most 16 KiB (4 blocks) live at once.
    let overlay = OverlayEnv::new(&directory.0, 64 << 10).unwrap();
    let o = overlay.clone();
    overlay
        .run(async move {
            let disk = o.disk();
            for i in 0..10 {
                let f = disk.create("wal/seg.tmp").await.unwrap();
                let buf = AlignedBuf::from_slice(&[0xAB; 16 << 10]);
                let (res, _) = disk.write_at(f, 0, buf).await;
                assert_eq!(
                    res,
                    Ok(16 << 10),
                    "iteration {i}: live overlay data is 16 KiB (<= 64 KiB limit), failed with {:?}",
                    o.failure()
                );
                disk.close(f).await.unwrap();
                disk.remove("wal/seg.tmp").await.unwrap();
            }
        })
        .unwrap();
}

#[test]
fn crashed_metadata_lock_exclusion_and_two_flipped_bits() {
    use columnite_buffer::page::PageType;

    // 1. Crashed database check leaves every file's bytes, size and mtime untouched,
    //    and shares the exclusive directory flock.
    let crashed = database(true);
    let snapshot = |dir: &Directory| {
        let mut snap = BTreeMap::new();
        for sub in ["", "wal", "pages"] {
            for entry in std::fs::read_dir(dir.0.join(sub)).unwrap() {
                let path = entry.unwrap().path();
                if path.is_file() {
                    let meta = std::fs::metadata(&path).unwrap();
                    let rel = path.strip_prefix(&dir.0).unwrap().display().to_string();
                    snap.insert(
                        rel,
                        (
                            meta.len(),
                            meta.modified().ok(),
                            std::fs::read(&path).unwrap(),
                        ),
                    );
                }
            }
        }
        snap
    };
    let before = snapshot(&crashed);
    let (out, code) = crashed.check();
    assert_eq!(code, ExitCode::SUCCESS, "{out}");
    assert_eq!(snapshot(&crashed), before);

    let held = File::open(&crashed.0).unwrap();
    held.try_lock().unwrap();
    let (locked_out, locked_code) = crashed.check();
    assert_eq!(locked_code, ExitCode::from(1), "{locked_out}");
    assert!(
        locked_out.contains("a server or another check uses it"),
        "{locked_out}"
    );
    drop(held);
    assert_eq!(crashed.check().1, ExitCode::SUCCESS);

    // 2. Flip one bit in a mapping page and one in a hot-row page: exit 3,
    //    blames the mapping slot's checksum, and does not blame the hot-row slot.
    let closed = database(false);
    let (mut mapping_slot, mut hot_slot) = (None, None);
    closed.edit(PAGE_FILE, |bytes| {
        for (slot, page) in (0u64..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(2) {
            if page[4] == PageType::Mapping as u8 && mapping_slot.is_none() {
                page[200] ^= 0x01;
                mapping_slot = Some(slot);
            } else if page[4] == PageType::HotRow as u8 && hot_slot.is_none() {
                page[400] ^= 0x80;
                hot_slot = Some(slot);
            }
        }
    });
    let (mapping_slot, hot_slot) = (mapping_slot.unwrap(), hot_slot.unwrap());
    let (out, code) = closed.check();
    assert_eq!(code, ExitCode::from(3), "{out}");
    assert!(out.contains(&format!("slot {mapping_slot}")), "{out}");
    assert!(out.contains("checksum mismatch"), "{out}");
    assert!(!out.contains(&format!("slot {hot_slot}")), "{out}");
    assert!(out.ends_with("status: damaged\n"), "{out}");
}

#[test]
fn newer_type_headers_truncated_slots_and_foreign_pages() {
    use columnite_base::id::{PageId, Slot};
    use columnite_buffer::page::{Owner, PageHeader, PageType};

    // 3. dump-page on newer type format (format = 9) for types 3, 4, 5, 7,
    //    plus truncated slot and foreign database status lines.
    let codec = PageCodec::new([0x42; 16]);
    for (page_type, name) in [
        (PageType::BtreeInner, "btree-inner"),
        (PageType::BtreeLeaf, "btree-leaf"),
        (PageType::HotRow, "hot-row"),
        (PageType::SystemRoot, "system-root"),
    ] {
        let mut page = vec![0u8; PAGE_SIZE];
        let mut h = PageHeader::new(page_type, PageId::new(17), Owner::SYSTEM);
        h.flags = 0x5a;
        h.format = 9;
        h.page_lsn = Lsn::new(8192);
        h.count = 11;
        h.free = 900;
        h.write_to(&mut page);
        codec.seal(Slot::MIN, &mut page);
        let rendered = crate::dump_page(Some(Slot::MIN), &page, &Ok(codec));
        assert!(
            rendered.contains(&format!("header: unknown {name} page format 9\n")),
            "{rendered}"
        );
        for field in [
            "flags: 0x5a\n",
            "page_lsn: 8192\n",
            "page_id: 17\n",
            "count: 11\n",
            "free: 900\n",
        ] {
            assert!(rendered.contains(field), "missing {field} in {rendered}");
        }
        assert!(
            rendered.ends_with(&format!("status: unknown {name} page format 9\n")),
            "{rendered}"
        );
        assert!(!rendered.contains("status: ok"), "{rendered}");
    }
    let trunc = crate::dump_page(Some(Slot::MIN), &[0xAA; 500], &Ok(codec));
    assert!(
        trunc.ends_with("status: truncated: 500 of 16384 bytes\n"),
        "{trunc}"
    );
    let mut foreign = vec![0u8; PAGE_SIZE];
    PageHeader::new(PageType::HotRow, PageId::new(3), Owner::SYSTEM).write_to(&mut foreign);
    codec.seal(Slot::MIN, &mut foreign);
    let other_codec = PageCodec::new([0x99; 16]);
    let foreign_out = crate::dump_page(Some(Slot::MIN), &foreign, &Ok(other_codec));
    assert!(
        foreign_out.contains("written by another database or to another slot"),
        "{foreign_out}"
    );
    assert!(!foreign_out.ends_with("status: ok\n"), "{foreign_out}");
}

#[test]
fn xx001_opening_faults_exit_damaged_not_unable() {
    let damaged = ExitCode::from(3);

    // 1. Both manifest copies corrupted by bit rot: `Manifests::open` classifies
    //    `NoCopy([Invalid(..), Invalid(..)])` as `SqlState::DATA_CORRUPTED` (XX001).
    let both_corrupt = database(false);
    both_corrupt.edit("MANIFEST.a", |bytes| bytes[100] ^= 1);
    both_corrupt.edit("MANIFEST.b", |bytes| bytes[100] ^= 1);
    let (_, code_corrupt) = both_corrupt.check();

    // 2. Both manifests missing while `wal/` and `pages/` exist: `Manifests::open`
    //    returns `ManifestError::Lost("the manifest")` (`XX001`).
    let lost_manifests = database(false);
    std::fs::remove_file(lost_manifests.0.join("MANIFEST.a")).unwrap();
    std::fs::remove_file(lost_manifests.0.join("MANIFEST.b")).unwrap();
    let (_, code_lost) = lost_manifests.check();

    // 3. `pages/main.db` truncated to 2 slots (missing mapping root in slot 2):
    //    `verify` classifies `< 3` slots as `XX001` ("the file is too short").
    let short_pages = database(false);
    short_pages.edit(PAGE_FILE, |bytes| bytes.truncate(2 * PAGE_SIZE));
    let (_, code_short) = short_pages.check();

    assert_eq!(
        [
            ("corrupt_manifests", code_corrupt),
            ("lost_manifests", code_lost),
            ("truncated_page_file", code_short),
        ],
        [
            ("corrupt_manifests", damaged),
            ("lost_manifests", damaged),
            ("truncated_page_file", damaged),
        ]
    );
}

#[test]
fn overlay_subtracts_blocks_of_removed_files() {
    let directory = Directory::new();
    std::fs::create_dir(directory.0.join("wal")).unwrap();
    // 128 KiB limit (32 blocks). Writing and removing one 64 KiB file at a time
    // never holds more than 64 KiB in memory.
    let overlay = OverlayEnv::new(&directory.0, 128 << 10).unwrap();
    let o = overlay.clone();
    overlay
        .run(async move {
            let disk = o.disk();
            for i in 0..4 {
                let path = format!("wal/seg-{i}.tmp");
                let file = disk.create(&path).await.unwrap();
                let buf = AlignedBuf::from_slice(&vec![0xA5; 64 << 10]);
                let (res, _) = disk.write_at(file, 0, buf).await;
                assert_eq!(res, Ok(64 << 10), "iteration {i} failed: {:?}", o.failure());
                disk.close(file).await.unwrap();
                disk.remove(&path).await.unwrap();
            }
        })
        .unwrap();
}

#[test]
fn overlay_refuses_rename_over_existing_directory() {
    let directory = Directory::new();
    std::fs::write(directory.0.join("a"), b"hello").unwrap();
    std::fs::create_dir(directory.0.join("wal")).unwrap();
    let overlay = OverlayEnv::new(&directory.0, 1 << 20).unwrap();
    let o = overlay.clone();
    overlay
        .run(async move {
            let (sim, ov) = (o.sim.disk(), o.disk());
            sim.create_dir("m").await.unwrap();
            sim.create_dir("m/wal").await.unwrap();
            copy(sim, "m/a", b"hello").await;

            let sim_res = sim.rename("m/a", "m/wal").await;
            let ov_res = ov.rename("a", "wal").await;
            assert_eq!(
                sim_res.is_ok(),
                ov_res.is_ok(),
                "SimDisk returned {sim_res:?}, Overlay returned {ov_res:?} (list: {:?})",
                ov.list("").await
            );
        })
        .unwrap();
}

#[test]
fn review_newer_page_format_must_exit_unable_not_damaged() {
    use columnite_base::id::Slot;
    use columnite_storage::table::FIRST_ROW;

    let directory = database(false);
    let manifest = super::manifest(&directory.0).unwrap().0.unwrap();
    let codec = PageCodec::new(manifest.log.cluster_id);

    // Stamp a hot-row page (`type == 5`) with newer page format `9` (bytes 6..8)
    // and reseal with a valid CRC32C.
    let mut patched = false;
    directory.edit(PAGE_FILE, |bytes| {
        for (slot, page) in (0u64..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(3) {
            if page[4] == 5 && !patched {
                page[6..8].copy_from_slice(&9_u16.to_le_bytes());
                codec.seal(Slot::new(slot).unwrap(), page);
                patched = true;
            }
        }
    });
    assert!(patched, "expected at least one hot-row page");

    // 1. Confirm `Database` / `Pool` classifies reading this page as `0A000`
    //    (`FEATURE_NOT_SUPPORTED`), distinguishing a newer format from `XX001` damage.
    let srv_env = OverlayEnv::new(&directory.0, MAX_OVERLAY).unwrap();
    let srv_cfg = Config {
        geometry: manifest.log.geometry,
        log_buffer: MIN_LOG_BUFFER,
        versions: MIN_VERSIONS,
        budget: MemoryBudget::root("srv", Limit::Unlimited),
        max_frames: FRAMES,
        grow_by: 1 << 20,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::OFF,
        free_trees: true,
    };
    let schema = Schema {
        version: 1,
        columns: vec![Column {
            id: 1,
            data_type: DataType::Int8,
            nullable: false,
        }],
        indexes: vec![IndexSchema {
            columns: vec![(0, false)],
            unique: true,
        }],
    };
    let srv_err = srv_env
        .run({
            let e = srv_env.clone();
            async move {
                let db = Database::open(e, srv_cfg).await.unwrap();
                let roots = db.tables().await.unwrap().remove(0);
                let table = db.table(roots.table, &schema, &roots.index_ids()).await?;
                let mut from = Some(FIRST_ROW);
                while let Some(next) = from {
                    let batch = table.scan(next).await?;
                    from = batch.peek().next;
                }
                Ok::<_, columnite_storage::table::TableError>(())
            }
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(
        srv_err.sqlstate(),
        SqlState::FEATURE_NOT_SUPPORTED,
        "{srv_err}"
    );

    // 2. `columnitectl check` must exit 1 ("could not check"), not 3 ("damaged").
    let (out, code) = directory.check();
    assert_eq!(
        code,
        ExitCode::from(1),
        "engine reported 0A000 FEATURE_NOT_SUPPORTED ({srv_err}), yet check exited {code:?}:\n{out}"
    );
}

#[test]
fn review_unmapped_high_slot_wal_record_must_not_pass_check() {
    use columnite_base::id::{RowId, Slot, TableId};
    use columnite_buffer::page::Owner;
    use columnite_hot::page::{INIT as HOT_INIT, RM_HOT, init_body};
    use columnite_wal::record::{RecordHeader, Seed, stamp};
    use columnite_wal::segment::file_name;

    let directory = database(false);
    let manifest = super::manifest(&directory.0).unwrap().0.unwrap();

    // Append one valid-CRC WAL group at `manifest.anchor.end` for unmapped
    // `PageId(99_999)` claiming `Slot::MAX` (`4_294_967_295`, ~64 TiB offset).
    let owner = Owner::table(TableId::new(1)).unwrap();
    let cols = [Column {
        id: 1,
        data_type: DataType::Int8,
        nullable: false,
    }];
    let init = init_body(owner, 1, RowId::new(999_999), 4, &cols);
    let mut body = Vec::new();
    body.extend_from_slice(&99_999_u64.to_le_bytes());
    body.extend_from_slice(&u32::try_from(Slot::MAX.get()).unwrap().to_le_bytes());
    body.extend_from_slice(&1_u32.to_le_bytes()); // Base::Empty
    body.extend_from_slice(&init);

    let hdr = RecordHeader {
        rm: RM_HOT,
        kind: HOT_INIT,
        group_end: true,
        page_images: false,
        space: 0,
        txn: None,
    };
    let mut rec = Vec::new();
    hdr.append_to(&body, &mut rec).unwrap();
    let start_lsn = manifest.anchor.end;
    stamp(
        Seed::new(&manifest.log),
        &mut rec,
        start_lsn,
        manifest.anchor.crc,
        start_lsn,
    );

    let (seg_no, seg_off) = manifest.log.geometry.locate(start_lsn);
    let seg_rel = format!("wal/{}", file_name(seg_no));
    directory.edit(&seg_rel, |bytes| {
        bytes[seg_off..seg_off + rec.len()].copy_from_slice(&rec);
    });

    let (out, code) = directory.check();
    assert_eq!(
        code,
        ExitCode::from(3),
        "check returned {code:?} on a corrupt WAL record writing unmapped PageId(99999) to Slot::MAX:\n{out}"
    );
}

fn copy_sim_to_dir(env: &SimEnv) -> Directory {
    let directory = Directory::new();
    let (sim, root) = (env.clone(), directory.0.clone());
    env.block_on(async move {
        let disk = sim.disk();
        for part in ["", "wal", "pages"] {
            for name in disk.list(part).await.unwrap() {
                let path = [part, &name].join("/");
                let path = path.trim_start_matches('/');
                if matches!(path, "wal" | "pages") {
                    std::fs::create_dir(root.join(path)).unwrap();
                    continue;
                }
                let file = disk.open(path).await.unwrap();
                let len = usize::try_from(disk.len(file).await.unwrap()).unwrap();
                let (mut io, mut bytes) = (AlignedBuf::zeroed(1 << 16), Vec::new());
                read_all(disk, file, 0, len, &mut io, &mut bytes)
                    .await
                    .unwrap();
                std::fs::write(root.join(path), bytes).unwrap();
            }
        }
    })
    .unwrap();
    directory
}

fn zero_column_hot_directory() -> Directory {
    use columnite_base::id::Slot;
    use columnite_storage::table::FIRST_ROW;

    let env = SimEnv::new(19, SimConfig::default());
    let sim = env.clone();
    env.block_on(async move {
        let cfg = config();
        create(sim.clone(), cfg.geometry, &cfg.budget)
            .await
            .unwrap();
        let db = Database::open(sim, cfg).await.unwrap();
        let one = Schema {
            version: 1,
            columns: vec![Column {
                id: 1,
                data_type: DataType::Int8,
                nullable: false,
            }],
            indexes: vec![],
        };
        let table = db.create_table(one).await.unwrap();
        let ins = table.insert(&[Datum::Int8(7)]).await.unwrap();
        table.confirm(ins).await.unwrap();
        let del = table.delete(FIRST_ROW).await.unwrap();
        table.confirm(del).await.unwrap();
        db.checkpoint().await.unwrap();
        db.close().await.unwrap();
    })
    .unwrap();
    let dir = copy_sim_to_dir(&env);
    let m0 = Manifest::decode(&std::fs::read(dir.0.join(FILES[0])).unwrap()).unwrap();
    let codec0 = PageCodec::new(m0.log.cluster_id);
    dir.edit(PAGE_FILE, |bytes| {
        for (raw_slot, page) in (0u64..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(3) {
            if page[4] == 5 {
                page[28..30].copy_from_slice(&0u16.to_le_bytes());
                page[30..32].copy_from_slice(&16_320u16.to_le_bytes());
                page[44..46].copy_from_slice(&1u16.to_le_bytes());
                page[46..48].copy_from_slice(&0u16.to_le_bytes());
                page[48..16_320].fill(0);
                codec0.seal(Slot::new(raw_slot).unwrap(), page);
            }
        }
    });
    dir
}

#[test]
fn check_rejects_zero_column_and_mixed_schema_hot_pages_that_server_refuses() {
    use columnite_base::error::{SqlError, SqlState};
    use columnite_base::id::{Slot, TableId};
    use columnite_storage::table::{FIRST_ROW, TableError};

    // Case 1: Mixed `schema_version` across two `HotRow` pages of the same table.
    let mixed = database(false);
    let manifest = Manifest::decode(&std::fs::read(mixed.0.join(FILES[0])).unwrap()).unwrap();
    let codec = PageCodec::new(manifest.log.cluster_id);
    let mut tampered = false;
    mixed.edit(PAGE_FILE, |bytes| {
        for (raw_slot, page) in (0u64..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(3) {
            if page[4] == 5 && page[32..40] == 1u64.to_le_bytes() {
                page[40..44].copy_from_slice(&2u32.to_le_bytes());
                codec.seal(Slot::new(raw_slot).unwrap(), page);
                tampered = true;
                break;
            }
        }
    });
    assert!(tampered, "expected first HotRow page");

    let overlay = OverlayEnv::new(&mixed.0, 1 << 30).unwrap();
    let ov_env = overlay.clone();
    overlay
        .run(async move {
            let db = Database::open(ov_env, config()).await.unwrap();
            let v1 = Schema {
                version: 1,
                columns: vec![Column {
                    id: 1,
                    data_type: DataType::Int8,
                    nullable: false,
                }],
                indexes: vec![IndexSchema {
                    columns: vec![(0, false)],
                    unique: true,
                }],
            };
            let v2 = Schema {
                version: 2,
                ..v1.clone()
            };
            let ids: Vec<_> = (1..)
                .take(v1.indexes.len())
                .map(columnite_base::id::IndexId::new)
                .collect();
            // Damage since broad review B1: the first page agrees with v2.
            let refused = db.table(TableId::new(1), &v2, &ids).await.err().unwrap();
            assert!(
                matches!(refused, TableError::Schema | TableError::Damaged(_)),
                "{refused:?}"
            );
            let table = db.table(TableId::new(1), &v1, &ids).await.unwrap();
            let scan_err = table.scan(FIRST_ROW).await.err().unwrap();
            assert_eq!(scan_err.sqlstate(), SqlState::DATA_CORRUPTED);
            drop(table);
            db.close().await.unwrap();
        })
        .unwrap();
    let (mixed_out, mixed_code) = mixed.check();

    // Case 2: A `HotRow` page with `columns == 0` (`hot.md:55` requires >= 1 column).
    let zero_cols = zero_column_hot_directory();
    let overlay0 = OverlayEnv::new(&zero_cols.0, 1 << 30).unwrap();
    let ov0 = overlay0.clone();
    overlay0
        .run(async move {
            let db = Database::open(ov0, config()).await.unwrap();
            for cols in [
                vec![],
                vec![Column {
                    id: 1,
                    data_type: DataType::Int8,
                    nullable: false,
                }],
            ] {
                let candidate = Schema {
                    version: 1,
                    columns: cols,
                    indexes: vec![],
                };
                // Damage since broad review A2: no page has 0 columns.
                let refused = db
                    .table(TableId::new(1), &candidate, &[])
                    .await
                    .err()
                    .unwrap();
                assert!(
                    refused == TableError::Schema || refused.sqlstate() == SqlState::DATA_CORRUPTED,
                    "{refused:?}"
                );
            }
            db.close().await.unwrap();
        })
        .unwrap();
    let (zero_out, zero_code) = zero_cols.check();

    assert_eq!(
        (mixed_code, zero_code),
        (ExitCode::from(3), ExitCode::from(3)),
        "columnitectl check reported ok on tables the server refuses:\nmixed:\n{mixed_out}\nzero_cols:\n{zero_out}"
    );
}

#[test]
fn check_rejects_non_default_wal_segment_size_that_server_refuses() {
    use columnite_base::error::{SqlError, SqlState};

    // Real server deployments fix `Geometry::DEFAULT` (64 MiB; P1-A15, `manifest.md:92`),
    // so opening a 1 MiB-segment directory with the server's geometry fails with `0A000`.
    let dir = database(false);
    let overlay = OverlayEnv::new(&dir.0, 1 << 30).unwrap();
    let o = overlay.clone();
    overlay
        .run(async move {
            let server_cfg = Config {
                geometry: Geometry::DEFAULT,
                ..config()
            };
            let err = Database::open(o, server_cfg).await.err().unwrap();
            assert_eq!(err.sqlstate(), SqlState::FEATURE_NOT_SUPPORTED);
        })
        .unwrap();

    let (out, code) = dir.check_as_server();
    assert_ne!(
        code,
        ExitCode::SUCCESS,
        "columnitectl check reported status: ok on a 1 MiB segment database that the server refuses with 0A000:\n{out}"
    );
}

/// The manifest copies are judged in the server's order: a refused copy a
/// with damage and a copy b of a newer format is damage (exit 3), as the
/// server refuses it, not "cannot be checked" (broad review A2).
#[test]
fn the_manifest_copies_are_judged_in_the_servers_order() {
    use columnite_base::crc32c::crc32c;
    use columnite_storage::manifest::MANIFEST_SIZE;
    let seal = |bytes: &mut Vec<u8>| {
        for at in [32, MANIFEST_SIZE - 4] {
            let crc = crc32c(&bytes[..at]);
            bytes[at..at + 4].copy_from_slice(&crc.to_le_bytes());
        }
    };
    let page_size = |bytes: &mut Vec<u8>| {
        bytes[12..16].copy_from_slice(&8192_u32.to_le_bytes());
        seal(bytes);
    };
    let newer = |bytes: &mut Vec<u8>| {
        bytes[8..12].copy_from_slice(&3_u32.to_le_bytes());
        seal(bytes);
    };
    let damaged_then_newer = database(false);
    damaged_then_newer.edit("MANIFEST.a", page_size);
    damaged_then_newer.edit("MANIFEST.b", newer);
    let (out, code) = damaged_then_newer.check();
    assert_eq!(code, ExitCode::from(3), "{out}");
    let newer_then_damaged = database(false);
    newer_then_damaged.edit("MANIFEST.a", newer);
    newer_then_damaged.edit("MANIFEST.b", page_size);
    let (out, code) = newer_then_damaged.check();
    assert_eq!(code, ExitCode::from(1), "{out}");
}
