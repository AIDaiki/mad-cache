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

## Phase 3: Multithreaded and async caches

- [x] **3.1.** Document multithreaded and async cache design decisions,
  research (`docs/research/concurrent.md`), and Phase 3 plan (D17–D20). Done:
  "Document concurrent cache design, research, and Phase 3 plan"
  (I6c4144e9daee566974ac66499d786a65eb76b2b6998dc19ef51be1010d0ed40d).
- [x] **3.2.** Prefactor `src/sys/` for two-phase `Pinned` allocations and
  `SharedStorage` concurrent reads (`&self` lock-free reads on `Madvise`,
  per-entry `Mutex` on `Mach` and `WinOffer`), reusing `Pinned` in `new_with`
  (D17). Done: "Add two-phase Pinned allocations and SharedStorage reads to
  sys" (Ie135c50deef57284767d5b5833c5421b9a7c6cd8db585ac37f1e0fdb99d7dc10).
- [x] **3.3.** Add ABA-safe `Evictor::on_hit_if` in `src/evict.rs` for
  concurrent hit recording (D20). Done: "Add Evictor::on_hit_if for ABA-safe
  concurrent hit tracking"
  (I45591c05cb0d5e18962449e3f3ac52851ba4bf02fbebe91ed7a9a0cd392fc0ef).
- [x] **3.4.** Implement `#![forbid(unsafe_code)]` concurrent single-flight
  engine, `PinnedBuf` / `Allocator` / `CachedSlice` / `AccessError`, sibling
  `SyncCache` (`blocking::Cache`) and `AsyncCache` (`asynchronous::Cache`)
  traits + views, and `concurrent::{HashCache, BTreeCache}` with the core
  3-callback and direct APIs (D18, D19, D20). Done: "Add concurrent HashCache,
  BTreeCache, and SyncCache/AsyncCache traits"
  (Ie44e7a21cbc83a03e94d8ccdf7628455b032f2be3cbbcf7ee866f00e1355cb86).
- [x] **3.5.** Add simpler convenience methods (`get_or_try_insert`,
  `get_or_insert`, `get_or_try_fetch_with_buf`, `get_or_try_fetch`,
  `get_or_fetch`) built on the 3-callback core (D19, D20). Done: "Add simpler
  convenience methods built on the three-callback cache core"
  (I94acd27725a53477ccdd9cf2008945bc195240530870a48fc8011aff4ea941e5).
- [x] **3.6.** Add optional `dashmap` feature providing `concurrent::DashCache`
  with lock-free `Policy::NoEviction` and strict lock-hierarchy eviction
  (D18, D20). Done: "Add optional DashMap-backed concurrent::DashCache"
  (Ie95d84976d1e43d9e49dfc32455d9861d303e9222aee4f12e4cb29bb9b9ed7dd).
- [x] **3.7.** Add mixed sync+async recursive archive extraction example and
  update `README.md`, `CHANGELOG.md`, and `AGENTS.md`. Done: "Add recursive
  sync+async archive example and document concurrent caches"
  (I430c9cf3b8af673b7fe75d57f5574866ea3b3f098d629f63f74b1d5b5f5b1d3f).
- [x] **3.8.** Add single-flight range reads (`get_range_into_or_try_insert`,
  `get_range_into_or_insert`, and `RangeError`) to both sibling traits and
  all concurrent caches, so that a hit copies and verifies only the pages of
  the requested range (D22). Done: "Add single-flight range reads to
  concurrent caches"
  (I3efcfecb8f0039ccc9faed17fe3e35efe64118eecdab04c1f99ed4b13b34c57d).
- [x] **3.9.** Take files and CAB archives out of their cached containers
  with range reads in the recursive archive example (D22). Done: "Read files
  by range in the recursive archive example"
  (Iaf61af45afcc1073440010dc5cbc597e833cd0efebd053a727c5177341f3829b).

## Phase 4: Borrowed keys (`0.2.0`)

- [x] **4.1.** Document the decision to borrow the key in every method, the
  research behind it (`docs/research/borrowed-keys.md`), and the Phase 4
  plan (D23). Done: "Document borrowed keys for 0.2.0 and the Phase 4 plan"
  (Id94ad47ad00ecc42ececea31d7d41c0d0b96a113cc21f350a722474a3464823a).
- [x] **4.2.** Borrow the key (`&K`) in the single-flight methods of the
  concurrent caches: `get_or_try_insert_with_buf` and the `get_or_*` helpers
  of both sibling traits (D23). Done: "Borrow the key in the single-flight
  methods of concurrent caches"
  (I33c9f4ce4edb63328fe1ea77f1c57856a4c152492e302dec04861a9adee2bcbe).
- [x] **4.3.** Borrow the key in `insert`, `insert_pinned`, and
  `try_insert_with` of the concurrent caches: `&K` in the traits and `&Q` in
  the inherent methods (D23). Done: "Borrow the key in the insert methods of
  concurrent caches"
  (Ibad7a84f4b27d18935b3b9a676e00f6534c5dbec9b0d81a350fd3e060cfb7b5d).
- [x] **4.4.** Borrow the key (`&Q`) in `insert`, `insert_with`, and
  `try_insert_with` of `HashCache` and `BTreeCache`, storing the old key
  again when an entry is replaced (D23). Done: "Borrow the key in the insert
  methods of HashCache and BTreeCache"
  (Ic7b5f08c334e374a323c0198b53931fe046a4f30d6cc7a767bb89da1922a7314).
- [x] **4.5.** Borrow the key (`&Q`) in `insert`, `insert_with`, and
  `try_insert_with` of the `typed` caches (D23). Done: "Borrow the key in the
  insert methods of typed caches"
  (Ic036b4392a7822f3b93aa114b248711acafeaeb6a6564cc58067f1c88f1cf233).
- [x] **4.6.** Release the breaking changes as `0.2.0`: crate version,
  `CHANGELOG.md`, and `README.md`. Done: "Bump mad-cache to 0.2.0"
  (I8c8ac4487cc097d04d2bf6042c05bfb3085299cf44dffefad3ca503878192b96).
- [x] **4.7.** Document the decision to accept borrowed forms of the key in
  the sibling traits, and the split of `ConcurrentCache` that it needs (D24,
  API-2). Done: "Document borrowed key forms in the sibling traits"
  (I954c61518fc05d60d3f71bc3a6102a81feff500363f264d6b78b075464967dba).
- [x] **4.8.** Look entries up by any borrowed form of the key inside the
  concurrent engine (`MapBackend` and the map adapters), with no change to
  the public API (D24). Done: "Look up entries by borrowed key forms in the
  concurrent engine"
  (If9653697e9e389d5c37bbba7c9005162408bbf464c5339768af580f7c856f71a).
- [x] **4.9.** Split `ConcurrentCache`: keep the operations that take no key
  and drop its type parameter, and move `contains_key`, `slice_len`,
  `remove`, `insert`, and `insert_pinned` to `KeyedCache`, the new common
  supertrait of the sibling traits (D24). Done: "Split the keyed methods of
  ConcurrentCache into KeyedCache"
  (Ibf1612d5bfd262f62cdfdfb495425782a7afe1c98ec6522edbbcb67bbff12aaf).
- [x] **4.10.** Implement `KeyedCache<Q>`, `SyncCache<Q>`, and
  `AsyncCache<Q>` for every borrowed form `Q` of a cache's key (D24, API-2).
  Done: "Accept borrowed key forms in the sibling cache traits"
  (If0f4c5e8e78cc8a170af87fadd186f4b754bd1646cbf6f1de0880759eb4f5a1b).

## Revisions

* 2026-12-23: initial plan created for `mad-cache` `0.1.0`.
* 2026-12-23: added and completed step 1.6 (256 GiB oversubscription stress
  test and Linux behavior documentation, D10).
* 2026-12-23: added step 2.0 and updated steps 2.1/2.2 for D11 (shared
  `src/sys/madvise.rs` plus dual macOS and Windows backends selectable by
  submodule and feature flag).
* 2026-12-29: added Phase 3 for multithreaded and async caches (D17–D20).
* 2026-12-31: added steps 3.8 and 3.9 for single-flight range reads (D22).
* 2026-12-31: added Phase 4 for borrowed keys in `0.2.0` (D23).
* 2026-12-31: added steps 4.7 to 4.10 for borrowed forms of the key in the
  sibling traits (D24). They follow the version bump of step 4.6 and are
  part of `0.2.0`, which is not published yet.
