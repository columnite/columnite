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
use crate::database::{Database, MIN_LOG_BUFFER};
use crate::store::Config;
use crate::table::{IndexSchema, MAX_PINS, Schema};

const ID: usize = 16;

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv) -> F) {
    let env = SimEnv::new(1, SimConfig::default());
    env.block_on(f(env.clone())).unwrap();
}

/// Makes a database with a few rows and closes it.
async fn closed(e: &SimEnv) -> ([u8; 16], Lsn) {
    let config = Config {
        geometry: Geometry::new(1 << 20).unwrap(),
        log_buffer: MIN_LOG_BUFFER,
        budget: MemoryBudget::root("test", Limit::Unlimited),
        max_frames: MAX_PINS,
        grow_by: 1 << 18,
        apply: |_, _| false,
        checkpoints: crate::store::Checkpoints::DEFAULT,
    };
    let created = create(e.clone(), config.geometry, &config.budget).await;
    created.unwrap();
    let db = Database::open(e.clone(), config).await.unwrap();
    let schema = Schema {
        version: 1,
        columns: vec![Column {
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
