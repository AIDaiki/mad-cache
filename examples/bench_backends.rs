// Copyright (C) 2026 Igor Pavlychev
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Head-to-head benchmark for all discardable-memory backends available on the
//! current operating system.
//!
//! On macOS this runs `macos::madvise` (`MADV_FREE_REUSABLE`) and
//! `macos::mach` (`mach_vm_purgable_control`) back-to-back in a single binary
//! to help decide which should be the default feature.
//!
//! Usage:
//! ```sh
//! cargo run --release --example bench_backends -- [--quick]
//! ```

#![forbid(unsafe_code)]

use std::collections::hash_map::RandomState;
use std::env;
use std::hint::black_box;
use std::time::{Duration, Instant};

use mad_cache::generic::HashCache;
use mad_cache::{Backend, Policy};

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

struct BenchCase {
    name: &'static str,
    slice_bytes: usize,
    entries: usize,
    full_reads: usize,
    sub_bytes: usize,
    sub_reads: usize,
}

fn cases(quick: bool) -> Vec<BenchCase> {
    if quick {
        vec![
            BenchCase {
                name: "4 KiB",
                slice_bytes: 4 * KIB,
                entries: 64,
                full_reads: 512,
                sub_bytes: 4 * KIB,
                sub_reads: 512,
            },
            BenchCase {
                name: "1 MiB",
                slice_bytes: MIB,
                entries: 16,
                full_reads: 32,
                sub_bytes: 4 * KIB,
                sub_reads: 512,
            },
        ]
    } else {
        vec![
            BenchCase {
                name: "4 KiB",
                slice_bytes: 4 * KIB,
                entries: 1024,
                full_reads: 20_000,
                sub_bytes: 4 * KIB,
                sub_reads: 20_000,
            },
            BenchCase {
                name: "64 KiB",
                slice_bytes: 64 * KIB,
                entries: 512,
                full_reads: 8_000,
                sub_bytes: 4 * KIB,
                sub_reads: 20_000,
            },
            BenchCase {
                name: "1 MiB",
                slice_bytes: MIB,
                entries: 128,
                full_reads: 1_024,
                sub_bytes: 4 * KIB,
                sub_reads: 20_000,
            },
            BenchCase {
                name: "16 MiB",
                slice_bytes: 16 * MIB,
                entries: 32,
                full_reads: 128,
                sub_bytes: 64 * KIB,
                sub_reads: 8_000,
            },
        ]
    }
}

fn gib_per_sec(bytes: usize, dur: Duration) -> f64 {
    let secs = dur.as_secs_f64().max(1e-9);
    (bytes as f64) / (1024.0 * 1024.0 * 1024.0) / secs
}

fn us_per_op(ops: usize, dur: Duration) -> f64 {
    (dur.as_secs_f64() * 1_000_000.0) / (ops.max(1) as f64)
}

fn bench_backend<B: Backend>(label: &str, cases: &[BenchCase]) {
    println!("\n=== Backend: {label} ===");
    println!(
        "{:<8} | {:>20} | {:>20} | {:>20} | {:>22}",
        "Size", "Insert (non-zero)", "Insert (all-zero)", "Full read (get_into)", "Subslice read"
    );
    println!("{}", "-".repeat(102));

    for c in cases {
        let nonzero: Vec<u8> = (0..c.slice_bytes).map(|i| ((i % 251) + 1) as u8).collect();
        let zeros = vec![0u8; c.slice_bytes];

        // 1. Insert non-zero slices.
        let mut cache: HashCache<usize, RandomState, B> =
            HashCache::with_capacity(Policy::NoEviction, c.entries);
        let t0 = Instant::now();
        for i in 0..c.entries {
            assert!(cache.insert(i, black_box(&nonzero)).unwrap());
        }
        let d_ins = t0.elapsed();

        // 2. Full-slice reads (`get_into` reusing buffer).
        // Do not panic if the OS legitimately reclaims volatile entries under
        // memory pressure; report any purges and measure throughput on hits.
        let mut full_buf = Vec::with_capacity(c.slice_bytes);
        let mut full_hits = 0usize;
        let mut full_misses = 0usize;
        let t0 = Instant::now();
        for r in 0..c.full_reads {
            let key = r % c.entries;
            if cache.get_into(&key, &mut full_buf) {
                full_hits += 1;
                black_box(full_buf.as_slice());
            } else {
                full_misses += 1;
            }
        }
        let d_full = t0.elapsed();

        // Refill any entries purged during the insert/full-read phases before
        // measuring subslice reads.
        if cache.len() < c.entries {
            for i in 0..c.entries {
                if !cache.contains_key(&i) {
                    let _ = cache.insert(i, black_box(&nonzero));
                }
            }
        }

        // 3. Subslice reads (`get_range_into` into fixed buffer).
        let mut sub_buf = vec![0u8; c.sub_bytes];
        let max_off = c.slice_bytes - c.sub_bytes;
        let mut sub_hits = 0usize;
        let mut sub_misses = 0usize;
        let t0 = Instant::now();
        for r in 0..c.sub_reads {
            let key = r % c.entries;
            let off = if max_off == 0 {
                0
            } else {
                (r.wrapping_mul(4096)) % (max_off + 1)
            };
            match cache.get_range_into(&key, off, &mut sub_buf) {
                Ok(true) => {
                    sub_hits += 1;
                    black_box(sub_buf.as_slice());
                }
                Ok(false) => {
                    sub_misses += 1;
                }
                Err(e) => panic!("unexpected OutOfBounds: {e}"),
            }
        }
        let d_sub = t0.elapsed();
        drop(cache);

        // 4. Insert all-zero slices (measures zero-page fast path vs copy).
        let mut zero_cache: HashCache<usize, RandomState, B> =
            HashCache::with_capacity(Policy::NoEviction, c.entries);
        let t0 = Instant::now();
        for i in 0..c.entries {
            assert!(zero_cache.insert(i, black_box(&zeros)).unwrap());
        }
        let d_zero = t0.elapsed();
        drop(zero_cache);

        let purge_note = if full_misses > 0 || sub_misses > 0 {
            format!(
                "  [OS purged: full={full_misses}/{}, sub={sub_misses}/{}]",
                c.full_reads, c.sub_reads
            )
        } else {
            String::new()
        };

        println!(
            "{:<8} | {:6.2} GiB/s ({:7.1}us) | {:6.2} GiB/s ({:7.1}us) | {:6.2} GiB/s ({:7.1}us) | {:3}K {:6.2}us ({:5.2}G/s){purge_note}",
            c.name,
            gib_per_sec(c.entries * c.slice_bytes, d_ins),
            us_per_op(c.entries, d_ins),
            gib_per_sec(c.entries * c.slice_bytes, d_zero),
            us_per_op(c.entries, d_zero),
            gib_per_sec(full_hits * c.slice_bytes, d_full),
            us_per_op(full_hits, d_full),
            c.sub_bytes / KIB,
            us_per_op(sub_hits, d_sub),
            gib_per_sec(sub_hits * c.sub_bytes, d_sub),
        );
    }
}

fn main() {
    let quick = env::args().skip(1).any(|a| a == "--quick");
    let cases = cases(quick);

    #[cfg(any(target_os = "linux", target_os = "android"))]
    bench_backend::<mad_cache::linux::madvise::Backend>("linux::madvise (MADV_FREE)", &cases);

    #[cfg(target_os = "macos")]
    {
        bench_backend::<mad_cache::macos::madvise::Backend>(
            "macos::madvise (MADV_FREE_REUSABLE)",
            &cases,
        );
        bench_backend::<mad_cache::macos::mach::Backend>(
            "macos::mach (mach_vm_purgable_control)",
            &cases,
        );
    }
}
