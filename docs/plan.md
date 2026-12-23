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

- [ ] **2.1.** macOS backend (`src/sys/macos.rs`), verified manually on macOS
  (Q1, OS-1).
- [ ] **2.2.** Windows backend (`src/sys/windows.rs`), verified manually on
  Windows (Q2, OS-2).

## Revisions

* 2026-12-23: initial plan created for `mad-cache` `0.1.0`.
* 2026-12-23: added and completed step 1.6 (256 GiB oversubscription stress
  test and Linux behavior documentation, D10).
