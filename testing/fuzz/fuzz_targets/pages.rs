// SPDX-License-Identifier: AGPL-3.0-only

//! Fuzzes what redo and `columnitectl check` do with a page of a tree, a page
//! of rows or the system root. The input is a program that is run on one
//! page: changes from the log, and bytes that are overwritten as by damage
//! whose checksum is right.
//! A change that does not fit is refused, and a damaged page is noticed;
//! nothing panics. A page in which the checker finds no problem can be read
//! completely.

#![forbid(unsafe_code)]
#![no_main]

use columnite_base::id::PageId;
use columnite_btree::node::{self, Node};
use columnite_buffer::access::{Page, PageMut};
use columnite_buffer::change::Change;
use columnite_buffer::page::{BODY, PAGE_SIZE};
use columnite_hot::page::{self as hot, HotPage, State};
use columnite_storage::system::{self, System};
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
            let entry = node.entry(index).map(|e| (node.bytes(e.key), e.value));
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
            let _ = (rows.variable(slot), rows.update_space(slot, &[]));
        }
        let _ = (rows.gap(), rows.room(), rows.used(), rows.base());
    }
}

fuzz_target!(|data: &[u8]| {
    let mut bytes = vec![0; PAGE_SIZE];
    let mut page = PageMut::empty(&mut bytes, PageId::new(1)).expect("the size of a page");
    let mut data = data;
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
            let at = if code & 8 == 0 { BODY.start + at % 64 } else { at };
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
        let done = match rm {
            1 => hot::apply(change(hot::RM_HOT), &mut page),
            2 => system::apply(change(system::RM_SYSTEM), &mut page),
            _ => node::apply(change(node::RM_BTREE), &mut page),
        };
        if !done {
            // Recovery ends here.
            break;
        }
    }
    read(&bytes);
});
