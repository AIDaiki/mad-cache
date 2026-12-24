# Plan

Order of work for `mad-cache`. Items referred to (`D1`, `OS-1`, `Q1`...) are
documented in [ideas.md](ideas.md).

## Maintaining the plan

* Steps keep their numbers; completed steps record the commit subject and
  Change-Id.
* Plan changes (added, split, reordered, or dropped steps) are noted in
  [Revisions](#revisions).

## Phase 1: Linux `0.1.0` core

- [x] **1.1.** Project skeleton: crate manifest, license, `README.md`,
  `AGENTS.md`, `.gitignore`, and `hooks/commit-msg` in a SHA-256 git
  repository (D1, D2). Done: "Create the mad-cache project skeleton"
  (Ie67489dc83bca6dd86d6de194ac76510cadf1f7d2ed03adb23f480d12641fdaa).
- [x] **1.2.** Isolated platform storage module (`src/sys.rs`) and Linux
  `mmap` + `madvise(MADV_FREE)` backend (`src/sys/linux.rs`) with runtime page
  size up to 64 KiB, `u16` per-page sentinels (`0xffff` for all-zero pages),
  copy-then-verify reads, and `MADV_DONTNEED` tests (D3, D5, D6, D7). Done:
  "Add Linux discardable-memory storage backend"
  (Ieb4a75392a57f14483a62b33ca283f9c3760f52759dfb863bba0ea24c0e2ee06).
- [x] **1.3.** Record design decisions, eviction strategy research, and
  roadmap in `docs/` (D8, D9). Done: "Document design decisions, eviction
  research, and plan"
  (I147c242a80aa6762df67b292956a3a62d84c9c73a4ad829613280b0da53558ec).
- [x] **1.4.** Implement 100%-safe eviction policies (`src/evict.rs`):
  `Limits`, `Policy`, `SlotList<K>`, `NoEviction`, `Sieve`, and `Lru`, with
  unit and randomized tests (D3, D8, D9). Done: "Add safe eviction policies:
  NoEviction, Sieve, and Lru"
  (Ia74a000ac6e9816573955919f65ef370f52ab27ff9a7022fb59130571e54059e).
- [x] **1.5.** Implement 100%-safe `HashCache<K, S>` and `BTreeCache<K>`
  wrappers with full-slice and subslice reads, `Borrow<Q>` lookups, lazy
  kernel-reclamation removal, and documentation/examples (D3, D4, D5, D6, D9).
  Done: "Add HashCache and BTreeCache with subslice reads"
  (Ib4ab2b4e322041d167a2dda26887f4963cc5305eca8bb114ab92deca98a2e89d).
- [x] **1.6.** Add 256 GiB oversubscription stress test
  (`examples/stress_256gib.rs`), run it beyond host RAM + swap, and document
  behavior and caveats (D10). Done: "Add 256 GiB oversubscription stress test
  and document results"
  (I78a1381af8db1a2ed0f6eb2ab244eb4ba5d66efa7c800b8c07995eee31f72c9f).

## Phase 2: macOS and Windows backends

- [x] **2.0.** Extract shared sentinel backend into `src/sys/madvise.rs`,
  introduce sealed `Backend` trait and backend-generic `HashCache` /
  `BTreeCache`, and export `linux::madvise` (D11). Done: "Extract shared
  sentinel backend into sys/madvise.rs"
  (If595cf1a5326a673f217da989bed794914c6a1abb9b6bf1058237ebcf8841d66).
- [x] **2.1.** macOS backends: `madvise(MADV_FREE_REUSABLE)` (via shared
  `src/sys/madvise.rs`) and Mach `mach_vm_purgable_control`
  (`src/sys/mach.rs`), both exported under `mad_cache::macos::{madvise,
  mach}` with Cargo feature `macos-mach` picking the default, plus a
  cross-backend benchmark example (Q1, D11, D12, OS-1). Done: "Add macOS
  madvise and Mach purgeable backends"
  (I43cf9ab165cc761717405b32847e2106ae9a69e74d457232df5bcf4ac36965a4), verified
  and benchmarked on macOS in "Default macOS to madvise backend and record
  50-round benchmarks"
  (Idb19fd0ae6825850432c50814bc5c2b2344f5a46cb64d534bb1957582cacc32d).
- [x] **2.2.** Windows backends: `VirtualAlloc(MEM_RESET)` (via shared
  `src/sys/madvise.rs`) and `OfferVirtualMemory` / `ReclaimVirtualMemory`
  (`src/sys/win_offer.rs`), both exported under `mad_cache::windows` with a
  Cargo feature (`windows-offer`) picking the default (Q2, D11, D13, OS-2).
  Done: "Add Windows MEM_RESET and OfferVirtualMemory backends"
  (I488ca08853dd6a8354e5bd4465cfb1f5f85884a73edc10a8c7f7947371f997f4), verified
  and benchmarked on Windows in "Record Windows 50-round benchmarks and
  confirm mem_reset default"
  (Idd2889dc00cdf2922ee632da60fc0ea23df58a290921a2c2145a93682faf91a3).

## Revisions

* 2026-12-23: initial plan created for `mad-cache` `0.1.0`.
* 2026-12-23: added and completed step 1.6 (256 GiB oversubscription stress
  test and Linux behavior documentation, D10).
* 2026-12-23: added step 2.0 and updated steps 2.1/2.2 for D11 (shared
  `src/sys/madvise.rs` plus dual macOS and Windows backends selectable by
  submodule and feature flag).
