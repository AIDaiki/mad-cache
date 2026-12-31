# Decisions, open questions and ideas

This document tracks the design of `mad-cache` beyond the code: the decisions
made so far, open questions, and ideas for future work. The order of work is
planned in [plan.md](plan.md).

## Maintaining this document

* Every CL that makes a decision, answers a question, implements an idea, or
  rejects one updates this document in the same CL.
* Items have stable identifiers (`D1`, `Q1`, `OS-1`...), which are never
  renumbered or reused.
* Documents refer to commits by their subject and Change-Id, never by hash.

## Decisions

### Project and safety boundary

* **D1.** `mad-cache` is an independent Rust library crate (edition 2024,
  Apache License 2.0) with minimal dependencies. Its git repository uses
  SHA-256 object format. Development uses the latest stable Rust, but
  `rust-version` records the oldest release tested successfully with the
  current crate. We adopt newer features when useful rather than rewriting
  code to minimize the MSRV.
* **D2.** Work is split into small, self-contained CLs, each passing `cargo
  fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`,
  and `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps`.
* **D3.** All `unsafe` code is isolated inside per-OS storage submodules under
  `src/sys/` (`linux`, and later `macos` and `windows`), exposing a completely
  safe API (`sys::Discardable`). `Cargo.toml` sets `unsafe_code = "deny"` and
  `clippy::undocumented_unsafe_blocks = "deny"`; every safe module outside
  `src/sys/` starts with `#![forbid(unsafe_code)]`.

### Data model and OS storage

* **D4.** Version `0.1.0` caches raw `u8` slices keyed by generic user types,
  providing both `HashMap`-based (`HashCache`) and `BTreeMap`-based
  (`BTreeCache`) variants. Conversion of arbitrary typed values to/from bytes
  is out of scope for `0.1.0`.
* **D5.** Empty (0-byte) slices succeed without making any OS mapping call;
  1-byte and partial-page slices allocate one page cleanly without panicking.
  Whether a slice is large enough to justify `mmap`/`madvise` is the caller's
  choice.
* **D6.** Reads support arbitrary subslices copied into a caller-provided
  buffer (`&mut [u8]`), touching and verifying only the pages covered by the
  requested subslice. `sys::Discardable::read_range` takes `&mut self` so that
  future macOS (`vm_purgable_control`) and Windows (`ReclaimVirtualMemory` /
  `OfferVirtualMemory`) backends can transition page state without per-entry
  locking.
* **D7.** On Linux (`src/sys/linux.rs`), slices live in anonymous private
  `mmap` regions advised with `MADV_FREE`. Runtime page size is obtained via
  `sysconf(_SC_PAGESIZE)` and validated to be a power of two up to 64 KiB.
  Each page stores a `u16` byte offset of one non-zero aligned `usize` word;
  `0xffff` (impossible as an aligned word offset on pages up to 64 KiB) marks
  an all-zero page, which skips writing physical frames on insert and needs no
  verification on read. Reads copy first, issue an `AcqRel` memory fence, and
  then volatile-read the sentinel word of every touched page. Tests simulate
  reclamation with `madvise(..., MADV_DONTNEED)`.

### Eviction and budgeting

* **D8.** Provide three eviction policies via a runtime `#[non_exhaustive]`
  `Policy` enum ([research/eviction.md](research/eviction.md)):
  * `Policy::NoEviction`: entries leave only via explicit removal or detected
    OS reclamation.
  * `Policy::Sieve(Limits)`: NSDI '24 SIEVE algorithm — O(1) amortized,
    single-bit hit update, quick demotion of one-hit scans, and clean handling
    of variable-sized entries without sub-queue splits.
  * `Policy::Lru(Limits)`: classic strict-O(1) LRU sharing the same safe
    `u32`-indexed slab list (`SlotList<K>`) as SIEVE.
* **D9.** Bounded policies accept `Limits { max_bytes: Option<usize>,
  max_entries: Option<usize> }`. Bounding `max_entries` guards against OS
  mapping limits such as Linux `vm.max_map_count` even when `max_bytes` is
  unbounded. Byte limits charge `mapped_len.max(128)` so page-aligned slices
  fit exact budgets while 0-byte entries cannot grow unboundedly. On `insert`,
  an existing entry for the same key is removed first, oversized entries skip
  caching without evicting existing items, and victims are evicted and unmapped
  before mapping the replacement. Lazy kernel reclamation detected on `get`
  unlinks the dead entry in O(1) (advancing the SIEVE hand if it pointed at
  the dead slot).
* **D10.** Oversubscribing RAM + swap with `Policy::NoEviction` is supported on
  default Linux (`vm.overcommit_memory = 0`) without data corruption, OOM
  kills, or swapping cached pages, but is **not advised unbounded** for large
  or unbounded key spaces
  ([research/overcommit-256gib.md](research/overcommit-256gib.md)). Measured
  with `examples/stress_256gib.rs` inserting `256 GiB` (`16,384 × 16 MiB`) on a
  `94.3 GiB` RAM + `93.2 GiB` swap host (`187.5 GiB` combined): `183.4 GiB`
  was discarded cleanly via `pglazyfreed`, `ProcSwap` stayed at `0.0 MiB`, and
  all `4,526` surviving chunks (`70.7 GiB`) verified bit-exact. Unbounded use
  is nonetheless discouraged because stale entries retain ~`2.0 MiB/GiB` of
  pinned kernel `VmPTE` (`513.3 MiB` at `256 GiB`), `0.5 MiB/GiB` of heap
  sentinel tables on 4 KiB pages (`128 MiB`), VMAs against `vm.max_map_count`,
  and `Committed_AS` (which fails with `ENOMEM` under
  `vm.overcommit_memory = 2`); it also displaces host disk page cache and can
  push cold anonymous pages of other idle processes to swap (~`523 MiB`).
  Callers should bound large caches via `Limits::both` or `Limits::entries`.

* **D11.** Share the sentinel-verified copy-then-verify engine in
  `src/sys/madvise.rs` across Linux `madvise(MADV_FREE)`, macOS
  `madvise(MADV_FREE_REUSABLE)`, and (later) Windows `VirtualAlloc(MEM_RESET)`
  with only tiny per-OS allocation/advisory/discard hooks. In addition, keep
  OS-native purgeable/offer backends (`src/sys/mach.rs` and later
  `src/sys/win_offer.rs`) so all five implementations remain available.
  Export each platform's backends under its OS submodule (`linux::madvise`,
  `macos::madvise`, `macos::mach`, and later `windows::mem_reset`,
  `windows::offer`) via a sealed `Backend` trait and generic `HashCache` /
  `BTreeCache`, with a Cargo feature flag picking the platform default at the
  crate root so benchmarks can decide the final default without losing any
  backend (resolves Q1 and Q2's "either/or" framing: keep both and benchmark).
* **D12.** On macOS, default to `macos::madvise` (`MADV_FREE_REUSABLE`,
  `default = []` in `Cargo.toml`) and keep `macos::mach`
  (`mach_vm_purgable_control`, `VM_VOLATILE_GROUP_7`) exported under
  `mad_cache::macos::mach` and selectable as default via `--features
  macos-mach` (resolves Q1;
  [research/macos-backends.md](research/macos-backends.md)). Measured over 50
  interleaved rounds on macOS: `macos::mach` pays two Mach traps per read and
  was slower than `macos::madvise` on every subslice read (`0.18×–0.80×`),
  every small/medium full read (`0.25×` at 4 KiB, `0.78×` at 64 KiB, `0.99×` at
  1 MiB), every all-zero insert (`0.17×–0.44×`), and tied/slightly slower on
  non-zero inserts (`0.95×–1.00×`), winning only on `16 MiB` full reads by 4%
  (`1.04×`, `20.83` vs `20.03 GiB/s`). Defaulting to `macos::madvise` gives
  both higher performance on typical subslice/mixed workloads and a single
  shared sentinel engine across Linux and macOS.
* **D13.** On Windows, keep `windows::mem_reset` (`VirtualAlloc(MEM_RESET)`,
  `default = []` in `Cargo.toml`) as the default backend and keep
  `windows::offer` (`OfferVirtualMemory` / `ReclaimVirtualMemory`) exported
  under `mad_cache::windows::offer` and selectable via `--features
  windows-offer` (resolves Q2;
  [research/windows-backends.md](research/windows-backends.md)). Measured over
  50 interleaved rounds on Windows: `windows::mem_reset` beat `windows::offer`
  across every metric and every size — `25.6×–78×` faster on subslice reads
  (`0.01×–0.04×`), `4.0×–58×` faster on full reads (`0.02×–0.25×`, including
  `9.14` vs `2.26 GiB/s` at 16 MiB), `1.4×–2.3×` faster on non-zero inserts
  (`0.43×–0.71×`), and `4.0×–8.4×` faster on all-zero inserts (`0.12×–0.25×`).
  Because `OfferVirtualMemory` removes pages from the working set and marks
  PTEs inaccessible, every read incurs reclaim, per-page soft faults, and
  re-offer TLB teardown. All three platforms now default to the shared
  `src/sys/madvise.rs` sentinel-verified engine.
* **D14.** Vectorize per-page sentinel scanning in `src/sys/madvise.rs`
  without adding external SIMD crate dependencies (such as `fearless_simd`):
  the naive early-exit word loop was not auto-vectorized by LLVM (`9.7 GiB/s`
  scalar on x86-64). Keeping an O(1) first-word check for dense non-zero pages
  and scanning 128-byte blocks via a branch-free four-stripe `[u8; 32]` OR
  fold (`std::array::from_fn` + `.fold`) lets LLVM emit spill-free SSE2
  (`35–49 GiB/s`), NEON on AArch64, and — via a single runtime-dispatched
  `#[target_feature(enable = "avx2")]` entry point on x86/x86-64 — an
  8-instruction AVX2 `vmovdqu` + 3×`vpor` + `vptest` loop (`43–87 GiB/s` in
  L2/L3, saturating DRAM at `~30 GiB/s`). End-to-end Linux `bench_backends`
  all-zero inserts jumped from `9.23` to `52.49 GiB/s` at 1 MiB (`5.7×`) and
  from `9.47` to `26.46 GiB/s` at 16 MiB (`2.8×`) with zero extra crate
  dependencies.
* **D15.** `insert_with` and `try_insert_with` lend the caller a zeroed
  `&mut [u8]` of the requested length in the final mapping. This avoids a
  staging buffer without accepting arbitrary memory for OS reclamation.
  Apply D9 before allocating, own the mapping before invoking the callback,
  and release it on error or unwinding. After successful initialization,
  scan the completed bytes for sentinels where needed, end all borrows, and
  only then make the mapping reclaimable. Ordinary `insert` still scans its
  input on sentinel backends to avoid writing all-zero pages.
* **D16.** Keep the byte caches unchanged and layer the optional `typed`
  wrappers on top (API-1). `zerocopy::IntoBytes` excludes padding, so the
  byte length minus the zero-tail header size uniquely determines the count
  of nonzero-sized `SplitAt::Elem` elements. No per-entry type or length
  metadata is needed. `FromBytes` is essential: even bytes copied before a
  failed verification must be valid in a typed destination. Never lend out
  a reference after initialization. A power-of-two page size of 4 to 64 KiB
  guarantees 4 KiB alignment. Check sized values and tail elements at compile
  time and check the full DST alignment at insertion, since the header can
  require stricter alignment than its elements.

### Multithreaded and async concurrency

* **D17.** Split platform storage creation in `src/sys/` into two phases via
  an internal `Pinned` non-discardable OS mapping (`as_slice`, `as_mut_slice`,
  `into_discardable(self)`) and add a `Shared` concurrent read interface
  ([research/concurrent.md](research/concurrent.md)). On `Madvise` (default
  across Linux, macOS, and Windows), `read_range` takes `&self` with zero
  locking; `Mach` and `WinOffer` synchronize concurrent reads with a
  per-entry `Mutex`. Consuming `Pinned` by value on `into_discardable`
  statically guarantees no `&[u8]` borrow can outlive the non-discardable
  phase.
* **D18.** Provide one unified sync+async concurrent cache per map backend
  (`concurrent::HashCache`, `concurrent::BTreeCache`, and optional
  `concurrent::DashCache` behind `--features dashmap`) rather than separate
  sync-only, async-only, and mixed types
  ([research/concurrent.md](research/concurrent.md)). In-flight coordination
  uses only `std::sync::{Mutex, Condvar}` and `std::task::Waker` / `Future`
  (zero external async dependencies, runtime-agnostic) and is dropped once an
  entry seals into discardable memory, leaving zero steady-state wait
  overhead while supporting mixed sync+async workloads on one shared cache.
* **D19.** Expose the concurrent cache through a three-callback single-flight
  core (`get_or_try_insert_with_buf(&key, produce, use_data, alloc_buf)`) with
  simpler convenience methods (`get_or_try_insert`, `get_or_insert`,
  `get_or_try_fetch_with_buf`, `get_or_try_fetch`, `get_or_fetch`, plus
  direct read/write methods) layered on top
  ([research/concurrent.md](research/concurrent.md)). No cache, eviction, or
  shard lock is ever held across user callbacks, data copies, OS mapping
  calls, or waits, so callbacks can use the same cache without deadlocking on
  a cache lock (D21 covers the waits that can still deadlock). Producer and
  waiters share the pinned `mmap` directly via `CachedSlice` without calling
  `alloc_buf`, and the last consumer seals it into discardable memory.
* **D20.** Provide two sibling traits with identical method names and mirror
  signatures — `concurrent::SyncCache` (`blocking::Cache`) and
  `concurrent::AsyncCache` (`asynchronous::Cache`) — so callers can write
  sync/async-generic code with `bisync2`, `async-generic`, `maybe-async`, and
  `maybe-async-cfg2`, plus `.blocking()` and `.asynchronous()` zero-cost
  views on concrete caches to avoid inherent method shadowing and enforce
  paradigm isolation ([research/concurrent.md](research/concurrent.md)).
  `DashCache` uses zero global locks under `Policy::NoEviction` and a strict
  `evictor_mutex -> DashMap shard` lock hierarchy with generation IDs under
  bounded policies.
* **D21.** Document dependency cycles between keys instead of detecting them
  ([research/concurrent.md](research/concurrent.md)). Single-flight makes a
  `get_or_*` or `get_range_into_or_*` caller wait while another caller's
  `produce` for the same key runs, so a `produce` that waits, directly or
  through other keys, for its own key never returns: on one thread (`A`
  requests `A`) or across threads (`X` requests `Y` while `Y` requests `X`).
  Detection would need a wait-for graph spanning threads and async tasks,
  maintained on every wait, so keeping key dependencies acyclic is left to
  the caller. Only a running `produce` makes other callers wait:
  non-producing reads report a miss instead, `use_data` and `alloc_buf` run
  once the data is available, and a failed, panicking, or cancelled `produce`
  wakes its waiters.
* **D22.** Add single-flight range reads (`get_range_into_or_try_insert` and
  `get_range_into_or_insert` on both sibling traits) next to the
  three-callback core ([research/concurrent.md](research/concurrent.md)). The
  callbacks of D19 hand `use_data` a whole entry, and since discardable
  memory is never lent out as a slice, a hit has to copy all of it. That
  gives up D6 in the case this cache is built for: taking one small file out
  of a large unpacked solid archive. A range read copies and verifies only
  the pages of the requested range on a hit. On a miss, or when a page of the
  range was reclaimed, it joins the same single flight as D19 and copies the
  range from the pinned mapping. It is a second entry point into the engine
  rather than a helper over the three callbacks, which cannot express a
  partial copy. The key is borrowed, as in `get_range_into`, so that a hit
  clones nothing.

### API conventions

* **D23.** From `0.2.0` on, every method that takes a key borrows it
  ([research/borrowed-keys.md](research/borrowed-keys.md)). Through `0.1.2`
  only pure lookups and the range reads of D22 did, while `insert*` and the
  single-flight `get_or_*` methods took `K` by value, so a `get_or_*` hit,
  the common case for a cache, needed an owned key only to drop it. Now a
  method never takes a key away from its caller, and the cache makes its own
  copy of the key when it stores an entry. Inherent methods take `&Q` with
  `K: Borrow<Q>`, plus `Q: ToOwned<Owned = K>` where the key may be stored,
  so that `cache.insert("name", data)` works for `String` keys. The byte
  caches store the old key again when they replace an entry. A trait method
  cannot take `&Q` in this way, because the bounds on `Q` differ between hash
  and ordered maps, so the sibling traits name the borrowed form in their
  type parameter (D24). A caller that could have given its key away pays for
  one key copy per stored entry, next to mapping and filling that entry.
* **D24.** The sibling traits accept the key in any borrowed form as well
  ([research/borrowed-keys.md](research/borrowed-keys.md), API-2). Their type
  parameter becomes the type that the methods borrow as the key, and it may
  be unsized: a cache keyed by `K` implements `KeyedCache<Q>`,
  `SyncCache<Q>`, and `AsyncCache<Q>` for every `Q` with `K: Borrow<Q>` and
  `Q: ToOwned<Owned = K>`, `K` included. `C: SyncCache<String>` keeps its
  meaning, `C: SyncCache<str>` asks for `&str` keys, and the bounds on `Q`,
  which differ between hash and ordered maps, stay in the implementations.
  Methods that take no key would leave `Q` undetermined, so
  `ConcurrentCache` keeps only those and loses its type parameter, and the
  per-key methods that never wait move to `KeyedCache<Q>`, the new common
  supertrait of the sibling traits.

## Open questions

(None currently.)

## Ideas

* **EVICT-1. Additional policies if needed (post-`0.1.0`).** Because `Policy`
  is `#[non_exhaustive]`, policies such as S3-FIFO or logical-byte accounting
  can be added without breaking callers.

## Implemented

* **API-1. Optional typed-value wrappers (0.1.1).** `typed::HashCache` and
  `typed::BTreeCache` support sized values, slices, and slice DSTs (D16).
* **API-2. Borrowed forms of the key in the sibling traits (0.2.0).**
  `KeyedCache<Q>`, `SyncCache<Q>`, and `AsyncCache<Q>` take the key as `&Q`,
  so a cache keyed by `String` is queried through them with a `&str` (D24).
  Implemented in "Look up entries by borrowed key forms in the concurrent
  engine" (If9653697e9e389d5c37bbba7c9005162408bbf464c5339768af580f7c856f71a),
  "Split the keyed methods of ConcurrentCache into KeyedCache"
  (Ibf1612d5bfd262f62cdfdfb495425782a7afe1c98ec6522edbbcb67bbff12aaf), and
  "Accept borrowed key forms in the sibling cache traits"
  (If0f4c5e8e78cc8a170af87fadd186f4b754bd1646cbf6f1de0880759eb4f5a1b).
* **OS-1. macOS discardable-memory backends.** Implemented `macos::madvise`
  (`MADV_FREE_REUSABLE`) and `macos::mach` (`mach_vm_purgable_control`) in
  "Add macOS madvise and Mach purgeable backends"
  (I43cf9ab165cc761717405b32847e2106ae9a69e74d457232df5bcf4ac36965a4), refined
  in "Fix macOS doc links, Mach volatile group, and bench purge handling"
  (I27052e29c8effbe0e80a2a0e1c6ac94872e7bda758149be17d3479642b4b1537), and
  defaulted to `macos::madvise` after 50-round benchmarks in "Default macOS to
  madvise backend and record 50-round benchmarks"
  (Idb19fd0ae6825850432c50814bc5c2b2344f5a46cb64d534bb1957582cacc32d) (D12).
* **OS-2. Windows discardable-memory backends.** Implemented
  `windows::mem_reset` (`VirtualAlloc(MEM_RESET)` in `src/sys/madvise.rs`) and
  `windows::offer` (`OfferVirtualMemory` / `ReclaimVirtualMemory` in
  `src/sys/win_offer.rs`) with zero external Windows dependencies in "Add
  Windows MEM_RESET and OfferVirtualMemory backends"
  (I488ca08853dd6a8354e5bd4465cfb1f5f85884a73edc10a8c7f7947371f997f4), and
  confirmed `windows::mem_reset` as default after 50-round benchmarks in
  "Record Windows 50-round benchmarks and confirm mem_reset default"
  (Idd2889dc00cdf2922ee632da60fc0ea23df58a290921a2c2145a93682faf91a3) (D13).
