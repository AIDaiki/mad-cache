# AGENTS.md

Guide for AI agents (and humans) working on `mad-cache`.

## Project overview

`mad-cache` is a tiny, independent Rust crate implementing an OS-reclaimable
byte-slice cache backed by `madvise(..., MADV_FREE)` on Linux and equivalent
discardable-memory primitives on macOS and Windows. Priorities, in order:

1. **Soundness and integrity.** Never return torn or silently zeroed data when
   the kernel reclaims pages, and isolate all `unsafe` code inside a minimal
   platform storage module with a safe API.
2. **Robustness.** Never panic on edge-case inputs such as 0-byte or 1-byte
   slices, partial pages, runtime page sizes from 4 to 64 KiB, or allocation
   failures.
3. **Fast subslice reads and low overhead.** Copy only the requested subslice
   and verify only the pages it covers; keep book-keeping compact and safe.

## Repository layout

| Path                                 | Contents                                          |
| ------------------------------------ | ------------------------------------------------- |
| `Cargo.toml`                         | Crate manifest (`mad-cache` library)              |
| `src/lib.rs`                         | Library root                                      |
| `src/cache.rs`                       | Safe `HashCache` and `BTreeCache` wrappers        |
| `src/concurrent.rs`                  | Concurrent sync/async cache module root           |
| `src/concurrent/flight.rs`           | Single-flight engine, `PinnedBuf`, `CachedSlice`  |
| `src/concurrent/traits.rs`           | Sibling `SyncCache` and `AsyncCache` traits/views |
| `src/concurrent/map.rs`              | Concurrent `HashCache` and `BTreeCache`           |
| `src/concurrent/dash.rs`             | Optional `DashMap`-backed `concurrent::DashCache` |
| `src/typed.rs`                       | Optional typed caches for values and slice DSTs  |
| `src/evict.rs`                       | Safe eviction policies (`NoEviction`, `Sieve`, `Lru`) |
| `src/sys.rs`                         | Safe facade, sealed `Backend` trait, and wrappers |
| `src/sys/madvise.rs`                 | Shared sentinel-verified backend (`MADV_FREE` etc.) |
| `src/sys/mach.rs`                    | macOS Mach `mach_vm_purgable_control` backend     |
| `src/sys/win_offer.rs`               | Windows `OfferVirtualMemory` / `ReclaimVirtualMemory` |
| `examples/async_generic.rs`          | Shared sync/async cache example using `async-generic` |
| `examples/bench_backends.rs`         | Cross-backend throughput/latency benchmark        |
| `examples/bisync2/`                  | Shared sync/async cache example using `bisync2`   |
| `examples/maybe_async/`              | Shared sync/async cache example using `maybe-async` |
| `examples/maybe_async_cfg2.rs`       | Shared sync/async cache example using `maybe-async-cfg2` |
| `examples/recursive_archive.rs`      | Mixed sync+async recursive archive cache example  |
| `examples/stress_256gib.rs`          | 256 GiB oversubscription stress test              |
| `docs/ideas.md`                      | Design decisions, open questions, and ideas       |
| `docs/plan.md`                       | Ordered development plan                          |
| `docs/research/eviction.md`          | Eviction strategy research behind D8 and D9       |
| `docs/research/concurrent.md`        | Concurrent sync/async cache research (D17–D22)    |
| `docs/research/borrowed-keys.md`     | Borrowed-key API research behind D23              |
| `docs/research/macos-backends.md`    | macOS 50-round `madvise` vs Mach benchmarks (D12) |
| `docs/research/windows-backends.md`  | Windows 50-round `MEM_RESET` vs offer benchmarks (D13) |
| `docs/research/overcommit-256gib.md` | 256 GiB oversubscription test results (D10)       |
| `hooks/commit-msg`                   | Commit hook adding Change-Id lines for Gerrit     |
| `README.md`                          | User documentation                                |
| `CHANGELOG.md`                       | User-visible changes by release                   |
| `AGENTS.md`                          | This file                                         |
| `LICENSE`                            | Apache License 2.0                                |

Keep this table up to date when adding files or modules.

## Safety boundary

* `Cargo.toml` sets `unsafe_code = "deny"` and
  `clippy::undocumented_unsafe_blocks = "deny"`.
* All `unsafe` code lives strictly inside the dedicated platform storage
  module (split into separate Linux, macOS, and Windows submodules), which
  exposes a completely safe API to the rest of the crate.
* Every safe module (book-keeping, map wrappers, eviction policies) starts
  with `#![forbid(unsafe_code)]`.
* Every `unsafe` block carries a `// SAFETY:` comment explaining every
  invariant it relies on.
* Never expose a Rust slice into discardable memory: the kernel may replace
  reclaimed pages asynchronously. `insert_with` and `try_insert_with` may
  lend `&mut [u8]` only during initialization, before the mapping becomes
  discardable. The mapping must already have an owner that frees it on error
  or unwinding.

## Toolchain and dependencies

* Use Rust edition 2024 and the latest stable toolchain for development.
* Set `rust-version` in `Cargo.toml` to the oldest Rust release on which the
  current crate has passed `cargo test`. Verify a new minimum on that
  toolchain before declaring it. A new stable release alone is not a reason
  to raise the minimum.
* Use newer stable features when they help. Don't rewrite code just to lower
  the MSRV or aim to support compilers more than a year old.
* Use the latest versions of dependencies, and keep the list of dependencies
  as short as possible. Target-gate OS bindings and keep `zerocopy` and
  `dashmap` optional for library users. The `typed` API must not expose
  discardable references.

## Checks

Every commit must pass all of these without warnings:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
```

Also run these checks with `--all-features` (except `cargo fmt`) to cover
`typed` and the platform-specific default backends.

## Coding conventions

* Every source file starts with the Apache 2.0 license header
  (`Copyright (C) 2026 The Android Open Source Project`). Copied helper
  scripts such as `hooks/commit-msg` keep their original copyright header.
  Markdown files don't have a license header.
* Library code never prints anything.
* Use checked arithmetic for offsets, lengths, and page rounding.
* All public items have doc comments (`missing_docs` is enabled).
* Unit tests live next to the code, in `#[cfg(test)] mod tests`.
* Wrap documentation prose at 79 columns.

## Changes

Work is done as a series of small, self-contained, reviewable changes (CLs):

* One logical change per CL. An isolated step stays a CL of its own, even if
  it changes a single line.
* Size: ideally at most 200-300 lines of code added. Removed lines don't
  count, nor do tests, documentation, and comments, which go into the CL of
  the code they test or describe, whatever their size.
* The size never decides how the work is split: a logical change goes beyond
  300 lines rather than be split into "part 1, part 2, ..., part N" CLs, and
  small isolated steps aren't joined into larger CLs.
* Every CL builds and passes all checks on its own.
* Documentation (`README.md`, `AGENTS.md`, `docs/`) is updated in the same CL
  as the code it describes.
* `docs/ideas.md` tracks design decisions, open questions, and ideas not
  implemented yet. `docs/plan.md` orders the work. Research that a decision
  rests on is kept in `docs/research/` in the CL that makes the decision.
* Commit message: a short summary line in imperative mood (at most 72
  characters), a blank line, a description of what changes and why, a
  `Test:` line describing how the change was tested, and the `Change-Id:`
  line added by `hooks/commit-msg` (install it with
  `git config core.hooksPath hooks`).
* Documents refer to commits by their subject and their Change-Id, never by
  their hash, which changes whenever a commit is amended or rebased. A CL
  that refers to itself puts a Change-Id in its message first:
  `hooks/commit-msg FILE` adds one to the message in FILE.
