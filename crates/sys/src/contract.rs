// SPDX-License-Identifier: AGPL-3.0-only

//! Behaviour every [`Env`] backend must share. Run against `sim` on every
//! platform and against `uring` on Linux, so the simulator cannot drift from
//! the real system (decision D6).

#![allow(clippy::many_single_char_names)]

use std::time::Duration;

use crate::buf::{ALIGN, AlignedBuf};
use crate::{Disk, Env, Listener, Net, Stream, SysError};

fn pattern(seed: u8, len: usize) -> AlignedBuf {
    #[allow(clippy::cast_possible_truncation)] // i % 251 < 256
    let data: Vec<u8> = (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect();
    AlignedBuf::from_slice(&data)
}

/// Writes, reads back, syncs, closes, reopens.
pub(crate) async fn file_roundtrip<E: Env>(env: E, dir: &str) {
    let d = env.disk();
    d.create_dir(dir).await.unwrap();
    let path = format!("{dir}/f.dat");
    let f = d.create(&path).await.unwrap();
    assert_eq!(d.len(f).await.unwrap(), 0);

    let data = pattern(3, 3 * ALIGN);
    // Short writes are allowed; retry the rest.
    let mut off = 0;
    while off < data.len() {
        let (r, _) = d
            .write_at(f, off as u64, AlignedBuf::from_slice(&data[off..]))
            .await;
        off += r.unwrap();
    }
    d.fsync(f).await.unwrap();
    assert_eq!(d.len(f).await.unwrap(), 3 * ALIGN as u64);

    // Read back, tolerating short reads.
    let mut got = Vec::new();
    while got.len() < data.len() {
        let (r, b) = d
            .read_at(
                f,
                got.len() as u64,
                AlignedBuf::zeroed(data.len() - got.len()),
            )
            .await;
        let n = r.unwrap();
        assert!(n > 0);
        got.extend_from_slice(&b[..n]);
    }
    assert_eq!(&got[..], &data[..]);

    // Reading at end of file returns 0.
    let (r, _) = d
        .read_at(f, 3 * ALIGN as u64, AlignedBuf::zeroed(ALIGN))
        .await;
    assert_eq!(r.unwrap(), 0);

    // set_len shrinks; allocate grows with zeros.
    d.set_len(f, ALIGN as u64 + 10).await.unwrap();
    assert_eq!(d.len(f).await.unwrap(), ALIGN as u64 + 10);
    d.allocate(f, 0, 4 * ALIGN as u64).await.unwrap();
    assert_eq!(d.len(f).await.unwrap(), 4 * ALIGN as u64);
    let (r, b) = d.read_at(f, ALIGN as u64, AlignedBuf::zeroed(ALIGN)).await;
    assert_eq!(r.unwrap(), ALIGN);
    assert_eq!(&b[..10], &data[ALIGN..ALIGN + 10]);
    assert!(
        b[10..].iter().all(|&x| x == 0),
        "bytes past a truncation must read as zero"
    );

    d.close(f).await.unwrap();
    assert_eq!(d.close(f).await, Err(SysError::BadHandle));
    let g = d.open(&path).await.unwrap();
    let (r, b) = d.read_at(g, 0, AlignedBuf::zeroed(ALIGN)).await;
    assert_eq!(r.unwrap(), ALIGN);
    assert_eq!(&b[..], &data[..ALIGN]);
    d.close(g).await.unwrap();
}

/// Alignment, missing paths, duplicates and namespace operations.
pub(crate) async fn file_errors_and_namespace<E: Env>(env: E, dir: &str) {
    let d = env.disk();
    d.create_dir(dir).await.unwrap();
    assert_eq!(d.create_dir(dir).await, Err(SysError::AlreadyExists));
    assert_eq!(
        d.create_dir(&format!("{dir}/x/y")).await,
        Err(SysError::NotFound)
    );
    assert_eq!(
        d.open(&format!("{dir}/missing")).await,
        Err(SysError::NotFound)
    );

    let a = format!("{dir}/a");
    let b = format!("{dir}/b");
    let f = d.create(&a).await.unwrap();
    assert_eq!(d.create(&a).await, Err(SysError::AlreadyExists));

    let (r, _) = d.write_at(f, 1, AlignedBuf::zeroed(ALIGN)).await;
    assert!(matches!(r, Err(SysError::InvalidInput(_))), "{r:?}");
    let mut odd = AlignedBuf::zeroed(ALIGN);
    odd.set_len(100);
    let (r, _) = d.write_at(f, 0, odd).await;
    assert!(matches!(r, Err(SysError::InvalidInput(_))), "{r:?}");
    let (r, _) = d.read_at(f, 7, AlignedBuf::zeroed(ALIGN)).await;
    assert!(matches!(r, Err(SysError::InvalidInput(_))), "{r:?}");
    // Aligned ranges past `off_t` (or past `u64`) fail the same way on both
    // backends instead of overflowing.
    for offset in [0x7FFF_FFFF_FFFF_F000, 0xFFFF_FFFF_FFFF_F000] {
        let (r, _) = d.write_at(f, offset, AlignedBuf::zeroed(ALIGN)).await;
        assert!(matches!(r, Err(SysError::InvalidInput(_))), "{r:?}");
        let (r, _) = d.read_at(f, offset, AlignedBuf::zeroed(ALIGN)).await;
        assert!(matches!(r, Err(SysError::InvalidInput(_))), "{r:?}");
    }

    d.rename(&a, &b).await.unwrap();
    assert_eq!(d.list(dir).await.unwrap(), vec!["b".to_owned()]);
    assert_eq!(d.rename(&a, &b).await, Err(SysError::NotFound));
    d.sync_dir(dir).await.unwrap();
    d.remove(&b).await.unwrap();
    assert_eq!(d.remove(&b).await, Err(SysError::NotFound));
    assert!(d.list(dir).await.unwrap().is_empty());
    assert_eq!(
        d.list(&format!("{dir}/nope")).await,
        Err(SysError::NotFound)
    );
    // The handle survives the unlink, like POSIX.
    d.close(f).await.unwrap();
}

/// A TCP echo server and client.
pub(crate) async fn tcp_echo<E: Env + Clone + 'static>(env: E) {
    let listener = env.net().listen("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr();
    let server = env.spawn(async move {
        let s = listener.accept().await.unwrap();
        let mut total = 0;
        loop {
            let (r, b) = s.read(vec![0; 1000]).await;
            let n = r.unwrap();
            if n == 0 {
                break total;
            }
            total += n;
            s.write_all(&b[..n]).await.unwrap();
        }
    });
    let c = env.net().connect(&addr).await.unwrap();
    #[allow(clippy::cast_possible_truncation)] // i % 253 < 256
    let msg: Vec<u8> = (0..10_000u32).map(|i| (i % 253) as u8).collect();
    c.write_all(&msg).await.unwrap();
    let mut got = Vec::new();
    while got.len() < msg.len() {
        let (r, b) = c.read(vec![0; 4096]).await;
        let n = r.unwrap();
        assert!(n > 0, "unexpected end of stream");
        got.extend_from_slice(&b[..n]);
    }
    assert_eq!(got, msg);
    drop(c);
    assert_eq!(server.await, msg.len());
    assert!(matches!(
        env.net().connect(&addr).await,
        Err(SysError::ConnectionRefused)
    ));
}

/// Sleeping advances time by at least the requested duration.
pub(crate) async fn timers<E: Env>(env: E) {
    let t0 = env.now();
    env.sleep(Duration::from_millis(5)).await;
    let t1 = env.now();
    assert!(t1 - t0 >= Duration::from_millis(5));
    env.sleep(Duration::ZERO).await;
    assert!(env.now() >= t1);
}

/// Stream argument rules both backends enforce identically.
pub(crate) async fn stream_rules<E: Env + Clone + 'static>(env: E) {
    let listener = env.net().listen("127.0.0.1:0").await.unwrap();
    let c = env.net().connect(&listener.local_addr()).await.unwrap();
    let s = std::rc::Rc::new(listener.accept().await.unwrap());
    let (r, _) = s.read(Vec::new()).await;
    assert!(matches!(r, Err(SysError::InvalidInput(_))), "{r:?}");
    let s2 = std::rc::Rc::clone(&s);
    let first = env.spawn(async move { s2.read(vec![0; 4]).await.0 });
    // Let the first read start and block.
    env.sleep(Duration::from_millis(1)).await;
    let (r, _) = s.read(vec![0; 4]).await;
    assert!(matches!(r, Err(SysError::InvalidInput(_))), "{r:?}");
    c.write_all(b"x").await.unwrap();
    assert_eq!(first.await, Ok(1));
}
