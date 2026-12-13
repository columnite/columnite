// SPDX-License-Identifier: AGPL-3.0-only

//! Fuzzes the decoders of a page and of the file header (slot 0). Depending
//! on the first byte, the rest of the input is the slot itself, of any
//! length, or is laid over a valid page or file header (XOR) whose checksum
//! is made right again, so that the rules behind it are reached. Any bytes
//! must give a header or an error, never a panic; a page that is accepted
//! matches no other slot, and an error's SQLSTATE is `XX001` or `0A000`.

#![forbid(unsafe_code)]
#![no_main]

use columnite_base::crc32c::crc32c;
use columnite_base::error::SqlState;
use columnite_base::id::{PageId, Slot};
use columnite_buffer::page::{FileHeader, Owner, PAGE_SIZE, PageCodec, PageHeader, PageType};
use libfuzzer_sys::fuzz_target;

const CLUSTER: [u8; 16] = [7; 16];

fn overlay(base: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for (o, d) in out.iter_mut().zip(data) {
        *o ^= d;
    }
    out
}

fn sound(e: &columnite_buffer::page::PageError) {
    let state = e.sqlstate();
    assert!(state == SqlState::DATA_CORRUPTED || state == SqlState::FEATURE_NOT_SUPPORTED);
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let codec = PageCodec::new(CLUSTER);
    let slot = Slot::new(9).expect("a valid slot");
    match mode % 3 {
        0 => {
            if let Err(e) = codec.verify(slot, rest, PageId::new(5)) {
                sound(&e);
            }
            if let Err(e) = FileHeader::decode(rest) {
                sound(&e);
            }
            let _ = codec.sealed_for(rest, [slot]);
        }
        1 => {
            let mut valid = vec![0; PAGE_SIZE];
            PageHeader::new(PageType::BtreeLeaf, PageId::new(5), Owner::SYSTEM).write_to(&mut valid);
            codec.seal(slot, &mut valid);
            let mut page = overlay(&valid, rest);
            // Sealing refuses non-zero reserved bytes; such a page keeps its
            // old checksum, and the decoder must refuse it all the same.
            if columnite_buffer::page::check_reserved(&page).is_ok() {
                codec.seal(slot, &mut page);
            }
            match codec.verify(slot, &page, PageId::new(5)) {
                Ok(_) => {
                    let other = Slot::new(10).expect("a valid slot");
                    assert!(codec.verify(other, &page, PageId::new(5)).is_err());
                }
                Err(e) => sound(&e),
            }
        }
        _ => {
            let valid = FileHeader { cluster_id: CLUSTER }.encode();
            let mut slot0 = overlay(&valid, rest);
            if slot0.len() >= 36 {
                let crc = crc32c(&slot0[..32]);
                slot0[32..36].copy_from_slice(&crc.to_le_bytes());
            }
            match FileHeader::decode(&slot0) {
                Ok(h) => assert_eq!(FileHeader::decode(&h.encode()), Ok(h)),
                Err(e) => sound(&e),
            }
        }
    }
});
