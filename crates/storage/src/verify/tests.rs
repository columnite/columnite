// SPDX-License-Identifier: AGPL-3.0-only

//! Damage whose checksums are right. The scenario `table` of `testing/sim`
//! checks the files of databases without any.

use std::future::Future;

use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::page::{Owner, PageHeader, PageType};
use columnite_hot::page::Column;
use columnite_sys::io::write_all;
use columnite_sys::sim::{SimConfig, SimEnv};
use columnite_types::{DataType, Datum};
use columnite_wal::segment::Geometry;

use super::*;
use crate::create::create;
use crate::database::{Database, MIN_LOG_BUFFER, MIN_VERSIONS};
use crate::store::Config;
use crate::table::{IndexSchema, MAX_PINS, Schema};
use crate::transaction::Level;

const ID: usize = 16;

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv) -> F) {
    run_seed(1, f);
}

fn run_seed<F: Future<Output = ()> + 'static>(seed: u64, f: impl FnOnce(SimEnv) -> F) {
    let env = SimEnv::new(seed, SimConfig::default());
    env.block_on(f(env.clone())).unwrap();
}

/// Makes a database with a few rows and closes it.
async fn closed(e: &SimEnv) -> ([u8; 16], Lsn) {
    let config = Config {
        geometry: Geometry::new(1 << 20).unwrap(),
        log_buffer: MIN_LOG_BUFFER,
        versions: MIN_VERSIONS,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: MAX_PINS,
        grow_by: 1 << 18,
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: crate::store::Checkpoints::DEFAULT,
        free_trees: true,
    };
    let created = create(e.clone(), config.geometry, &config.budget).await;
    created.unwrap();
    let db = Database::open(e.clone(), config).await.unwrap();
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
    for n in 0..3000 {
        let _ = table.insert(&[Datum::Int8(n)]).await.unwrap();
    }
    db.checkpoint().await.unwrap();
    let id = db.store().log().cluster_id;
    let end = db.store().wal().insert_position();
    db.close().await.unwrap();
    (id, end)
}

async fn read(e: &SimEnv, slot: u64) -> Vec<u8> {
    let file = e.disk().open(PAGE_FILE).await.unwrap();
    let (mut io, mut page) = (AlignedBuf::zeroed(PAGE_SIZE), Vec::new());
    let at = slot * PAGE_SIZE as u64;
    let read = read_all(e.disk(), file, at, PAGE_SIZE, &mut io, &mut page).await;
    read.unwrap();
    e.disk().close(file).await.unwrap();
    page
}

async fn write(e: &SimEnv, slot: u64, page: &[u8]) {
    let file = e.disk().open(PAGE_FILE).await.unwrap();
    let (at, buf) = (slot * PAGE_SIZE as u64, AlignedBuf::from_slice(page));
    let written = write_all(e.disk(), &|| Ok(file), &|e| e, at, buf).await;
    written.0.unwrap();
    e.disk().close(file).await.unwrap();
}

#[test]
fn an_intact_file() {
    run(|e| async move {
        let (id, end) = closed(&e).await;
        let report = verify(&e, id, end).await.unwrap();
        assert_eq!((report.tables.tables, report.tables.rows), (1, 3000));
        // The space page and one page on each level.
        assert_eq!(report.mapping, 4);
        let newer = verify(&e, id, Lsn::ZERO).await.unwrap_err();
        assert!(
            newer
                .to_string()
                .contains(": slot 1: it is newer than the log"),
            "{newer}"
        );
        let other = verify(&e, [9; 16], end).await.unwrap_err();
        assert!(other.to_string().contains("another database"), "{other}");
        assert_eq!(other.sqlstate(), SqlState::DATA_CORRUPTED);
    });
}

#[test]
fn every_contradiction_is_named() {
    run(|e| async move {
        let (id, end) = closed(&e).await;
        let codec = PageCodec::new(id);
        let space = read(&e, 1).await;
        let (next_id, next_slot) = counters(Page::from_bytes(&space).unwrap()).unwrap();
        // The leaf of the mapping, whose slot the level above names.
        let slot_in = |page: &[u8]| entry(Page::from_bytes(page).unwrap(), 0).unwrap();
        let middle = slot_in(&read(&e, 2).await).unwrap().get();
        let leaf = slot_in(&read(&e, middle).await).unwrap().get();
        let mapping = read(&e, leaf).await;
        let at = |page: u64| 32 + 16 * usize::try_from(page).unwrap();
        let of = |page: u64| mapping[at(page)..at(page) + 8].to_vec();
        let number = |n: u64| n.to_le_bytes().to_vec();
        let allocated = |slot: u64| number(slot | 1 << 48);

        let cases = [
            (1, 32, number(next_id + 1), "the mapping lacks it"),
            (1, 32, number(next_id - 1), "it has not been given out yet"),
            (1, 32, number(next_slot + 1), "more pages than slots"),
            (1, 40, number(next_slot + 1), "belongs to no page"),
            (
                1,
                40,
                number(next_slot - 1),
                "its slot has not been given out yet",
            ),
            (1, 40, number(1 << 30), "but the file has only"),
            (1, 40, number(1), "the counters are damaged"),
            (leaf, at(3), of(4), "belongs to another page too"),
            (leaf, at(3), number(0), "the mapping lacks it"),
            (leaf, at(3), number(7), "entry 3 is damaged"),
            (
                leaf,
                at(next_id),
                allocated(3),
                "it has not been given out yet",
            ),
            (leaf, ID, number(5), "slot"),
        ];
        for (slot, at, bytes, problem) in cases {
            let intact = read(&e, slot).await;
            let mut page = intact.clone();
            assert_ne!(page[at..at + 8], bytes, "{problem}");
            page[at..at + 8].copy_from_slice(&bytes);
            codec.seal(Slot::new(slot).unwrap(), &mut page);
            write(&e, slot, &page).await;
            let error = verify(&e, id, end).await.unwrap_err();
            assert!(
                error.to_string().contains(problem),
                "{error}, not {problem}"
            );
            write(&e, slot, &intact).await;
        }

        // A page that the mapping has and nobody uses.
        let mut page = mapping.clone();
        page[at(next_id)..][..8].copy_from_slice(&allocated(next_slot));
        codec.seal(Slot::new(leaf).unwrap(), &mut page);
        write(&e, leaf, &page).await;
        let mut counters = space.clone();
        counters[32..40].copy_from_slice(&number(next_id + 1));
        counters[40..48].copy_from_slice(&number(next_slot + 1));
        codec.seal(space_slot(), &mut counters);
        write(&e, 1, &counters).await;
        let mut extra = vec![0; PAGE_SIZE];
        PageHeader::new(PageType::BtreeLeaf, PageId::new(next_id), Owner::SYSTEM)
            .write_to(&mut extra);
        codec.seal(Slot::new(next_slot).unwrap(), &mut extra);
        write(&e, next_slot, &extra).await;
        let error = verify(&e, id, end).await.unwrap_err();
        assert_eq!(error, fault(PageId::new(next_id), "nothing refers to it"));
        write(&e, 1, &space).await;
        write(&e, leaf, &mapping).await;

        // The page of another slot, written here: it names the slot it was
        // meant for.
        let intact = read(&e, leaf + 1).await;
        write(&e, leaf + 1, &read(&e, middle).await).await;
        let error = verify(&e, id, end).await.unwrap_err();
        let meant = format!("it was written for slot {middle}");
        assert!(error.to_string().contains(&meant), "{error}");
        write(&e, leaf + 1, &intact).await;

        // A flipped bit, a damaged header, a file that was cut off.
        let mut page = read(&e, leaf + 1).await;
        page[999] ^= 1;
        write(&e, leaf + 1, &page).await;
        let error = verify(&e, id, end).await.unwrap_err();
        assert!(error.to_string().contains("checksum"), "{error}");
        write(&e, 0, &vec![1; PAGE_SIZE]).await;
        assert!(verify(&e, id, end).await.is_err());
        let file = e.disk().open(PAGE_FILE).await.unwrap();
        e.disk().set_len(file, 2 * PAGE_SIZE as u64).await.unwrap();
        e.disk().close(file).await.unwrap();
        let error = verify(&e, id, end).await.unwrap_err();
        assert_eq!(error.to_string(), "pages/main.db: the file is too short");
        e.disk().remove(PAGE_FILE).await.unwrap();
        let error = verify(&e, id, end).await.unwrap_err();
        assert_eq!(error, VerifyError::Io(SysError::NotFound));
        assert_eq!(error.sqlstate(), SqlState::IO_ERROR);
        assert!(error.to_string().starts_with("read of pages/main.db"));
    });
}

#[test]
fn empty_index_on_nonempty_table_is_rejected() {
    use columnite_btree::tree::Tree;

    run(|e| async move {
        let config = Config {
            geometry: Geometry::new(1 << 20).unwrap(),
            log_buffer: MIN_LOG_BUFFER,
            versions: MIN_VERSIONS,
            budget: MemoryBudget::root("test", Limit::Unlimited),
            max_frames: MAX_PINS,
            grow_by: 1 << 18,
            apply: |_, _| false,
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::store::Checkpoints::DEFAULT,
            free_trees: true,
        };
        create(e.clone(), config.geometry, &config.budget)
            .await
            .unwrap();
        let db = Database::open(e.clone(), config).await.unwrap();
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
        let ins = table.insert(&[Datum::Int8(42)]).await.unwrap();
        table.confirm(ins).await.unwrap();

        // Remove the sole entry from the index tree so `found.entries == 0` while `live.len == 1`.
        let key = table
            .index_entries(table.nth(0), &[])
            .await
            .unwrap()
            .peek()
            .entries[0]
            .0
            .clone();
        let roots = db.tables().await.unwrap().remove(0);
        let (idx_id, idx_root) = (roots.indexes[0].id, roots.indexes[0].root);
        let pool = db.store().pool();
        let tree = Tree::new(pool.clone(), idx_root, Owner::index(idx_id).unwrap());
        let permit = pool.permit(1).await.unwrap();
        assert!(tree.delete(&permit, &key).await.unwrap().0);
        drop(permit);

        db.checkpoint().await.unwrap();
        let id = db.store().log().cluster_id;
        let end = db.store().wal().insert_position();
        db.close().await.unwrap();

        let err = verify(&e, id, end).await.unwrap_err();
        assert!(
            err.to_string().contains(": slot ")
                && err
                    .to_string()
                    .contains("the index lacks the entry of a row"),
            "{err}"
        );
    });
}

#[test]
fn index_entry_with_nonempty_value_is_rejected() {
    use columnite_btree::tree::{SPLIT_PINS, Tree};

    run(|e| async move {
        let config = Config {
            geometry: Geometry::new(1 << 20).unwrap(),
            log_buffer: MIN_LOG_BUFFER,
            versions: MIN_VERSIONS,
            budget: MemoryBudget::root("test", Limit::Unlimited),
            max_frames: MAX_PINS,
            grow_by: 1 << 18,
            apply: |_, _| false,
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::store::Checkpoints::DEFAULT,
            free_trees: true,
        };
        create(e.clone(), config.geometry, &config.budget)
            .await
            .unwrap();
        let db = Database::open(e.clone(), config).await.unwrap();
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
        let ins = table.insert(&[Datum::Int8(7)]).await.unwrap();
        table.confirm(ins).await.unwrap();

        // Replace the index entry's empty value with non-empty bytes (violating `docs/format/hot.md`).
        let key = table
            .index_entries(table.nth(0), &[])
            .await
            .unwrap()
            .peek()
            .entries[0]
            .0
            .clone();
        let roots = db.tables().await.unwrap().remove(0);
        let (idx_id, idx_root) = (roots.indexes[0].id, roots.indexes[0].root);
        let pool = db.store().pool();
        let tree = Tree::new(pool.clone(), idx_root, Owner::index(idx_id).unwrap());
        let permit = pool.permit(SPLIT_PINS).await.unwrap();
        assert!(tree.delete(&permit, &key).await.unwrap().0);
        tree.put(&permit, &key, b"nonempty").await.unwrap();
        drop(permit);

        db.checkpoint().await.unwrap();
        let id = db.store().log().cluster_id;
        let end = db.store().wal().insert_position();
        db.close().await.unwrap();

        let res = verify(&e, id, end).await;
        assert!(
            res.is_err(),
            "verify accepted an index entry with a non-empty value: {res:?}"
        );
    });
}

#[test]
fn overlapping_hot_row_variable_values_are_rejected() {
    use std::borrow::Cow;

    run(|e| async move {
        let config = Config {
            geometry: Geometry::new(1 << 20).unwrap(),
            log_buffer: MIN_LOG_BUFFER,
            versions: MIN_VERSIONS,
            budget: MemoryBudget::root("test", Limit::Unlimited),
            max_frames: MAX_PINS,
            grow_by: 1 << 18,
            apply: |_, _| false,
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::store::Checkpoints::DEFAULT,
            free_trees: true,
        };
        create(e.clone(), config.geometry, &config.budget)
            .await
            .unwrap();
        let db = Database::open(e.clone(), config).await.unwrap();
        let schema = Schema {
            version: 1,
            columns: vec![Column {
                id: 1,
                data_type: DataType::Text,
                nullable: false,
            }],
            indexes: vec![],
        };
        let table = db.create_table(schema.clone()).await.unwrap();
        let r0 = table
            .insert(&[Datum::Text(Cow::Borrowed("alpha"))])
            .await
            .unwrap();
        let r1 = table
            .insert(&[Datum::Text(Cow::Borrowed("bravo"))])
            .await
            .unwrap();
        let r2 = table
            .insert(&[Datum::Text(Cow::Borrowed("charl"))])
            .await
            .unwrap();
        table.confirm(r0.clone()).await.unwrap();
        table.confirm(r1.clone()).await.unwrap();
        let id2 = table.confirm(r2).await.unwrap();
        // Delete row 3 so `END - heap == 15` and `garbage == 5`.
        let del = table.delete(id2).await.unwrap();
        table.confirm(del).await.unwrap();
        db.checkpoint().await.unwrap();
        let id = db.store().log().cluster_id;
        let end = db.store().wal().insert_position();
        db.close().await.unwrap();

        let codec = PageCodec::new(id);
        let space = read(&e, 1).await;
        let (_, next_slot) = counters(Page::from_bytes(&space).unwrap()).unwrap();
        let mut aliased = false;
        for slot in 3..next_slot {
            let mut page = read(&e, slot).await;
            if page[4] == PageType::HotRow as u8 {
                // Column 0's values array offset is stored at `64 + 6..64 + 8`.
                let values_at = usize::from(u16::from_le_bytes([page[70], page[71]]));
                let ref0 = page[values_at..values_at + 4].to_vec();
                // Alias live row 1 onto live row 0's slice; `live (10) + garbage (5) == 15` still holds!
                page[values_at + 4..values_at + 8].copy_from_slice(&ref0);
                codec.seal(Slot::new(slot).unwrap(), &mut page);
                write(&e, slot, &page).await;
                aliased = true;
                break;
            }
        }
        assert!(aliased, "expected hot-row page");

        let res = verify(&e, id, end).await;
        assert!(
            res.is_err(),
            "verify accepted a hot-row page where two live rows share variable-value bytes: {res:?}"
        );
    });
}

/// Review 11A: an index key has at least one byte before the row ID.
#[test]
fn index_keys_hold_more_than_the_row_id() {
    use columnite_btree::tree::{SPLIT_PINS, Tree};

    run(|e| async move {
        let config = Config {
            geometry: Geometry::new(1 << 20).unwrap(),
            log_buffer: MIN_LOG_BUFFER,
            versions: MIN_VERSIONS,
            budget: MemoryBudget::root("test", Limit::Unlimited),
            max_frames: MAX_PINS,
            grow_by: 1 << 18,
            apply: |_, _| false,
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::store::Checkpoints::DEFAULT,
            free_trees: true,
        };
        create(e.clone(), config.geometry, &config.budget)
            .await
            .unwrap();
        let db = Database::open(e.clone(), config).await.unwrap();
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
        let ins = table.insert(&[Datum::Int8(7)]).await.unwrap();
        table.confirm(ins).await.unwrap();

        // Only the row ID is left of the key.
        let key = table
            .index_entries(table.nth(0), &[])
            .await
            .unwrap()
            .peek()
            .entries[0]
            .0
            .clone();
        let roots = db.tables().await.unwrap().remove(0);
        let (idx_id, idx_root) = (roots.indexes[0].id, roots.indexes[0].root);
        let pool = db.store().pool();
        let tree = Tree::new(pool.clone(), idx_root, Owner::index(idx_id).unwrap());
        let permit = pool.permit(SPLIT_PINS).await.unwrap();
        assert!(tree.delete(&permit, &key).await.unwrap().0);
        tree.put(&permit, &key[key.len() - 8..], b"").await.unwrap();
        drop(permit);

        db.checkpoint().await.unwrap();
        let id = db.store().log().cluster_id;
        let end = db.store().wal().insert_position();
        db.close().await.unwrap();

        let error = verify(&e, id, end).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("an entry of the index is damaged"),
            "{error}"
        );
    });
}

#[test]
fn an_empty_index_with_live_rows_is_rejected() {
    use crate::system::{SYSTEM_ROOT, System};
    use columnite_buffer::page::BODY;

    run(|e| async move {
        let config = Config {
            geometry: Geometry::new(1 << 20).unwrap(),
            log_buffer: MIN_LOG_BUFFER,
            versions: MIN_VERSIONS,
            budget: MemoryBudget::root("test", Limit::Unlimited),
            max_frames: MAX_PINS,
            grow_by: 1 << 18,
            apply: |_, _| false,
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::store::Checkpoints::DEFAULT,
            free_trees: true,
        };
        create(e.clone(), config.geometry, &config.budget)
            .await
            .unwrap();
        let db = Database::open(e.clone(), config).await.unwrap();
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
        for n in 0..10 {
            let _ = table.insert(&[Datum::Int8(n)]).await.unwrap();
        }
        db.checkpoint().await.unwrap();
        let id = db.store().log().cluster_id;
        let end = db.store().wal().insert_position();
        db.close().await.unwrap();

        let codec = PageCodec::new(id);
        let slot_in = |page: &[u8], idx: u64| entry(Page::from_bytes(page).unwrap(), idx).unwrap();
        let middle = slot_in(&read(&e, 2).await, 0).unwrap().get();
        let leaf = slot_in(&read(&e, middle).await, 0).unwrap().get();
        let mapping = read(&e, leaf).await;

        let sys_slot = slot_in(&mapping, SYSTEM_ROOT.get()).unwrap().get();
        let sys_bytes = read(&e, sys_slot).await;
        let sys = System::read(Page::from_bytes(&sys_bytes).unwrap()).unwrap();
        let index = sys.tables[0].indexes[0];
        let (index_id, index_root) = (index.id, index.root);
        let index_slot = slot_in(&mapping, index_root.get()).unwrap();

        let mut empty_leaf = vec![0; PAGE_SIZE];
        let mut header = PageHeader::new(
            PageType::BtreeLeaf,
            index_root,
            Owner::index(index_id).unwrap(),
        );
        header.free = u16::try_from(BODY.end).unwrap();
        header.write_to(&mut empty_leaf);
        codec.seal(index_slot, &mut empty_leaf);
        write(&e, index_slot.get(), &empty_leaf).await;

        let error = verify(&e, id, end).await.unwrap_err();
        // Since review 11A the message names the slot.
        let problem = format!("slot {index_slot}: the index lacks the entry of a row");
        assert_eq!(error, fault(index_root, problem));
    });
}

/// A page of a newer format is not damage: `0A000`, so that the check says
/// it could not check (broad review B1).
#[test]
fn a_newer_page_format_is_unsupported() {
    run(|e| async move {
        let (id, end) = closed(&e).await;
        let codec = PageCodec::new(id);
        let mut page = read(&e, 3).await;
        page[6..8].copy_from_slice(&9_u16.to_le_bytes());
        codec.seal(columnite_base::id::Slot::new(3).unwrap(), &mut page);
        write(&e, 3, &page).await;
        let error = verify(&e, id, end).await.unwrap_err();
        assert!(matches!(error, VerifyError::Unsupported { .. }), "{error}");
        assert_eq!(error.sqlstate(), SqlState::FEATURE_NOT_SUPPORTED);
        assert!(error.to_string().contains("format 9"), "{error}");
    });
}

#[test]
fn single_checksum_error_scans_all_file_slots_and_detects_tail_misdirect() {
    run(|e| async move {
        let (id, end) = closed(&e).await;
        let codec = PageCodec::new(id);
        // Adapted: since broad review B1 the search ends at the next slot,
        // the highest a page can have been written for; the tail slot is
        // the last one below it.
        let space = read(&e, 1).await;
        let (_, next_slot) = counters(Page::from_bytes(&space).unwrap()).unwrap();
        let tail_slot = next_slot - 1;

        // Grow `pages/main.db` sparsely to 2,048 slots (32 MiB logical length).
        let file = e.disk().open(PAGE_FILE).await.unwrap();
        e.disk()
            .set_len(file, 2048 * PAGE_SIZE as u64)
            .await
            .unwrap();
        e.disk().close(file).await.unwrap();

        // 1. A page sealed for the very last slot (`tail_slot`) but misplaced into slot 2
        //    must be identified by `sealed_for` as written for `tail_slot`.
        // Adapted: slot 2, the mapping's root, which is read after the space
        // page has told the next slot; a damaged space page leaves it unknown.
        let intact_root = read(&e, 2).await;
        let mut misdirected = intact_root.clone();
        codec.seal(Slot::new(tail_slot).unwrap(), &mut misdirected);
        write(&e, 2, &misdirected).await;
        let err = verify(&e, id, end).await.unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("it was written for slot {tail_slot}")),
            "expected misdirected tail slot {tail_slot}, got: {err}"
        );

        // 2. Flipping 1 bit in slot 2 forces `Reader::read` -> `sealed_for` to run `tail_slot`
        //    full-page (16 KiB) CRC32C passes before reporting a checksum mismatch.
        let mut rotten = intact_root.clone();
        rotten[512] ^= 0x01;
        write(&e, 2, &rotten).await;
        let err = verify(&e, id, end).await.unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");

        // Restore slot 2 and shrink back to `next_slot` so intact verification succeeds.
        write(&e, 2, &intact_root).await;
        let file = e.disk().open(PAGE_FILE).await.unwrap();
        e.disk()
            .set_len(file, next_slot * PAGE_SIZE as u64)
            .await
            .unwrap();
        e.disk().close(file).await.unwrap();
        assert_eq!(verify(&e, id, end).await.unwrap().tables.rows, 3000);
    });
}

/// Entries of deleted rows and of earlier keys are no damage and are counted
/// (P2-D7). They do not make up for the entry of another live row, and a row
/// that never was has none.
#[test]
fn stale_entries_are_counted() {
    use columnite_btree::tree::{SPLIT_PINS, Tree};

    /// Gives the index of three rows, of which the last is deleted, these
    /// entries more, and takes that of a row away.
    async fn with(
        e: SimEnv,
        more: Vec<(u8, u64)>,
        less: Option<usize>,
    ) -> Result<Report, VerifyError> {
        let config = Config {
            geometry: Geometry::new(1 << 20).unwrap(),
            log_buffer: MIN_LOG_BUFFER,
            versions: MIN_VERSIONS,
            budget: MemoryBudget::root("test", Limit::Unlimited),
            max_frames: MAX_PINS,
            grow_by: 1 << 18,
            apply: |_, _| false,
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::store::Checkpoints::DEFAULT,
            free_trees: true,
        };
        create(e.clone(), config.geometry, &config.budget)
            .await
            .unwrap();
        let db = Database::open(e.clone(), config).await.unwrap();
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
        let roots = db.tables().await.unwrap().remove(0);
        for n in 0..3 {
            let _ = table.insert(&[Datum::Int8(n)]).await.unwrap();
        }
        // Its snapshot needs the deleted row, so the entry stays.
        let mut reader = db.begin(Level::RepeatableRead);
        drop(reader.statement().unwrap());
        let _ = table.delete(3.into()).await.unwrap();
        let entries = table
            .index_entries(table.nth(0), &[])
            .await
            .unwrap()
            .peek()
            .entries
            .clone();
        let (index, root) = (roots.indexes[0].id, roots.indexes[0].root);
        let pool = db.store().pool();
        let tree = Tree::new(pool.clone(), root, Owner::index(index).unwrap());
        let permit = pool.permit(SPLIT_PINS).await.unwrap();
        for (key, row) in more {
            let key = [&[key][..], &row.to_be_bytes()].concat();
            tree.put(&permit, &key, b"").await.unwrap();
        }
        if let Some(less) = less {
            assert!(tree.delete(&permit, &entries[less].0).await.unwrap().0);
        }
        drop(permit);
        db.checkpoint().await.unwrap();
        let id = db.store().log().cluster_id;
        let end = db.store().wal().insert_position();
        // Closing stops the cleaning before it can begin.
        drop(reader);
        db.close().await.unwrap();
        verify(&e, id, end).await
    }

    let lacks = "the index lacks the entry of a row";
    let unknown = "an entry of the index belongs to no row";
    let cases: [(&[_], _, _); 8] = [
        // The deleted row has one.
        (&[], None, Ok(1)),
        // Of an earlier key of that row, and of two of a live one.
        (&[(1, 3)], None, Ok(2)),
        (&[(1, 3), (1, 1), (2, 1)], None, Ok(4)),
        (&[(1, 3)], Some(0), Err(lacks)),
        (&[(1, 1)], Some(1), Err(lacks)),
        (&[(1, 0)], None, Err(unknown)),
        (&[(1, 4)], None, Err(unknown)),
        // Nothing may be stored for it.
        (&[(1, u64::MAX)], None, Err(unknown)),
    ];
    // The order in which tasks go on must not matter.
    for ((more, less, expected), seed) in
        cases.into_iter().flat_map(|c| (1..=4).map(move |n| (c, n)))
    {
        run_seed(seed, move |e| async move {
            let found = with(e, more.to_vec(), less).await;
            match (found, expected) {
                (Ok(found), Ok(stale)) => {
                    assert_eq!((found.tables.stale, found.tables.rows), (stale, 2));
                }
                (Err(e), Err(text)) => assert!(e.to_string().contains(text), "{e}"),
                (found, _) => panic!("{more:?}: {found:?}, not {expected:?}"),
            }
        });
    }
}

/// Free pages are neither read nor missed; a list that is wrong is named.
#[test]
fn free_pages() {
    use columnite_btree::tree::{INIT_LOG, init_root};
    use columnite_buffer::pool::{ALLOCATION_PINS, RELEASE_PINS};
    run(|e| async move {
        let (id, _) = closed(&e).await;
        let budget = MemoryBudget::root("test", Limit::Unlimited);
        let config = Config {
            geometry: Geometry::new(1 << 20).unwrap(),
            log_buffer: MIN_LOG_BUFFER,
            versions: MIN_VERSIONS,
            budget,
            max_frames: MAX_PINS,
            grow_by: 1 << 18,
            apply: |_, _| false,
            check: |_| None,
            undo: |_| None,
            checkpoints: crate::store::Checkpoints::DEFAULT,
            free_trees: true,
        };
        let db = Database::open(e.clone(), config).await.unwrap();
        let pool = db.store().pool();
        let ids = {
            let permit = pool.permit(4 + ALLOCATION_PINS).await.unwrap();
            let new = permit.allocate(4).await.unwrap();
            let ids = new.ids().to_vec();
            let credit = pool.credit_new(4 * INIT_LOG, 0, &new).await.unwrap();
            let done = pool.with_new(&[], new, credit, |w| {
                (0..4).for_each(|n| init_root(w, n, Owner::SYSTEM));
                Ok::<_, ()>(())
            });
            done.unwrap().unwrap();
            let permit = pool.permit(RELEASE_PINS).await.unwrap();
            let release = permit.give_back(&ids).await.unwrap();
            let credit = pool.credit_release(0, 0, &release).await.unwrap();
            let done = pool.with_release(&[], release, credit, |_| Ok::<_, ()>(()));
            done.unwrap().unwrap();
            ids
        };
        let next_slot = pool.permit(1).await.unwrap().counters().await.unwrap().1;
        let slots = [next_slot - 4, next_slot - 3];
        db.checkpoint().await.unwrap();
        let end = db.store().wal().insert_position();
        db.close().await.unwrap();
        let report = verify(&e, id, end).await.unwrap();
        assert_eq!((report.free, report.tables.rows), (4, 3000));

        // As if it had never been written, or torn.
        for byte in [0, 7] {
            write(&e, slots[1], &vec![byte; PAGE_SIZE]).await;
            assert_eq!(verify(&e, id, end).await.unwrap(), report);
        }

        let codec = PageCodec::new(id);
        let intact = read(&e, slots[0]).await;
        let next = ids[3].get() + 1;
        for (at, value, problem) in [
            (48, next, "is free, but not given out"),
            (48, 1, "not a page of the list of free pages"),
            (48, 2, "it is free, but used"),
            (48, ids[2].get(), "not a page of the list of free pages"),
        ] {
            let mut page = intact.clone();
            page[at..at + 8].copy_from_slice(&value.to_le_bytes());
            codec.seal(Slot::new(slots[0]).unwrap(), &mut page);
            write(&e, slots[0], &page).await;
            let error = verify(&e, id, end).await.unwrap_err();
            assert!(
                error.to_string().contains(problem),
                "{error}, not {problem}"
            );
        }
        // One ID is missing.
        let mut page = intact.clone();
        page[28] = 2;
        page[64..72].fill(0);
        codec.seal(Slot::new(slots[0]).unwrap(), &mut page);
        write(&e, slots[0], &page).await;
        let error = verify(&e, id, end).await.unwrap_err();
        assert_eq!(error, fault(ids[3], "nothing refers to it"));
        // A second list page, with too little on it.
        let mut page = intact.clone();
        page[28] = 1;
        page[32..40].copy_from_slice(&ids[1].get().to_le_bytes());
        page[40] = 2;
        page[48..56].copy_from_slice(&ids[2].get().to_le_bytes());
        page[56..72].fill(0);
        codec.seal(Slot::new(slots[0]).unwrap(), &mut page);
        write(&e, slots[0], &page).await;
        let mut second = vec![0; PAGE_SIZE];
        PageHeader::new(PageType::FreeList, ids[1], Owner::SYSTEM).write_to(&mut second);
        second[28] = 1;
        second[48..56].copy_from_slice(&ids[3].get().to_le_bytes());
        codec.seal(Slot::new(slots[1]).unwrap(), &mut second);
        write(&e, slots[1], &second).await;
        let error = verify(&e, id, end).await.unwrap_err();
        assert_eq!(error, fault(ids[1], "too few free pages are on it"));
        let mut page = page.clone();
        page[40] = 3;
        codec.seal(Slot::new(slots[0]).unwrap(), &mut page);
        write(&e, slots[0], &page).await;
        let error = verify(&e, id, end).await.unwrap_err();
        assert_eq!(error, fault(ids[1], "the number of free pages is wrong"));
    });
}
