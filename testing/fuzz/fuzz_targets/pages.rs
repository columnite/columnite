// SPDX-License-Identifier: AGPL-3.0-only

//! Fuzzes what redo and `columnitectl check` do with a page of a tree, a page
//! of rows or the system root. The input is a program that is run on one
//! page: changes from the log, and bytes that are overwritten as by damage
//! whose checksum is right.
//! A change that does not fit is refused and changes nothing, and a damaged
//! page is noticed; nothing panics. A page in which the checker finds no
//! problem can be read completely.
//!
//! The first byte picks a page to begin with that random bytes would hardly
//! build (review 11B): a leaf with the longest fence and entries, a page of
//! rows with every type and the longest values, or a system root with a
//! table of 16 indexes.

#![forbid(unsafe_code)]
#![no_main]

use columnite_base::id::{IndexId, PageId, RowId, TableId};
use columnite_btree::node::{self, Node};
use columnite_buffer::access::{Page, PageMut};
use columnite_buffer::change::Change;
use columnite_buffer::page::{BODY, Owner, PAGE_SIZE};
use columnite_hot::page::{self as hot, Column, HotPage, State};
use columnite_storage::system::{self, System};
use columnite_types::datum::{DataType, Datum};
use libfuzzer_sys::fuzz_target;

/// Reads everything that the engine would read.
fn read(bytes: &[u8]) {
    let page = Page::from_bytes(bytes).expect("the size of a page");
    let _ = System::read(page);
    if let Some(node) = Node::open(page) {
        let intact = node.problem().is_none();
        let (low, _) = (node.low(), node.high());
        for key in [&low[..], b"", b"key"] {
            let _ = (node.side(key), node.search(key), node.floor(key));
        }
        for index in 0..node.count() {
            let entry = node
                .entry(index)
                .map(|e| (node.bytes(e.key), node.bytes(e.value)));
            let child = node.level() == 0 || node.child(index).is_some();
            assert!(!intact || (entry.is_some() && child), "entry {index}");
        }
        let _ = (node.room(), node.sibling());
    }
    if let Some(rows) = HotPage::open(page) {
        let intact = rows.problem().is_none();
        for slot in 0..rows.count() {
            let state = rows.state(slot);
            let row = rows.row(slot);
            let live = state == Some(Some(State::Live));
            assert!(!intact || state.is_some(), "state {slot}");
            assert!(!intact || !live || row.is_some(), "row {slot}");
            // An update with the values that are there.
            let values: Vec<_> = row.into_iter().flatten().enumerate().collect();
            let _ = (rows.variable(slot), rows.update_space(slot, &values));
        }
        let _ = (rows.gap(), rows.room(), rows.used(), rows.base());
    }
}

/// Encodes a length as the formats do.
fn short(out: &mut Vec<u8>, n: usize) {
    out.extend(u16::try_from(n).expect("a short length").to_le_bytes());
}

/// The records of the page to begin with.
fn prelude(choice: u8) -> Vec<(u8, u8, Vec<u8>)> {
    match choice % 4 {
        1 => {
            // A leaf with a high fence of `MAX_KEY` and two entries of `MAX_ENTRY`.
            let owner = Owner::index(IndexId::new(1)).expect("an index");
            let high = vec![b'z'; node::MAX_KEY];
            let mut rebuild = owner.raw().to_le_bytes().to_vec();
            rebuild.extend(0_u16.to_le_bytes());
            short(&mut rebuild, 0);
            rebuild.extend(2_u64.to_le_bytes());
            short(&mut rebuild, 0);
            short(&mut rebuild, high.len());
            rebuild.extend([0; 4]);
            rebuild.extend(&high);
            let insert = |index: usize, key: Vec<u8>, value: Vec<u8>| {
                let mut out = Vec::new();
                short(&mut out, index);
                short(&mut out, 0);
                short(&mut out, key.len());
                short(&mut out, value.len());
                out.extend(key);
                out.extend(value);
                (node::RM_BTREE, 2, out)
            };
            let longest = node::MAX_ENTRY - node::MAX_KEY;
            vec![
                (node::RM_BTREE, 1, rebuild),
                insert(0, vec![b'a'; node::MAX_KEY], vec![7; longest]),
                insert(1, vec![b'b'; longest], vec![8; node::MAX_KEY]),
            ]
        }
        2 => {
            // Every type, nullable or not, and the longest values.
            use DataType::*;
            let types = [
                Bool,
                Int2,
                Int4,
                Int8,
                Float4,
                Float8,
                Text,
                Bytea,
                Date,
                Timestamp,
                TimestampTz,
                Uuid,
            ];
            let columns: Vec<_> = (0..24)
                .map(|n| Column {
                    data_type: types[n % 12],
                    nullable: n >= 12,
                })
                .collect();
            let owner = Owner::table(TableId::new(1)).expect("a table");
            let init = hot::init_body(owner, 1, RowId::new(1), 3, &columns);
            let long = "x".repeat(hot::MAX_VALUE);
            let value = |n: usize| match n % 12 {
                0 => Datum::Bool(true),
                1 => Datum::Int2(-2),
                2 => Datum::Int4(-4),
                3 => Datum::Int8(-8),
                4 => Datum::Float4(-0.0),
                5 => Datum::Float8(f64::NAN),
                6 if n < 12 => Datum::Text(long.as_str().into()),
                7 if n < 12 => Datum::Bytea(long.as_bytes().into()),
                6 => Datum::Text("t".into()),
                7 => Datum::Bytea(b"b".as_slice().into()),
                8 => Datum::Date(8),
                9 => Datum::Timestamp(9),
                10 => Datum::TimestampTz(10),
                _ => Datum::Uuid([11; 16]),
            };
            let full: Vec<_> = (0..24).map(value).collect();
            let nulls: Vec<_> = (0..24)
                .map(|n| if n >= 12 { Datum::Null } else { value(n) })
                .collect();
            let short = [
                (6, Datum::Text("s".into())),
                (7, Datum::Bytea(b"s".as_slice().into())),
            ];
            let longs = [(6, value(6)), (7, value(7))];
            vec![
                (hot::RM_HOT, hot::INIT, init),
                (hot::RM_HOT, hot::INSERT, hot::insert_body(0, &full)),
                (hot::RM_HOT, hot::INSERT, hot::insert_body(1, &nulls)),
                (hot::RM_HOT, hot::UPDATE, hot::update_body(0, &short, &full)),
                (hot::RM_HOT, hot::RESTORE, hot::restore_body(0, &longs)),
                (hot::RM_HOT, hot::DELETE, hot::delete_body(1, &nulls)),
                (hot::RM_HOT, hot::UNDELETE, hot::undelete_body(1, &nulls)),
            ]
        }
        3 => {
            // A table with 16 indexes.
            let tree = |index: u32| {
                let id = 1_u64 | u64::from(index) << 32;
                let root = u64::from(index & 0xFF) + 2;
                [id.to_le_bytes(), root.to_le_bytes()].concat()
            };
            let add = (0..=16).flat_map(tree).collect();
            // One more, that is dropped until it is filled.
            let more = tree(17 | 1 << 31);
            let id = tree(17)[..8].to_vec();
            vec![
                (system::RM_SYSTEM, 1, Vec::new()),
                (system::RM_SYSTEM, 2, add),
                (system::RM_SYSTEM, 2, more),
                (system::RM_SYSTEM, 4, id),
                (system::RM_SYSTEM, 3, 1_u64.to_le_bytes().to_vec()),
                (system::RM_SYSTEM, 4, 1_u64.to_le_bytes().to_vec()),
            ]
        }
        _ => Vec::new(),
    }
}

fuzz_target!(|data: &[u8]| {
    let mut bytes = vec![0; PAGE_SIZE];
    let mut page = PageMut::empty(&mut bytes, PageId::new(1)).expect("the size of a page");
    let Some((&choice, mut data)) = data.split_first() else {
        return;
    };
    for (rm, kind, body) in prelude(choice) {
        let change = Change {
            rm,
            kind,
            body: &body,
        };
        let done = match rm {
            hot::RM_HOT => hot::apply(change, &mut page),
            system::RM_SYSTEM => system::apply(change, &mut page),
            _ => node::apply(change, &mut page),
        };
        assert!(
            done,
            "the page to begin with, {choice}: record {kind} of {rm}"
        );
    }
    while let Some((&code, rest)) = data.split_first() {
        data = rest;
        if code >= 0x80 {
            let Some((&[low, high, value], rest)) = data.split_first_chunk::<3>() else {
                break;
            };
            data = rest;
            let number = u16::from_le_bytes([low, high]);
            // Half of them in the fields at the start.
            let at = usize::from(number);
            let at = if code & 8 == 0 {
                BODY.start + at % 64
            } else {
                at
            };
            match code & 7 {
                0 => page.set_flags(value),
                1 => page.set_count(number),
                2 => page.set_free(number),
                _ if BODY.contains(&at) => page.put(at, &[value]),
                _ => {}
            }
            continue;
        }
        let Some((len, rest)) = data.split_first_chunk::<2>() else {
            break;
        };
        // Records are padded to 8 bytes; up to 32 KiB, beyond the longest
        // key, entry and value (review 11A).
        let len = usize::from(u16::from_le_bytes(*len) & 0x0fff) * 8;
        let (body, rest) = rest.split_at(rest.len().min(len));
        data = rest;
        let (rm, kind) = (code >> 4 & 3, code & 15);
        let change = |rm| Change { rm, kind, body };
        let mut before = Vec::with_capacity(PAGE_SIZE);
        page.as_page().copy_to(0..PAGE_SIZE, &mut before);
        let done = match rm {
            1 => hot::apply(change(hot::RM_HOT), &mut page),
            2 => system::apply(change(system::RM_SYSTEM), &mut page),
            _ => node::apply(change(node::RM_BTREE), &mut page),
        };
        if !done {
            // Recovery would end here. A refused record of rows or of the
            // system root changes nothing (docs/format/hot.md), so the program
            // goes on to reach more. A node may be left half changed, which
            // neither redo nor a writer ever uses: there it ends.
            if rm != 1 && rm != 2 {
                break;
            }
            let mut after = Vec::with_capacity(PAGE_SIZE);
            page.as_page().copy_to(0..PAGE_SIZE, &mut after);
            assert!(before == after, "a refused record changed the page");
        }
    }
    read(&bytes);
});
