# macOS Backend Benchmarks (`madvise` vs Mach)

Experiment behind decision D12 (resolving Q1) in [../ideas.md](../ideas.md),
conducted on 2026-12-23 on macOS using
[../../examples/bench_backends.rs](../../examples/bench_backends.rs) to decide
whether `macos::madvise` (`madvise(..., MADV_FREE_REUSABLE)`) or `macos::mach`
(`mach_vm_allocate(..., VM_FLAGS_PURGABLE)` + `mach_vm_purgable_control`)
should be the default macOS backend.

## Decision

**Default to `macos::madvise` (`MADV_FREE_REUSABLE`) on macOS** (`default = []`
in `Cargo.toml`), keeping `macos::mach` compiled, exported under
`mad_cache::macos::mach`, and selectable as crate-root default via
`--features macos-mach`.

## Benchmark command

```sh
cargo run --release --example bench_backends -- --rounds 50
```

One unmeasured warmup round followed by 50 interleaved measured rounds per
slice size (alternating `madvise` and `mach` order on even/odd rounds).
`macos::mach` used `VM_VOLATILE_GROUP_7` (switching from `VM_VOLATILE_GROUP_0`
eliminated the premature OS purges previously observed on the 512 MiB `16 MiB`
pass). Zero OS purges occurred across all 50 rounds for both backends.

## Measured results

### Best of 50 rounds

| Size | Op | `macos::madvise` | `macos::mach` | `mach / madvise` |
| --- | --- | ---: | ---: | ---: |
| 4 KiB | Insert (non-zero) | 2.82 GiB/s (1.4 µs) | 2.69 GiB/s (1.4 µs) | 0.95× |
| 4 KiB | Insert (all-zero) | 5.76 GiB/s (0.7 µs) | 2.52 GiB/s (1.5 µs) | 0.44× |
| 4 KiB | Full read (`get_into`) | 24.89 GiB/s (0.2 µs) | 6.14 GiB/s (0.6 µs) | 0.25× |
| 4 KiB | 4 KiB subslice read | 0.10 µs (39.28 GiB/s) | 0.55 µs (6.97 GiB/s) | 0.18× |
| 64 KiB | Insert (non-zero) | 4.90 GiB/s (12.5 µs) | 4.75 GiB/s (12.8 µs) | 0.97× |
| 64 KiB | Insert (all-zero) | 23.02 GiB/s (2.7 µs) | 4.76 GiB/s (12.8 µs) | 0.21× |
| 64 KiB | Full read (`get_into`) | 25.67 GiB/s (2.4 µs) | 20.08 GiB/s (3.0 µs) | 0.78× |
| 64 KiB | 4 KiB subslice read | 0.29 µs (13.35 GiB/s) | 0.75 µs (5.07 GiB/s) | 0.38× |
| 1 MiB | Insert (non-zero) | 5.38 GiB/s (181.5 µs) | 5.38 GiB/s (181.4 µs) | 1.00× |
| 1 MiB | Insert (all-zero) | 29.18 GiB/s (33.5 µs) | 5.34 GiB/s (182.9 µs) | 0.18× |
| 1 MiB | Full read (`get_into`) | 21.82 GiB/s (44.8 µs) | 21.69 GiB/s (45.0 µs) | 0.99× |
| 1 MiB | 4 KiB subslice read | 0.23 µs (16.27 GiB/s) | 0.67 µs (5.73 GiB/s) | 0.35× |
| 16 MiB | Insert (non-zero) | 5.21 GiB/s (3000.9 µs) | 5.15 GiB/s (3035.1 µs) | 0.99× |
| 16 MiB | Insert (all-zero) | 29.85 GiB/s (523.5 µs) | 5.04 GiB/s (3097.7 µs) | 0.17× |
| 16 MiB | Full read (`get_into`) | 20.03 GiB/s (780.0 µs) | 20.83 GiB/s (750.3 µs) | 1.04× |
| 16 MiB | 64 KiB subslice read | 1.92 µs (31.83 GiB/s) | 2.41 µs (25.36 GiB/s) | 0.80× |

### Median of 50 rounds

| Size | Op | `macos::madvise` | `macos::mach` |
| --- | --- | ---: | ---: |
| 4 KiB | Insert (non-zero / all-zero) | 2.18 / 5.32 GiB/s | 1.85 / 1.80 GiB/s |
| 4 KiB | Full / 4 KiB subslice read | 22.85 GiB/s / 0.10 µs | 4.39 GiB/s / 0.71 µs |
| 64 KiB | Insert (non-zero / all-zero) | 4.35 / 22.42 GiB/s | 4.35 / 4.31 GiB/s |
| 64 KiB | Full / 4 KiB subslice read | 24.60 GiB/s / 0.31 µs | 17.45 GiB/s / 0.82 µs |
| 1 MiB | Insert (non-zero / all-zero) | 5.00 / 28.44 GiB/s | 4.99 / 4.95 GiB/s |
| 1 MiB | Full / 4 KiB subslice read | 20.69 GiB/s / 0.25 µs | 20.72 GiB/s / 0.71 µs |
| 16 MiB | Insert (non-zero / all-zero) | 4.89 / 29.22 GiB/s | 4.81 / 4.79 GiB/s |
| 16 MiB | Full / 64 KiB subslice read | 18.59 GiB/s / 2.00 µs | 19.34 GiB/s / 2.53 µs |

## Analysis

* **Why `madvise` wins almost everywhere:**
  * **Zero syscalls on read:** `macos::mach` pays two `mach_vm_purgable_control`
    traps (`NONVOLATILE` + `VOLATILE`, ~0.5–0.6 µs combined) on every read,
    making `madvise` **1.25×–5.6× faster on subslice reads** at every size (and
    up to **4.0×–5.2× faster** on small full reads).
  * **Zero-page fast path:** `madvise` skips faulting physical frames for
    all-zero pages (`0xffff` sentinel), making all-zero inserts **2.3×–5.9×
    faster** while consuming no physical RAM for zero pages.
  * **Negligible non-zero sentinel overhead:** on non-zero data `find_sentinel`
    terminates on the first word of each page, so non-zero insert throughput is
    tied or slightly faster with `madvise` (`0.95×–1.00×` for `mach`).
  * **Shared cross-platform codepath:** defaulting to `madvise` runs the same
    sentinel-verified engine on both Linux and macOS.
* **Where `mach` wins:** only full reads of very large blocks (`16 MiB`:
  `1.04×`, `750 µs` vs `780 µs`), where skipping the post-copy per-page
  sentinel loop finally outweighs the two Mach traps. Callers with exclusively
  large full-slice reads and no zero-page benefit can still opt in via
  `--features macos-mach` or `mad_cache::macos::mach`.
