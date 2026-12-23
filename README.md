# mad-cache

`mad-cache` is an OS-reclaimable byte-slice cache for Rust.

The name comes from `madvise` — specifically `madvise(..., MADV_FREE)` on
Linux — together with equivalent discardable-memory primitives on macOS and
Windows. Book-keeping metadata lives in ordinary memory while cached byte
slices live in discardable virtual memory that the operating system may reclaim
automatically under memory pressure.

## Design

* **Generic keys, byte-slice values.** Both `HashMap`-based and
  `BTreeMap`-based cache variants are provided for arbitrary key types. Values
  are `u8` slices (including 1-byte and 0-byte slices without panicking).
* **Subslice reads.** Callers can read any subslice into a provided buffer,
  touching and verifying only the pages covered by that subslice.
* **Copy, then verify (Linux).** Because `MADV_FREE` allows the kernel to
  reclaim a page at any instant — even during `memcpy` — reads copy the
  requested bytes first and then verify a per-page non-zero sentinel word
  afterward. A sentinel offset of `0xffff` marks an all-zero page, which needs
  no verification. Page sizes are queried at runtime (up to 64 KiB).
* **Isolated `unsafe`.** All `unsafe` OS calls live in a dedicated platform
  storage module exposing a safe API. All cache book-keeping and eviction
  policies are 100% safe Rust (`#![forbid(unsafe_code)]`).
* **Pluggable eviction.** Supports a "no eviction" policy (entries leave only
  when removed manually or when OS reclamation is detected) alongside explicit
  eviction strategies.

## Status

Early development (`0.1.0`): Linux support is implemented first; macOS and
Windows backends are planned as separate platform modules.

## Building and testing

`mad-cache` uses Rust edition 2024 and the latest stable toolchain:

```sh
cargo test
```

## Documentation

* [AGENTS.md](AGENTS.md): guide for contributors, both humans and AI agents.

## License

Apache License 2.0, see [LICENSE](LICENSE).
