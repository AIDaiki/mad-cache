# mad-cache

`mad-cache` is an OS-reclaimable byte-slice cache for Rust.

The name comes from `madvise` — specifically `madvise(..., MADV_FREE)` on
Linux — together with equivalent discardable-memory primitives on macOS and
Windows. Book-keeping metadata lives in ordinary memory while cached byte
slices live in discardable virtual memory that the operating system may reclaim
automatically under memory pressure.

## Features

* **`HashCache` and `BTreeCache`.** Generic keys (`Eq + Hash` or `Ord`),
  supporting borrowed lookups (`Borrow<Q>`). Values are `u8` slices (0-byte and
  1-byte slices work cleanly without panicking; deciding whether a slice
  warrants `mmap`/`madvise` belongs to the caller).
* **Subslice reads.** `get_range_into` and `get_range` copy any subslice into a
  caller buffer or `Vec<u8>`, touching and verifying only the backing pages
  covered by that range. Full-slice `get` and reusable-buffer `get_into` are
  also provided.
* **Copy, then verify (Linux).** Because `MADV_FREE` allows the kernel to
  reclaim a page asynchronously (even mid-`memcpy`), reads copy the requested
  bytes first, issue an `AcqRel` fence, and then volatile-read a per-page
  non-zero aligned `usize` sentinel word. A `u16` offset of `0xffff` marks an
  all-zero page, which requires no verification and allocates no physical frame
  on insert. Page size is queried at runtime (up to 64 KiB).
* **Isolated `unsafe`.** `Cargo.toml` denies `unsafe_code` and undocumented
  unsafe blocks; all `unsafe` OS calls live strictly inside `src/sys/<os>.rs`.
  All book-keeping, map wrappers, and eviction algorithms (`src/cache.rs`,
  `src/evict.rs`) carry `#![forbid(unsafe_code)]`.
* **Pluggable eviction policies.**
  * `Policy::NoEviction` — entries leave only via explicit removal or detected
    OS reclamation.
  * `Policy::Sieve(Limits)` — SIEVE (NSDI '24), O(1) amortized with quick
    demotion of one-hit scans and unified handling of variable-sized entries.
  * `Policy::Lru(Limits)` — strict O(1) least-recently-used eviction.
  * `Limits` supports bounding accounted bytes (`max_bytes`), entry count
    (`max_entries`, e.g. to bound Linux `vm.max_map_count` while letting the OS
    manage RAM), or both.

## Example

```rust
use mad_cache::{BTreeCache, HashCache, Limits, Policy};

let mut cache = HashCache::new(Policy::Sieve(Limits::both(64 * 1024 * 1024, 1024)));
cache.insert("chunk-0".to_string(), &[42u8; 8192]).unwrap();

let mut buf = [0u8; 64];
if cache.get_range_into("chunk-0", 4096, &mut buf).unwrap() {
    assert_eq!(buf, [42u8; 64]);
}

let mut ordered = BTreeCache::new(Policy::NoEviction);
ordered.insert(1u64, b"hello").unwrap();
assert_eq!(ordered.get(&1).as_deref(), Some(b"hello".as_slice()));
```

## Status

`0.1.0` implements the Linux backend (`src/sys/linux.rs`), safe eviction
policies, and `HashCache` / `BTreeCache`. macOS and Windows backends are
planned as separate modules under `src/sys/`.

## Building and testing

`mad-cache` uses Rust edition 2024 and the latest stable toolchain:

```sh
cargo test
```

## Documentation

* [AGENTS.md](AGENTS.md): guide for contributors, both humans and AI agents.
* [docs/ideas.md](docs/ideas.md): design decisions, open questions, and ideas.
* [docs/plan.md](docs/plan.md): ordered development plan.
* [docs/research/eviction.md](docs/research/eviction.md): eviction strategy
  analysis.

## License

Apache License 2.0, see [LICENSE](LICENSE).
