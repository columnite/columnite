// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use columnite_base::id::IndexId;
use columnite_buffer::page::PAGE_SIZE;
use proptest::prelude::*;

use super::*;

const OWNER: Owner = match Owner::index(IndexId::new(5)) {
    Some(owner) => owner,
    None => panic!(),
};

/// A page that is changed as it is live, and one as it is in redo, where the
/// log has padded the bodies.
struct Twin(Vec<u8>, Vec<u8>);

impl Twin {
    fn new(contents: &Contents<'_>) -> Self {
        let mut twin = Self(vec![0; PAGE_SIZE], vec![0; PAGE_SIZE]);
        let body = contents.body();
        let mut padded = body.clone();
        padded.resize(body.len().next_multiple_of(8), 0);
        for (bytes, body) in [(&mut twin.0, &body), (&mut twin.1, &padded)] {
            let mut page = PageMut::empty(bytes, PageId::new(9)).unwrap();
            assert!(apply(change(REBUILD, body), &mut page));
        }
        twin.node();
        twin
    }

    fn node(&self) -> Node<'_> {
        assert!(self.0 == self.1, "redo makes another page");
        let node = Node::open(Page::from_bytes(&self.0).unwrap()).unwrap();
        assert_eq!(node.problem(), None);
        node
    }

    fn apply(&mut self, kind: u8, body: &[u8]) -> bool {
        let mut padded = body.to_vec();
        padded.resize(body.len().next_multiple_of(8), 0);
        let before = self.0.clone();
        let done = with(&mut self.0, |page| apply(change(kind, body), page));
        assert_eq!(
            with(&mut self.1, |page| apply(change(kind, &padded), page)),
            done
        );
        if !done {
            // The pool panics or recovery stops, so what is left is of no
            // interest.
            self.0.clone_from(&before);
            self.1 = before;
        }
        done
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> bool {
        let index = self.node().search(key).unwrap().unwrap_err();
        self.apply(INSERT, &insert_body(index, key, value))
    }
}

/// Opens bytes as a page that can be changed, keeping them.
fn with<R>(bytes: &mut [u8], f: impl FnOnce(&mut PageMut<'_>) -> R) -> R {
    let old = bytes.to_vec();
    let mut page = PageMut::empty(bytes, PageId::new(9)).unwrap();
    let node = Page::from_bytes(&old).unwrap();
    page.set_kind(node.page_type().unwrap(), OWNER);
    page.set_count(node.count());
    page.set_free(node.free());
    page.put(BODY.start, &old[BODY]);
    f(&mut page)
}

const fn change(kind: u8, body: &[u8]) -> Change<'_> {
    let rm = RM_BTREE;
    Change { rm, kind, body }
}

const fn contents<'a>(level: u16, low: &'a [u8], high: &'a [u8]) -> Contents<'a> {
    Contents {
        owner: OWNER,
        level,
        sibling: if high.is_empty() {
            None
        } else {
            Some(PageId::new(77))
        },
        low,
        high,
        entries: Vec::new(),
    }
}

fn model(node: &Node<'_>) -> BTreeMap<Vec<u8>, Vec<u8>> {
    (0..node.count())
        .map(|i| {
            let e = node.entry(i).unwrap();
            (node.bytes(e.key), node.bytes(e.value))
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    /// Random changes against a map, with sizes that fill the node again and
    /// again, and a cut now and then.
    #[test]
    fn a_node_is_a_sorted_map(
        ops in prop::collection::vec((any::<u8>(), 0usize..1500, 0usize..500, 0u8..20), 1..150),
    ) {
        let mut twin = Twin::new(&contents(0, &[], &[]));
        let mut expected = BTreeMap::new();
        for (n, k, v, what) in ops {
            let mut key = vec![n];
            key.resize(1 + if n % 3 == 0 { k } else { k % 20 }, n);
            let value = vec![n ^ 1; v];
            let (found, room) = (twin.node().search(&key).unwrap(), twin.node().room());
            prop_assert_eq!(found.is_ok(), expected.contains_key(&key));
            match (found, what) {
                (Ok(index), _) => {
                    prop_assert!(twin.apply(REMOVE, &remove_body(index)));
                    expected.remove(&key);
                }
                (Err(index), 1..) => {
                    let done = twin.apply(INSERT, &insert_body(index, &key, &value));
                    let fits = room >= entry_space(key.len(), v)
                        && twin.node().side(&key) == Side::Here;
                    prop_assert_eq!(done, fits);
                    if done {
                        expected.insert(key, value);
                    }
                }
                (Err(_), 0) if expected.len() > 1 && room < 4000 => {
                    let at = twin.node().split_point(&key).unwrap();
                    let high = expected.keys().nth(at).unwrap().clone();
                    let body = cut_body(at, PageId::new(5), &high);
                    prop_assert!(twin.apply(CUT, &body));
                    expected.split_off(&high);
                    prop_assert_eq!(twin.node().high(), Some(high));
                    prop_assert_eq!(twin.node().sibling(), Some(PageId::new(5)));
                }
                _ => {}
            }
            prop_assert_eq!(&model(&twin.node()), &expected);
        }
    }

    /// Damage never causes a panic, neither in reading nor in changing.
    #[test]
    fn damage_is_survived(
        flips in prop::collection::vec((4usize..BODY.end, any::<u8>()), 1..6),
        near in prop::collection::vec((24usize..110, any::<u8>()), 0..4),
        key in prop::collection::vec(any::<u8>(), 0..30),
        kind in 0u8..6,
        body in prop::collection::vec(any::<u8>(), 0..60),
    ) {
        let mut twin = Twin::new(&contents(0, &[], &[200]));
        for n in 0..20 {
            prop_assert!(twin.put(&[n, n], &[n; 50]));
        }
        prop_assert!(twin.node().split_point(&key).is_some());
        let mut bytes = twin.0;
        for (at, value) in flips.into_iter().chain(near) {
            bytes[at] = value;
        }
        if let Some(node) = Node::open(Page::from_bytes(&bytes).unwrap()) {
            let _ = (node.problem(), node.search(&key), node.floor(&key), node.side(&key));
            let _ = (node.low(), node.high(), node.child(3), node.split_point(&key));
            let _ = entries(&node, 0..node.count());
            let _ = with(&mut bytes, |page| apply(change(kind, &body), page));
            for kind in [INSERT, REMOVE, CUT] {
                let body = match kind {
                    INSERT => insert_body(3, &key, &[1; 16000]),
                    REMOVE => remove_body(3).to_vec(),
                    _ => cut_body(3, PageId::new(3), &[3, 3]),
                };
                let _ = with(&mut bytes.clone(), |page| apply(change(kind, &body), page));
            }
        }
    }
}

#[test]
fn fences_and_floor() {
    let mut twin = Twin::new(&contents(0, b"d", b"m"));
    for key in [b"d", b"f", b"k"] {
        assert!(twin.put(key, b"1"));
    }
    let node = twin.node();
    for (key, side) in [
        (&b"c"[..], Side::Left),
        (b"", Side::Left),
        (b"d", Side::Here),
        (b"lz", Side::Here),
        (b"m", Side::Right),
        (b"z", Side::Right),
    ] {
        assert_eq!(node.side(key), side);
    }
    assert_eq!(node.floor(b"e"), Some(Some(0)));
    assert_eq!(node.floor(b"f"), Some(Some(1)));
    assert_eq!(node.floor(b"c"), Some(None));
    assert_eq!(node.child(0), None, "a leaf has no children");
    // Outside of the fences, or at the wrong place.
    for (index, key) in [(0, b"c"), (3, b"m"), (2, b"e"), (4, b"l")] {
        assert!(!twin.apply(INSERT, &insert_body(index, key, b"")));
    }
    assert!(!twin.apply(REMOVE, &remove_body(3)));
    for (count, high) in [(0, b"d"), (1, b"g"), (3, b"l")] {
        assert!(!twin.apply(CUT, &cut_body(count, PageId::new(1), high)));
    }
    // A node that is cut has a new sibling.
    assert!(!twin.apply(CUT, &cut_body(1, PageId::new(0), b"f")));
    assert!(twin.apply(CUT, &cut_body(1, PageId::new(1), b"f")));
}

/// Where a node is cut: in the middle by size, or before the last entry when
/// keys arrive in order.
#[test]
fn split_points() {
    let mut twin = Twin::new(&contents(0, &[], &[]));
    assert_eq!(twin.node().split_point(b"x"), None);
    assert!(twin.put(&[0], &[]));
    assert_eq!(twin.node().split_point(b"x"), None);
    for n in 1..10 {
        assert!(twin.put(&[n], &vec![0; if n < 5 { 100 } else { 1000 }]));
    }
    assert_eq!(twin.node().split_point(&[10]), Some(9));
    assert_eq!(twin.node().split_point(&[8, 1]), Some(7));
    let mut twin = Twin::new(&contents(0, &[], &[99]));
    assert!(twin.put(&[0], &[0; 2000]) && twin.put(&[1], &[]));
    assert_eq!(twin.node().split_point(&[10]), Some(1), "not the last node");
}

/// The last node of a load in key order is full to the last byte, and still
/// gets its fence.
#[test]
fn a_full_node_can_be_cut() {
    for value in 0..40 {
        let mut twin = Twin::new(&contents(0, &[0; 16], &[]));
        let mut n = 0u64;
        let key = |n: u64| [[0; 8], (n + 1).to_be_bytes()].concat();
        while twin.put(&key(n), &vec![7; value]) {
            n += 1;
        }
        assert!(twin.node().room() < entry_space(16, value));
        let at = twin.node().split_point(&key(n)).unwrap();
        assert_eq!(at, twin.node().count() - 1);
        let high = key(at as u64);
        assert!(
            twin.apply(CUT, &cut_body(at, PageId::new(8), &high)),
            "{value}"
        );
    }
}

#[test]
fn inner_nodes() {
    let child = |n: u64| n.to_le_bytes();
    let mut root = contents(1, &[], &[]);
    root.entries = vec![encode_entry(&[], &child(5)), encode_entry(b"k", &child(6))];
    let mut twin = Twin::new(&root);
    assert_eq!(twin.node().child(1), Some(PageId::new(6)));
    assert!(twin.put(&[200; MAX_KEY], &child(7)));
    assert!(!twin.put(b"z", b"short"), "no child");
    assert!(!twin.put(b"y", &child(0)), "child 0 (broad review B1)");
    // An inner node is never without a child (P2-A10).
    assert!(!twin.apply(REMOVE, &remove_body(0)));
    assert!(twin.apply(REMOVE, &remove_body(1)));
    assert_eq!((twin.node().count(), twin.node().problem()), (2, None));
    assert!(twin.apply(REMOVE, &remove_body(1)));
    assert!(!twin.apply(REMOVE, &remove_body(0)));
    // The first child must begin at the low fence, and there must be one.
    for entries in [vec![], vec![encode_entry(b"a", &child(5))]] {
        root.entries = entries;
        let mut bytes = vec![0; PAGE_SIZE];
        let mut page = PageMut::empty(&mut bytes, PageId::new(9)).unwrap();
        assert!(!apply(change(REBUILD, &root.body()), &mut page));
    }
}

/// The bytes of the specification.
#[test]
fn bytes_of_the_format() {
    let mut twin = Twin::new(&contents(0, b"a", b"c"));
    assert!(twin.put(b"b", b"xyz"));
    let b = &twin.0;
    assert_eq!((b[4], &b[24..28]), (4, &[5, 0, 0, 128][..]));
    assert_eq!(b[28..32], [1, 0, 0xB6, 0x3F]);
    assert_eq!(b[32..40], [77, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(b[40..52], [0, 0, 0, 0, 0xBF, 0x3F, 1, 0, 0xBE, 0x3F, 1, 0]);
    assert_eq!(b[64..68], [0xB6, 0x3F, 0, 0]);
    assert_eq!(b[0x3FB6..0x3FC0], *b"\x01\0\x03\0bxyzca");
    assert_eq!(insert_body(2, b"b", b"xyz"), b"\x02\0\0\0\x01\0\x03\0bxyz");
    assert_eq!(remove_body(2), [2, 0, 0, 0, 0, 0, 0, 0]);
    let cut = cut_body(2, PageId::new(9), b"c");
    assert_eq!(cut, b"\x02\0\x01\0\0\0\0\0\x09\0\0\0\0\0\0\0c");
    let mut node = contents(1, b"a", b"c");
    node.entries.push(encode_entry(b"a", b"12345678"));
    assert_eq!(
        node.body(),
        b"\x05\0\0\x80\x01\0\x01\0\x4d\0\0\0\0\0\0\0\x01\0\x01\0\0\0\0\0ac\x01\0\x08\0a12345678"
    );
}

/// Adversarial (Q6/Q7): inflating `GARBAGE` up to `END - heap` passes
/// `Node::open` and makes `node.room()` overstate free space; `INSERT` must
/// refuse, not panic after `compact`.
#[test]
fn insert_with_inflated_garbage_is_refused() {
    let mut twin = Twin::new(&contents(0, &[], &[]));
    for n in 0..8u8 {
        assert!(twin.put(&[n * 10], &[n; 2000]));
    }
    let mut bytes = twin.0;
    // `heap` is 280 (`END - heap` = 16,040), so `GARBAGE = 1000` passes `Node::open`.
    bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&1000_u16.to_le_bytes());
    assert!(Node::open(Page::from_bytes(&bytes).unwrap()).is_some());
    let applied = with(&mut bytes, |page| {
        apply(change(INSERT, &insert_body(8, &[99], &[7; 500])), page)
    });
    assert!(!applied);
}

/// Adversarial (Q6): `CUT`, `REMOVE` and `INSERT` can all return `true` while
/// leaving a page for which `Node::open` returns `None`.
#[test]
fn apply_leaves_pages_that_do_not_open() {
    let mut broken = Vec::new();

    // 1. `CUT` with non-zero sibling and empty high fence.
    let mut cut_page = Twin::new(&contents(0, &[], &[]));
    assert!(cut_page.put(b"a", b"1") && cut_page.put(b"b", b"2"));
    let mut bytes = cut_page.0;
    let second_slot = usize::from(u16::from_le_bytes([bytes[66], bytes[67]]));
    bytes[second_slot..second_slot + 2].copy_from_slice(&0_u16.to_le_bytes());
    assert!(Node::open(Page::from_bytes(&bytes).unwrap()).is_some());
    if with(&mut bytes, |p| {
        apply(change(CUT, &cut_body(1, PageId::new(5), b"")), p)
    }) && Node::open(Page::from_bytes(&bytes).unwrap()).is_none()
    {
        broken.push("CUT left sibling != 0 with empty high fence");
    }

    // 2. `REMOVE` pushing `GARBAGE` past `END - heap`.
    let mut rem_page = Twin::new(&contents(0, &[], &[]));
    assert!(rem_page.put(b"a", b"12"));
    let mut bytes = rem_page.0;
    let heap = usize::from(Page::from_bytes(&bytes).unwrap().free());
    let max_garbage = u16::try_from(END - heap).unwrap();
    bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&max_garbage.to_le_bytes());
    assert!(Node::open(Page::from_bytes(&bytes).unwrap()).is_some());
    if with(&mut bytes, |p| apply(change(REMOVE, &remove_body(0)), p))
        && Node::open(Page::from_bytes(&bytes).unwrap()).is_none()
    {
        broken.push("REMOVE pushed GARBAGE above END - heap");
    }

    // 3. `INSERT` after `compact` overwriting the slot array (`free < SLOTS + 2*count`).
    let mut ins_page = Twin::new(&contents(0, &[], &[]));
    for n in 0..8u8 {
        assert!(ins_page.put(&[n * 10], &[n; 2000]));
    }
    let mut bytes = ins_page.0;
    bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&1000_u16.to_le_bytes());
    assert!(Node::open(Page::from_bytes(&bytes).unwrap()).is_some());
    if with(&mut bytes, |p| {
        apply(change(INSERT, &insert_body(8, &[99], &[7; 210])), p)
    }) && Node::open(Page::from_bytes(&bytes).unwrap()).is_none()
    {
        broken.push("INSERT overwrote slot array so free < SLOTS + 2*count");
    }

    assert!(broken.is_empty(), "{broken:?}");
}

/// Adversarial (Q6): `node::apply` accepts records `tree.rs` can never produce:
/// `REBUILD` over an existing non-root leaf, `CUT` with a high fence below the
/// low fence, and `INSERT` exceeding `MAX_KEY` / `MAX_ENTRY`.
#[test]
fn apply_accepts_non_root_rebuild_inverted_cut_and_oversized_entry() {
    let mut accepted = Vec::new();

    // 1. `REBUILD` over an existing non-root leaf of the same owner.
    let mut non_root = Twin::new(&contents(0, b"a", b"c"));
    assert!(non_root.put(b"b", b"1"));
    let mut replacement = contents(0, b"x", b"z");
    replacement.entries.push(encode_entry(b"y", b"2"));
    if non_root.apply(REBUILD, &replacement.body()) {
        accepted.push("REBUILD over non-root leaf");
    }

    // 2. `CUT` with new high fence (`"a"`) below low fence (`"m"`).
    let mut inverted = Twin::new(&contents(0, b"m", &[]));
    assert!(inverted.put(b"m", b"1") && inverted.put(b"n", b"2"));
    let mut bytes = inverted.0;
    let second_slot = usize::from(u16::from_le_bytes([bytes[66], bytes[67]]));
    bytes[second_slot + 4] = b'a';
    if with(&mut bytes, |p| {
        apply(change(CUT, &cut_body(1, PageId::new(9), b"a")), p)
    }) {
        let problem = Node::open(Page::from_bytes(&bytes).unwrap()).and_then(|n| n.problem());
        assert_eq!(problem, Some("a key is outside of the fences"));
        accepted.push("CUT with high fence below low fence");
    }

    // 3. `INSERT` with key longer than `MAX_KEY` and entry longer than `MAX_ENTRY`.
    let mut oversized = Twin::new(&contents(0, &[], &[]));
    if oversized.put(&vec![b'k'; MAX_KEY + 100], b"value") {
        accepted.push("INSERT exceeding MAX_KEY and MAX_ENTRY");
    }

    assert!(accepted.is_empty(), "{accepted:?}");
}

/// Adversarial (Q7): a low fence that overlaps an entry, while `GARBAGE`
/// makes the sizes add up, is found by `Node::problem`. `REMOVE` alone cannot
/// see it, and wipes the fence, which is why `columnitectl check` and
/// `REBUILD` run the whole check.
#[test]
fn problem_finds_a_fence_that_overlaps_an_entry() {
    let mut twin = Twin::new(&contents(0, b"bbbbb", &[]));
    assert!(twin.put(b"bbbbb", b"x"));
    let mut bytes = twin.0;
    let slot0 = u16::from_le_bytes([bytes[SLOTS], bytes[SLOTS + 1]]);
    // Point `LOW` at `entry(0)`'s key (`slot0 + 4..slot0 + 9`), leaving the
    // original 5-byte fence at `END - 5..END` as non-zero unreferenced bytes
    // while `used (5 + 10) + GARBAGE (0) == END - heap (15)` still holds.
    bytes[LOW..LOW + 2].copy_from_slice(&(slot0 + 4).to_le_bytes());
    bytes[LOW + 2..LOW + 4].copy_from_slice(&5_u16.to_le_bytes());
    let node = Node::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(node.problem(), Some("parts of the heap overlap"));
}

/// An inner node with one child, 7.
fn inner_node() -> Twin {
    let mut inner = contents(1, &[], &[]);
    inner.entries = vec![encode_entry(&[], &7_u64.to_le_bytes())];
    Twin::new(&inner)
}

/// What `Node::problem` says about a leaf with `a`, `b` after `damage`.
fn problem_after(damage: impl FnOnce(&mut Vec<u8>)) -> Option<&'static str> {
    let mut twin = Twin::new(&contents(0, b"a", b"c"));
    assert!(twin.put(b"a", b"1") && twin.put(b"b", b"2"));
    let mut bytes = twin.0;
    damage(&mut bytes);
    Node::open(Page::from_bytes(&bytes).unwrap()).and_then(|node| node.problem())
}

#[test]
fn problem_covers_all_rules_of_the_format() {
    assert_eq!(problem_after(|_| {}), None);
    assert_eq!(problem_after(|b| b[5] = 1), Some("the flags are not zero"));
    // A byte of the heap that nothing uses may hold anything: a removal
    // leaves the entry there.
    assert_eq!(
        problem_after(|b| {
            let heap = usize::from(u16::from_le_bytes([b[30], b[31]]));
            let free = u16::try_from(heap - 1).unwrap();
            b[30..32].copy_from_slice(&free.to_le_bytes());
            b[GARBAGE..GARBAGE + 2].copy_from_slice(&1_u16.to_le_bytes());
            b[heap - 1] = 7;
        }),
        None
    );
    // A byte between the offsets and the heap may not.
    assert_eq!(
        problem_after(|b| {
            let heap = usize::from(u16::from_le_bytes([b[30], b[31]]));
            b[heap - 1] = 7;
        }),
        Some("unused bytes are not zero")
    );
    // Equal fences.
    assert_eq!(
        problem_after(|b| {
            let high = usize::from(u16::from_le_bytes([b[HIGH], b[HIGH + 1]]));
            b[high] = b'a';
        }),
        Some("the fences do not rise")
    );
    let mut long = Twin::new(&contents(0, &[], &[]));
    assert!(long.put(&[1; MAX_KEY], &[2; 8]));
    let mut bytes = long.0.clone();
    let at = usize::from(u16::from_le_bytes([bytes[SLOTS], bytes[SLOTS + 1]]));
    // A key longer than a key may be: it takes a byte of the value.
    let (key, value) = (u16::try_from(MAX_KEY + 1).unwrap(), 7_u16);
    bytes[at..at + 2].copy_from_slice(&key.to_le_bytes());
    bytes[at + 2..at + 4].copy_from_slice(&value.to_le_bytes());
    let node = Node::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(node.problem(), Some("an entry is too long"));
}

#[test]
fn records_are_refused_where_they_would_break_the_node() {
    let mut twin = Twin::new(&contents(0, b"b", b"y"));
    assert!(twin.put(b"c", b"1") && twin.put(b"d", b"2"));
    for (why, body) in [
        ("its own sibling", cut_body(1, PageId::new(9), b"d")),
        ("no sibling", cut_body(1, PageId::new(0), b"d")),
        ("first entry", cut_body(0, PageId::new(5), b"c")),
        ("not the key", cut_body(1, PageId::new(5), b"e")),
    ] {
        assert!(!twin.apply(CUT, &body), "{why}");
    }
    assert!(twin.apply(CUT, &cut_body(1, PageId::new(5), b"d")));
    // A key too long, and an entry too long.
    let mut leaf = Twin::new(&contents(0, &[], &[]));
    assert!(!leaf.put(&[1; MAX_KEY + 1], b""));
    assert!(!leaf.put(&[1; 8], &[2; MAX_ENTRY]));
    assert!(leaf.put(&[1; 8], &[2; MAX_ENTRY - 8]));
    // REMOVE only in leaves.
    assert!(!inner_node().apply(REMOVE, &remove_body(0)));
}

#[test]
fn a_root_is_rebuilt_only_as_a_split_makes_it() {
    let root = |children: [u64; 2], level: u16| {
        let mut new = contents(level, &[], &[]);
        new.entries = vec![
            encode_entry(&[], &children[0].to_le_bytes()),
            encode_entry(b"m", &children[1].to_le_bytes()),
        ];
        let mut twin = Twin::new(&contents(0, &[], &[]));
        assert!(twin.put(b"k", b"v"));
        twin.apply(REBUILD, &new.body())
    };
    assert!(root([20, 21], 1));
    assert!(!root([20, 20], 1), "the same child twice");
    assert!(!root([9, 21], 1), "itself as a child");
    assert!(!root([20, 21], 2), "two levels up");
    // Child 0 is no child.
    let mut bytes = inner_node().0;
    let at = usize::from(u16::from_le_bytes([bytes[SLOTS], bytes[SLOTS + 1]]));
    bytes[at + ENTRY..at + ENTRY + 8].fill(0);
    let node = Node::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(node.child(0), None);
    assert_eq!(node.problem(), Some("an entry has no child"));
}

#[test]
fn fits_and_removable_see_garbage_that_does_not_add_up() {
    let mut twin = Twin::new(&contents(0, &[], &[]));
    for n in 0..7u8 {
        assert!(twin.put(&[n], &[n; 2000]));
    }
    let node = twin.node();
    assert_eq!(node.fits(10), Some(true));
    assert_eq!(node.fits(3000), Some(false));
    assert!(node.removable(0).is_some());
    let mut bytes = twin.0.clone();
    let heap = usize::from(Page::from_bytes(&bytes).unwrap().free());
    let garbage = u16::try_from(END - heap).unwrap();
    bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&garbage.to_le_bytes());
    let node = Node::open(Page::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(node.fits(10), Some(true), "the gap alone suffices");
    assert_eq!(node.fits(3000), None);
    assert_eq!(node.removable(0), None);
}

/// A leaf with entries 0 = "aa" and 1 = "zz" at `at`, a high fence "~" at
/// `END - 1` and the heap from `END - 20`; the header adds up if they do not
/// share bytes.
fn shared(at: [usize; 2]) -> Vec<u8> {
    let mut bytes = vec![0; PAGE_SIZE];
    let mut page = PageMut::empty(&mut bytes, PageId::new(9)).unwrap();
    page.set_kind(PageType::BtreeLeaf, OWNER);
    page.set_count(2);
    page.set_free(short(END - 20));
    page.put_u64(SIBLING, 77);
    page.put_u16(GARBAGE, 2);
    page.put_u16(HIGH, short(END - 1));
    page.put_u16(HIGH + 2, 1);
    page.put(END - 1, b"~");
    for (index, (at, entry)) in at
        .into_iter()
        .zip([&b"\x02\0\x05\0aa12345"[..], b"\x02\0\0\0zz"])
        .enumerate()
    {
        page.put_u16(SLOTS + 2 * index, short(at));
        page.put(at, entry);
    }
    bytes
}

#[test]
fn a_removal_leaves_parts_that_share_bytes_alone() {
    let apart = shared([END - 20, END - 9]);
    assert_eq!(
        Node::open(Page::from_bytes(&apart).unwrap())
            .unwrap()
            .problem(),
        None
    );
    // Entry 1 starts inside entry 0, or reaches into the high fence; the
    // entry that goes shares its bytes with the one or the fence that stays.
    for (at, index) in [([END - 20, END - 14], 0), ([END - 20, END - 6], 1)] {
        let mut bytes = shared(at);
        assert!(
            Node::open(Page::from_bytes(&bytes).unwrap())
                .unwrap()
                .problem()
                .is_some()
        );
        let before = bytes.clone();
        assert!(with(&mut bytes, |page| apply(
            change(REMOVE, &remove_body(index)),
            page
        )));
        assert_eq!(bytes[END - 20..END], before[END - 20..END], "{at:?}");
        // Fill the gap up to 30 bytes, then insert an entry that needs a
        // compaction, which lays out what stays from a copy.
        let insert = |bytes: &mut Vec<u8>, key: &[u8], len: usize| {
            let node = Node::open(Page::from_bytes(bytes).unwrap()).unwrap();
            let Some(Err(at)) = node.search(key) else {
                panic!()
            };
            let body = insert_body(at, key, &vec![7; len]);
            with(bytes, |page| apply(change(INSERT, &body), page))
        };
        let gap = |bytes: &Vec<u8>| Node::open(Page::from_bytes(bytes).unwrap()).unwrap().gap();
        let mut n = 0;
        while insert(&mut bytes, &[b'b', n], 2_000) {
            n += 1;
        }
        let filler = gap(&bytes) - 2 - 5 - 30;
        assert!(insert(&mut bytes, b"c", filler));
        assert_eq!(gap(&bytes), 30);
        assert!(insert(&mut bytes, b"d", 30 - 2 - 5 + 1), "{at:?}");
        let node = Node::open(Page::from_bytes(&bytes).unwrap()).unwrap();
        assert_eq!(node.problem(), None, "{at:?}");
    }
}

#[test]
fn cut_with_empty_fence_leaves_unopenable_page() {
    let mut twin = Twin::new(&contents(0, &[], &[]));
    assert!(twin.put(b"a", b"1") && twin.put(b"b", b"2"));
    let mut bytes = twin.0;
    // Corrupt entry 1's key length to 0 while keeping header invariants intact.
    let slot1 = usize::from(u16::from_le_bytes([bytes[66], bytes[67]]));
    bytes[slot1..slot1 + 2].copy_from_slice(&0u16.to_le_bytes());
    assert!(Node::open(Page::from_bytes(&bytes).unwrap()).is_some());

    let accepted = with(&mut bytes, |page| {
        apply(change(CUT, &cut_body(1, PageId::new(9), b"")), page)
    });
    if accepted {
        assert!(
            Node::open(Page::from_bytes(&bytes).unwrap()).is_some(),
            "CUT returned true but left a page that Node::open refuses"
        );
    }
}

#[test]
fn insert_and_remove_with_inflated_garbage_panic_and_corrupt() {
    // 1. REMOVE with GARBAGE near END - heap leaves a page that does not open.
    let mut twin = Twin::new(&contents(0, &[], &[]));
    assert!(twin.put(b"abc", b"xyz"));
    let mut rem_bytes = twin.0.clone();
    let heap = usize::from(Page::from_bytes(&rem_bytes).unwrap().free());
    let max_garbage = u16::try_from(END - heap).unwrap();
    rem_bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&max_garbage.to_le_bytes());
    assert!(Node::open(Page::from_bytes(&rem_bytes).unwrap()).is_some());
    let rem_ok = with(&mut rem_bytes, |page| {
        apply(change(REMOVE, &remove_body(0)), page)
    });
    let reopens = Node::open(Page::from_bytes(&rem_bytes).unwrap()).is_some();

    // 2. INSERT that triggers compact() with inflated GARBAGE underflows/panics or corrupts slots.
    let mut full = Twin::new(&contents(0, &[], &[]));
    for n in 0..8u8 {
        assert!(full.put(&[n * 2], &[n; 2000]));
    }
    let mut ins_bytes = full.0;
    let ins_heap = usize::from(Page::from_bytes(&ins_bytes).unwrap().free());
    let inflated = u16::try_from(END - ins_heap).unwrap();
    ins_bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&inflated.to_le_bytes());
    assert!(Node::open(Page::from_bytes(&ins_bytes).unwrap()).is_some());

    let panicked = std::panic::catch_unwind(|| {
        let mut copy = ins_bytes.clone();
        with(&mut copy, |page| {
            apply(change(INSERT, &insert_body(1, &[1], &[7; 500])), page)
        })
    });
    assert!(
        !rem_ok || reopens,
        "REMOVE returned true but left an unopenable page"
    );
    assert!(
        panicked.is_ok(),
        "INSERT panicked on damaged page with inflated GARBAGE"
    );
}

#[test]
fn problem_rejects_overlapping_heap_oversized_keys_and_nonzero_flags() {
    // 1. Entry overlapping the high fence, with sizes summing to END - heap.
    let mut bytes = vec![0u8; PAGE_SIZE];
    {
        let mut page = PageMut::empty(&mut bytes, PageId::new(9)).unwrap();
        page.set_kind(PageType::BtreeLeaf, OWNER);
        page.set_count(1);
        page.set_free(short(END - 7));
        page.put_u64(SIBLING, 77);
        // High fence "z" at END - 1..END (1 byte).
        page.put_u16(HIGH, short(END - 1));
        page.put_u16(HIGH + 2, 1);
        // Entry "b" -> "z" at END - 6..END (6 bytes), sharing END - 1 with high fence.
        page.put_u16(SLOTS, short(END - 6));
        page.put(END - 6, b"\x01\0\x01\0bz");
    }
    let overlap_clean = Node::open(Page::from_bytes(&bytes).unwrap())
        .and_then(|n| n.problem().map(|_| ()).or(Some(())))
        .is_some()
        && Node::open(Page::from_bytes(&bytes).unwrap())
            .unwrap()
            .problem()
            .is_none();

    // 2. Oversized 9,000-byte key (> MAX_KEY = 2,040 and > MAX_ENTRY = 2,048).
    let mut big = Twin::new(&contents(0, &[], &[]));
    let huge_accepted = big.apply(INSERT, &insert_body(0, &vec![b'k'; 9000], b""));
    let huge_clean =
        Node::open(Page::from_bytes(&big.0).unwrap()).is_some_and(|n| n.problem().is_none());

    // 3. Non-zero common header flags (docs/format/btree.md: "flags are 0").
    let mut flagged = Twin::new(&contents(0, &[], &[])).0;
    flagged[5] = 1;
    let flags_clean =
        Node::open(Page::from_bytes(&flagged).unwrap()).is_some_and(|n| n.problem().is_none());

    assert!(!overlap_clean, "problem() accepted entry overlapping fence");
    assert!(!huge_accepted, "apply accepted a 9000-byte key");
    // Refused, so the page stays as it was: empty and whole.
    assert!(huge_clean);
    assert!(!flags_clean, "problem() accepted non-zero header flags");
}

#[test]
fn rebuild_over_non_root_leaf_is_refused() {
    let mut non_root = Twin::new(&contents(0, b"a", b"m"));
    assert!(non_root.put(b"b", b"1"));
    let replacement = contents(0, b"a", b"m");
    assert!(
        !non_root.apply(REBUILD, &replacement.body()),
        "REBUILD accepted over an existing non-root leaf"
    );
}

#[test]
fn record_truncations_and_padding_boundaries() {
    let mut base = Twin::new(&contents(0, b"a", b"z"));
    assert!(base.put(b"d", b"111") && base.put(b"m", b"222"));

    let mut fresh = vec![0u8; PAGE_SIZE];
    let rebuild_body = contents(0, b"a", b"z").body();
    for cut_at in 0..rebuild_body.len() {
        let mut p = PageMut::empty(&mut fresh, PageId::new(9)).unwrap();
        assert!(!apply(change(REBUILD, &rebuild_body[..cut_at]), &mut p));
    }
    for pad in 0..=7 {
        let mut padded = rebuild_body.clone();
        padded.resize(rebuild_body.len() + pad, 0);
        let mut p = PageMut::empty(&mut fresh, PageId::new(9)).unwrap();
        assert!(apply(change(REBUILD, &padded), &mut p));
        if pad > 0 {
            padded[rebuild_body.len() + pad - 1] = 1;
            let mut p = PageMut::empty(&mut fresh, PageId::new(9)).unwrap();
            assert!(!apply(change(REBUILD, &padded), &mut p));
        }
    }
    let mut eight = rebuild_body.clone();
    eight.resize(rebuild_body.len() + 8, 0);
    let mut p = PageMut::empty(&mut fresh, PageId::new(9)).unwrap();
    assert!(!apply(change(REBUILD, &eight), &mut p));

    for (kind, valid_body) in [
        (INSERT, insert_body(1, b"g", b"333")),
        (REMOVE, remove_body(0).to_vec()),
        (CUT, cut_body(1, PageId::new(88), b"m")),
    ] {
        for cut_at in 0..valid_body.len() {
            let mut copy = base.0.clone();
            assert!(!with(&mut copy, |p| apply(
                change(kind, &valid_body[..cut_at]),
                p
            )));
        }
        for pad in 0..=7 {
            let mut padded = valid_body.clone();
            padded.resize(valid_body.len() + pad, 0);
            let mut copy = base.0.clone();
            assert!(with(&mut copy, |p| apply(change(kind, &padded), p)));
            if pad > 0 {
                padded[valid_body.len() + pad - 1] = 1;
                let mut copy = base.0.clone();
                assert!(!with(&mut copy, |p| apply(change(kind, &padded), p)));
            }
        }
        let mut eight = valid_body.clone();
        eight.resize(valid_body.len() + 8, 0);
        let mut copy = base.0.clone();
        assert!(!with(&mut copy, |p| apply(change(kind, &eight), p)));
    }
}

#[test]
fn split_point_uses_middle_when_node_has_sibling() {
    // Non-last node (sibling = 77) with 6 entries so `last` (5) != midpoint (1).
    let mut twin = Twin::new(&contents(0, &[], &[99]));
    assert!(twin.put(&[0], &[0; 1000]));
    assert!(twin.put(&[1], &[0; 1000]));
    for k in 2..6u8 {
        assert!(twin.put(&[k], &[0; 10]));
    }
    assert_eq!(twin.node().split_point(&[50]), Some(1));
}
