# 256 GiB Oversubscription Stress Test (Linux)

Experiment behind decision D10 in [../ideas.md](../ideas.md), conducted on
2026-12-23 using [../../examples/stress_256gib.rs](../../examples/stress_256gib.rs)
to test inserting 256 GiB — exceeding the host's combined physical RAM and swap
— into a `mad-cache` `HashCache` configured with `Policy::NoEviction`.

## Verdict

**Supported on default Linux (`vm.overcommit_memory = 0`), but not advised
unbounded (`Policy::NoEviction`) for large or unbounded key spaces.**

The cache functions safely past combined RAM + swap with zero data corruption,
zero OOM kills, and zero swap-out of cached `MADV_FREE` pages. However,
unbounded `Policy::NoEviction` retains unreclaimed kernel page tables
(~2.0 MiB/GiB), normal-memory sentinel arrays (~0.5 MiB/GiB at 4 KiB pages),
and VMAs until stale entries are read or removed; it also fails with `ENOMEM`
under strict overcommit (`vm.overcommit_memory = 2`), displaces host disk page
cache, and can trigger modest indirect swap-out of other idle processes'
anonymous pages. Production callers with unbounded key spaces should bound the
cache with `Policy::Sieve(Limits)` or `Policy::Lru(Limits)`.

## Host configuration

* **Kernel:** Linux `7.3.3-1rodete1-amd64` (x86_64), 4 KiB pages
* **Memory:** `MemTotal = 94.3 GiB` (`98,867,976 kB`), `MemAvailable = 82.3 GiB`
  (with `Cached = 75.0 GiB` clean file cache at baseline)
* **Swap:** `SwapTotal = 93.2 GiB` (`/dev/dm-2`), `42.6 MiB` used at baseline
  (combined RAM + swap = `187.5 GiB`)
* **VM settings:** `vm.overcommit_memory = 0`, `vm.overcommit_ratio = 50`
  (`CommitLimit = 140.4 GiB`, baseline `Committed_AS = 22.6 GiB`),
  `vm.swappiness = 60`, `vm.max_map_count = 4,194,304`, MGLRU enabled
  (`0x0007`), THP `[always]` (`defrag = [madvise]`), `nr_balloon_pages = 0`
* **OOM monitor:** `systemd-oomd` active (monitoring `user@19581.service` at
  50% memory PSI for 20 s and system swap at 90%); process executed in an
  isolated `systemd-run --user --scope` with no cgroup `memory.max` limit

## Workload

```sh
cargo build --release --example stress_256gib
systemd-run --user --scope --quiet -- \
  ./target/release/examples/stress_256gib --total-gib 256 --chunk-mib 16 --report-gib 16
```

* Inserts `16,384 × 16 MiB` chunks (`256.0 GiB`) under `Policy::NoEviction`.
  Every 4 KiB page carries unique non-zero head/tail tags identifying
  `(chunk_id, page_idx)` and `0x5a` interior bytes.
* Reads back every entry afterward (plus a middle-page `get_range_into`
  subslice read on every 8th chunk) and verifies every byte of every hit.
* Clears and drops the cache and checks post-drop kernel accounting.

## Measured results

| Phase | Inserted | `VmSize` | Process `RSS` | `LazyFree` | `VmPTE` | Proc Swap | `MemAvail` | `FileCache` | Host Swap | `Committed_AS` | `dLazyFreed` | `dSwpOut` | Max insert |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| baseline | 0.0 GiB | 0.0 GiB | 0.0 GiB | 0.0 GiB | 0.0 MiB | 0.0 MiB | 82.3 GiB | 75.0 GiB | 42.6 MiB | 22.6 GiB | 0 | 0 | 0.0 ms |
| inserting | 32.0 GiB | 32.0 GiB | 32.0 GiB | 32.0 GiB | 64.2 MiB | 0.0 MiB | 82.3 GiB | 44.8 GiB | 42.7 MiB | 54.6 GiB | 1,024 | 46 | 98.1 ms |
| inserting | 64.0 GiB | 64.1 GiB | 64.0 GiB | 64.0 GiB | 128.4 MiB | 0.0 MiB | 82.3 GiB | 15.1 GiB | 42.7 MiB | 86.8 GiB | 1,024 | 46 | 94.6 ms |
| inserting | 80.0 GiB | 80.1 GiB | 72.4 GiB | 72.3 GiB | 160.5 MiB | 0.0 MiB | 81.7 GiB | 9.7 GiB | 335.9 MiB | 104.2 GiB | 2,018,729 | 70,006 | 97.2 ms |
| inserting | 128.0 GiB | 128.1 GiB | 73.5 GiB | 73.4 GiB | 256.7 MiB | 0.0 MiB | 81.7 GiB | 8.9 GiB | 554.5 MiB | 152.2 GiB | 14,302,643 | 115,246 | 45.9 ms |
| inserting | 192.0 GiB | 192.1 GiB | 73.4 GiB | 73.3 GiB | 385.0 MiB | 0.0 MiB | 81.7 GiB | 8.9 GiB | 648.4 MiB | 216.3 GiB | 31,119,880 | 132,638 | 56.0 ms |
| inserting | 256.0 GiB | 256.1 GiB | 72.7 GiB | 72.6 GiB | 513.3 MiB | 0.0 MiB | 81.5 GiB | 9.3 GiB | 653.6 MiB | 280.3 GiB | 48,077,465 | 133,994 | 37.7 ms |
| verified | 256.0 GiB | 70.9 GiB | 70.9 GiB | 70.7 GiB | 142.1 MiB | 0.0 MiB | 81.8 GiB | 9.9 GiB | 653.5 MiB | 95.0 GiB | 48,374,419 | 133,994 | — |
| dropped | 0.0 GiB | 0.1 GiB | 0.1 GiB | 0.0 GiB | 0.3 MiB | 0.0 MiB | 80.7 GiB | 9.9 GiB | 653.5 MiB | 24.6 GiB | 48,374,419 | 133,994 | — |

Summary totals (total wall time 9m35s; balloon activity `0 / 0 / 0`):

* **Insert phase:** `16,384 / 16,384` chunks (`256.0 GiB`) in `380.71 s`
  (`0.67 GiB/s`), max single insert `104.1 ms` (`23.9–62.4 ms` in steady-state
  reclaim past `96 GiB`).
* **Verify phase:** `184.24 s`; **4,526 full hits** (`70.7 GiB`, chunks
  `8922..=16383`) and **573 subslice hits**, **11,858 misses** (`185.3 GiB`,
  chunks `0..=11997`). **0 corruptions** across every byte checked.
* **Kernel reclaim:** `pglazyfree = 67,104,583` pages (`256.0 GiB`),
  `pglazyfreed = 48,077,465` pages (`183.4 GiB` cleanly discarded without swap
  I/O); `pgsteal_kswapd = 67,082,895`, `pgsteal_direct = 178,634` (0.27%
  direct reclaim); THP `alloc / split / deferred_split = 8,764 / 280 / 433`.
* **Health:** `oom_kill = 0`; `systemd-oomd` logged zero actions (`user@19581`
  cumulative PSI remained unchanged at `9 s`, host `PSI full` delta `7.26 s`
  over `575 s` = ~1.3%); `MemAvailable` stayed at `81.5–82.3 GiB`; process
  `Swap` stayed at **`0.0 MiB`** throughout.

## Observed side effects and reasons not to run unbounded

1. **Pinned kernel page tables (`VmPTE`):** Reclaiming `MADV_FREE` leaf frames
   does not free page-table pages until `munmap`. `VmPTE` grew linearly at
   **~2.0 MiB per GiB** (`513.3 MiB` at `256 GiB`) and only dropped back when
   stale entries were lazily detected (`142.1 MiB`) and cleared (`0.3 MiB`).
   An unbounded `Policy::NoEviction` cache that never re-reads old keys would
   eventually exhaust RAM in unswappable kernel PTEs (~2 GiB per TiB of stale
   `VmSize`).
2. **Normal-memory sentinel metadata:** On Linux with 4 KiB pages, `sentinels`
   consumes **0.5 MiB per GiB** (`128 MiB` at `256 GiB`) of non-discardable
   heap memory until dead entries are detected or evicted. (After `clear()`,
   glibc retained ~`130.7 MiB` of freed 8 KiB sentinel chunks in its heap
   arena until process exit.) On 16 KiB pages this drops 4× to 128 KiB/GiB.
3. **Strict overcommit (`vm.overcommit_memory = 2`):** `Committed_AS` rose
   linearly to **`280.3 GiB`**, twice the host's `CommitLimit` (`140.4 GiB`).
   This succeeded only because default Linux uses heuristic overcommit
   (`vm.overcommit_memory = 0`). Under `vm.overcommit_memory = 2`, `mmap`
   returns `ENOMEM` once `Committed_AS` reaches `CommitLimit` (which
   `mad-cache` surfaces cleanly as `Err(io::Error)` without panicking, leaving
   the cache consistent).
4. **Disk page cache displacement:** Because Linux places `MADV_FREE` pages on
   the file/lazyfree LRU alongside clean disk cache, host `Cached` dropped from
   `75.0 GiB` to `8.8 GiB` as the cache filled RAM up to its `~73 GiB` steady
   state.
5. **Indirect swap-out of other processes' cold pages:** Although the cache
   process itself had `ProcSwap = 0.0 MiB`, host `SwapUsed` rose from
   `42.6 MiB` to `653.6 MiB` (`pswpout = 133,994` pages = `523.4 MiB`) as
   MGLRU balanced file/lazyfree and anon scanning under `vm.swappiness = 60`,
   pushing cold anonymous pages of other idle processes to swap (~350:1 in
   favor of lazy-freeing cache pages, plateauing around `650 MiB`).
6. **Per-mapping VMA limits (`vm.max_map_count`):** `16,384 × 16 MiB` chunks
   fit under default Linux `vm.max_map_count = 65,530`, whereas smaller chunks
   (e.g. `256 GiB` of 1 MiB slices = `262,144` VMAs) hit `ENOMEM` unless
   bounded by `Limits::entries(...)`.
