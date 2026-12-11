// SPDX-License-Identifier: AGPL-3.0-only

//! Micro-benchmarks for `columnite-base`: CRC32C throughput, memory budget
//! reservation cost and histogram recording.

#![allow(missing_docs)]
#![forbid(unsafe_code)]

use std::hint::black_box;

use columnite_base::crc32c::crc32c;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_base::metrics::Histogram;
use criterion::{Criterion, Throughput, criterion_group, criterion_main};

fn bench_crc(c: &mut Criterion) {
    let mut g = c.benchmark_group("crc32c");
    for size in [64usize, 4096, 16384, 1 << 20] {
        let data = vec![0xA5u8; size];
        g.throughput(Throughput::Bytes(size as u64));
        g.bench_function(format!("{size}B"), |b| b.iter(|| crc32c(black_box(&data))));
    }
    g.finish();
}

fn bench_budget(c: &mut Criterion) {
    let root = MemoryBudget::root("server", Limit::Bytes(1 << 30));
    let query = root
        .child("queries", Limit::Unlimited)
        .child("q", Limit::Bytes(1 << 28));
    c.bench_function("budget/reserve_release_depth3", |b| {
        b.iter(|| drop(black_box(query.try_reserve(black_box(65_536)))));
    });
    let mut r = query.try_reserve(0).ok();
    c.bench_function("budget/grow_shrink_depth3", |b| {
        b.iter(|| {
            if let Some(r) = r.as_mut() {
                let _ = r.try_grow(black_box(4096));
                r.shrink(4096);
            }
        });
    });
}

fn bench_histogram(c: &mut Criterion) {
    let h = Histogram::new();
    let mut v = 1u64;
    c.bench_function("histogram/record", |b| {
        b.iter(|| {
            v = v.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            h.record(black_box(v >> 40));
        });
    });
}

criterion_group!(benches, bench_crc, bench_budget, bench_histogram);
criterion_main!(benches);
