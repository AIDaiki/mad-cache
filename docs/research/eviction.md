# Eviction Strategy Research

Research behind decisions D8 and D9 in [../ideas.md](../ideas.md), conducted
on 2026-12-23 to choose explicit eviction policies alongside `NoEviction` for
`mad-cache` `0.1.0`.

## Problem constraints

`mad-cache` stores variable-sized `u8` slices in OS-reclaimable virtual memory
(one `mmap` allocation per non-empty entry on Linux) while book-keeping lives
in ordinary memory. Key constraints:

1. **Variable entry sizes.** Callers may mix kilobyte slices and multi-megabyte
   chunks (e.g., 4–64 MiB compressed archive chunks and container streams)
   inside the same cache, including entries occupying up to 100% of the byte
   budget.
2. **Mixed workloads and scans.** Sequential reads of large streams often
   interleave with hot shared entries that are expensive to recompute.
3. **Key overwrites.** Callers may replace an existing key with a differently
   sized slice (for instance, replacing a partially decoded prefix with a full
   stream).
4. **O(1) arbitrary removal.** When copy-then-verify detects kernel reclamation
   on `get`, that entry is removed immediately out of order without leaving
   tombstones.
5. **100% safe Rust and zero extra dependencies.** Eviction data structures
   must run under `#![forbid(unsafe_code)]` and work identically for both
   `HashMap`-based (`Eq + Hash`) and `BTreeMap`-based (`Ord`-only) caches.
6. **OS mapping limits.** On Linux, each non-empty entry consumes a VMA counted
   toward `vm.max_map_count` (commonly 65,530 by default). Bounding entry count
   matters independently of bounding bytes.

## Candidate comparison

| Strategy | Safe structure | Hit / Insert / Remove | Scan resistance | Variable sizes (up to 100% budget) | Works with `BTreeMap` (`Ord`-only) | Decision |
| --- | --- | --- | --- | --- | --- | --- |
| No-Eviction | None | O(1) / O(1) / O(1) | OS decides | Trivial | Yes | **Selected (required)** |
| FIFO | Slab list | O(1) / O(1) / O(1) | Poor | Clean | Yes | Rejected (dominated by SIEVE) |
| CLOCK | Circular slab list + `hand` + `visited` | O(1) / O(1) amort. / O(1) | Moderate | Clean | Yes | Rejected (dominated by SIEVE) |
| **SIEVE** (NSDI '24) | Slab list + `hand` + `visited` | O(1) / O(1) amort. / O(1) | Strong on skewed & interleaved scans | Clean (single queue) | Yes | **Selected (primary bounded)** |
| **LRU** | Same slab list | O(1) / strict O(1) / O(1) | Weak on long scans | Clean (single queue) | Yes | **Selected (second bounded)** |
| Batch-sort LRU | Timestamp in map + sort | O(1) / O(N log N) | Weak | Poor when entry > batch slice | Yes | Rejected |
| SLRU / 2Q | 2–3 slab lists | O(1) / O(1) / O(1) | Very strong | Friction: large entry > probationary cap | Yes | Deferred |
| S3-FIFO (SOSP '23) | Small + Main + Ghost queues | O(1) / O(1) amort. / O(1) | Excellent | Friction: 10% small queue < single large entry | Yes | Deferred (candidate for `0.2+`) |
| W-TinyLFU | Count-Min Sketch + SLRU | O(1) | Excellent | Friction + multi-victim mismatch | No (requires `Hash`) | Rejected |
| ARC / LIRS | 4 lists + adaptive target | O(1) | Very strong | Complex adaptive target & ghosts | Yes | Rejected (too complex for `0.1.0`) |

## Rationale for chosen policies

### 1. `NoEviction`

Never evicts proactively; entries leave only on `remove`/`clear` or when `get`
detects OS reclamation. Ideal when the key universe is naturally bounded and
the caller wants the OS kernel alone to govern physical memory retention via
`MADV_FREE`. Documentation must note that unbounded distinct keys without
subsequent reads will grow metadata RAM and VMA count.

### 2. `Sieve` (Zhang et al., NSDI '24)

Built on a safe `u32`-indexed doubly-linked slab (`SlotList<K>`) plus a single
eviction `hand` index and one `visited: bool` per slot:

* **Hit:** sets `visited = true` without relinking pointers.
* **Insert:** inserts at `head` with `visited = false`.
* **Evict:** scans from `hand` (wrapping to `tail` when reaching `NONE`) toward
  `head`, clearing `visited` on visited entries until finding an unvisited
  victim, advances `hand = victim.prev`, and removes the victim.
* **Out-of-order removal (lazy OS reclamation or explicit `remove`):** if
  `hand == removed_slot`, advances `hand = slot.prev` before unlinking.

SIEVE achieves quick demotion of one-hit wonders while keeping a single unified
queue, so an entry taking 50–100% of the byte budget needs no special bypass
logic. Caveat: a single eviction can scan up to N visited entries in the worst
case (O(1) amortized), and an uninterrupted sequential scan exceeding the cache
size with zero hits to hot items will still flush them.

### 3. `Lru`

Reuses the exact same `SlotList<K>` (~25 lines of additional policy logic):
hits move the slot to `head`, inserts push at `head`, and evictions pop from
`tail` in strict worst-case O(1). Including `Lru` alongside `Sieve` gives
callers textbook deterministic eviction order, strict O(1) tail latency, and an
easy A/B baseline against `Sieve` and `NoEviction`.

## Budget limits and key ownership

* **`Limits` struct** exposes both `max_bytes: Option<usize>` and
  `max_entries: Option<usize>`. In particular, `Limits::entries(n)` with
  `max_bytes: None` lets the OS manage physical memory via `MADV_FREE` while
  keeping Linux VMA count (`vm.max_map_count`) strictly bounded.
* **Byte cost accounting** charges `mapped_len.max(128)`: non-empty slices
  charge their exact OS page-rounded `mapped_len` (so a 64 MiB chunk fits in a
  64 MiB budget without surprise fudge factors), while 0-byte entries charge
  128 bytes so they cannot grow unboundedly under a byte-only limit.
* **Key storage in safe Rust:** `std::collections::{HashMap, BTreeMap}` do not
  expose raw entry handles, so `SlotList<K>` holds a clone of `K` (cloned once
  on `insert` for bounded policies, never on `get`/`remove`). Storing `K`
  directly in the map preserves `Borrow<Q>` lookups (e.g. looking up `&str` in
  a `String`-keyed cache) without extra `Arc` heap allocations.
* **Runtime `Policy` enum:** exposing `#[non_exhaustive] pub enum Policy`
  keeps `HashCache<K, S>` and `BTreeCache<K>` signatures clean, lets callers
  switch policies at runtime (e.g. from CLI flags), and leaves room to add
  future policies without breaking SemVer.
