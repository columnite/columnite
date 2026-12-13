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
    assert!(!twin.apply(REMOVE, &remove_body(1)), "no merges");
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
