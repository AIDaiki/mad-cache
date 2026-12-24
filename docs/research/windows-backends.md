# Windows Backend Benchmarks (`MEM_RESET` vs `OfferVirtualMemory`)

Experiment behind decision D13 (resolving Q2) in [../ideas.md](../ideas.md),
conducted on 2026-12-24 on Windows using
[../../examples/bench_backends.rs](../../examples/bench_backends.rs) to decide
whether `windows::mem_reset` (`VirtualAlloc(..., MEM_RESET)`) or
`windows::offer` (`OfferVirtualMemory` / `ReclaimVirtualMemory`) should be the
default Windows backend.

## Decision

**Keep `windows::mem_reset` (`VirtualAlloc(MEM_RESET)`) as the default Windows
backend** (`default = []` in `Cargo.toml`), keeping `windows::offer` compiled,
exported under `mad_cache::windows::offer`, and selectable as crate-root
default via `--features windows-offer`.

With this decision, all three platforms (Linux `MADV_FREE`, macOS
`MADV_FREE_REUSABLE`, and Windows `MEM_RESET`) default to the same shared
sentinel-verified `src/sys/madvise.rs` backend.

## Benchmark command

```cmd
cargo run --release --example bench_backends -- --rounds 50
```

One unmeasured warmup round followed by 50 interleaved measured rounds per
slice size (alternating `mem_reset` and `offer` order on even/odd rounds).
`windows::offer` used `VmOfferPriorityNormal` and reclaimed/re-offered only the
page-aligned subrange covering each read. Zero OS purges occurred across all 50
rounds for both backends.

## Measured results

### Best of 50 rounds

| Size | Op | `windows::mem_reset` | `windows::offer` | `offer / mem_reset` |
| --- | --- | ---: | ---: | ---: |
| 4 KiB | Insert (non-zero) | 1.59 GiB/s (2.4 µs) | 0.68 GiB/s (5.6 µs) | 0.43× |
| 4 KiB | Insert (all-zero) | 2.83 GiB/s (1.3 µs) | 0.71 GiB/s (5.3 µs) | 0.25× |
| 4 KiB | Full read (`get_into`) | 38.69 GiB/s (0.1 µs) | 0.67 GiB/s (5.7 µs) | 0.02× |
| 4 KiB | 4 KiB subslice read | 0.07 µs (53.31 GiB/s) | 5.60 µs (0.68 GiB/s) | 0.01× |
| 64 KiB | Insert (non-zero) | 3.11 GiB/s (19.7 µs) | 2.22 GiB/s (27.5 µs) | 0.71× |
| 64 KiB | Insert (all-zero) | 18.45 GiB/s (3.3 µs) | 2.74 GiB/s (22.3 µs) | 0.15× |
| 64 KiB | Full read (`get_into`) | 25.72 GiB/s (2.4 µs) | 2.17 GiB/s (28.1 µs) | 0.08× |
| 64 KiB | 4 KiB subslice read | 0.17 µs (22.17 GiB/s) | 6.88 µs (0.55 GiB/s) | 0.02× |
| 1 MiB | Insert (non-zero) | 7.17 GiB/s (136.2 µs) | 3.69 GiB/s (264.8 µs) | 0.51× |
| 1 MiB | Insert (all-zero) | 30.25 GiB/s (32.3 µs) | 5.23 GiB/s (186.7 µs) | 0.17× |
| 1 MiB | Full read (`get_into`) | 21.98 GiB/s (44.4 µs) | 2.59 GiB/s (376.9 µs) | 0.12× |
| 1 MiB | 4 KiB subslice read | 0.20 µs (19.30 GiB/s) | 8.42 µs (0.45 GiB/s) | 0.02× |
| 16 MiB | Insert (non-zero) | 6.76 GiB/s (2311.3 µs) | 4.02 GiB/s (3888.8 µs) | 0.59× |
| 16 MiB | Insert (all-zero) | 30.95 GiB/s (504.8 µs) | 3.67 GiB/s (4256.7 µs) | 0.12× |
| 16 MiB | Full read (`get_into`) | 9.14 GiB/s (1710.3 µs) | 2.26 GiB/s (6903.6 µs) | 0.25× |
| 16 MiB | 64 KiB subslice read | 2.23 µs (27.41 GiB/s) | 57.16 µs (1.07 GiB/s) | 0.04× |

### Median of 50 rounds

| Size | Op | `windows::mem_reset` | `windows::offer` |
| --- | --- | ---: | ---: |
| 4 KiB | Insert (non-zero / all-zero) | 1.52 / 2.79 GiB/s | 0.65 / 0.69 GiB/s |
| 4 KiB | Full / 4 KiB subslice read | 32.20 GiB/s / 0.08 µs | 0.66 GiB/s / 5.72 µs |
| 64 KiB | Insert (non-zero / all-zero) | 2.92 / 17.91 GiB/s | 2.06 / 2.65 GiB/s |
| 64 KiB | Full / 4 KiB subslice read | 24.80 GiB/s / 0.19 µs | 2.12 GiB/s / 7.06 µs |
| 1 MiB | Insert (non-zero / all-zero) | 5.36 / 29.27 GiB/s | 3.45 / 4.86 GiB/s |
| 1 MiB | Full / 4 KiB subslice read | 20.90 GiB/s / 0.22 µs | 2.54 GiB/s / 8.61 µs |
| 16 MiB | Insert (non-zero / all-zero) | 5.16 / 29.99 GiB/s | 3.44 / 3.61 GiB/s |
| 16 MiB | Full / 64 KiB subslice read | 9.06 GiB/s / 2.27 µs | 2.25 GiB/s / 57.83 µs |

## Analysis

`windows::mem_reset` outperformed `windows::offer` across **every single metric
and every slice size** — by a far wider margin than `macos::madvise` over
`macos::mach`:

* **Subslice reads (`25.6×–78×` faster with `mem_reset`):** `0.07 µs`
  (`53.31 GiB/s`) vs `5.60 µs` (`0.68 GiB/s`) for a 4 KiB read, and `2.23 µs`
  (`27.41 GiB/s`) vs `57.16 µs` (`1.07 GiB/s`) for a 64 KiB read from 16 MiB.
* **Full reads (`4.0×–58×` faster with `mem_reset`):** unlike macOS Mach (which
  edged out `madvise` by 4% at 16 MiB because `mach_vm_purgable_control` is
  O(1) per VM object), Windows `OfferVirtualMemory` removes every offered page
  from the process working set and marks its PTE inaccessible. Each read
  therefore pays `ReclaimVirtualMemory`, soft page faults to bring every
  touched page back into the working set during the copy, and
  `OfferVirtualMemory` to strip those pages out of the working set and flush
  TLBs again — scaling linearly with page count (`~1.3 µs` per 4 KiB page,
  limiting 16 MiB full reads to `2.26 GiB/s` vs `9.14 GiB/s`).
* **Non-zero inserts (`1.4×–2.3×` faster with `mem_reset`):** `VirtualAlloc`
  with `MEM_RESET` leaves pages resident in the working set until Windows
  experiences memory pressure, whereas `OfferVirtualMemory` pays immediate
  working-set removal and TLB invalidation on insert.
* **All-zero inserts (`4.0×–8.4×` faster with `mem_reset`):** `mem_reset` skips
  faulting physical pages for all-zero pages (`0xffff` sentinel), reaching
  `30.95 GiB/s` at 16 MiB vs `3.67 GiB/s` for `offer`.
* **Why keep `windows::offer` opt-in:** `src/sys/win_offer.rs` is small and
  zero-dependency, and remains available via `mad_cache::windows::offer` or
  `--features windows-offer` for callers that explicitly want aggressive
  working-set trimming, OS-reported discard status (`ERROR_BUSY`), or zero
  per-page sentinel heap overhead.
