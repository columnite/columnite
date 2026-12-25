// SPDX-License-Identifier: AGPL-3.0-only

//! The records that change pages (`docs/format/wal.md`, Page records).

use columnite_base::id::{Lsn, PageId, Slot};
use columnite_wal::record::{MAX_RECORD, Record, RecordHeader, TXN_FIELDS, TxnFields};
use columnite_wal::writer::undo_need;

use crate::access::{Page, PageMut};
use crate::page::BODY;

/// Bytes at the start of the body of every page record.
pub const PREFIX: usize = 16;
/// Bytes of a full page image: the page without its reserved end.
pub const IMAGE: usize = BODY.end;
/// Bytes that a change of a transaction takes besides [`change_len`] or
/// [`later_change_len`].
pub const TXN_LEN: usize = TXN_FIELDS;
/// Prefix flag: the change starts from an empty page.
const INIT: u32 = 1;

/// A change as its record describes it.
#[derive(Clone, Copy, Debug)]
pub struct Change<'a> {
    /// The resource manager.
    pub rm: u8,
    /// Its operation.
    pub kind: u8,
    /// The operation's data. In redo followed by up to 7 zero bytes of
    /// padding.
    pub body: &'a [u8],
}

/// Applies a change to a page, when it is made and again in redo.
///
/// It must depend on nothing but its arguments.
///
/// # Returns
/// `false` if there is no such change or it does not fit to the page: a
/// programming error when it is made, corruption in redo.
pub type Apply = fn(Change<'_>, &mut PageMut<'_>) -> bool;

/// Finds out what reverses a change that undo has to reverse, from its record
/// alone. The body it gives must not be longer than the change's (P2-A3).
///
/// # Returns
/// The kind and the body of a change of the same resource manager; `None` if
/// the record is none that can be reversed.
pub type Undo = fn(Change<'_>) -> Option<(u8, Vec<u8>)>;

/// Checks the format of a whole page of any type, when it comes into memory
/// from the file or from an image in the log (broad review B1).
///
/// It must depend on nothing but its argument.
///
/// # Returns
/// What is wrong, or `None` if the owner of the page can use it.
pub type Check = fn(Page<'_>) -> Option<&'static str>;

/// What a change starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Base<'a> {
    /// The page as it is.
    Page,
    /// An empty page.
    Empty,
    /// This image, [`IMAGE`] bytes.
    Image(&'a [u8]),
}

/// Bytes that a change takes in the log, without an image.
///
/// # Arguments
/// * `body` - length of the operation's data.
///
/// # Returns
/// `None` if the record would be too long when it carries an image and the
/// fields of a transaction, whether it will or not (P2-A2).
#[must_use]
pub const fn change_len(body: usize) -> Option<usize> {
    len(body, IMAGE)
}

/// [`change_len`] of a change that never carries an image, since another
/// change of the same page is before it in its group.
///
/// # Arguments
/// * `body` - length of the operation's data.
///
/// # Returns
/// `None` if the record would be too long with the fields of a transaction.
#[must_use]
pub const fn later_change_len(body: usize) -> Option<usize> {
    len(body, 0)
}

/// The most that the sizes of a run may add up to, see [`run_len`].
pub const MAX_RUN: usize = MAX_RECORD;

/// Size of a change of a transaction in a run: what its record takes without
/// an image. The one that reverses it is not longer.
///
/// # Arguments
/// * `len` - [`change_len`] or [`later_change_len`] of the change.
#[must_use]
pub const fn item_len(len: usize) -> usize {
    len + TXN_LEN
}

/// Bytes of the records that reverse a run at most: changes of one page that
/// are reversed in one step, so that only one of them can need an image
/// (P2-A11).
///
/// # Arguments
/// * `size` - the sum of [`item_len`] over the run.
#[must_use]
pub const fn run_len(size: usize) -> usize {
    size + IMAGE
}

/// What the undo of a run needs in the log at most. Its first change
/// reserves this for itself, each later one its [`item_len`].
///
/// # Arguments
/// * `size` - the sum of [`item_len`] over the run.
#[must_use]
pub const fn run_need(size: usize) -> u64 {
    undo_need(run_len(size))
}

const fn len(body: usize, image: usize) -> Option<usize> {
    if body > MAX_RECORD {
        return None;
    }
    let mut longest = header(0, 0, true);
    longest.txn = Some(TxnFields {
        txn: 0,
        prev: Lsn::ZERO,
        compensation: false,
    });
    if longest.record_len(PREFIX + image + body).is_none() {
        return None;
    }
    header(0, 0, false).record_len(PREFIX + body)
}

/// The header of a change that undo does not see.
pub(crate) const fn header(rm: u8, kind: u8, page_images: bool) -> RecordHeader {
    RecordHeader {
        rm,
        kind,
        group_end: false,
        page_images,
        space: 0,
        txn: None,
    }
}

/// Builds the body of a record.
pub(crate) fn encode(id: PageId, slot: Slot, base: Base<'_>, body: &[u8]) -> Vec<u8> {
    let image = if let Base::Image(image) = base {
        image
    } else {
        &[]
    };
    let mut out = Vec::with_capacity(PREFIX + image.len() + body.len());
    out.extend(id.get().to_le_bytes());
    // A slot is at most 2^32 - 1.
    out.extend(&slot.get().to_le_bytes()[..4]);
    out.extend((if base == Base::Empty { INIT } else { 0 }).to_le_bytes());
    out.extend(image);
    out.extend(body);
    out
}

/// The page and the change of a page record.
///
/// # Returns
/// `None` if it is no page record.
#[must_use]
pub fn decode_change<'a>(record: &Record<'a>) -> Option<(PageId, Change<'a>)> {
    let h = record.header();
    let (id, _, _, body) = decode(h.page_images, record.body())?;
    let (rm, kind) = (h.rm, h.kind);
    Some((id, Change { rm, kind, body }))
}

/// Takes the body of a record apart.
///
/// # Returns
/// `None` if it is none that [`encode`] builds.
pub(crate) fn decode(images: bool, body: &[u8]) -> Option<(PageId, Slot, Base<'_>, &[u8])> {
    let (prefix, rest) = body.split_first_chunk::<PREFIX>()?;
    let u32_at = |at: usize| {
        let b = &prefix[at..at + 4];
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    };
    let id = u64::from(u32_at(0)) | u64::from(u32_at(4)) << 32;
    let slot = Slot::new(u64::from(u32_at(8)))?;
    let (base, change) = match (u32_at(12), images) {
        (0, false) => (Base::Page, rest),
        (INIT, false) => (Base::Empty, rest),
        (0, true) => {
            let (image, change) = rest.split_at_checked(IMAGE)?;
            (Base::Image(image), change)
        }
        _ => return None,
    };
    Some((PageId::new(id), slot, base, change))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_round_trip_and_nothing_else_is_accepted() {
        let (id, slot) = (PageId::new(1 << 63 | 5), Slot::MAX);
        let image = vec![7; IMAGE];
        for base in [Base::Page, Base::Empty, Base::Image(&image)] {
            let images = matches!(base, Base::Image(_));
            let mut body = encode(id, slot, base, b"change");
            assert_eq!(
                decode(images, &body),
                Some((id, slot, base, &b"change"[..]))
            );
            assert_eq!(decode(images, &body[..15]), None);
            body[12] |= 2;
            assert_eq!(decode(images, &body), None, "an unknown flag");
            body[12] = 1;
            assert_eq!(decode(true, &body), None, "an image of an empty page");
            body[8..12].fill(0);
            assert_eq!(decode(false, &body), None, "slot 0");
        }
        let short = encode(id, slot, Base::Page, &[0; IMAGE - 1]);
        assert_eq!(decode(true, &short), None);
        // The bytes of the specification.
        let body = encode(PageId::new(258), Slot::new(3).unwrap(), Base::Empty, &[9]);
        assert_eq!(body, [2, 1, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 1, 0, 0, 0, 9]);
    }

    #[test]
    fn lengths() {
        // Record header 24, prefix 16; the limits leave 16 for a transaction.
        assert_eq!(change_len(0), Some(40));
        assert_eq!(change_len(1), Some(48));
        let most = 16_392;
        assert_eq!(most, 32 * 1024 - 24 - 16 - PREFIX - IMAGE);
        assert_eq!(change_len(most), Some(40 + most));
        assert_eq!(change_len(most + 1), None);
        assert_eq!(change_len(usize::MAX), None);
        assert_eq!(later_change_len(1), Some(48));
        assert_eq!(later_change_len(32_712), Some(40 + 32_712));
        assert_eq!(later_change_len(32_713), None);
        // The numbers of P2-A3.
        assert_eq!((item_len(144), run_need(160)), (160, 20_592));
        // The longest run fits into the smallest log buffer.
        assert_eq!(run_need(MAX_RUN), 53_200);
    }
}
