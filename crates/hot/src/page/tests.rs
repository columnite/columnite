// SPDX-License-Identifier: AGPL-3.0-only

use columnite_base::id::{IndexId, PageId, TableId};
use columnite_buffer::page::PAGE_SIZE;
use proptest::prelude::*;

use super::*;

type Row = Vec<Datum<'static>>;

const OWNER: Owner = match Owner::table(TableId::new(5)) {
    Some(owner) => owner,
    None => panic!(),
};

const fn change(kind: u8, body: &[u8]) -> Change<'_> {
    Change {
        rm: RM_HOT,
        kind,
        body,
    }
}

/// A page that is changed as it is live, and one as it is in redo, where the
/// log has padded the bodies.
struct Twin([Vec<u8>; 2]);

impl Twin {
    fn new(columns: &[Column], capacity: u16) -> Self {
        let mut twin = Self([vec![0; PAGE_SIZE], vec![0; PAGE_SIZE]]);
        for bytes in &mut twin.0 {
            PageMut::empty(bytes, PageId::new(9)).unwrap();
        }
        let body = init_body(OWNER, 3, RowId::new(1000), capacity, columns);
        assert!(twin.apply(INIT, &body));
        twin
    }

    fn page(&self) -> HotPage<'_> {
        assert!(self.0[0] == self.0[1], "redo makes another page");
        let page = HotPage::open(Page::from_bytes(&self.0[0]).unwrap()).unwrap();
        assert_eq!(page.problem(), None);
        page
    }

    fn apply(&mut self, kind: u8, body: &[u8]) -> bool {
        let mut padded = body.to_vec();
        padded.resize(body.len().next_multiple_of(8), 0);
        let before = self.0.clone();
        let mut done = [false; 2];
        let bodies = [body, &padded];
        for ((bytes, body), done) in self.0.iter_mut().zip(bodies).zip(&mut done) {
            *done = with(bytes, |page| apply(change(kind, body), page));
        }
        assert_eq!(done[0], done[1]);
        if !done[0] {
            // The pool panics or recovery stops, so what is left is of no
            // interest.
            self.0 = before;
        }
        done[0]
    }
}

/// Changes a page outside of the pool.
fn with<R>(bytes: &mut [u8], f: impl FnOnce(&mut PageMut<'_>) -> R) -> R {
    let old = bytes.to_vec();
    let id = Page::from_bytes(&old).unwrap().page_id();
    let mut page = PageMut::empty(bytes, id).unwrap();
    let old = Page::from_bytes(&old).unwrap();
    if let (Some(page_type), Some(owner)) = (old.page_type(), Owner::from_raw(old.owner())) {
        page.set_kind(page_type, owner);
    }
    page.set_flags(old.flags());
    page.set_count(old.count());
    page.set_free(old.free());
    let mut body = Vec::new();
    old.copy_to(BODY, &mut body);
    page.put(BODY.start, &body);
    f(&mut page)
}

fn column() -> impl Strategy<Value = Column> {
    (proptest::sample::select(&TYPES[..]), any::<bool>()).prop_map(|(data_type, nullable)| Column {
        id: 1,
        data_type,
        nullable,
    })
}

/// A value for a column, made from random bytes.
fn datum(column: Column, seed: &[u8; 16], len: usize, null: bool) -> Datum<'static> {
    if null && column.nullable {
        return Datum::Null;
    }
    let four = i32::from_le_bytes([seed[0], seed[1], seed[2], seed[3]]);
    let eight = i64::from(four) << 32 | i64::from(seed[4]);
    match column.data_type {
        DataType::Bool => Datum::Bool(seed[0] & 1 == 1),
        DataType::Int2 => Datum::Int2(i16::from_le_bytes([seed[0], seed[1]])),
        DataType::Int4 => Datum::Int4(four),
        DataType::Int8 => Datum::Int8(eight),
        DataType::Float4 => Datum::Float4(f32::from(seed[0]) / 3.0),
        DataType::Float8 => Datum::Float8(f64::from(four) / 3.0),
        DataType::Text => {
            let letter = char::from(b'a' + seed[0] % 26);
            Datum::Text(Cow::Owned(letter.to_string().repeat(len)))
        }
        DataType::Bytea => Datum::Bytea(Cow::Owned(vec![seed[0]; len])),
        DataType::Date => Datum::Date(four),
        DataType::Timestamp => Datum::Timestamp(eight),
        DataType::TimestampTz => Datum::TimestampTz(eight),
        DataType::Uuid => Datum::Uuid(*seed),
    }
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// A page behaves like a list of rows, and redo makes the same page.
    #[test]
    fn a_page_is_a_list_of_rows(
        columns in proptest::collection::vec(column(), 1..9).prop_map(numbered),
        average in 0..600_usize,
        ops in proptest::collection::vec(
            (0..10_u8, any::<prop::sample::Index>(), any::<u16>(), any::<u16>(), any::<[u8; 16]>()),
            0..150,
        ),
    ) {
        let capacity = capacity(&columns, average, 0).unwrap();
        let mut twin = Twin::new(&columns, capacity);
        let mut rows: Vec<Option<Row>> = Vec::new();
        for (what, at, mask, len, seed) in ops {
            let value = |c: usize| {
                let len = usize::from(len).wrapping_mul(c + 1) % if mask & 1 == 0 { 2049 } else { 60 };
                datum(columns[c], &seed, len, mask >> c & 1 == 1)
            };
            let page = twin.page();
            match what {
                0..=4 => {
                    let row: Row = (0..columns.len()).map(value).collect();
                    let need: usize = row.iter().map(variable_bytes).sum();
                    let fits = rows.len() < page.capacity() && need <= page.room();
                    prop_assert_eq!(twin.apply(INSERT, &insert_body(rows.len(), &row)), fits);
                    if fits {
                        rows.push(Some(row));
                    }
                }
                5 => prop_assert!(twin.apply(COMPACT, &[])),
                _ if rows.is_empty() => {}
                6 | 7 => {
                    let slot = at.index(rows.len());
                    match rows[slot].take() {
                        Some(row) => prop_assert!(twin.apply(DELETE, &delete_body(slot, &row))),
                        None => prop_assert!(!twin.apply(REMOVE, &remove_body(slot))),
                    }
                }
                _ => {
                    let slot = at.index(rows.len());
                    let values: Vec<_> = (0..columns.len())
                        .filter(|c| mask >> (c + 5) & 1 == 1)
                        .map(|c| (c, value(c)))
                        .collect();
                    let Some(row) = &mut rows[slot] else {
                        prop_assert!(!twin.apply(RESTORE, &restore_body(slot, &values)));
                        continue;
                    };
                    let need = page.update_space(slot, &values).unwrap();
                    let fits = need <= page.room();
                    prop_assert_eq!(twin.apply(UPDATE, &update_body(slot, &values, row)), fits);
                    if fits {
                        for (c, value) in values {
                            row[c] = value;
                        }
                    }
                }
            }
            let page = twin.page();
            prop_assert_eq!(page.count(), rows.len());
            for (slot, row) in rows.iter().enumerate() {
                let live = page.state(slot).unwrap() == Some(State::Live);
                prop_assert_eq!(live, row.is_some());
                if let Some(row) = row {
                    prop_assert_eq!(&page.row(slot).unwrap(), row);
                }
            }
        }
    }

    /// Whatever the bytes are, nothing panics.
    #[test]
    fn damage_is_survived(
        columns in proptest::collection::vec(column(), 1..6).prop_map(numbered),
        damage in proptest::collection::vec((0..400_usize, any::<u8>()), 1..6),
        far in proptest::collection::vec((0..PAGE_SIZE, any::<u8>()), 0..4),
        kind in 0..10_u8,
        body in proptest::collection::vec(0..20_u8, 0..60),
    ) {
        let mut twin = Twin::new(&columns, 20);
        for slot in 0..10 {
            let row: Row = columns.iter().map(|&c| datum(c, &[7; 16], 9, slot % 3 == 0)).collect();
            prop_assert!(twin.apply(INSERT, &insert_body(slot, &row)));
        }
        let bytes = &mut twin.0[0];
        for (at, byte) in damage.into_iter().chain(far) {
            bytes[at] = byte;
        }
        if let Some(page) = HotPage::open(Page::from_bytes(bytes).unwrap()) {
            let _ = (page.problem(), page.room(), page.used());
            for slot in 0..25 {
                let _ = (page.state(slot), page.row(slot), page.variable(slot));
                let _ = page.update_space(slot, &[(0, Datum::Null), (9, Datum::Null)]);
            }
        }
        with(bytes, |page| {
            let _ = apply(change(COMPACT, &[]), page);
            let row: Row = columns.iter().map(|&c| datum(c, &[7; 16], 9, false)).collect();
            let _ = apply(change(DELETE, &delete_body(1, &row)), page);
            let _ = apply(change(REMOVE, &remove_body(4)), page);
            let _ = apply(change(UNDELETE, &undelete_body(4, &row)), page);
            let _ = apply(change(RESTORE, &restore_body(2, &[(0, Datum::Null)])), page);
            let _ = apply(change(UPDATE, &update_body(5, &[(0, Datum::Null)], &row)), page);
            let _ = apply(change(kind, &body), page);
        });
    }
}

const fn col(data_type: DataType, nullable: bool) -> Column {
    Column {
        id: 1,
        data_type,
        nullable,
    }
}

#[test]
fn how_many_rows() {
    let ints = [col(DataType::Int4, false)];
    // 72 bytes of header and directory, a state and four bytes per row, rounded up.
    assert_eq!(capacity(&ints, 500, 0), Some(3248));
    let text = [col(DataType::Text, true)];
    let many = capacity(&text, 0, 0).unwrap();
    assert!((400..450).contains(&many), "{many}");
    assert_eq!(capacity(&text, 100, 0), capacity(&text, 100, 100));
    assert!(capacity(&text, 0, 2048).unwrap() > 380);
    // One row fits, but not one of average length.
    assert_eq!(capacity(&text, 20_000, 2048), Some(1));
    assert_eq!(capacity(&text, 0, 16_220), Some(2));
    assert_eq!(capacity(&text, 0, 16_300), None);
    let wide = numbered([col(DataType::Uuid, true); MAX_COLUMNS]);
    assert!(capacity(&wide, 0, 0).is_some());
}

#[test]
fn records_that_do_not_fit() {
    let columns = numbered([col(DataType::Bool, false), col(DataType::Text, true)]);
    let mut twin = Twin::new(&columns, 2);
    let row = |b, text: &'static str| [Datum::Bool(b), Datum::Text(text.into())];
    assert!(twin.apply(INSERT, &insert_body(0, &row(true, "one"))));
    // Not the next slot, a null where none may be, a wrong boolean, wrong
    // text, a body that is too long, an unknown change.
    assert!(!twin.apply(INSERT, &insert_body(0, &row(true, "x"))));
    let null = [Datum::Null, Datum::Null];
    assert!(!twin.apply(INSERT, &insert_body(1, &null)));
    let old = row(true, "one");
    assert!(!twin.apply(UPDATE, &update_body(0, &[(0, Datum::Null)], &old)));
    assert!(!twin.apply(INSERT, &[1, 0, 2, 2]));
    assert!(!twin.apply(INSERT, &[1, 0, 0, 1, 1, 0, 0xFF]));
    assert!(!twin.apply(INSERT, &[1, 0, 2, 1, 1]));
    assert!(!twin.apply(RESTORE, &restore_body(0, &[(2, Datum::Null)])));
    assert!(!twin.apply(COMPACT, &[1]));
    assert!(!twin.apply(9, &[]));
    let long = "x".repeat(MAX_VALUE + 1);
    assert!(!twin.apply(
        INSERT,
        &insert_body(1, &[Datum::Bool(true), Datum::Text(long.into())])
    ));
    assert!(twin.apply(INSERT, &insert_body(1, &row(false, ""))));
    // Full.
    assert!(!twin.apply(INSERT, &insert_body(2, &row(true, ""))));
    assert_eq!(twin.page().state(2), Some(None));
    assert_eq!(twin.page().value(2, 0), None);
    with(&mut twin.0[0], |page| {
        let other = Change {
            rm: 1,
            kind: INIT,
            body: &[],
        };
        assert!(!apply(other, page));
    });
    // Pages of no table, without slots, and of rows that are too long.
    let index = Owner::index(IndexId::new(5)).unwrap();
    let first = RowId::new(1);
    assert!(!twin.apply(INIT, &init_body(index, 0, first, 1, &columns)));
    assert!(!twin.apply(INIT, &init_body(OWNER, 0, first, 0, &columns)));
    assert!(!twin.apply(INIT, &init_body(OWNER, 0, first, 9999, &columns)));
    // A page that has had rows keeps its layout; one without rows can get
    // another.
    assert!(!twin.apply(INIT, &init_body(OWNER, 4, first, 7, &columns[..1])));
    let mut twin = Twin::new(&columns, 2);
    assert!(twin.apply(INIT, &init_body(OWNER, 4, first, 7, &columns[..1])));
    let page = twin.page();
    assert_eq!((page.capacity(), page.columns(), page.count()), (7, 1, 0));
    assert_eq!((page.base(), page.schema_version()), (first, 4));
}

/// The last array is padded, and the heap may not begin in the padding.
#[test]
fn a_heap_inside_the_padding() {
    let twin = Twin::new(&[col(DataType::Int2, false)], 3);
    let mut bytes = twin.0[0].clone();
    // States at 72, the numbers at 80..86, the padding up to 88.
    bytes[30..32].copy_from_slice(&86_u16.to_le_bytes());
    // The sizes add up.
    bytes[48..50].copy_from_slice(&(16_320_u16 - 86).to_le_bytes());
    let page = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert!(page.problem().is_some());
}

#[test]
fn bytes_of_the_format() {
    let columns = numbered([col(DataType::Int4, false), col(DataType::Text, true)]);
    let mut twin = Twin::new(&columns, 3);
    assert!(twin.apply(
        INSERT,
        &insert_body(0, &[Datum::Int4(-2), Datum::Text("abc".into())])
    ));
    assert!(twin.apply(INSERT, &insert_body(1, &[Datum::Int4(7), Datum::Null])));
    let row = [Datum::Int4(-2), Datum::Text("abc".into())];
    let body = delete_body(0, &row);
    assert_eq!(
        body,
        [0, 0, 0, 0xFE, 0xFF, 0xFF, 0xFF, 3, 0, b'a', b'b', b'c']
    );
    assert!(twin.apply(DELETE, &body));
    twin.page();
    let bytes = &twin.0[0];
    assert_eq!(bytes[4..8], [5, 0, 2, 0]);
    assert_eq!(bytes[24..32], [5, 0, 0, 0, 2, 0, 0xBD, 0x3F]);
    assert_eq!(bytes[32..40], 1000u64.to_le_bytes());
    assert_eq!(bytes[40..50], [3, 0, 0, 0, 3, 0, 2, 0, 3, 0]);
    // Directory, states, the integers, the null bitmap, the references.
    assert_eq!(bytes[64..72], [3, 0, 1, 0, 0, 0, 88, 0]);
    assert_eq!(bytes[72..80], [7, 0, 2, 0, 104, 0, 112, 0]);
    assert_eq!(bytes[80..88], [2, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(bytes[88..96], [0xFE, 0xFF, 0xFF, 0xFF, 7, 0, 0, 0]);
    assert_eq!(bytes[104..112], [2, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(bytes[112..120], [0xBD, 0x3F, 3, 0, 0, 0, 0, 0]);
    assert_eq!(bytes[0x3FBD..0x3FC0], *b"abc");
    let new = [(1, Datum::Text("z".into())), (0, Datum::Int4(7))];
    let body = restore_body(1, &new);
    let want = [1, 0, 2, 0, 1, 0, 1, 0, b'z', 0, 0, 4, 0, 7, 0, 0, 0];
    assert_eq!(body, want);
    let body = update_body(1, &new[..1], &[Datum::Int4(7), Datum::Null]);
    assert_eq!(body, [1, 0, 1, 0, 1, 0, 1, 0, b'z', 0xFF, 0xFF]);
    assert_eq!(remove_body(258), [2, 1]);
}

#[test]
fn strict_redo_rejects_foreign_page_init_and_duplicate_update_columns() {
    let columns = [col(DataType::Int4, false)];
    // An existing non-hot page whose header `count` happens to be 0 (such as
    // an empty system root or empty B+tree leaf) must not be overwritten by a
    // stray `RM_HOT / INIT` record in redo.
    let mut foreign = vec![0; PAGE_SIZE];
    let mut page = PageMut::empty(&mut foreign, PageId::new(1)).unwrap();
    page.set_kind(PageType::SystemRoot, Owner::SYSTEM);
    page.set_free(64);
    let init = init_body(OWNER, 1, RowId::new(1), 4, &columns);
    let accepted_foreign = apply(change(INIT, &init), &mut page);

    // `table.rs` and `hot.md` forbid naming the same column twice in an
    // `UPDATE` record; `hot::apply` must refuse it in redo as `XX001`.
    let mut twin = Twin::new(&columns, 4);
    assert!(twin.apply(INSERT, &insert_body(0, &[Datum::Int4(10)])));
    let same = [(0, Datum::Int4(10)), (0, Datum::Int4(10))];
    let dup = update_body(0, &same, &[Datum::Int4(10)]);
    let accepted_dup = twin.apply(UPDATE, &dup);

    assert!(
        !accepted_foreign && !accepted_dup,
        "accepted foreign INIT ({accepted_foreign}) or duplicate UPDATE column ({accepted_dup})"
    );
}

/// A page with a text and a number that is never null, and three rows.
fn sample() -> Twin {
    let columns = numbered([col(DataType::Text, true), col(DataType::Int4, false)]);
    let mut twin = Twin::new(&columns, 8);
    for (slot, text) in ["aaaa", "bbbbbbbb", "cc"].into_iter().enumerate() {
        let row = [Datum::Text(text.into()), Datum::Int4(7)];
        assert!(twin.apply(INSERT, &insert_body(slot, &row)));
    }
    twin
}

/// Offset and length of the text of a slot of [`sample`].
fn text_of(bytes: &[u8], slot: usize) -> (usize, (usize, usize)) {
    let hot = HotPage::open(Page::from_bytes(bytes).unwrap()).unwrap();
    let (_, _, values) = hot.arrays(0).unwrap();
    (values + 4 * slot, hot.reference(values, slot).unwrap())
}

/// The record is refused, by [`accepts`] too, and the page is unchanged.
fn refused(bytes: &mut [u8], kind: u8, body: &[u8]) {
    let before = bytes.to_vec();
    let page = Page::from_bytes(&before).unwrap();
    assert!(!accepts(change(kind, body), page), "{kind} {body:?}");
    assert!(!with(bytes, |page| apply(change(kind, body), page)));
    assert!(bytes == before, "record {kind} changed a page it refused");
}

fn set_u16(bytes: &mut [u8], at: usize, value: usize) {
    bytes[at..at + 2].copy_from_slice(&u16::try_from(value).unwrap().to_le_bytes());
}

#[test]
fn records_are_checked_whole_before_the_page_changes() {
    let twin = sample();
    let mut bytes = twin.0[0].clone();
    let row = |text: &'static str| [Datum::Text(text.into()), Datum::Int4(1)];
    // A null bit after the last column; a null where none may be.
    let mut body = insert_body(3, &row("d"));
    body[2] |= 0x80;
    refused(&mut bytes, INSERT, &body);
    refused(
        &mut bytes,
        INSERT,
        &insert_body(3, &[Datum::Null, Datum::Null]),
    );
    // A later column fails after an earlier one could have been written.
    let late = [(0, Datum::Text("zz".into())), (1, Datum::Null)];
    let old = [Datum::Text("aaaa".into()), Datum::Int4(7)];
    refused(&mut bytes, UPDATE, &update_body(0, &late, &old));
    refused(&mut bytes, RESTORE, &restore_body(0, &late));
    let twice = [(0, Datum::Text("z".into())), (0, Datum::Text("y".into()))];
    refused(&mut bytes, RESTORE, &restore_body(1, &twice));
    // Values that do not fit into the heap any more.
    let mut twin = Twin::new(
        &numbered([col(DataType::Text, true), col(DataType::Int4, false)]),
        32,
    );
    let long = "x".repeat(MAX_VALUE);
    assert!(twin.apply(INSERT, &insert_body(0, &row(""))));
    for slot in 1.. {
        let body = insert_body(slot, &[Datum::Text(long.as_str().into()), Datum::Int4(1)]);
        if !accepts(change(INSERT, &body), twin.page().page) {
            refused(&mut twin.0[0], INSERT, &body);
            break;
        }
        assert!(twin.apply(INSERT, &body), "{slot}");
    }
    let grow = [(0, Datum::Text(long.as_str().into()))];
    refused(&mut twin.0[0], UPDATE, &update_body(0, &grow, &row("")));

    // More garbage than the header allows once a value is deleted, and
    // garbage that the live values do not account for.
    let mut bytes = sample().0[0].clone();
    let heap = usize::from(Page::from_bytes(&bytes).unwrap().free());
    set_u16(&mut bytes, GARBAGE, END - heap - 14 + 10);
    let second = [Datum::Text("bbbbbbbb".into()), Datum::Int4(7)];
    refused(&mut bytes, DELETE, &delete_body(1, &second));
    refused(&mut bytes, REMOVE, &remove_body(1));
    refused(&mut bytes, COMPACT, &[]);
    let records = [(COMPACT, Vec::new()), (INSERT, insert_body(3, &row("d")))];
    assert!(!accepts_all(&records, Page::from_bytes(&bytes).unwrap()));
    // On a whole page they are accepted one after the other.
    let mut twin = sample();
    assert!(twin.apply(DELETE, &delete_body(1, &second)));
    assert!(accepts_all(&records, twin.page().page));
    assert!(accepts_all(&records[1..], twin.page().page));
}

#[test]
fn init_only_on_a_new_page_or_an_empty_one_of_the_table() {
    let columns = [col(DataType::Int4, false)];
    let body = |owner, base, columns: &[Column]| init_body(owner, 1, RowId::new(base), 4, columns);
    let mut bytes = vec![0; PAGE_SIZE];
    let mut page = PageMut::empty(&mut bytes, PageId::new(3)).unwrap();
    page.set_kind(PageType::BtreeLeaf, OWNER);
    refused(&mut bytes, INIT, &body(OWNER, 1, &columns));
    // An empty page of another table.
    let mut twin = Twin::new(&columns, 4);
    let other = Owner::table(TableId::new(6)).unwrap();
    refused(&mut twin.0[0], INIT, &body(other, 1, &columns));
    // No columns, row ID 0, row IDs past the end.
    refused(&mut twin.0[0], INIT, &body(OWNER, 1, &[]));
    refused(&mut twin.0[0], INIT, &body(OWNER, 0, &columns));
    // The last slot's ID would be `RowId::MAX`, which is no row.
    refused(&mut twin.0[0], INIT, &body(OWNER, u64::MAX - 3, &columns));
    assert!(twin.apply(INIT, &body(OWNER, u64::MAX - 4, &columns)));
    // A page that says so does not open.
    for base in [0, u64::MAX - 3] {
        let mut bytes = twin.0[0].clone();
        bytes[BASE..BASE + 8].copy_from_slice(&base.to_le_bytes());
        assert!(HotPage::open(Page::from_bytes(&bytes).unwrap()).is_none());
    }
}

#[test]
fn problem_finds_what_a_record_would_trip_over() {
    // Two live values in the same place, with sizes that add up.
    let mut bytes = sample().0[0].clone();
    let (at, (first, _)) = (text_of(&bytes, 1).0, text_of(&bytes, 0).1);
    set_u16(&mut bytes, at, first);
    set_u16(&mut bytes, at + 2, 4);
    set_u16(&mut bytes, GARBAGE, 4);
    let hot = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(hot.problem(), Some("two values overlap"));
    // A null that refers to bytes.
    let mut bytes = sample().0[0].clone();
    let hot = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    let (_, nulls, _) = hot.arrays(0).unwrap();
    bytes[nulls] |= 1 << 2;
    let hot = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(
        (hot.value(2, 0), hot.problem()),
        (None, Some("a value is damaged"))
    );
    // No slots at all.
    let mut bytes = Twin::new(&[col(DataType::Int4, false)], 4).0[0].clone();
    set_u16(&mut bytes, CAPACITY, 0);
    let hot = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(hot.problem(), Some("it has no slots"));
}

#[test]
fn slots_not_used_yet_and_padding_are_zero() {
    let bytes = sample().0[0].clone();
    let hot = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(hot.problem(), None);
    let (_, nulls, texts) = hot.arrays(0).unwrap();
    let (_, _, numbers) = hot.arrays(1).unwrap();
    let states = DIRECTORY + ENTRY * 2;
    // Three of eight slots are used.
    for (at, mask, what) in [
        (5, 1, "the flags are not zero"),
        (states + 3, 1, "unused bytes are not zero"),
        (states + 7, 2, "unused bytes are not zero"),
        (nulls, 1 << 3, "unused bytes are not zero"),
        (nulls + 1, 1, "unused bytes are not zero"),
        (texts + 4 * 3, 1, "unused bytes are not zero"),
        (numbers + 4 * 7 + 3, 1, "unused bytes are not zero"),
    ] {
        let mut bytes = bytes.clone();
        bytes[at] ^= mask;
        let hot = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
        assert_eq!(hot.problem(), Some(what), "byte {at}");
    }
    // Five slots: the states are padded to eight bytes.
    let mut bytes = Twin::new(&[col(DataType::Int4, false)], 5).0[0].clone();
    bytes[DIRECTORY + ENTRY + 6] = 1;
    let hot = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(hot.problem(), Some("unused bytes are not zero"));
}

#[test]
fn floats_keep_their_bits() {
    let columns = numbered([col(DataType::Float4, false), col(DataType::Float8, false)]);
    let mut twin = Twin::new(&columns, 4);
    let floats = [
        (-0.0_f32, -0.0_f64),
        (
            f32::from_bits(0x7FC0_1234),
            f64::from_bits(0xFFF8_0000_0000_4321),
        ),
    ];
    for (slot, &(a, b)) in floats.iter().enumerate() {
        let body = insert_body(slot, &[Datum::Float4(a), Datum::Float8(b)]);
        assert!(twin.apply(INSERT, &body));
    }
    let page = twin.page();
    for (slot, &(a, b)) in floats.iter().enumerate() {
        // `==` would take -0.0 for 0.0 and no NaN for itself.
        let bits = match page.row(slot).unwrap()[..] {
            [Datum::Float4(x), Datum::Float8(y)] => (x.to_bits(), y.to_bits()),
            ref other => panic!("{other:?}"),
        };
        assert_eq!(bits, (a.to_bits(), b.to_bits()));
    }
}

#[test]
fn any_sizes_give_a_capacity() {
    let text = [col(DataType::Text, false)];
    assert_eq!(capacity(&text, usize::MAX, usize::MAX), None);
    assert_eq!(capacity(&text, usize::MAX, 10), Some(1));
    assert!(capacity(&text, 0, 0).is_some_and(|rows| rows > 100));
}

#[test]
fn hot_init_refuses_non_hot_page_zero_columns_and_base_overflow() {
    let cols = [col(DataType::Int4, false)];
    let mut bytes = vec![0; PAGE_SIZE];
    let mut sys = PageMut::empty(&mut bytes, PageId::new(1)).unwrap();
    sys.set_kind(PageType::SystemRoot, Owner::SYSTEM);
    sys.set_free(64);
    assert!(
        !apply(
            change(INIT, &init_body(OWNER, 1, RowId::new(1), 4, &cols)),
            &mut sys
        ),
        "hot::INIT overwrote an empty SystemRoot page"
    );

    let mut empty = vec![0; PAGE_SIZE];
    let mut page = PageMut::empty(&mut empty, PageId::new(9)).unwrap();
    assert!(
        !apply(
            change(INIT, &init_body(OWNER, 1, RowId::new(1), 4, &[])),
            &mut page
        ),
        "hot::INIT accepted zero columns"
    );
    assert!(
        !apply(
            change(INIT, &init_body(OWNER, 1, RowId::MAX, 2, &cols)),
            &mut page
        ),
        "hot::INIT accepted base + capacity overflowing u64"
    );
}

#[test]
fn hot_apply_refuses_duplicate_update_columns_and_unused_null_bits() {
    let mut twin = Twin::new(&[col(DataType::Int4, false)], 4);
    assert!(twin.apply(INSERT, &insert_body(0, &[Datum::Int4(10)])));
    assert!(
        !twin.apply(
            UPDATE,
            &update_body(
                0,
                &[(0, Datum::Int4(10)), (0, Datum::Int4(10))],
                &[Datum::Int4(10)]
            )
        ),
        "hot::UPDATE accepted the same column twice"
    );
    // Slot 1, unused null-bitmap bits 1..8 set to 1 (0xFE), Int4 = 3.
    assert!(
        !twin.apply(INSERT, &[1, 0, 0xFE, 3, 0, 0, 0]),
        "hot::INSERT accepted non-zero unused bits in null bitmap"
    );
}

#[test]
fn problem_rejects_overlapping_references_and_base_overflow() {
    let cols = numbered([col(DataType::Text, false), col(DataType::Bytea, false)]);
    let mut twin = Twin::new(&cols, 2);
    assert!(twin.apply(
        INSERT,
        &insert_body(
            0,
            &[
                Datum::Text("hello".into()),
                Datum::Bytea(b"".as_slice().into())
            ]
        )
    ));
    assert!(twin.apply(
        INSERT,
        &insert_body(
            1,
            &[
                Datum::Text("".into()),
                Datum::Bytea(b"world".as_slice().into())
            ]
        )
    ));
    let mut bytes = twin.0[0].clone();
    // Directory: col 0 values at 88, col 1 values at 96. Point slot 1's Bytea
    // reference (offset 96 + 4 = 100) to slot 0's Text slice (16315, 5).
    bytes[100..102].copy_from_slice(&16_315_u16.to_le_bytes());
    bytes[102..104].copy_from_slice(&5_u16.to_le_bytes());
    let page = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert!(
        page.problem().is_some(),
        "HotPage::problem missed overlapping live variable references"
    );
}

#[test]
fn capacity_does_not_overflow_on_large_inputs() {
    // The average is only expected: a first row that fits has a page of its own.
    assert_eq!(
        capacity(&[col(DataType::Text, true)], usize::MAX / 2, 0),
        Some(1)
    );
    assert_eq!(capacity(&[col(DataType::Int4, false)], 0, usize::MAX), None);
}

/// A value as an update, a delete and their undo take it.
fn text(len: usize) -> Datum<'static> {
    Datum::Text("t".repeat(len).into())
}

/// A page of one row of texts that fill it, and the row.
fn full(columns: usize, nullable: bool) -> (Twin, Row) {
    let columns = numbered(vec![col(DataType::Text, nullable); columns]);
    let mut twin = Twin::new(&columns, 1);
    let room = twin.page().room();
    let mut left = room;
    let row: Row = (0..columns.len())
        .map(|at| {
            let len = left.div_ceil(columns.len() - at).min(MAX_VALUE);
            left -= len;
            text(len)
        })
        .collect();
    assert!(twin.apply(INSERT, &insert_body(0, &row)));
    (twin, row)
}

#[test]
fn a_record_makes_room_by_itself() {
    let columns = numbered([col(DataType::Text, true), col(DataType::Text, true)]);
    let mut twin = Twin::new(&columns, 4);
    let room = twin.page().room();
    // Eight texts of about 2,000 bytes fill the page.
    let len = room / 8;
    let row = || vec![text(len), text(len)];
    for slot in 0..4 {
        assert!(twin.apply(INSERT, &insert_body(slot, &row())));
    }
    assert!(twin.page().gap() < 8);
    // One grows by what the other shrinks: neither has room before.
    let new = [(0, text(len + 10)), (1, text(len - 10))];
    let small = [(0, text(len + 10)), (1, text(len))];
    assert!(twin.page().room() < 10);
    assert!(!twin.apply(UPDATE, &update_body(1, &small, &row())));
    assert!(twin.apply(UPDATE, &update_body(1, &new, &row())));
    assert_eq!(
        twin.page().row(1).unwrap(),
        [text(len + 10), text(len - 10)]
    );
    let old = [(0, text(len)), (1, text(len))];
    assert!(twin.apply(RESTORE, &restore_body(1, &old)));
    assert_eq!(twin.page().row(1).unwrap(), row());
    // The deleted row's bytes serve another one, and are gone for undelete.
    assert!(twin.apply(DELETE, &delete_body(2, &row())));
    assert!(!twin.apply(DELETE, &delete_body(2, &row())));
    let more = [(0, text(len + 10))];
    assert!(twin.apply(UPDATE, &update_body(3, &more, &row())));
    refused(&mut twin.0[0], UNDELETE, &undelete_body(2, &row()));
    assert!(twin.apply(RESTORE, &restore_body(3, &old[..1])));
    assert!(twin.apply(UNDELETE, &undelete_body(2, &row())));
    for slot in 0..4 {
        assert_eq!(twin.page().row(slot).unwrap(), row());
    }
    // Only a deleted row comes back, and only in a slot that was used.
    refused(&mut twin.0[0], UNDELETE, &undelete_body(2, &row()));
    let mut twin = Twin::new(&columns, 4);
    refused(&mut twin.0[0], UNDELETE, &undelete_body(0, &row()));
    refused(&mut twin.0[0], REMOVE, &remove_body(0));
}

/// Undelete takes the place of references that are garbage already.
#[test]
fn undelete_before_and_after_a_compaction() {
    for compact in [false, true] {
        let mut twin = sample();
        let row = [Datum::Text("bbbbbbbb".into()), Datum::Int4(7)];
        let before = twin.page().room();
        assert!(twin.apply(DELETE, &delete_body(1, &row)));
        if compact {
            assert!(twin.apply(COMPACT, &[]));
        }
        assert!(twin.apply(UNDELETE, &undelete_body(1, &row)));
        let page = twin.page();
        assert_eq!((page.count(), page.room()), (3, before));
        assert_eq!(page.row(1).unwrap(), row);
    }
}

/// The old values of a record are compared bit by bit.
#[test]
fn old_values_must_be_those_of_the_page() {
    let columns = numbered([col(DataType::Float8, true), col(DataType::Text, true)]);
    let mut twin = Twin::new(&columns, 4);
    let row = |v, t: &'static str| [Datum::Float8(v), Datum::Text(t.into())];
    assert!(twin.apply(INSERT, &insert_body(0, &row(f64::NAN, "a"))));
    assert!(twin.apply(INSERT, &insert_body(1, &row(-0.0, ""))));
    assert!(twin.apply(INSERT, &insert_body(2, &[Datum::Null, Datum::Null])));
    let new = [(0, Datum::Float8(1.0)), (1, Datum::Text("b".into()))];
    for (slot, wrong) in [
        (0, row(f64::from_bits(f64::NAN.to_bits() | 1), "a")),
        (0, row(f64::NAN, "b")),
        (0, [Datum::Float8(f64::NAN), Datum::Null]),
        (1, row(0.0, "")),
        // An empty text is not null.
        (1, [Datum::Float8(-0.0), Datum::Null]),
        (2, [Datum::Null, Datum::Text("".into())]),
    ] {
        refused(&mut twin.0[0], UPDATE, &update_body(slot, &new, &wrong));
        refused(&mut twin.0[0], DELETE, &delete_body(slot, &wrong));
    }
    assert!(twin.apply(UPDATE, &update_body(0, &new, &row(f64::NAN, "a"))));
    assert!(twin.apply(DELETE, &delete_body(1, &row(-0.0, ""))));
    assert!(twin.apply(DELETE, &delete_body(2, &[Datum::Null, Datum::Null])));
    // An update of nothing is a record too.
    assert!(twin.apply(UPDATE, &update_body(0, &[], &[])));
}

/// The limits of P2-A2: only an update can be too long beside an image, and
/// after a compaction it always fits.
#[test]
fn the_longest_records_fit() {
    use columnite_buffer::change::{change_len, later_change_len};
    let mut long = 0;
    for columns in [1, 2, 7, 8, 9, 40, MAX_COLUMNS] {
        for nullable in [false, true] {
            let (mut twin, row) = full(columns, nullable);
            let all: Vec<_> = row.iter().cloned().enumerate().collect();
            assert!(change_len(insert_body(0, &row).len()).is_some());
            assert!(change_len(restore_body(0, &all).len()).is_some());
            let new: Vec<_> = row
                .iter()
                .map(|value| Datum::Text("u".repeat(variable_bytes(value)).into()))
                .enumerate()
                .collect();
            let body = update_body(0, &new, &row);
            assert!(later_change_len(body.len()).is_some(), "{columns}");
            long += u8::from(change_len(body.len()).is_none());
            assert!(twin.apply(COMPACT, &[]) && twin.apply(UPDATE, &body));
            assert!(twin.apply(RESTORE, &restore_body(0, &all)));
            assert_eq!(twin.page().row(0).unwrap(), row);
        }
    }
    assert!(long >= 8, "{long}");
    let uuids = numbered([col(DataType::Uuid, false); MAX_COLUMNS]);
    let body = init_body(OWNER, 1, RowId::new(1), 1, &uuids);
    assert!(change_len(body.len()).is_some());
}

#[test]
fn column_ids_rise() {
    let columns = numbered([col(DataType::Int4, false), col(DataType::Bool, true)]);
    let body = init_body(OWNER, 1, RowId::new(1), 4, &columns);
    // Types, whether nullable, and IDs follow 20 bytes.
    assert_eq!(body[20..], [3, 0, 1, 0, 1, 1, 2, 0]);
    let mut twin = Twin::new(&columns, 4);
    let page = twin.page();
    let ids = [0, 1, 2].map(|at| page.column(at).map(|column| column.id));
    assert_eq!(ids, [Some(1), Some(2), None]);
    for (first, second, fine) in [(0, 1, false), (2, 2, false), (3, 2, false), (3, 9, true)] {
        let mut body = body.clone();
        (body[22], body[26]) = (first, second);
        assert_eq!(twin.apply(INIT, &body), fine, "{first} {second}");
        let mut bytes = twin.0[0].clone();
        (bytes[DIRECTORY + 2], bytes[DIRECTORY + ENTRY + 2]) = (first, second);
        let page = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
        assert_eq!(page.problem().is_none(), fine, "{first} {second}");
    }
}

/// How to undo a change.
struct Step {
    kind: u8,
    body: Vec<u8>,
    slot: usize,
    before: Option<Row>,
    /// Room that this will take.
    hold: usize,
}

/// A page with the room that unfinished transactions hold on it, as the
/// table will keep it (P2-A2).
struct Held {
    twin: Twin,
    rows: Vec<Option<Row>>,
    /// What is committed, and who has changed a row since.
    committed: Vec<Option<Row>>,
    locks: Vec<Option<usize>>,
    steps: [Vec<Step>; 3],
}

impl Held {
    fn held(&self) -> usize {
        self.steps.iter().flatten().map(|step| step.hold).sum()
    }

    fn available(&self) -> usize {
        let room = self.twin.page().room();
        room.checked_sub(self.held()).expect("held above room")
    }

    fn check(&self) {
        self.available();
        let page = self.twin.page();
        assert_eq!(page.count(), self.rows.len());
        for (slot, row) in self.rows.iter().enumerate() {
            let live = page.state(slot).unwrap() == Some(State::Live);
            assert_eq!(live.then(|| page.row(slot).unwrap()), *row);
        }
    }

    fn forward(&mut self, who: usize, kind: u8, body: &[u8], after: Option<Row>, undo: Step) {
        assert!(self.twin.apply(kind, body), "a change {kind} with room");
        // Recovery finds the same undo in the record, with its padding.
        let mut padded = body.to_vec();
        padded.resize(body.len().next_multiple_of(8), 0);
        let (reverse, found) = compensation(change(kind, &padded)).unwrap();
        assert!(found.len() <= padded.len());
        found[undo.body.len()..]
            .iter()
            .for_each(|&b| assert_eq!(b, 0));
        assert_eq!(
            (reverse, &found[..undo.body.len()]),
            (undo.kind, &undo.body[..])
        );
        if undo.slot == self.rows.len() {
            self.rows.push(None);
            self.committed.push(None);
            self.locks.push(None);
        }
        self.rows[undo.slot] = after;
        self.locks[undo.slot] = Some(who);
        self.steps[who].push(undo);
    }

    fn undo(&mut self, who: usize) {
        if let Some(step) = self.steps[who].pop() {
            let done = self.twin.apply(step.kind, &step.body);
            assert!(done, "undo {} finds no room", step.kind);
            self.rows[step.slot] = step.before;
        }
        self.unlock(who);
    }

    fn commit(&mut self, who: usize) {
        for step in self.steps[who].drain(..) {
            self.committed[step.slot].clone_from(&self.rows[step.slot]);
        }
        self.unlock(who);
    }

    /// Gives back the rows that a transaction has no change of any more.
    fn unlock(&mut self, who: usize) {
        for (slot, lock) in self.locks.iter_mut().enumerate() {
            if *lock == Some(who) && self.steps[who].iter().all(|step| step.slot != slot) {
                *lock = None;
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// Undo always has room, in any order and with commits, savepoints and
    /// compactions between, and brings the rows back (P2-A2).
    #[test]
    fn undo_always_fits(
        columns in proptest::collection::vec(column(), 1..6).prop_map(numbered),
        average in 0..3000_usize,
        ops in proptest::collection::vec(
            (0..16_u8, 0..3_usize, any::<prop::sample::Index>(), any::<u16>(), any::<u16>(), any::<[u8; 16]>()),
            0..150,
        ),
        order in proptest::collection::vec(0..3_usize, 0..150),
    ) {
        let mut page = Held {
            twin: Twin::new(&columns, capacity(&columns, average, 0).unwrap()),
            rows: Vec::new(),
            committed: Vec::new(),
            locks: Vec::new(),
            steps: [const { Vec::new() }; 3],
        };
        for (what, who, at, mask, len, seed) in ops {
            let value = |c: usize| {
                let len = usize::from(len).wrapping_mul(c + 1) % if mask & 1 == 0 { 2049 } else { 60 };
                datum(columns[c], &seed, len, mask >> c & 1 == 1)
            };
            let slot = if page.rows.is_empty() { 0 } else { at.index(page.rows.len()) };
            let free = page.locks.get(slot).is_some_and(|lock| lock.is_none_or(|by| by == who));
            let old = page.rows.get(slot).cloned().flatten().filter(|_| free);
            match (what, old) {
                (0..=4, _) => {
                    let row: Row = (0..columns.len()).map(value).collect();
                    let need: usize = row.iter().map(variable_bytes).sum();
                    let slot = page.rows.len();
                    if slot < page.twin.page().capacity() && need <= page.available() {
                        let undo = Step { kind: REMOVE, body: remove_body(slot), slot, before: None, hold: 0 };
                        page.forward(who, INSERT, &insert_body(slot, &row), Some(row), undo);
                    }
                }
                (5 | 6, Some(old)) => {
                    let hold = old.iter().map(variable_bytes).sum();
                    let body = delete_body(slot, &old);
                    let undo = Step {
                        kind: UNDELETE, body: undelete_body(slot, &old), slot, before: Some(old), hold,
                    };
                    page.forward(who, DELETE, &body, None, undo);
                }
                (7..=11, Some(old)) => {
                    let values: Vec<_> = (0..columns.len())
                        .filter(|c| mask >> (c + 5) & 1 == 1)
                        .map(|c| (c, value(c)))
                        .collect();
                    if page.twin.page().update_space(slot, &values).unwrap() <= page.available() {
                        let before: Vec<_> = values.iter().map(|(c, _)| (*c, old[*c].clone())).collect();
                        let sum = |values: &[(usize, Datum<'_>)]| -> usize {
                            values.iter().map(|(_, value)| variable_bytes(value)).sum()
                        };
                        let hold = sum(&before).saturating_sub(sum(&values));
                        let body = update_body(slot, &values, &old);
                        let mut new = old.clone();
                        for (c, value) in values {
                            new[c] = value;
                        }
                        let undo = Step {
                            kind: RESTORE, body: restore_body(slot, &before), slot, before: Some(old), hold,
                        };
                        page.forward(who, UPDATE, &body, Some(new), undo);
                    }
                }
                (12, _) => prop_assert!(page.twin.apply(COMPACT, &[])),
                (13, _) => page.commit(who),
                (14 | 15, _) => page.undo(who),
                _ => {}
            }
            page.check();
        }
        for who in order.into_iter().chain((0..3).flat_map(|who| [who; 150])) {
            if !page.steps[who].is_empty() {
                page.undo(who);
                page.check();
            }
        }
        prop_assert_eq!(&page.rows, &page.committed);
    }
}

#[test]
fn only_whole_forward_records_have_an_undo() {
    let row = [Datum::Int4(7), Datum::Text("abc".into())];
    let update = update_body(1, &[(1, Datum::Text("x".into())), (0, Datum::Null)], &row);
    assert!(compensation(change(UPDATE, &update)).is_some());
    for len in 0..update.len() {
        let cut = compensation(change(UPDATE, &update[..len]));
        assert_eq!(cut, None, "{len} bytes");
    }
    assert_eq!(
        compensation(change(UPDATE, &[&update[..], &[1]].concat())),
        None
    );
    assert_eq!(compensation(change(INSERT, &[1])), None);
    for kind in [0, INIT, COMPACT, RESTORE, UNDELETE, REMOVE, 9] {
        assert_eq!(compensation(change(kind, &update)), None);
    }
    let other = Change {
        rm: RM_HOT + 1,
        kind: INSERT,
        body: &[0; 8],
    };
    assert_eq!(compensation(other), None);
}
