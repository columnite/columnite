// SPDX-License-Identifier: AGPL-3.0-only

//! Fuzzes the decoder of index keys (`docs/format/key.md`; review 9B). The
//! first byte gives the number of columns, one byte each their type and
//! direction; the rest is the stored key. Any bytes must give values or an
//! error, never a panic. Values that are accepted encode to exactly the bytes
//! they were read from, so every key has one encoding.

#![forbid(unsafe_code)]
#![no_main]

use columnite_types::datum::DataType;
use columnite_types::key::{KeyColumn, decode, decode_row_id, encode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&count, rest)) = data.split_first() else {
        return;
    };
    let count = usize::from(count % 5) + 1;
    if rest.len() < count {
        return;
    }
    let (kinds, bytes) = rest.split_at(count);
    let columns: Vec<_> = kinds
        .iter()
        .map(|&b| KeyColumn {
            data_type: DataType::ALL[usize::from(b & 0x7f) % DataType::ALL.len()],
            descending: b & 0x80 != 0,
        })
        .collect();
    let Ok((values, after)) = decode(&columns, bytes) else {
        return;
    };
    let read = &bytes[..bytes.len() - after.len()];
    let mut again = Vec::new();
    encode(&columns, &values, &mut again).expect("decoded values fit their columns");
    assert_eq!(again, read, "a key with two encodings");
    // What follows a stored key is its row ID, eight bytes exactly.
    assert_eq!(decode_row_id(after).is_some(), after.len() == 8);
});
