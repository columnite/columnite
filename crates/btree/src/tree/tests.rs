// SPDX-License-Identifier: AGPL-3.0-only

//! Directed tests. The scenario `tree` of `testing/sim` covers concurrent
//! operations, crashes and recovery.

use std::future::Future;

use columnite_base::id::TableId;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_buffer::access::PageMut;
use columnite_buffer::change::Change;
use columnite_buffer::mapping;
use columnite_buffer::page::{PAGE_SIZE, PageCodec};
use columnite_buffer::pool;
use columnite_sys::Disk;
use columnite_sys::buf::AlignedBuf;
use columnite_sys::io::write_all;
use columnite_sys::sim::{SimConfig, SimEnv};
use columnite_wal::error::WalError;
use columnite_wal::open::{self, Opening};
use columnite_wal::record::Record;
use columnite_wal::scan::Anchor;
use columnite_wal::segment::{Geometry, LogId};
use columnite_wal::writer::Wal;

use super::*;
use crate::check::{Fault, Stopped, Summary, check};
use crate::node;

const OWNER: Owner = match Owner::table(TableId::new(3)) {
    Some(owner) => owner,
    None => panic!(),
};

fn run<F: Future<Output = ()> + 'static>(f: impl FnOnce(SimEnv) -> F) {
    let env = SimEnv::new(1, SimConfig::default());
    env.block_on(f(env.clone())).unwrap();
}

async fn start(e: &SimEnv, max_frames: usize) -> (Tree<SimEnv>, Wal<SimEnv>) {
    start_with(e, max_frames, |change, page| {
        change.rm == RM_BTREE && crate::node::apply(change, page)
    })
    .await
}

async fn start_with(
    e: &SimEnv,
    max_frames: usize,
    apply: columnite_buffer::change::Apply,
) -> (Tree<SimEnv>, Wal<SimEnv>) {
    let geometry = Geometry::new(1 << 20).unwrap();
    let log = LogId {
        cluster_id: [3; 16],
        timeline: 1,
        geometry,
    };
    let budget = MemoryBudget::root("test", Limit::Unlimited);
    e.disk().create_dir("wal").await.unwrap();
    open::create(e, &log, &budget).await.unwrap();
    let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
    let config = open::Config {
        log,
        buffer_limit: 1 << 20,
        budget: budget.clone(),
    };
    let mut visit = |_: &Record<'_>| {};
    let opening = Opening::start(e.clone(), config, anchor, anchor.redo, &mut visit);
    let opening = opening.await.unwrap();
    let file = e.disk().create("main.db").await.unwrap();
    let codec = PageCodec::new([3; 16]);
    let buf = AlignedBuf::from_slice(&mapping::initial(&codec, 1));
    let written = write_all(e.disk(), &|| Ok(file), &|e| e, PAGE_SIZE as u64, buf).await;
    written.0.unwrap();
    let config = pool::Config {
        file,
        codec,
        budget,
        max_frames,
        grow_by: 1 << 20,
        apply,
        check: |_| None,
    };
    let pool = Pool::start(e, config, anchor.redo, opening.end(), geometry);
    let wal = opening.into_wal();
    pool.attach(wal.clone());
    let root = create(&pool).await;
    (Tree::new(pool, root, OWNER), wal)
}

async fn create(pool: &Pool<SimEnv>) -> PageId {
    let permit = pool.permit(1 + ALLOCATION_PINS).await.unwrap();
    let new = permit.allocate(1).await.unwrap();
    let root = new.id(0);
    let credit = pool.credit_new(INIT_LOG, 0, &new).await.unwrap();
    let made = pool.with_new(&[], new, credit, |w| {
        init_root(w, 0, OWNER);
        Ok::<_, ()>(())
    });
    made.unwrap().unwrap();
    root
}

async fn close(tree: Tree<SimEnv>, wal: Wal<SimEnv>) {
    tree.pool.close().await.unwrap();
    wal.close().await.unwrap();
}

async fn page(tree: &Tree<SimEnv>, id: PageId) -> Result<Vec<u8>, PoolError> {
    let permit = tree.pool.permit(1).await?;
    permit.page(id).await?.read(|page| {
        let mut bytes = Vec::new();
        page.copy_to(0..PAGE_SIZE, &mut bytes);
        bytes
    })
}

async fn checked(tree: &Tree<SimEnv>) -> Summary {
    let read = async |id| page(tree, id).await;
    check(tree.root, OWNER, read, |_, _| {}).await.unwrap()
}

/// All entries, by scanning.
async fn all(tree: &Tree<SimEnv>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let permit = tree.pool.permit(1).await.unwrap();
    let (mut found, mut from) = (Vec::new(), Some(Vec::new()));
    while let Some(key) = from {
        let batch = tree.scan(&permit, &key).await.unwrap();
        found.extend(batch.entries);
        from = batch.next;
    }
    found
}

/// Loading in key order fills the pages.
#[test]
fn a_load_in_key_order() {
    run(|e| async move {
        let (tree, wal) = start(&e, SPLIT_PINS).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        for n in 0..20_000u64 {
            tree.put(&permit, &n.to_be_bytes(), b"12345678")
                .await
                .unwrap();
        }
        assert!(!tree.delete(&permit, b"no").await.unwrap().0);
        for n in [0u64, 1, 777, 19_999] {
            let (value, lsn) = tree.get(&permit, &n.to_be_bytes()).await.unwrap();
            assert_eq!(value.as_deref(), Some(&b"12345678"[..]));
            assert!(lsn > Lsn::ZERO);
        }
        assert_eq!(
            tree.get(&permit, &20_000u64.to_be_bytes()).await.unwrap().0,
            None
        );
        drop(permit);
        let summary = checked(&tree).await;
        assert_eq!((summary.levels, summary.entries), (2, 20_000));
        // 22 bytes each in 16,256, less a fence.
        assert_eq!(summary.nodes, 1 + 20_000u64.div_ceil(737));
        let keys: Vec<_> = all(&tree).await.into_iter().map(|e| e.0).collect();
        assert!(
            keys.iter().map(Vec::as_slice).eq((0..20_000u64)
                .map(u64::to_be_bytes)
                .collect::<Vec<_>>()
                .iter()
                .map(<[u8; 8]>::as_slice))
        );
        close(tree, wal).await;
    });
}

/// The longest keys, which differ in their last bytes only, in an order that
/// splits everywhere. So inner nodes hold few and full separators.
#[test]
fn the_longest_keys() {
    run(|e| async move {
        let (tree, wal) = start(&e, 2 * SPLIT_PINS).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        let key = |n: u64| {
            [
                vec![9; MAX_KEY - 8],
                (n * 7919 % 1000).to_be_bytes().to_vec(),
            ]
            .concat()
        };
        for n in 0..1000 {
            let value = vec![1; usize::try_from(n % 9).unwrap()];
            tree.put(&permit, &key(n), &value).await.unwrap();
        }
        for n in (0..1000).step_by(3) {
            assert!(tree.delete(&permit, &key(n)).await.unwrap().0);
            assert!(!tree.delete(&permit, &key(n)).await.unwrap().0);
        }
        for (key, value) in [
            (MAX_KEY + 1, 0),
            (MAX_KEY, MAX_ENTRY - MAX_KEY + 1),
            (1, MAX_ENTRY),
        ] {
            let put = tree.put(&permit, &vec![1; key], &vec![1; value]).await;
            assert_eq!(put, Err(TreeError::TooLong));
        }
        drop(permit);
        let summary = checked(&tree).await;
        assert!(summary.levels >= 4 && summary.entries == 666, "{summary:?}");
        close(tree, wal).await;
    });
}

/// A leaf that was found before the root was split is not used any more,
/// although its fences would allow it.
#[test]
fn a_leaf_that_became_an_inner_node() {
    run(|e| async move {
        let (tree, wal) = start(&e, 3 * SPLIT_PINS).await;
        let mine = tree.pool.permit(1).await.unwrap();
        let old = tree.leaf(&mine, b"k").await.unwrap();
        let place = |pin: &Pin<SimEnv>, key: &[u8], space| {
            pin.read(|page| tree.place(page, key, space)).unwrap()
        };
        assert!(!place(&old, b"k", 100).unwrap().found());
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        for n in 0..10u8 {
            tree.put(&permit, &[n], &[n; 2000]).await.unwrap();
        }
        assert_eq!(place(&old, b"k", 100), Err(Refused::Restart));
        // A leaf that has lost the key to the right, and one without room.
        let leaf = tree.leaf(&permit, &[1]).await.unwrap();
        assert!(place(&leaf, &[1], 0).unwrap().found());
        assert_eq!(place(&leaf, &[9], 0), Err(Refused::Restart));
        assert_eq!(place(&leaf, &[1], 16_000), Err(Refused::Restart));
        drop((old, mine, leaf, permit));
        checked(&tree).await;
        close(tree, wal).await;
    });
}

/// A descent that comes to a node which was split in the meantime goes on to
/// the right, on every level.
#[test]
fn a_descent_that_comes_late() {
    run(|e| async move {
        let (tree, wal) = start(&e, 4 * SPLIT_PINS).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        for n in 0..100u8 {
            tree.put(&permit, &[n; MAX_KEY], &[n]).await.unwrap();
        }
        let late = tree.pool.permit(2).await.unwrap();
        for level in [0, 1] {
            let first = tree.descend(&late, &[0], level).await.unwrap();
            let found = tree.descend_from(&late, first, &[99; MAX_KEY], 0).await;
            let value = found.unwrap().read(|page| {
                let node = Node::open(page).unwrap();
                let index = node.search(&[99; MAX_KEY]).unwrap().unwrap();
                node.bytes(node.entry(index).unwrap().value)
            });
            assert_eq!(value.unwrap(), [99]);
        }
        drop((late, permit));
        assert!(checked(&tree).await.levels >= 3);
        close(tree, wal).await;
    });
}

/// A root that claims the highest level there can be.
#[test]
fn a_level_that_is_too_high() {
    let root = Contents {
        owner: OWNER,
        level: u16::MAX,
        sibling: None,
        low: &[],
        high: &[],
        entries: vec![encode_entry(&[], &9_u64.to_le_bytes())],
    };
    let mut bytes = vec![0; PAGE_SIZE];
    let mut page = PageMut::empty(&mut bytes, PageId::new(1)).unwrap();
    let body = root.body();
    let change = Change {
        rm: RM_BTREE,
        kind: REBUILD,
        body: &body,
    };
    assert!(!node::apply(change, &mut page), "nobody may make one");
    run(|_| async move {
        // As if its level had been damaged afterwards.
        let mut body = body;
        body[4..6].copy_from_slice(&1_u16.to_le_bytes());
        let mut page = PageMut::empty(&mut bytes, PageId::new(1)).unwrap();
        let body = &body[..];
        let (rm, kind) = (RM_BTREE, REBUILD);
        assert!(node::apply(Change { rm, kind, body }, &mut page));
        bytes[40..42].copy_from_slice(&u16::MAX.to_le_bytes());
        let read = async |_| Ok::<_, ()>(bytes.clone());
        let checked = check(PageId::new(1), OWNER, read, |_, _| {}).await;
        assert!(matches!(checked, Err(Stopped::Fault(_))));
    });
}

/// The neighbours of keys that are not there.
#[test]
fn ceiling_and_floor() {
    run(|e| async move {
        let (tree, wal) = start(&e, SPLIT_PINS).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        let key = |n: u64| [vec![b'k'; 500], n.to_be_bytes().to_vec()].concat();
        assert_eq!(tree.ceiling(&permit, b"").await.unwrap().0, None);
        assert_eq!(tree.floor(&permit, &key(9)).await.unwrap().0, None);
        for n in 0..300 {
            tree.put(&permit, &key(2 * n), b"v").await.unwrap();
        }
        for n in 0..599 {
            let (found, lsn) = tree.ceiling(&permit, &key(n)).await.unwrap();
            assert_eq!(found, Some((key(n.next_multiple_of(2)), b"v".to_vec())));
            assert!(lsn > Lsn::ZERO);
            let (found, _) = tree.floor(&permit, &key(n)).await.unwrap();
            assert_eq!(found, Some((key(n / 2 * 2), b"v".to_vec())));
        }
        // Over leaves that have become empty.
        for n in 100..200 {
            assert!(tree.delete(&permit, &key(2 * n)).await.unwrap().0);
        }
        let (found, _) = tree.ceiling(&permit, &key(200)).await.unwrap();
        assert_eq!(found.unwrap().0, key(400));
        assert_eq!(tree.ceiling(&permit, &key(599)).await.unwrap().0, None);
        drop(permit);
        close(tree, wal).await;
    });
}

/// What is not a node of this tree is reported.
#[test]
fn pages_of_others() {
    run(|e| async move {
        let (tree, wal) = start(&e, 2 * SPLIT_PINS).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        tree.put(&permit, b"a", b"1").await.unwrap();
        let other = Tree::new(tree.pool.clone(), tree.root, Owner::SYSTEM);
        let damaged = TreeError::Damaged(tree.root);
        assert_eq!(other.get(&permit, b"a").await, Err(damaged.clone()));
        assert_eq!(other.put(&permit, b"a", b"1").await, Err(damaged.clone()));
        assert_eq!(other.delete(&permit, b"a").await, Err(damaged.clone()));
        assert_eq!(other.scan(&permit, b"a").await, Err(damaged));
        let pin = tree.leaf(&permit, b"a").await.unwrap();
        let place = pin.read(|page| other.place(page, b"a", 0)).unwrap();
        assert_eq!(place, Err(Refused::Damaged(tree.root)));
        drop((pin, permit));
        close(tree, wal).await;
    });
}

/// A leaf with room whose search fails is reported, not split for ever.
#[test]
fn a_damaged_leaf_with_room() {
    run(|e| async move {
        // Applies a change, then points the first slot of the page before
        // its heap whenever the key `poison` arrives.
        let apply: columnite_buffer::change::Apply = |change, page| {
            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
            if change.body.windows(6).any(|w| w == b"poison") {
                page.put_u16(64, 0);
            }
            done
        };
        let (tree, wal) = start_with(&e, 2 * SPLIT_PINS, apply).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        tree.put(&permit, b"poison", b"1").await.unwrap();
        let damaged = Err(TreeError::Damaged(tree.root));
        assert_eq!(tree.put(&permit, b"other", b"2").await, damaged);
        drop(permit);
        close(tree, wal).await;
    });
}

/// The checker finds contradictions between pages that are fine alone.
#[test]
fn faults_between_pages() {
    run(|e| async move {
        let (tree, wal) = start(&e, 3 * SPLIT_PINS).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        for n in 0..40u8 {
            tree.put(&permit, &[n], &[n; 2000]).await.unwrap();
        }
        drop(permit);
        let mut ids = Vec::new();
        let read = async |id| page(&tree, id).await;
        let summary = check(tree.root, OWNER, read, |id, _| ids.push(id)).await;
        assert_eq!(summary.unwrap().nodes, ids.len() as u64);
        // The second leaf in order of the keys.
        let (leaf, next) = (ids[2], ids[3]);
        for (at, value, problem) in [
            (16, 99, "it belongs to something else"),
            (24, 99, "it belongs to something else"),
            (4, 5, "not a node"),
            (60, 1, "unused bytes are not zero"),
            (32, 99, "the node before it has another sibling"),
        ] {
            let read = async |id| {
                let mut bytes = page(&tree, id).await?;
                if id == leaf {
                    bytes[at] = value;
                }
                Ok::<_, PoolError>(bytes)
            };
            let error = check(tree.root, OWNER, read, |_, _| {}).await.unwrap_err();
            let at_next = problem.contains("sibling");
            let page = if at_next { next } else { leaf };
            assert_eq!(error, Stopped::Fault(Fault { page, problem }));
        }
        // Two leaves exchanged, and a leaf instead of the root.
        for (wrong, instead) in [(leaf, next), (tree.root, leaf)] {
            let read = async |id| {
                let mut bytes = page(&tree, if id == wrong { instead } else { id }).await?;
                bytes[16..24].copy_from_slice(&id.get().to_le_bytes());
                Ok::<_, PoolError>(bytes)
            };
            let error = check(tree.root, OWNER, read, |_, _| {}).await.unwrap_err();
            let problem = "its fences are not those of its parent";
            let fault = Fault {
                page: wrong,
                problem,
            };
            assert!(fault.to_string().contains(problem));
            assert_eq!(error, Stopped::Fault(fault));
        }
        let read = async |_| Err(PoolError::Closed);
        let error = check(tree.root, OWNER, read, |_, _| {}).await;
        assert_eq!(error, Err(Stopped::Read(PoolError::Closed)));
        let read = async |_| Ok::<_, ()>(vec![0; 9]);
        let error = check(tree.root, OWNER, read, |_, _| {}).await;
        assert!(matches!(error, Err(Stopped::Fault(_))));
        close(tree, wal).await;
    });
}

#[test]
fn errors_speak_for_their_source() {
    use std::error::Error as _;
    for (error, text, state, source) in [
        (
            TreeError::Pool(PoolError::Log(WalError::DiskFull)),
            "space",
            SqlState::DISK_FULL,
            true,
        ),
        (
            TreeError::Damaged(PageId::new(8)),
            "page 8 is damaged",
            SqlState::DATA_CORRUPTED,
            false,
        ),
        (
            TreeError::TooLong,
            "longer than 2040 bytes, or a key and value longer than 2048",
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            false,
        ),
    ] {
        assert!(error.to_string().contains(text), "{error}");
        assert_eq!(error.sqlstate(), state);
        assert_eq!(error.source().is_some(), source);
        assert!(error.hint().is_some());
    }
}

/// Stepping right checks that the sibling's low fence equals the high fence
/// the descent came from.
#[test]
fn descent_detects_mismatched_sibling_low_fence() {
    run(|e| async move {
        let apply: columnite_buffer::change::Apply = |change, page| {
            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
            if change.body.windows(7).any(|w| w == b"bad_low") {
                let low_at = usize::from(page.as_page().u16_at(44));
                if low_at >= 64 {
                    page.put(low_at, b"a");
                }
            }
            done
        };
        let (tree, wal) = start_with(&e, 3 * SPLIT_PINS, apply).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        for n in 0..10u8 {
            tree.put(&permit, &[b'm' + n], &[n; 2000]).await.unwrap();
        }
        let late = tree.pool.permit(2).await.unwrap();
        let first = tree.descend(&late, b"m", 0).await.unwrap();
        tree.put(&permit, b"z_bad_low", b"1").await.unwrap();
        let found = tree.descend_from(&late, first, b"z", 0).await;
        assert!(matches!(found, Err(TreeError::Damaged(_))));
        drop((late, permit));
        close(tree, wal).await;
    });
}

/// Two tasks: one waits in `split` at `allocate` while the other splits both
/// the parent and the same leaf; the waiting task restarts inside `with_new`
/// and never reports `Damaged`.
#[test]
fn concurrent_split_while_other_task_splits_node_and_parent() {
    use columnite_sys::Env as _;
    use std::time::Duration;
    run(|e| async move {
        let (tree, wal) = start(&e, 8 * SPLIT_PINS).await;
        let setup = tree.pool.permit(SPLIT_PINS).await.unwrap();
        let big = |prefix: u8, sub: u8| {
            let mut k = vec![prefix; MAX_KEY];
            k[1] = sub;
            k
        };
        // Seven full leaves of max-sized keys fill the level-1 parent too.
        for p in (10..=70u8).step_by(10) {
            for s in (0..60u8).step_by(10) {
                tree.put(&setup, &big(p, s), &[1; 8]).await.unwrap();
            }
        }
        let hold = setup.allocate(1).await.unwrap();
        let t1 = tree.clone();
        let splitter = e.spawn(async move {
            let p = t1.pool.permit(SPLIT_PINS).await.unwrap();
            t1.put(&p, &big(10, 61), &[2; 8]).await.unwrap();
        });
        e.sleep(Duration::from_micros(20)).await;
        let t2 = tree.clone();
        let waiter = e.spawn(async move {
            let p = t2.pool.permit(SPLIT_PINS).await.unwrap();
            t2.put(&p, &big(10, 99), &[9; 8]).await.unwrap();
        });
        e.sleep(Duration::from_micros(20)).await;
        drop(hold);
        splitter.await;
        waiter.await;
        drop(setup);
        let summary = checked(&tree).await;
        assert!(summary.levels >= 3 && summary.entries == 44, "{summary:?}");
        close(tree, wal).await;
    });
}

/// Maximum-length keys (2,040 bytes) and maximum-length entries (2,048 bytes)
/// reach four levels in ascending, descending and pseudo-random order, and mix
/// with tiny entries.
#[test]
fn max_keys_and_entries_to_four_levels_in_all_orders() {
    for order in 0..3u8 {
        run(move |e| async move {
            let (tree, wal) = start(&e, 2 * SPLIT_PINS).await;
            let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
            let total = 320u64;
            let key = |n: u64| [vec![b'x'; MAX_KEY - 8], n.to_be_bytes().to_vec()].concat();
            for i in 0..total {
                if i % 25 == 5 {
                    let _ = tree.pool.begin_checkpoint();
                }
                let n = match order {
                    0 => i,
                    1 => total - 1 - i,
                    _ => i * 197 % total,
                };
                tree.put(&permit, &key(n), &n.to_le_bytes()).await.unwrap();
            }
            // Also mix a huge 2,048-byte entry next to many small entries.
            tree.put(&permit, &[b'!'; MAX_KEY], &[9; 8]).await.unwrap();
            for s in 0..200u16 {
                tree.put(&permit, &s.to_be_bytes(), b"").await.unwrap();
            }
            drop(permit);
            let summary = checked(&tree).await;
            assert!(
                summary.levels >= 4 && summary.entries == total + 201,
                "order {order}: {summary:?}"
            );
            close(tree, wal).await;
        });
    }
}

/// Runs `f` on a thread and returns `None` if it does not finish within
/// `timeout` (a cached tight loop never yields to `SimEnv`, so `max_steps`
/// alone cannot preempt it).
#[allow(clippy::disallowed_methods)]
fn run_bounded<T: Send + 'static>(
    timeout: std::time::Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    drop(std::thread::spawn(move || {
        let _ = tx.send(f());
    }));
    rx.recv_timeout(timeout).ok()
}

/// Adversarial (Q5): when a parent's high fence is damaged below its full
/// child's split separator (while every page passes `Node::problem` alone),
/// `put` reports `XX001` instead of retrying the split for ever.
#[test]
fn put_refuses_a_parent_fence_that_contradicts_its_child() {
    let finished = run_bounded(std::time::Duration::from_secs(2), || {
        let env = SimEnv::new(
            1,
            SimConfig {
                max_steps: 50_000,
                ..SimConfig::default()
            },
        );
        let e = env.clone();
        env.block_on(async move {
            let unchecked: columnite_buffer::change::Apply =
                |change, page| change.rm == RM_BTREE && crate::node::apply_unchecked(change, page);
            let (tree, _wal) = start_with(&e, 4 * SPLIT_PINS, unchecked).await;
            let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
            let big = |p: u8, s: u8| {
                let mut k = vec![p; MAX_KEY];
                k[1] = s;
                k
            };
            for p in (10..=90u8).step_by(10) {
                for s in (0..50u8).step_by(10) {
                    tree.put(&permit, &big(p, s), &[1; 8]).await.unwrap();
                }
            }
            let p0 = tree.descend(&permit, &big(10, 0), 1).await.unwrap();
            let (h_p, leaf_id, leaf_low) = p0
                .read(|page| {
                    let n = Node::open(page).unwrap();
                    let last = n.count() - 1;
                    let low = n.bytes(n.entry(last).unwrap().key);
                    (n.high().unwrap(), n.child(last).unwrap(), low)
                })
                .unwrap();
            drop(p0);
            assert!(h_p[0] < 0xF0);
            let leaf_pin = permit.page(leaf_id).await.unwrap();
            let sib = leaf_pin
                .read(|p| Node::open(p).unwrap().sibling().unwrap())
                .unwrap();
            let mut poison_entries = Vec::new();
            for (i, b0) in [leaf_low[0] + 1, leaf_low[0] + 2, 0xD0, 0xD5, 0xDA]
                .into_iter()
                .enumerate()
            {
                let mut k = vec![b0; MAX_KEY];
                k[2..8].copy_from_slice(b"POISON");
                k[8] = u8::try_from(i).unwrap();
                poison_entries.push(encode_entry(&k, &[7; 8]));
            }
            let high = vec![0xFE; MAX_KEY];
            let bad_leaf = Contents {
                owner: OWNER,
                level: 0,
                sibling: Some(sib),
                low: &leaf_low,
                high: &high,
                entries: poison_entries,
            };
            let credit = tree
                .pool
                .credit(log_len(REBUILD_HEAD + BODY.len()), 1)
                .await
                .unwrap();
            tree.pool
                .with_write(&[&leaf_pin], credit, |w| {
                    w.change(0, RM_BTREE, REBUILD, &bad_leaf.body());
                    Ok::<_, ()>(())
                })
                .unwrap()
                .unwrap();
            leaf_pin
                .read(|p| assert_eq!(Node::open(p).unwrap().problem(), None))
                .unwrap();
            drop(leaf_pin);

            let probe = big(leaf_low[0] + 3, 0);
            tree.put(&permit, &probe, &[1; 8]).await
        })
    });
    let outcome = finished.expect("put hung in a non-yielding endless loop (2s timeout)");
    let result = outcome.expect("put hit SimError::StepLimit");
    assert!(matches!(result, Err(TreeError::Damaged(_))), "{result:?}");
}

/// Adversarial (Q1/Q5): an empty leaf with `low == high` and `sibling == self`
/// (laid out without checks, as `REBUILD` and `Node::problem` refuse it) is
/// reported as damage, not stepped through for ever.
#[test]
fn descent_refuses_an_equal_fence_self_sibling() {
    let finished = run_bounded(std::time::Duration::from_secs(2), || {
        let env = SimEnv::new(
            1,
            SimConfig {
                max_steps: 50_000,
                ..SimConfig::default()
            },
        );
        let e = env.clone();
        env.block_on(async move {
            let unchecked: columnite_buffer::change::Apply =
                |change, page| change.rm == RM_BTREE && crate::node::apply_unchecked(change, page);
            let (tree, _wal) = start_with(&e, 2 * SPLIT_PINS, unchecked).await;
            let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
            let root_pin = permit.page(tree.root).await.unwrap();
            let cycle = Contents {
                owner: OWNER,
                level: 0,
                sibling: Some(tree.root),
                low: b"b",
                high: b"b",
                entries: Vec::new(),
            };
            let credit = tree.pool.credit(log_len(64), 1).await.unwrap();
            tree.pool
                .with_write(&[&root_pin], credit, |w| {
                    w.change(0, RM_BTREE, REBUILD, &cycle.body());
                    Ok::<_, ()>(())
                })
                .unwrap()
                .unwrap();
            root_pin
                .read(|p| {
                    let problem = Node::open(p).unwrap().problem();
                    assert_eq!(problem, Some("the fences do not rise"));
                })
                .unwrap();
            drop(root_pin);
            tree.put(&permit, b"z", b"1").await
        })
    });
    let outcome = finished.expect("descent hung in a non-yielding endless loop (2s timeout)");
    let result = outcome.expect("descent hit SimError::StepLimit");
    assert!(matches!(result, Err(TreeError::Damaged(_))), "{result:?}");
}

/// Adversarial (Q4/Q6/Q7): overwriting an existing key on a leaf whose
/// `GARBAGE` was damaged to `END - heap` used to pass `place`, log `REMOVE`
/// (pushing `GARBAGE` past `END - heap`) and panic in `Writer::record` on
/// `INSERT`; `place` returns `TreeError::Damaged` before anything is logged.
#[test]
fn live_put_overwrite_on_inflated_garbage_is_damage() {
    run(|e| async move {
        let apply: columnite_buffer::change::Apply = |change, page| {
            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
            if done && change.body.windows(7).any(|w| w == b"corrupt") {
                let end_minus_heap = 16320 - page.as_page().free();
                page.put_u16(42, end_minus_heap);
            }
            done
        };
        let (tree, wal) = start_with(&e, 2 * SPLIT_PINS, apply).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        tree.put(&permit, b"corrupt", b"old").await.unwrap();
        let res = tree.put(&permit, b"corrupt", b"new").await;
        assert_eq!(res, Err(TreeError::Damaged(tree.root)));
        drop(permit);
        close(tree, wal).await;
    });
}

/// A node that `Node::problem` refuses is not split, so that damage does not
/// spread into new nodes, whose `REBUILD` would refuse much of it.
#[test]
fn a_damaged_node_is_not_split() {
    run(|e| async move {
        let apply: columnite_buffer::change::Apply = |change, page| {
            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
            if done && change.body.windows(7).any(|w| w == b"flagged") {
                page.set_flags(1);
            }
            done
        };
        let (tree, wal) = start_with(&e, 2 * SPLIT_PINS, apply).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        tree.put(&permit, b"flagged", &[1; 2000]).await.unwrap();
        let mut result = Ok(Lsn::ZERO);
        for n in 0..10u8 {
            result = tree.put(&permit, &[n], &[n; 2000]).await;
            if result.is_err() {
                break;
            }
        }
        assert_eq!(result, Err(TreeError::Damaged(tree.root)));
        drop(permit);
        close(tree, wal).await;
    });
}

/// Puts `a`, `c`, `e`, finds the place of `c`, and writes `key` there in
/// `page` of the leaves of `c` and of a key far right.
fn misplace(key: &'static [u8], page: usize) {
    run(move |e| async move {
        let (tree, _wal) = start(&e, 2 * SPLIT_PINS).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        for k in [b"a", b"c", b"e"] {
            tree.put(&permit, k, b"1").await.unwrap();
        }
        // Enough to split the root: the leaf of "z..." is another page.
        for n in 0..12u8 {
            tree.put(&permit, &[b'z', n], &[n; 1_500]).await.unwrap();
        }
        let near = tree.leaf(&permit, b"c").await.unwrap();
        let far = tree.leaf(&permit, &[b'z', 11]).await.unwrap();
        let ids = [&near, &far].map(|pin| pin.read(|page| page.page_id()).unwrap());
        assert_ne!(ids[0], ids[1]);
        let credit = tree.pool.credit(write_log(1, 1), 2).await.unwrap();
        let _ = tree.pool.with_write(&[&near, &far], credit, |w| {
            let place = tree.place(w.page(0), b"c", entry_space(1, 1)).unwrap();
            tree.write(w, page, place, key, b"2");
            Ok::<(), ()>(())
        });
    });
}

#[test]
#[should_panic(expected = "the place is of another key")]
fn a_place_of_another_key_panics() {
    misplace(b"d", 0);
}

#[test]
#[should_panic(expected = "a place of another page or tree")]
fn a_place_of_another_page_panics() {
    misplace(b"c", 1);
}

#[test]
fn a_right_place_writes() {
    misplace(b"c", 0);
}

#[test]
fn a_put_over_an_overlapping_heap_hurts_no_other_entry() {
    run(|e| async move {
        let apply: columnite_buffer::change::Apply = |change, page| {
            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
            if change.body.windows(7).any(|w| w == b"overlap") {
                let end = BODY.end;
                page.fill(BODY, 0);
                page.set_count(2);
                page.set_free(u16::try_from(end - 20).unwrap());
                // Entry 0 at end - 16 (12 bytes): key "aa", value [2, 0, 2, 0, 'z', 'z'].
                page.put_u16(64, u16::try_from(end - 16).unwrap());
                page.put(end - 16, b"\x02\0\x06\0aa\x02\0\x02\0zz");
                // Entry 1 at end - 10 (8 bytes, overlapping entry 0's value!): key "zz", value "vv".
                page.put_u16(66, u16::try_from(end - 10).unwrap());
                page.put(end - 6, b"zzvv");
            }
            done
        };
        let (tree, wal) = start_with(&e, 2 * SPLIT_PINS, apply).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        tree.put(&permit, b"overlap", b"1").await.unwrap();
        drop(permit);

        let read = async |id| page(&tree, id).await;
        let check_res = check(tree.root, OWNER, read, |_, _| {}).await;
        eprintln!("check result on overlapping-entries leaf: {check_res:?}");

        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        // Overwriting "aa" runs REMOVE(0), which leaves the bytes of entry 0 and so entry 1 as
        // they are, and INSERT(0).
        let res = tree.put(&permit, b"aa", b"x").await;
        assert!(
            check_res.is_err() && res.is_ok(),
            "check={check_res:?}, put={res:?}"
        );
        let (zz, _) = tree.get(&permit, b"zz").await.unwrap();
        assert_eq!(zz.as_deref(), Some(&b"vv"[..]));
        drop(permit);
        close(tree, wal).await;
    });
}

#[test]
fn leaf_with_room_loops_forever_on_non_rising_fence_cycle() {
    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering as AtomicOrdering};
    static LAST_LEAF: AtomicU64 = AtomicU64::new(0);
    static LOOP_TO: AtomicU64 = AtomicU64::new(0);
    static LOOP_BYTE: AtomicU8 = AtomicU8::new(0);

    LAST_LEAF.store(0, AtomicOrdering::Relaxed);
    let cfg = SimConfig {
        max_steps: 40_000,
        ..SimConfig::default()
    };
    let env = SimEnv::new(1, cfg);
    let e = env.clone();
    let outcome = env.block_on(async move {
        let apply: columnite_buffer::change::Apply = |change, page| {
            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
            let target = LAST_LEAF.load(AtomicOrdering::Relaxed);
            if target != 0 && page.as_page().page_id().get() == target {
                let end = BODY.end;
                let node = Node::open(page.as_page()).unwrap();
                let low = node.low();
                let high = [LOOP_BYTE.load(AtomicOrdering::Relaxed)];
                page.fill(BODY, 0);
                page.put_u64(32, LOOP_TO.load(AtomicOrdering::Relaxed));
                let low_at = end - low.len();
                let high_at = low_at - high.len();
                page.put(low_at, &low);
                page.put(high_at, &high);
                page.put_u16(44, u16::try_from(low_at).unwrap());
                page.put_u16(46, u16::try_from(low.len()).unwrap());
                page.put_u16(48, u16::try_from(high_at).unwrap());
                page.put_u16(50, 1);
                page.set_count(0);
                page.set_free(u16::try_from(high_at).unwrap());
            }
            done
        };
        // Pool holds SPLIT_PINS (9) frames; cycling across >9 leaves evicts and yields each round.
        let (tree, _wal) = start_with(&e, SPLIT_PINS, apply).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        for n in 1..=100u8 {
            tree.put(&permit, &[n], &[n; 2000]).await.unwrap();
        }
        drop(permit);

        let mut leaves = Vec::new();
        let read = async |id| page(&tree, id).await;
        check(tree.root, OWNER, read, |id, node| {
            if node.level() == 0 {
                leaves.push((id, node.low()));
            }
        })
        .await
        .unwrap();
        assert!(leaves.len() > SPLIT_PINS + 2);
        let (second_id, second_low) = leaves[1].clone();
        let last_id = leaves.last().unwrap().0;
        LOOP_TO.store(second_id.get(), AtomicOrdering::Relaxed);
        LOOP_BYTE.store(second_low[0], AtomicOrdering::Relaxed);
        LAST_LEAF.store(last_id.get(), AtomicOrdering::Relaxed);

        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        // Trigger the damage on `last_id` so its high fence < low fence and sibling = `second_id`.
        tree.put(&permit, &[101], b"trigger").await.unwrap();
        LAST_LEAF.store(0, AtomicOrdering::Relaxed);

        // Now `put` for key `[250]` enters `leaf_with_room` -> `descend_from` and spins forever.
        tree.put(&permit, &[250], b"1").await
    });
    assert!(
        matches!(outcome, Ok(Err(TreeError::Damaged(_)))),
        "put spun until SimError::StepLimit instead of reporting XX001 Damaged: {outcome:?}"
    );
}

#[test]
fn split_below_panics_when_early_slot_is_damaged_in_ascending_load() {
    run(|e| async move {
        let apply: columnite_buffer::change::Apply = |change, page| {
            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
            if change.body.windows(8).any(|w| w == b"poison78") {
                // Corrupt slot 0 of the full rightmost non-root leaf.
                page.put_u16(64, 0);
            }
            done
        };
        let (tree, wal) = start_with(&e, 2 * SPLIT_PINS, apply).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        // 738 entries of 22 bytes split the root once (2 levels); find where the 2nd leaf fills up.
        let step_space = entry_space(8, 8);
        let mut n = 0u64;
        loop {
            tree.put(&permit, &n.to_be_bytes(), b"12345678")
                .await
                .unwrap();
            n += 1;
            if n > 800 {
                let leaf = tree.leaf(&permit, &n.to_be_bytes()).await.unwrap();
                let room = leaf.read(|p| Node::open(p).unwrap().room()).unwrap();
                if room >= step_space && room < 2 * step_space {
                    break;
                }
            }
        }
        // Fill the last remaining slot of the rightmost leaf and poison slot[0].
        tree.put(&permit, &n.to_be_bytes(), b"poison78")
            .await
            .unwrap();
        n += 1;
        // Next ascending key triggers `split_below`, which panics after `w.init` instead of returning Damaged.
        let res = tree.put(&permit, &n.to_be_bytes(), b"12345678").await;
        assert!(matches!(res, Err(TreeError::Damaged(_))), "{res:?}");
        drop(permit);
        close(tree, wal).await;
    });
}

#[test]
fn too_long_key_with_empty_value_falsely_claims_entry_exceeds_2048() {
    run(|e| async move {
        let (tree, wal) = start(&e, SPLIT_PINS).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        // Key is 2,041 bytes (> MAX_KEY = 2,040), value is empty -> total entry is 2,041 <= 2,048 bytes.
        let err = tree
            .put(&permit, &vec![b'k'; MAX_KEY + 1], b"")
            .await
            .unwrap_err();
        assert_eq!(err, TreeError::TooLong);
        let msg = err.to_string();
        assert!(
            !msg.contains("longer than 2048 bytes"),
            "2041-byte entry falsely reported as: {msg}"
        );
        drop(permit);
        close(tree, wal).await;
    });
}

#[test]
fn descent_catches_skipped_sibling_and_concurrent_splits_restart_cleanly() {
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    static SKIP_FROM: AtomicU64 = AtomicU64::new(0);
    static SKIP_TO: AtomicU64 = AtomicU64::new(0);

    SKIP_FROM.store(0, AtomicOrdering::Relaxed);
    run(|e| async move {
        let apply: columnite_buffer::change::Apply = |change, page| {
            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
            let target = SKIP_FROM.load(AtomicOrdering::Relaxed);
            if target != 0 && page.as_page().page_id().get() == target {
                page.put_u64(32, SKIP_TO.load(AtomicOrdering::Relaxed));
            }
            done
        };
        let (tree, wal) = start_with(&e, 6 * SPLIT_PINS, apply).await;

        // Part 1: Concurrent tasks inserting 2,040-byte keys (2,048-byte entries) in ascending,
        // descending, and interleaved order until the tree reaches 4 levels, contending on splits.
        let mut tasks = Vec::new();
        for task_id in 0..3u64 {
            let t_clone = tree.clone();
            tasks.push(e.spawn(async move {
                let permit = t_clone.pool.permit(SPLIT_PINS).await.unwrap();
                for i in 0..80u64 {
                    let ord = match task_id {
                        0 => i,
                        1 => 300 - i,
                        _ => (i * 73) % 240 + 301,
                    };
                    let mut key = vec![b'p'; MAX_KEY - 8];
                    key.extend_from_slice(&ord.to_be_bytes());
                    assert_eq!(key.len(), MAX_KEY);
                    let val = ord.to_le_bytes();
                    assert_eq!(key.len() + val.len(), MAX_ENTRY);
                    t_clone.put(&permit, &key, &val).await.unwrap();
                }
            }));
        }
        for task in tasks {
            task.await;
        }
        let summary = checked(&tree).await;
        assert!(summary.levels >= 4, "{summary:?}");

        // Part 2: Corrupt leaf 0's sibling pointer to skip leaf 1 and point directly to leaf 2.
        let mut leaves = Vec::new();
        let read = async |id| page(&tree, id).await;
        check(tree.root, OWNER, read, |id, node| {
            if node.level() == 0 {
                leaves.push((id, node.low()));
            }
        })
        .await
        .unwrap();
        let (leaf0, leaf2, leaf2_low) = (leaves[0].0, leaves[2].0, leaves[2].1.clone());
        SKIP_FROM.store(leaf0.get(), AtomicOrdering::Relaxed);
        SKIP_TO.store(leaf2.get(), AtomicOrdering::Relaxed);

        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        // Write into leaf 0 to apply the skipped-sibling pointer, then step right from leaf 0 to leaf 2.
        tree.put(&permit, &[0], b"x").await.unwrap();
        SKIP_FROM.store(0, AtomicOrdering::Relaxed);

        let first = tree.leaf(&permit, &[0]).await.unwrap();
        let res = tree.descend_from(&permit, first, &leaf2_low, 0).await;
        assert_eq!(res.err(), Some(TreeError::Damaged(leaf2)));
        drop(permit);
        close(tree, wal).await;
    });
}

#[test]
#[should_panic(expected = "an entry is longer than a tree allows")]
fn a_key_longer_than_a_key_may_be_panics_in_write() {
    run(|e| async move {
        let (tree, _wal) = start(&e, 2 * SPLIT_PINS).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        tree.put(&permit, b"a", b"1").await.unwrap();

        // Bypass `leaf_with_room` via public `leaf` + `place` + `write` with a 9,000-byte key (> MAX_KEY).
        let huge = vec![b'k'; 9_000];
        let pin = tree.leaf(&permit, &huge).await.unwrap();
        let credit = tree
            .pool
            .credit(change_len(8 + huge.len()).unwrap(), 1)
            .await
            .unwrap();
        let _ = tree.pool.with_write(&[&pin], credit, |w| {
            let place = tree.place(w.page(0), &huge, entry_space(huge.len(), 0))?;
            tree.write(w, 0, place, &huge, b"");
            Ok::<(), Refused>(())
        });
    });
}

#[test]
#[should_panic(expected = "a place of another page or tree")]
fn a_place_used_by_another_tree_panics() {
    run(|e| async move {
        let (tree, _wal) = start(&e, 2 * SPLIT_PINS).await;
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        for k in [b"a", b"c", b"e"] {
            tree.put(&permit, k, b"orig").await.unwrap();
        }
        // Another Tree handle with a different Owner (`Owner::SYSTEM`), which must reject `tree`'s pages.
        let wrong_tree = Tree::new(tree.pool.clone(), tree.root, Owner::SYSTEM);

        // The place of "c" (`found = true, index = 1`), used by the other tree with key "d".
        let pin = tree.leaf(&permit, b"c").await.unwrap();
        let credit = tree.pool.credit(write_log(1, 3), 1).await.unwrap();
        let _ = tree.pool.with_write(&[&pin], credit, |w| {
            let place = tree.place(w.page(0), b"c", entry_space(1, 3)).unwrap();
            wrong_tree.write(w, 0, place, b"d", b"new");
            Ok::<(), ()>(())
        });
    });
}

/// Gives a tree back from its right end on.
///
/// # Returns
/// How many groups it took.
async fn free(tree: &Tree<SimEnv>, target: Option<Target>) -> Result<usize, TreeError> {
    for groups in 1.. {
        let permit = tree.pool.permit(1 + pool::RELEASE_PINS).await?;
        let end = tree.right_end(&permit, target).await?;
        let release = permit.give_back(&end.pages).await?;
        let pins: Vec<_> = end.parent().into_iter().collect();
        let credit = tree.pool.credit_release(CUT_LOG, pins.len(), &release);
        let credit = credit.await?;
        let done = tree
            .pool
            .with_release(&pins, release, credit, |w| tree.cut_end(w, 0, &end))?;
        done?;
        if end.parent().is_none() {
            return Ok(groups);
        }
    }
    unreachable!()
}

/// Trees of one to four levels go from the right; after each group the rest
/// can be read, and in the end all pages can be used again.
#[test]
fn a_tree_is_freed_from_its_right_end() {
    for (entries, levels) in [(0u64, 1), (5, 1), (40, 2), (320, 4)] {
        run(move |e| async move {
            let (first, wal) = start(&e, 2 * SPLIT_PINS).await;
            // Page 1 is never one of a tree outside of these tests.
            let tree = Tree::new(first.pool.clone(), create(&first.pool).await, OWNER);
            let key = |n: u64| [vec![b'x'; MAX_KEY - 8], n.to_be_bytes().to_vec()].concat();
            let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
            for n in 0..entries {
                tree.put(&permit, &key(n), &[]).await.unwrap();
            }
            let before = permit.counters().await.unwrap();
            drop(permit);
            let summary = checked(&tree).await;
            assert!(summary.levels >= levels, "{summary:?}");
            // One step by hand: what is left of it is there.
            if summary.levels > 2 {
                let permit = tree.pool.permit(1 + pool::RELEASE_PINS).await.unwrap();
                let end = tree.right_end(&permit, None).await.unwrap();
                assert!(end.pages.len() > 1 && end.parent().is_some());
                assert!(!end.pages.contains(&tree.root));
                drop((end, permit));
            }
            let groups = free(&tree, None).await.unwrap();
            assert!((groups > 1) == (summary.levels > 2), "{groups} {summary:?}");
            // As many pages again, without the file getting longer.
            let mut left = summary.nodes;
            while left > 0 {
                let count = left.min(4);
                let permit = tree.pool.permit(4 + ALLOCATION_PINS).await.unwrap();
                let new = permit
                    .allocate(usize::try_from(count).unwrap())
                    .await
                    .unwrap();
                let credit = tree.pool.credit_new(4 * INIT_LOG, 0, &new).await.unwrap();
                let count = new.len();
                let made = tree.pool.with_new(&[], new, credit, |w| {
                    (0..count).for_each(|n| init_root(w, n, OWNER));
                    Ok::<_, ()>(())
                });
                made.unwrap().unwrap();
                left -= count as u64;
            }
            let permit = tree.pool.permit(1).await.unwrap();
            assert_eq!(permit.counters().await.unwrap(), before);
            drop(permit);
            close(tree, wal).await;
        });
    }
}

/// The pages that the leaves refer to go with their leaf. A wrong one stops
/// it before anything is given back.
#[test]
fn targets_are_freed_with_their_leaf() {
    fn target(_: &[u8], value: &[u8]) -> Option<PageId> {
        Some(PageId::new(u64::from_le_bytes(value.try_into().ok()?)))
    }
    run(|e| async move {
        let (first, wal) = start(&e, 2 * SPLIT_PINS).await;
        // Page 1 is never one of a tree outside of these tests.
        let tree = Tree::new(first.pool.clone(), create(&first.pool).await, OWNER);
        let mut pages = Vec::new();
        for n in 0..3u64 {
            let page = create(&tree.pool).await;
            let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
            let value = page.get().to_le_bytes();
            tree.put(&permit, &n.to_be_bytes(), &value).await.unwrap();
            pages.push(page);
        }
        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
        let end = tree.right_end(&permit, Some(target)).await.unwrap();
        pages.push(tree.root);
        assert_eq!(end.pages, pages);
        // A page twice; the system root; the root itself; no page ID; a page
        // of somebody else.
        let other = {
            let new = permit.allocate(1).await.unwrap();
            let id = new.id(0);
            let credit = tree.pool.credit_new(INIT_LOG, 0, &new).await.unwrap();
            let made = tree.pool.with_new(&[], new, credit, |w| {
                init_root(w, 0, Owner::SYSTEM);
                Ok::<_, ()>(())
            });
            made.unwrap().unwrap();
            id
        };
        for wrong in [pages[0].get(), 1, tree.root.get(), other.get()] {
            let value = wrong.to_le_bytes();
            tree.put(&permit, &[9; 8], &value).await.unwrap();
            let found = tree.right_end(&permit, Some(target)).await.err();
            assert_eq!(found, Some(TreeError::Damaged(tree.root)), "{wrong}");
        }
        tree.put(&permit, &[9; 8], b"short").await.unwrap();
        let found = tree.right_end(&permit, Some(target)).await.err();
        assert_eq!(found, Some(TreeError::Damaged(tree.root)));
        drop((end, permit));
        close(tree, wal).await;
    });
}
