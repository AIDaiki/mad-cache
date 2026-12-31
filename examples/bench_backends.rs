// Copyright (C) 2026 The Android Open Source Project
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
//! Runs a warmup pass followed by `N` interleaved measured rounds (default 15,
//! configurable with `--rounds N`), alternating backend order on each round to
//! reduce CPU frequency/thermal bias, and reports best (fastest) and median
//! measurements plus a direct speedup summary on multi-backend platforms.
//!
//! Usage:
//! ```sh
//! cargo run --release --example bench_backends -- [--rounds 15] [--quick]
//! ```

#![forbid(unsafe_code)]

use std::collections::hash_map::RandomState;
use std::env;
use std::hint::black_box;
use std::io::{self, Write};
use std::process;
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

#[derive(Default)]
struct MetricSamples {
    /// Per-round durations (in seconds per single operation) from clean runs.
    secs_per_op: Vec<f64>,
    /// Total OS purges observed across all rounds for this metric.
    purges: usize,
}

impl MetricSamples {
    fn record(&mut self, dur: Duration, ops: usize, purges: usize) {
        self.purges += purges;
        // Only include clean (zero-purge) rounds when possible so OS misses do
        // not distort timing.
        if purges == 0 && ops > 0 {
            self.secs_per_op.push(dur.as_secs_f64() / ops as f64);
        }
    }

    fn best_secs(&self) -> f64 {
        self.secs_per_op
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min)
    }

    fn median_secs(&self) -> f64 {
        if self.secs_per_op.is_empty() {
            return f64::INFINITY;
        }
        let mut sorted = self.secs_per_op.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let mid = sorted.len() / 2;
        if sorted.len().is_multiple_of(2) {
            0.5 * (sorted[mid - 1] + sorted[mid])
        } else {
            sorted[mid]
        }
    }
}

#[derive(Default)]
struct CaseStats {
    insert_nonzero: MetricSamples,
    insert_zero: MetricSamples,
    full_read: MetricSamples,
    sub_read: MetricSamples,
}

struct BackendResults {
    label: &'static str,
    per_case: Vec<CaseStats>,
}

impl BackendResults {
    fn new(label: &'static str, num_cases: usize) -> Self {
        Self {
            label,
            per_case: (0..num_cases).map(|_| CaseStats::default()).collect(),
        }
    }
}

fn run_one_round<B: Backend>(
    c: &BenchCase,
    nonzero: &[u8],
    zeros: &[u8],
    stats: Option<&mut CaseStats>,
) {
    // 1. Insert non-zero slices.
    let mut cache: HashCache<usize, RandomState, B> =
        HashCache::with_capacity(Policy::NoEviction, c.entries);
    let t0 = Instant::now();
    for i in 0..c.entries {
        assert!(cache.insert(&i, black_box(nonzero)).unwrap());
    }
    let d_ins = t0.elapsed();

    // 2. Full-slice reads (`get_into` reusing buffer).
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

    // Refill any purged entries before subslice reads.
    if cache.len() < c.entries {
        for i in 0..c.entries {
            if !cache.contains_key(&i) {
                let _ = cache.insert(&i, black_box(nonzero));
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

    // 4. Insert all-zero slices.
    let mut zero_cache: HashCache<usize, RandomState, B> =
        HashCache::with_capacity(Policy::NoEviction, c.entries);
    let t0 = Instant::now();
    for i in 0..c.entries {
        assert!(zero_cache.insert(&i, black_box(zeros)).unwrap());
    }
    let d_zero = t0.elapsed();
    drop(zero_cache);

    if let Some(st) = stats {
        st.insert_nonzero.record(d_ins, c.entries, 0);
        st.insert_zero.record(d_zero, c.entries, 0);
        st.full_read.record(d_full, full_hits, full_misses);
        st.sub_read.record(d_sub, sub_hits, sub_misses);
    }
}

fn format_throughput(bytes: usize, secs_per_op: f64) -> String {
    if !secs_per_op.is_finite() || secs_per_op <= 0.0 {
        return "       N/A          ".to_string();
    }
    let gib_s = (bytes as f64) / (1024.0 * 1024.0 * 1024.0) / secs_per_op;
    let us = secs_per_op * 1_000_000.0;
    format!("{gib_s:6.2} GiB/s ({us:7.1}us)")
}

fn format_sub(sub_bytes: usize, secs_per_op: f64) -> String {
    if !secs_per_op.is_finite() || secs_per_op <= 0.0 {
        return "         N/A          ".to_string();
    }
    let gib_s = (sub_bytes as f64) / (1024.0 * 1024.0 * 1024.0) / secs_per_op;
    let us = secs_per_op * 1_000_000.0;
    format!("{:3}K {us:6.2}us ({gib_s:5.2}G/s)", sub_bytes / KIB)
}

fn print_table(res: &BackendResults, cases: &[BenchCase], rounds: usize, use_median: bool) {
    let stat_name = if use_median {
        format!("median of {rounds}")
    } else {
        format!("best of {rounds}")
    };
    println!("\n=== Backend: {} ({stat_name}) ===", res.label);
    println!(
        "{:<8} | {:>24} | {:>24} | {:>24} | {:>24}",
        "Size", "Insert (non-zero)", "Insert (all-zero)", "Full read (get_into)", "Subslice read"
    );
    println!("{}", "-".repeat(116));

    for (c, st) in cases.iter().zip(&res.per_case) {
        let pick = |m: &MetricSamples| {
            if use_median {
                m.median_secs()
            } else {
                m.best_secs()
            }
        };
        let purge_note = if st.full_read.purges > 0 || st.sub_read.purges > 0 {
            format!(
                "  [purged: full={}, sub={}]",
                st.full_read.purges, st.sub_read.purges
            )
        } else {
            String::new()
        };
        println!(
            "{:<8} | {} | {} | {} | {}{purge_note}",
            c.name,
            format_throughput(c.slice_bytes, pick(&st.insert_nonzero)),
            format_throughput(c.slice_bytes, pick(&st.insert_zero)),
            format_throughput(c.slice_bytes, pick(&st.full_read)),
            format_sub(c.sub_bytes, pick(&st.sub_read)),
        );
    }
}

#[cfg(any(target_os = "macos", windows))]
fn print_comparison(
    base: &BackendResults,
    other: &BackendResults,
    cases: &[BenchCase],
    rounds: usize,
) {
    println!(
        "\n=== Speedup ratio (best of {rounds}): {} vs {} (>1.00x = {} faster) ===",
        other.label, base.label, other.label
    );
    println!(
        "{:<8} | {:>18} | {:>18} | {:>20} | {:>16}",
        "Size", "Insert (non-zero)", "Insert (all-zero)", "Full read (get_into)", "Subslice read"
    );
    println!("{}", "-".repeat(92));

    let ratio = |b: &MetricSamples, o: &MetricSamples| -> String {
        let bs = b.best_secs();
        let os = o.best_secs();
        if bs.is_finite() && os.is_finite() && os > 0.0 {
            format!("{:6.2}x", bs / os)
        } else {
            "   N/A".to_string()
        }
    };

    for ((c, bs), os) in cases.iter().zip(&base.per_case).zip(&other.per_case) {
        println!(
            "{:<8} | {:>18} | {:>18} | {:>20} | {:>16}",
            c.name,
            ratio(&bs.insert_nonzero, &os.insert_nonzero),
            ratio(&bs.insert_zero, &os.insert_zero),
            ratio(&bs.full_read, &os.full_read),
            ratio(&bs.sub_read, &os.sub_read),
        );
    }
}

fn parse_args() -> (usize, bool) {
    let mut rounds: Option<usize> = None;
    let mut quick = false;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--rounds" => {
                let n: usize = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .expect("--rounds requires a positive integer");
                assert!(n > 0, "--rounds must be >= 1");
                rounds = Some(n);
            }
            "--quick" => quick = true,
            other => {
                eprintln!("Unknown argument: {other}");
                eprintln!("Usage: bench_backends [--rounds N] [--quick]");
                process::exit(2);
            }
        }
    }
    let rounds = rounds.unwrap_or(if quick { 3 } else { 15 });
    (rounds, quick)
}

fn main() {
    let (rounds, quick) = parse_args();
    let cases = cases(quick);
    let payloads: Vec<(Vec<u8>, Vec<u8>)> = cases
        .iter()
        .map(|c| {
            let nonzero: Vec<u8> = (0..c.slice_bytes).map(|i| ((i % 251) + 1) as u8).collect();
            let zeros = vec![0u8; c.slice_bytes];
            (nonzero, zeros)
        })
        .collect();

    println!(
        "Running {} warmup + {rounds} interleaved measured rounds per size...",
        1
    );
    let _ = io::stdout().flush();

    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut res = BackendResults::new("linux::madvise (MADV_FREE)", cases.len());
        for (idx, (c, (nz, z))) in cases.iter().zip(&payloads).enumerate() {
            run_one_round::<mad_cache::linux::madvise::Backend>(c, nz, z, None);
            for _ in 0..rounds {
                run_one_round::<mad_cache::linux::madvise::Backend>(
                    c,
                    nz,
                    z,
                    Some(&mut res.per_case[idx]),
                );
            }
        }
        print_table(&res, &cases, rounds, false);
        print_table(&res, &cases, rounds, true);
    }

    #[cfg(target_os = "macos")]
    {
        let mut madv = BackendResults::new("macos::madvise (MADV_FREE_REUSABLE)", cases.len());
        let mut mach = BackendResults::new("macos::mach (mach_vm_purgable_control)", cases.len());

        for (idx, (c, (nz, z))) in cases.iter().zip(&payloads).enumerate() {
            // Unmeasured warmup for both backends.
            run_one_round::<mad_cache::macos::madvise::Backend>(c, nz, z, None);
            run_one_round::<mad_cache::macos::mach::Backend>(c, nz, z, None);

            // Alternate execution order across rounds to cancel thermal/turbo drift.
            for r in 0..rounds {
                if r.is_multiple_of(2) {
                    run_one_round::<mad_cache::macos::madvise::Backend>(
                        c,
                        nz,
                        z,
                        Some(&mut madv.per_case[idx]),
                    );
                    run_one_round::<mad_cache::macos::mach::Backend>(
                        c,
                        nz,
                        z,
                        Some(&mut mach.per_case[idx]),
                    );
                } else {
                    run_one_round::<mad_cache::macos::mach::Backend>(
                        c,
                        nz,
                        z,
                        Some(&mut mach.per_case[idx]),
                    );
                    run_one_round::<mad_cache::macos::madvise::Backend>(
                        c,
                        nz,
                        z,
                        Some(&mut madv.per_case[idx]),
                    );
                }
            }
        }

        print_table(&madv, &cases, rounds, false);
        print_table(&mach, &cases, rounds, false);
        print_comparison(&madv, &mach, &cases, rounds);
        print_table(&madv, &cases, rounds, true);
        print_table(&mach, &cases, rounds, true);
    }

    #[cfg(windows)]
    {
        let mut reset =
            BackendResults::new("windows::mem_reset (VirtualAlloc MEM_RESET)", cases.len());
        let mut offer = BackendResults::new("windows::offer (OfferVirtualMemory)", cases.len());

        for (idx, (c, (nz, z))) in cases.iter().zip(&payloads).enumerate() {
            // Unmeasured warmup for both backends.
            run_one_round::<mad_cache::windows::mem_reset::Backend>(c, nz, z, None);
            run_one_round::<mad_cache::windows::offer::Backend>(c, nz, z, None);

            // Alternate execution order across rounds to cancel thermal/turbo drift.
            for r in 0..rounds {
                if r.is_multiple_of(2) {
                    run_one_round::<mad_cache::windows::mem_reset::Backend>(
                        c,
                        nz,
                        z,
                        Some(&mut reset.per_case[idx]),
                    );
                    run_one_round::<mad_cache::windows::offer::Backend>(
                        c,
                        nz,
                        z,
                        Some(&mut offer.per_case[idx]),
                    );
                } else {
                    run_one_round::<mad_cache::windows::offer::Backend>(
                        c,
                        nz,
                        z,
                        Some(&mut offer.per_case[idx]),
                    );
                    run_one_round::<mad_cache::windows::mem_reset::Backend>(
                        c,
                        nz,
                        z,
                        Some(&mut reset.per_case[idx]),
                    );
                }
            }
        }

        print_table(&reset, &cases, rounds, false);
        print_table(&offer, &cases, rounds, false);
        print_comparison(&reset, &offer, &cases, rounds);
        print_table(&reset, &cases, rounds, true);
        print_table(&offer, &cases, rounds, true);
    }
}
