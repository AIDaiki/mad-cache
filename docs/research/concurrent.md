# Concurrent Cache Design Research

Research behind decisions D17–D22 in [../ideas.md](../ideas.md), conducted on
2026-12-29 to design a multithreading- and async-aware interface for
`mad-cache`. The analysis of dependency cycles between keys (D21) and the
range reads (D22) were added on 2026-12-31.

## Problem constraints

`mad-cache` targets large byte slices (often megabytes per entry), such as
downloaded archive containers, decompressed disk images, and extracted files.
Wrapping the existing single-threaded `HashCache` or `BTreeCache` in a
`std::sync::Mutex` breaks down for two reasons:

1. **Serialized data movement.** Metadata operations (map lookups, eviction
   book-keeping, state transitions) take tens of nanoseconds, whereas
   producing megabytes of data, copying out of discardable memory, scanning
   sentinels, and calling `mmap`/`madvise`/`munmap` take milliseconds to
   seconds. Holding a cache-wide lock across data movement serializes
   unrelated keys.
2. **Deadlocks on recursive callbacks.** Real pipelines resolve nested keys
   recursively inside the same cache — for example, reconstructing an OS
   installation image by downloading a 7zip-compressed floppy image in `async`
   code, unpacking the floppy image on a synchronous CPU worker, locating a
   CAB archive inside it, and unpacking target files from the CAB. Any global
   lock or map shard lock held during user callbacks deadlocks on recursion.

## Lock discipline

All concurrent caches enforce one invariant:

* **No map lock, eviction lock, or `DashMap` shard lock is ever held while
  running user callbacks (`produce`, `use_data`, `alloc_buf`), copying bytes
  out of discardable memory, scanning sentinels, allocating/advising/unmapping
  OS regions, or blocking/awaiting.**

Evicted or replaced storage handles are collected under the metadata lock and
dropped only after releasing all locks so kernel `munmap` / TLB shootdowns
never extend critical sections.

Key and hasher code (`Hash`, `Eq`, `Ord`, `Borrow`, `ToOwned`, `Clone`,
`Drop`, and `BuildHasher`) does run under these locks, as in any map, and
must not use the cache.

## Two-phase storage and three-callback protocol

A single initialization callback (`insert_with`) fits single-threaded inserts
well, because the caller rarely shares a freshly generated object with
concurrent waiters. In a multithreaded cache, callers normally produce data
both to **use** it immediately and to **cache** it for concurrent and future
readers:

1. **Callback 1 — `produce(Allocator<B>) -> Result<PinnedBuf<B>, E>`.** Runs
   once per cache miss (single-flight coalescing). `Allocator::alloc(len)`
   allocates a temporarily **non-discardable** OS mapping (`PinnedBuf<B>`,
   dereferencing to `&mut [u8]`) directly from `mmap` / `VirtualAlloc` /
   non-volatile Mach VM, avoiding any staging buffer. `Allocator::from_slice`
   supports producers whose length is only known after generating a `Vec<u8>`.
2. **Callback 2 — `use_data(CachedSlice<Buf>) -> Result<R, E>`.** Consumes the
   bytes as `&[u8]` (via `Deref<Target = [u8]>`). While an entry is freshly
   produced and still non-discardable, the producing caller and every waiter
   queued during production run `use_data` concurrently on the same pinned
   mapping with **zero copies and zero extra allocations**.
3. **Callback 3 — `alloc_buf(usize) -> Result<Buf, E>`.** Called **only** when
   the entry is already in OS-discardable memory. Because discardable pages
   may never be exposed as `&[u8]`, the cache requests a writable buffer of at
   least `len` bytes, copies and verifies the discardable bytes into it, and
   passes `CachedSlice::Copied` to `use_data`. Separating `alloc_buf` from
   `use_data` avoids allocating a copy buffer on the miss/waiter path where
   the temporarily non-discardable OS mapping is used directly.

When the **last** active consumer drops its `Pinned` lease, it takes exclusive
ownership of `Pinned` by value (statically guaranteeing that no `&[u8]`
references remain), converts it into discardable storage (`fill_sentinels` +
`madvise` / `MEM_RESET` / `VM_PURGABLE_VOLATILE` / `OfferVirtualMemory`)
outside all cache locks, and installs the `Arc<B::Shared>` entry into the
cache under policy limits.

### Entry state machine

An entry in the map is either:

* `Discardable(Arc<B::Shared>)` — steady-state cached entry with **zero**
  waiter, `Condvar`, or `Waker` memory overhead. On `Madvise` (default on
  Linux, macOS, and Windows), `B::Shared` is `Madvise` itself and supports
  lock-free parallel `&self` reads. On `Mach` and `WinOffer`, `B::Shared`
  uses a per-entry `Mutex` so unrelated keys never contend.
* `Active(Arc<ActiveEntry<B>>)` — transient in-flight state holding a `Mutex`,
  a `Condvar` (for sync waiters), and a `Waker` slot table (for async
  waiters):
  * `Producing` -> `Consuming` (producer succeeded; all sync and async waiters
    wake and run `use_data` on `Arc<B::Pinned>`).
  * `Producing` -> `Failed` (producer returned `Err`, panicked, or its async
    future was cancelled; RAII `ProducerGuard` detaches the entry from the map
    before waking waiters so they cleanly retry with their own callbacks and
    error types).
  * `Consuming` -> `Sealing` (last holder dropped; RAII `SealingGuard` ensures
    even a panic during `K::clone` wakes `Sealing` waiters).
  * `Sealing` -> `Sealed(Option<Arc<B::Shared>>)` (installed in map, or `None`
    if oversized / invalidated / OS error).

Every `+1` to the `holders` count is paired with an RAII guard
(`ProducerGuard`, sync wait guard, `WaitFuture`, or `PinnedLease`). If an
async waiter future is cancelled even after being woken into `Consuming`, its
`Drop` releases its holder count and triggers sealing if it was the last
holder, preventing leaked pins or hung entries.

### Dependency cycles between keys

The lock discipline removes the deadlocks that cache locks would cause: a
callback can use the same cache because no lock is held around it. It does
not make every use of the cache deadlock-free, because single-flight
coalescing is itself a wait.

Only two of the states above make a caller wait:

* `Producing`: single-flight callers (`get_or_*` and `get_range_into_or_*`)
  wait until the producer's `produce` returns or fails. `produce` is user
  code and can take arbitrarily long.
* `Sealing`: callers wait for the sentinel scan, the OS advisory call, and a
  metadata update. No callback runs, so this wait is short and bounded.

`Consuming`, `Sealed`, and discardable entries are served at once. The
non-producing reads (`get`, `get_into`, `get_range`, and `get_range_into`)
treat `Producing` as a miss instead of waiting.

A caller that waits in `Producing` while it is itself inside `produce` for
another key adds an edge to a wait-for graph between keys. A cycle in that
graph never resolves:

* `produce` for `A` requests `A`. The nested call finds `A` in `Producing`
  and waits for the very `produce` it runs in.
* `produce` for `X` requests `Y` while another thread's `produce` for `Y`
  requests `X`. Each nested call waits for the other thread's `produce`.

Sync callers block on the `Condvar` forever and async callers are never
woken. Mixed cycles behave the same way, since both kinds of callers share
`ActiveEntry`. Every other caller waiting for one of those keys is stuck
with them. Dropping a future that takes part in the cycle marks its flight
`Failed`, which wakes the waiters and lets one of them produce the key
itself. A cycle of blocked threads has no such way out.

Once `produce` returns, the entry is `Consuming` and nobody waits for it any
more. `use_data` can therefore request its own key again.

The same wait explains two hazards in async code. A producing future keeps
its key in `Producing` until it completes or is dropped, so waiters make no
progress while nobody polls it. A blocking `SyncCache` call inside an async
task blocks the executor thread while it waits, which deadlocks if the
producer needs that thread. `asynchronous::View` exposes only `AsyncCache` so
that async code cannot block by accident.

**Decision (D21):** Document dependency cycles instead of detecting them.
Detection would need a wait-for graph spanning threads and async tasks,
maintained on every wait. The workloads this cache targets have naturally
acyclic dependencies (file -> archive -> disk image -> download), and callers
that only want to look at a key without depending on it have the
non-producing reads.

## Unified sync+async vs. three separate implementations

We evaluated splitting into three implementations (`sync`-only, `async`-only,
and `sync+async`) versus one unified implementation per map backend:

| Criterion | 3 separate implementations | 1 unified implementation per map |
| --- | --- | --- |
| Steady-state cached entry cost | `Arc<B::Shared>` | `Arc<B::Shared>` (identical: 0 extra bytes) |
| Transient in-flight cost | ~48 B (sync) / ~24 B (async) / ~80 B (mixed) | ~80 B while producing a multi-MiB entry |
| External dependencies | None | None (`std::sync::Condvar` + `std::task::Waker`) |
| Type matrix (3 maps × modes) | 9 concrete cache types | 3 concrete cache types |
| Mixed sync+async interop | Requires choosing `mixed` up front | Always works (sync wakes async and vice versa) |
| Accidental blocking in async | Prevented by separate types | Prevented via `.asynchronous()` / `.blocking()` views & traits |

**Decision (D18):** Implement **one unified concurrent cache per map**
(`concurrent::HashCache`, `concurrent::BTreeCache`, and optional
`concurrent::DashCache`). Because `ActiveEntry` is freed the moment an entry
seals, steady-state cached entries pay zero overhead, and mixed workloads
(async downloads + sync CPU-bound extraction sharing one cache) work without
extra wrappers or runtime dependencies.

## Sibling traits for `bisync2` / `async-generic` / `maybe-async`

Generic libraries using `bisync2`, `maybe-async`, `maybe-async-cfg2`, or
`async-generic` write logic once in `async`/`await` style and strip `async` /
`.await` for blocking builds while swapping the imported trait:

* Expose two sibling traits with **identical method names and mirror
  signatures** (modulo `async`/`.await` and `+ Send` futures):
  * `concurrent::SyncCache<Q>` (also exported as `concurrent::blocking::Cache`)
  * `concurrent::AsyncCache<Q>` (also exported as
    `concurrent::asynchronous::Cache`)

  `Q` is the type that the methods borrow the key as, and a cache implements
  both traits for every borrowed form of its key
  ([borrowed-keys.md](borrowed-keys.md)).
* Concrete cache types do **not** define conflicting inherent methods of the
  same names (which in Rust would shadow the trait methods on concrete types).
  Instead, callers either import one sibling trait or call `.blocking()` /
  `.asynchronous()` zero-cost views (`blocking::View` implements only
  `SyncCache`; `asynchronous::View` implements only `AsyncCache`).
* Passing owned `Allocator<B>` to `produce` and owned `CachedSlice<Buf>` to
  `use_data` avoids higher-ranked lifetime bounds (`for<'a> FnOnce(&'a [u8])`)
  and unstable `AsyncFnOnce::CallOnceFuture: Send` bounds, allowing
  `-> impl Future<Output = ...> + Send` on stable Rust 1.88+ with zero boxing
  and enabling zero-copy handoff of `CachedSlice` into
  `tokio::task::spawn_blocking`.

## Convenience layers on top of the three-callback core

All simpler cache-fill helpers are implemented as default methods on both
sibling traits directly in terms of `get_or_try_insert_with_buf`:

* `get_or_try_insert(&key, produce, use_data)` — uses a default `Vec<u8>`
  copy buffer, returning `Result<R, E>`.
* `get_or_insert(&key, produce, use_data)` — infallible consumer with an
  `io::Result` producer and default `Vec<u8>` copy buffer.
* `get_or_try_fetch_with_buf(&key, produce, alloc_buf)` — returns
  `Result<CachedSlice<Buf>, AccessError<E>>` directly without a consumer
  callback.
* `get_or_try_fetch(&key, produce)` / `get_or_fetch(&key, produce)` —
  1-callback helpers returning `CachedSlice` (`Vec<u8>` copy buffer on
  discardable hits, zero copy on pinned hits).
* Direct non-producing reads (`get`, `get_into`, `get_range`, `get_range_into`)
  and direct writes (`insert`, `insert_pinned`, `try_insert_with`) mirror the
  single-threaded caches while keeping all data movement outside locks.

## Range reads with production on a miss

The three-callback protocol always works on a whole entry. That is the right
shape for a consumer that needs all of it, such as unpacking a downloaded
archive, and it costs nothing while the entry is pinned. On a hit in
discardable memory it is expensive: discardable pages are never lent out as a
slice, so `alloc_buf` must provide room for the whole entry and the cache
copies and verifies every page of it.

The workload this cache targets often needs far less. Installing one
10–100 KiB file out of a solid archive that unpacks to 10–100 MiB would copy
the whole unpacked stream to use a thousandth of it. The single-threaded
caches avoid this with `get_range_into`, which touches only the pages of the
requested range (D6). The concurrent caches have the same non-producing
`get_range_into`, but pairing it with a separate insert on a miss gives up
single-flight coalescing: every thread that misses unpacks the archive
itself.

**Decision (D22):** Add `get_range_into_or_try_insert(&key, offset, dst,
produce)` to both sibling traits, with an `io::Result` variant
`get_range_into_or_insert`:

* On a hit in discardable memory, copy `slice[offset..offset + dst.len()]`
  into `dst` and verify only the pages of that range. Other pages of the
  entry may be gone without anyone noticing or caring.
* On a miss, or when a page of the range was reclaimed (the entry is then
  dropped), join the single flight for the key: one caller runs `produce`
  for the whole slice, and it and every waiter copy their ranges from the
  pinned mapping before the last of them seals it.
* A range that exceeds the slice is `RangeError::OutOfBounds`. A slice that
  this call produced stays cached. The `io::Result` variant reports it as
  `UnexpectedEof`, like `read_exact_at` past the end of a file.
* The key is borrowed, as in `get_range_into`. These reads are mostly hits,
  and a hit should not have to build or clone an owned key (a `String`, say)
  just to drop it again. Only a miss clones the key, to store it.

The range reads share `ActiveEntry` with the three-callback methods, so a
range read can wait for a flight that a callback-based caller started and the
other way round. They are a second driver over the same engine
(`run_range_sync` and `run_range_async`) rather than a helper over
`get_or_try_insert_with_buf`, whose `alloc_buf(len)` contract cannot express
a partial copy.

## `DashMap` integration and lock ordering

`DashCache<K, S, B>` (behind the optional `dashmap` Cargo feature so default
builds remain dependency-free) stores entries in `dashmap::DashMap` shards:

* Under `Policy::NoEviction`, `DashCache` acquires **zero global locks**:
  lookups, hits, inserts, removals, and lazy reclamation use only per-shard
  locks and `AtomicUsize` counters.
* Under bounded policies (`Policy::Sieve` and `Policy::Lru`), `DashCache`
  enforces a strict lock hierarchy to rule out AB-BA shard/evictor deadlocks:
  1. **Level 1:** `evictor_mutex` (global O(1) eviction list only).
  2. **Level 2:** `DashMap` shard lock (never acquire `evictor_mutex` while
     holding any `DashMap` guard).
  3. **Level 3:** `ActiveEntry.state` mutex (always acquired alone, never
     nested with Level 1 or Level 2).
* Each entry carries a monotonic `u64` generation ID checked via
  `Evictor::on_hit_if` and `DashMap::remove_if`, eliminating handle-reuse ABA
  races when recording hits or lazily removing OS-reclaimed entries outside
  locks.
