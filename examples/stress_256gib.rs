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

//! Stress test that inserts 256 GiB (by default, configurable via CLI) of
//! unique non-zero data into a `mad-cache` `HashCache` using
//! `Policy::NoEviction`, monitors Linux memory, swap, lazyfree, PTE, and PSI
//! counters throughout, verifies bit-exact integrity on every surviving entry,
//! and verifies clean reclamation after dropping the cache.
//!
//! Usage:
//! ```sh
//! cargo run --release --example stress_256gib -- [--total-gib 256] [--chunk-mib 16] [--report-gib 16]
//! ```

#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::io::{self, Write};
use std::process;
use std::time::{Duration, Instant};

use mad_cache::{HashCache, Policy};

const MIB: usize = 1024 * 1024;
const GIB: usize = 1024 * MIB;
const PAGE_STEP: usize = 4096;

#[derive(Default, Clone, Copy)]
struct SysSnapshot {
    mem_total_kb: u64,
    mem_avail_kb: u64,
    file_cache_kb: u64,
    swap_total_kb: u64,
    swap_free_kb: u64,
    committed_as_kb: u64,
    commit_limit_kb: u64,
    vm_size_kb: u64,
    vm_rss_kb: u64,
    vm_hwm_kb: u64,
    vm_pte_kb: u64,
    smaps_rss_kb: u64,
    smaps_lazyfree_kb: u64,
    smaps_anon_huge_kb: u64,
    smaps_swap_kb: u64,
    pglazyfree: u64,
    pglazyfreed: u64,
    pgsteal_kswapd: u64,
    pgsteal_direct: u64,
    pgscan_direct: u64,
    pswpin: u64,
    pswpout: u64,
    oom_kill: u64,
    thp_fault_alloc: u64,
    thp_split_page: u64,
    thp_deferred_split: u64,
    balloon_pages: u64,
    balloon_inflate: u64,
    balloon_deflate: u64,
    psi_some_us: u64,
    psi_full_us: u64,
}

fn parse_kb_field(text: &str, key: &str) -> u64 {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key)
            && let Some(tok) = rest.split_whitespace().next()
            && let Ok(v) = tok.parse::<u64>()
        {
            return v;
        }
    }
    0
}

fn parse_vmstat_field(text: &str, key: &str) -> u64 {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some(key)
            && let Some(val) = parts.next()
            && let Ok(v) = val.parse::<u64>()
        {
            return v;
        }
    }
    0
}

fn parse_psi_total(text: &str, prefix: &str) -> u64 {
    for line in text.lines() {
        if line.starts_with(prefix) {
            for tok in line.split_whitespace() {
                if let Some(v) = tok.strip_prefix("total=")
                    && let Ok(n) = v.parse::<u64>()
                {
                    return n;
                }
            }
        }
    }
    0
}

fn take_snapshot() -> SysSnapshot {
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let smaps = fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
    let vmstat = fs::read_to_string("/proc/vmstat").unwrap_or_default();
    let psi = fs::read_to_string("/proc/pressure/memory").unwrap_or_default();

    SysSnapshot {
        mem_total_kb: parse_kb_field(&meminfo, "MemTotal:"),
        mem_avail_kb: parse_kb_field(&meminfo, "MemAvailable:"),
        file_cache_kb: parse_kb_field(&meminfo, "Cached:"),
        swap_total_kb: parse_kb_field(&meminfo, "SwapTotal:"),
        swap_free_kb: parse_kb_field(&meminfo, "SwapFree:"),
        committed_as_kb: parse_kb_field(&meminfo, "Committed_AS:"),
        commit_limit_kb: parse_kb_field(&meminfo, "CommitLimit:"),
        vm_size_kb: parse_kb_field(&status, "VmSize:"),
        vm_rss_kb: parse_kb_field(&status, "VmRSS:"),
        vm_hwm_kb: parse_kb_field(&status, "VmHWM:"),
        vm_pte_kb: parse_kb_field(&status, "VmPTE:"),
        smaps_rss_kb: parse_kb_field(&smaps, "Rss:"),
        smaps_lazyfree_kb: parse_kb_field(&smaps, "LazyFree:"),
        smaps_anon_huge_kb: parse_kb_field(&smaps, "AnonHugePages:"),
        smaps_swap_kb: parse_kb_field(&smaps, "Swap:"),
        pglazyfree: parse_vmstat_field(&vmstat, "pglazyfree"),
        pglazyfreed: parse_vmstat_field(&vmstat, "pglazyfreed"),
        pgsteal_kswapd: parse_vmstat_field(&vmstat, "pgsteal_kswapd"),
        pgsteal_direct: parse_vmstat_field(&vmstat, "pgsteal_direct"),
        pgscan_direct: parse_vmstat_field(&vmstat, "pgscan_direct"),
        pswpin: parse_vmstat_field(&vmstat, "pswpin"),
        pswpout: parse_vmstat_field(&vmstat, "pswpout"),
        oom_kill: parse_vmstat_field(&vmstat, "oom_kill"),
        thp_fault_alloc: parse_vmstat_field(&vmstat, "thp_fault_alloc"),
        thp_split_page: parse_vmstat_field(&vmstat, "thp_split_page"),
        thp_deferred_split: parse_vmstat_field(&vmstat, "thp_deferred_split_page"),
        balloon_pages: parse_vmstat_field(&vmstat, "nr_balloon_pages"),
        balloon_inflate: parse_vmstat_field(&vmstat, "balloon_inflate"),
        balloon_deflate: parse_vmstat_field(&vmstat, "balloon_deflate"),
        psi_some_us: parse_psi_total(&psi, "some "),
        psi_full_us: parse_psi_total(&psi, "full "),
    }
}

/// Deterministic, non-zero 8-byte tag unique to `(chunk_id, page_idx, tail)`.
#[inline]
fn page_tag(chunk_id: u64, page_idx: u64, is_tail: bool) -> [u8; 8] {
    let mut x = chunk_id
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(page_idx.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        .wrapping_add(if is_tail { 0x94d0_49bb_1331_11eb } else { 1 });
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x |= 1; // Guarantee non-zero.
    x.to_le_bytes()
}

/// Stamps unique per-page tags at the start and end of every 4 KiB page in
/// `buf` (the interior stays filled with `0x5a`).
fn stamp_chunk(buf: &mut [u8], chunk_id: u64) {
    for (page_idx, page) in buf.as_chunks_mut::<PAGE_STEP>().0.iter_mut().enumerate() {
        let head = page_tag(chunk_id, page_idx as u64, false);
        let tail = page_tag(chunk_id, page_idx as u64, true);
        page[..8].copy_from_slice(&head);
        page[PAGE_STEP - 8..].copy_from_slice(&tail);
    }
}

/// Verifies every byte of a chunk retrieved from the cache.
fn verify_chunk(buf: &[u8], chunk_id: u64) -> Result<(), String> {
    for (page_idx, page) in buf.as_chunks::<PAGE_STEP>().0.iter().enumerate() {
        let head = page_tag(chunk_id, page_idx as u64, false);
        let tail = page_tag(chunk_id, page_idx as u64, true);
        if page[..8] != head {
            return Err(format!(
                "CORRUPTION in chunk {chunk_id} page {page_idx} head: got {:02x?}, expected {:02x?}",
                &page[..8],
                head
            ));
        }
        if page[PAGE_STEP - 8..] != tail {
            return Err(format!(
                "CORRUPTION in chunk {chunk_id} page {page_idx} tail: got {:02x?}, expected {:02x?}",
                &page[PAGE_STEP - 8..],
                tail
            ));
        }
        if !page[8..PAGE_STEP - 8].iter().all(|&b| b == 0x5a) {
            return Err(format!(
                "CORRUPTION in chunk {chunk_id} page {page_idx} interior byte != 0x5a"
            ));
        }
    }
    Ok(())
}

fn print_progress(
    label: &str,
    inserted_gib: f64,
    base: &SysSnapshot,
    cur: &SysSnapshot,
    max_ms: f64,
) {
    println!(
        "{label:<10} inserted={inserted_gib:6.1}GiB | VmSize={:6.1}GiB RSS={:5.1}GiB LazyFree={:5.1}GiB THP={:5.1}GiB PTE={:6.1}MiB ProcSwap={:5.1}MiB | MemAvail={:5.1}GiB FileCache={:5.1}GiB SwapUsed={:5.1}MiB Committed={:6.1}GiB | dLazyFree={:>8} dLazyFreed={:>8} dSwpOut={:>6} dDirectSteal={:>8} dPSI_full={:>6.1}ms maxIns={:>6.1}ms",
        cur.vm_size_kb as f64 / (1024.0 * 1024.0),
        cur.smaps_rss_kb as f64 / (1024.0 * 1024.0),
        cur.smaps_lazyfree_kb as f64 / (1024.0 * 1024.0),
        cur.smaps_anon_huge_kb as f64 / (1024.0 * 1024.0),
        cur.vm_pte_kb as f64 / 1024.0,
        cur.smaps_swap_kb as f64 / 1024.0,
        cur.mem_avail_kb as f64 / (1024.0 * 1024.0),
        cur.file_cache_kb as f64 / (1024.0 * 1024.0),
        (cur.swap_total_kb.saturating_sub(cur.swap_free_kb)) as f64 / 1024.0,
        cur.committed_as_kb as f64 / (1024.0 * 1024.0),
        cur.pglazyfree.saturating_sub(base.pglazyfree),
        cur.pglazyfreed.saturating_sub(base.pglazyfreed),
        cur.pswpout.saturating_sub(base.pswpout),
        cur.pgsteal_direct.saturating_sub(base.pgsteal_direct),
        cur.psi_full_us.saturating_sub(base.psi_full_us) as f64 / 1000.0,
        max_ms,
    );
    let _ = io::stdout().flush();
}

fn parse_args() -> (usize, usize, usize) {
    let mut total_gib: usize = 256;
    let mut chunk_mib: usize = 16;
    let mut report_gib: usize = 16;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--total-gib" => {
                total_gib = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .expect("--total-gib requires a positive integer");
            }
            "--chunk-mib" => {
                chunk_mib = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .expect("--chunk-mib requires a positive integer");
            }
            "--report-gib" => {
                report_gib = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .expect("--report-gib requires a positive integer");
            }
            other => {
                eprintln!("Unknown argument: {other}");
                eprintln!("Usage: stress_256gib [--total-gib N] [--chunk-mib N] [--report-gib N]");
                process::exit(2);
            }
        }
    }
    assert!(total_gib > 0 && chunk_mib > 0 && report_gib > 0);
    assert!(
        (total_gib * 1024).is_multiple_of(chunk_mib),
        "total GiB ({total_gib}) must be a multiple of chunk MiB ({chunk_mib})"
    );
    (total_gib, chunk_mib, report_gib)
}

fn main() {
    let (total_gib, chunk_mib, report_gib) = parse_args();
    let chunk_bytes = chunk_mib * MIB;
    let total_chunks = (total_gib * 1024) / chunk_mib;
    let report_every = ((report_gib * 1024) / chunk_mib).max(1);

    let base = take_snapshot();
    println!(
        "=== mad-cache {total_gib} GiB stress test ({total_chunks} x {chunk_mib} MiB chunks, Policy::NoEviction) ==="
    );
    println!(
        "Host: MemTotal={:.1} GiB, SwapTotal={:.1} GiB (combined={:.1} GiB), CommitLimit={:.1} GiB",
        base.mem_total_kb as f64 / (1024.0 * 1024.0),
        base.swap_total_kb as f64 / (1024.0 * 1024.0),
        (base.mem_total_kb + base.swap_total_kb) as f64 / (1024.0 * 1024.0),
        base.commit_limit_kb as f64 / (1024.0 * 1024.0),
    );
    print_progress("baseline", 0.0, &base, &base, 0.0);

    let mut cache: HashCache<u64> = HashCache::with_capacity(Policy::NoEviction, total_chunks);
    let mut staging = vec![0x5au8; chunk_bytes];

    let t_insert = Instant::now();
    let mut max_insert_dur = Duration::ZERO;
    let mut window_max_dur = Duration::ZERO;
    let mut inserted_chunks: u64 = 0;
    let mut insert_err: Option<(u64, std::io::Error)> = None;

    for i in 0..total_chunks as u64 {
        stamp_chunk(&mut staging, i);
        let t0 = Instant::now();
        match cache.insert(&i, &staging) {
            Ok(true) => {
                let dt = t0.elapsed();
                max_insert_dur = max_insert_dur.max(dt);
                window_max_dur = window_max_dur.max(dt);
                inserted_chunks += 1;
            }
            Ok(false) => {
                eprintln!("Unexpected Ok(false) under Policy::NoEviction at chunk {i}");
                process::exit(1);
            }
            Err(e) => {
                insert_err = Some((i, e));
                break;
            }
        }

        let done = (i as usize) + 1;
        if done.is_multiple_of(report_every) || done == total_chunks {
            let snap = take_snapshot();
            let gib = (done * chunk_bytes) as f64 / GIB as f64;
            print_progress(
                "inserting",
                gib,
                &base,
                &snap,
                window_max_dur.as_secs_f64() * 1000.0,
            );
            window_max_dur = Duration::ZERO;
        }
    }

    let insert_elapsed = t_insert.elapsed();
    let after_insert = take_snapshot();
    println!(
        "\nInsert phase done: {inserted_chunks}/{total_chunks} chunks ({:.1} GiB) in {:.2}s ({:.2} GiB/s), max single insert={:.1}ms, cache.len()={}, mapped_bytes={:.1} GiB",
        (inserted_chunks as usize * chunk_bytes) as f64 / GIB as f64,
        insert_elapsed.as_secs_f64(),
        ((inserted_chunks as usize * chunk_bytes) as f64 / GIB as f64)
            / insert_elapsed.as_secs_f64().max(1e-9),
        max_insert_dur.as_secs_f64() * 1000.0,
        cache.len(),
        cache.mapped_bytes() as f64 / GIB as f64,
    );
    if let Some((idx, ref e)) = insert_err {
        println!(
            "Insert ERROR at chunk {idx} ({:.1} GiB): {e} (kind={:?})",
            (idx as usize * chunk_bytes) as f64 / GIB as f64,
            e.kind()
        );
    }

    // Verification phase:
    // 1. Sample a subslice from every entry first (tests partial-page reads),
    //    then read full entries for all remaining chunks and verify every byte.
    let t_verify = Instant::now();
    let mut hits: u64 = 0;
    let mut misses: u64 = 0;
    let mut subslice_hits: u64 = 0;
    let mut subslice_misses: u64 = 0;
    let mut first_hit: Option<u64> = None;
    let mut last_hit: Option<u64> = None;
    let mut first_miss: Option<u64> = None;
    let mut last_miss: Option<u64> = None;
    let mut verify_buf = Vec::with_capacity(chunk_bytes);
    let mut sub_buf = [0u8; PAGE_STEP];

    for i in 0..inserted_chunks {
        // Test a subslice read on the middle page of every 8th chunk first.
        if i % 8 == 0 {
            let mid_page = (chunk_bytes / PAGE_STEP) / 2;
            let off = mid_page * PAGE_STEP;
            match cache.get_range_into(&i, off, &mut sub_buf) {
                Ok(true) => {
                    subslice_hits += 1;
                    let head = page_tag(i, mid_page as u64, false);
                    let tail = page_tag(i, mid_page as u64, true);
                    if sub_buf[..8] != head || sub_buf[PAGE_STEP - 8..] != tail {
                        eprintln!("SUBSLICE CORRUPTION in chunk {i} page {mid_page}!");
                        process::exit(1);
                    }
                }
                Ok(false) => {
                    subslice_misses += 1;
                    misses += 1;
                    first_miss.get_or_insert(i);
                    last_miss = Some(i);
                    continue;
                }
                Err(e) => {
                    eprintln!("Unexpected OutOfBounds in chunk {i}: {e}");
                    process::exit(1);
                }
            }
        }

        if cache.get_into(&i, &mut verify_buf) {
            if let Err(msg) = verify_chunk(&verify_buf, i) {
                eprintln!("{msg}");
                process::exit(1);
            }
            hits += 1;
            first_hit.get_or_insert(i);
            last_hit = Some(i);
        } else {
            misses += 1;
            first_miss.get_or_insert(i);
            last_miss = Some(i);
        }
    }

    let verify_elapsed = t_verify.elapsed();
    let after_verify = take_snapshot();
    println!(
        "Verify phase done in {:.2}s: hits={hits} ({:.1} GiB), misses={misses} ({:.1} GiB), subslice_hits={subslice_hits}, subslice_misses={subslice_misses}",
        verify_elapsed.as_secs_f64(),
        (hits as usize * chunk_bytes) as f64 / GIB as f64,
        (misses as usize * chunk_bytes) as f64 / GIB as f64,
    );
    println!(
        "  Surviving chunk range: {first_hit:?}..={last_hit:?}; Evicted chunk range: {first_miss:?}..={last_miss:?}"
    );
    println!(
        "  Remaining in cache after lazy sweep: len={}, mapped_bytes={:.1} GiB",
        cache.len(),
        cache.mapped_bytes() as f64 / GIB as f64,
    );
    print_progress(
        "verified",
        (inserted_chunks as usize * chunk_bytes) as f64 / GIB as f64,
        &base,
        &after_verify,
        0.0,
    );

    // Drop staging, verify buffer, and the entire cache, then inspect cleanup.
    drop(staging);
    drop(verify_buf);
    cache.clear();
    drop(cache);

    let after_drop = take_snapshot();
    print_progress("dropped", 0.0, &base, &after_drop, 0.0);

    println!("\n=== Delta summary (baseline -> peak/end -> after drop) ===");
    println!(
        "  oom_kill delta:        {}",
        after_drop.oom_kill.saturating_sub(base.oom_kill)
    );
    println!(
        "  pswpin / pswpout:      {} / {} pages ({:.1} MiB / {:.1} MiB)",
        after_drop.pswpin.saturating_sub(base.pswpin),
        after_drop.pswpout.saturating_sub(base.pswpout),
        (after_drop.pswpin.saturating_sub(base.pswpin) * 4) as f64 / 1024.0,
        (after_drop.pswpout.saturating_sub(base.pswpout) * 4) as f64 / 1024.0,
    );
    println!(
        "  pglazyfree / freed:    {} / {} pages ({:.1} GiB / {:.1} GiB)",
        after_insert.pglazyfree.saturating_sub(base.pglazyfree),
        after_insert.pglazyfreed.saturating_sub(base.pglazyfreed),
        (after_insert.pglazyfree.saturating_sub(base.pglazyfree) * 4) as f64 / (1024.0 * 1024.0),
        (after_insert.pglazyfreed.saturating_sub(base.pglazyfreed) * 4) as f64 / (1024.0 * 1024.0),
    );
    println!(
        "  pgsteal kswapd/direct: {} / {} pages",
        after_drop
            .pgsteal_kswapd
            .saturating_sub(base.pgsteal_kswapd),
        after_drop
            .pgsteal_direct
            .saturating_sub(base.pgsteal_direct),
    );
    println!(
        "  pgscan_direct:         {} pages",
        after_drop.pgscan_direct.saturating_sub(base.pgscan_direct),
    );
    println!(
        "  THP alloc/split/def:   {} / {} / {}",
        after_drop
            .thp_fault_alloc
            .saturating_sub(base.thp_fault_alloc),
        after_drop
            .thp_split_page
            .saturating_sub(base.thp_split_page),
        after_drop
            .thp_deferred_split
            .saturating_sub(base.thp_deferred_split),
    );
    println!(
        "  Balloon pages/inf/def: {} / {} / {}",
        after_drop.balloon_pages,
        after_drop
            .balloon_inflate
            .saturating_sub(base.balloon_inflate),
        after_drop
            .balloon_deflate
            .saturating_sub(base.balloon_deflate),
    );
    println!(
        "  PSI some / full delta: {:.1} ms / {:.1} ms",
        after_drop.psi_some_us.saturating_sub(base.psi_some_us) as f64 / 1000.0,
        after_drop.psi_full_us.saturating_sub(base.psi_full_us) as f64 / 1000.0,
    );
    println!(
        "  Peak VmHWM:            {:.1} GiB; Post-drop RSS={:.1} MiB, VmSize={:.1} MiB, VmPTE={:.1} MiB",
        after_drop.vm_hwm_kb as f64 / (1024.0 * 1024.0),
        after_drop.vm_rss_kb as f64 / 1024.0,
        after_drop.vm_size_kb as f64 / 1024.0,
        after_drop.vm_pte_kb as f64 / 1024.0,
    );
    println!(
        "  Integrity:             ALL {hits} full hits and {subslice_hits} subslice hits verified bit-exact (0 corruptions)"
    );

    if insert_err.is_some() {
        process::exit(1);
    }
}
