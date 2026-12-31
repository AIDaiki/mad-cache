# mad-cache

`mad-cache` is an OS-reclaimable byte-slice cache for Rust.

The name comes from `madvise` — specifically `madvise(..., MADV_FREE)` on
Linux — together with equivalent discardable-memory primitives on macOS and
Windows. Book-keeping metadata lives in ordinary memory while cached byte
slices live in discardable virtual memory that the operating system may reclaim
automatically under memory pressure.

## Features

* **`HashCache` and `BTreeCache`.** Generic keys (`Eq + Hash` or `Ord`),
  borrowed by every method (`Borrow<Q>`), so a `String`-keyed cache takes a
  `&str` for inserts and lookups alike. Values are `u8` slices (0-byte and
  1-byte slices work cleanly without panicking; deciding whether a slice
  warrants `mmap`/`madvise` belongs to the caller).
* **In-place insertion.** `insert_with` lets you construct a value directly in
  its final mapping. `try_insert_with` also lets the callback return an I/O
  error, for example when reading from a file. Neither requires an extra
  buffer or a copy of the completed value.
* **Optional typed caches.** The `typed` feature supports fixed-size values,
  slices and structs ending in a slice, including reads of individual tail
  elements or ranges without copying the whole value.
* **Multithreaded and async caches (`concurrent`).** `concurrent::HashCache`,
  `concurrent::BTreeCache`, and optional `concurrent::DashCache` (behind
  `--features dashmap`) keep only brief metadata operations under locks while
  all data production, copying, sentinel scanning, OS advising/unmapping,
  waiting, and user callbacks run outside locks. A callback can therefore look
  up other keys in the same cache, as long as
  [key dependencies form no cycle](#key-dependencies-must-not-form-a-cycle).
  Each cache supports both synchronous threads and asynchronous tasks on the
  same instance (zero extra runtime dependencies) and exposes mirror sibling
  traits (`SyncCache` / `blocking::Cache` and `AsyncCache` /
  `asynchronous::Cache`) compatible with `bisync2`, `async-generic`,
  `maybe-async`, and `maybe-async-cfg2`.
* **Subslice reads.** `get_range_into` and `get_range` copy any subslice into a
  caller buffer or `Vec<u8>`, touching and verifying only the backing pages
  covered by that range. Full-slice `get` and reusable-buffer `get_into` are
  also provided. The concurrent caches add `get_range_into_or_insert`, which
  also produces a missing entry, once for all the callers waiting for it.
* **Copy, then verify (`madvise` / `MEM_RESET`).** On Linux
  (`madvise(MADV_FREE)`), macOS (`madvise(MADV_FREE_REUSABLE)`), and Windows
  (`VirtualAlloc(MEM_RESET)`), the shared `src/sys/madvise.rs` backend copies
  the requested bytes first, issues an `AcqRel` fence, and then volatile-reads
  a per-page non-zero aligned `usize` sentinel word. A `u16` offset of `0xffff`
  marks an all-zero page, which requires no verification and allocates no
  physical frame when copying a slice with `insert`. Page size is queried
  at runtime and must be a power of two from 4 to 64 KiB.
* **OS-native purgeable / offer backends.** On macOS, a Mach backend
  (`mach_vm_allocate(..., VM_FLAGS_PURGABLE)` + `mach_vm_purgable_control`) is
  provided alongside `madvise(MADV_FREE_REUSABLE)` under
  `mad_cache::macos::{madvise, mach}`. On Windows (8.1+ / 10+), an
  `OfferVirtualMemory` / `ReclaimVirtualMemory` backend is provided alongside
  `VirtualAlloc(MEM_RESET)` under `mad_cache::windows::{mem_reset, offer}`. By
  default, all platforms use the shared sentinel-verified backend, which
  outperformed both OS-native alternatives in 50-round benchmarks
  ([docs/research/macos-backends.md](docs/research/macos-backends.md),
  [docs/research/windows-backends.md](docs/research/windows-backends.md));
  enable `--features macos-mach` or `--features windows-offer` to make the
  OS-native backend the crate-root default on that platform.
* **Isolated `unsafe`.** `Cargo.toml` denies `unsafe_code` and undocumented
  unsafe blocks; all `unsafe` OS calls live strictly inside `src/sys/`
  submodules (`madvise.rs`, `mach.rs`, and `win_offer.rs`). All book-keeping,
  map wrappers, and eviction algorithms (`src/cache.rs`, `src/evict.rs`) carry
  `#![forbid(unsafe_code)]`.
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

let policy = Policy::Sieve(Limits::both(64 * 1024 * 1024, 1024));
let mut cache = HashCache::<String>::new(policy);
// Keys are borrowed: the cache makes its own `String` from the `&str`.
cache.insert("chunk-0", &[42u8; 8192]).unwrap();

let mut buf = [0u8; 64];
if cache.get_range_into("chunk-0", 4096, &mut buf).unwrap() {
    assert_eq!(buf, [42u8; 64]);
}

let mut ordered = BTreeCache::new(Policy::NoEviction);
ordered.insert(&1u64, b"hello").unwrap();
assert_eq!(ordered.get(&1).as_deref(), Some(b"hello".as_slice()));
```

### Writing directly into the cache

```rust
use mad_cache::{HashCache, Policy};
use std::io::Read;

let mut cache = HashCache::<String>::new(Policy::NoEviction);
cache
    .insert_with("block", 4096, |dst| {
        for (i, byte) in dst.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
    })
    .unwrap();

let mut input = b"hello".as_slice();
cache
    .try_insert_with("message", 5, |dst| input.read_exact(dst))
    .unwrap();
```

Both caches pass the callback exactly the requested number of zeroed bytes,
including an empty slice for length zero. The memory is ordinary writable
memory for the duration of the call. After the callback returns, the cache
records any required page sentinels and makes the mapping reclaimable.

As with `insert`, the cache removes any old value for the key first. If the
new value exceeds policy limits, the cache returns `Ok(false)` without
calling the initializer or evicting other keys. Otherwise, any necessary
victims are evicted before allocation. An initializer error releases the
mapping without installing partial data or restoring removed entries.

All three methods borrow the key, like the lookups. The cache stores
`key.to_owned()` with a new entry and keeps the key it already holds when it
replaces one, so pass `&key`, or a `&str` for a `String` key. A cache keyed
by `&'static str` takes `&"name"`.

### Typed values and slice-tailed structs

Starting with 0.1.1, enable `typed` for typed caches. Add `zerocopy` with
`derive` if you define custom types such as `Frame` below.

```toml
[dependencies]
mad-cache = { version = "0.2.0", features = ["typed"] }
zerocopy = { version = "0.8.66", features = ["derive"] }
```

```rust
use mad_cache::{Policy, typed::HashCache};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, SplitAt};

#[repr(C)]
#[derive(FromBytes, IntoBytes, Immutable, KnownLayout, SplitAt)]
struct Frame {
    width: u32,
    pixels: [u32],
}

let mut cache = HashCache::<u64, Frame>::new(Policy::NoEviction);
cache
    .insert_with(&1, 640 * 480, |frame| {
        frame.width = 640;
        frame.pixels.fill(0xff112233);
    })
    .unwrap();

// Read one row, not the header or the other rows.
let mut row = [0u32; 640];
if cache.get_range_into(&1, 640, &mut row).unwrap() {
    assert_eq!(row[0], 0xff112233);
}
let whole: Option<Box<Frame>> = cache.get(&1);
```

`typed::BTreeCache` has the same operations. For `[T]` and structs ending in
`[T]`, counts and ranges refer to tail elements, not bytes. `get` returns
an owned `Box` including the header, while `get_into` reuses a matching
caller-owned destination. For a fixed-size `T`, omit `SplitAt` and the count:
`cache.insert_with(&key, |value| ...)` initializes one `T`, and `get` returns
`Option<T>`. `try_insert_with` supports fallible initialization in both cases.
Keys are borrowed as in the byte caches.

Values must accept every bit pattern and have no padding or drop glue. Sized
values and tail elements must be nonzero-sized and aligned to at most 4 KiB.
A DST requiring more than 4 KiB alignment due to its header is rejected on
insertion. Empty tails are valid. The writable borrow ends before the OS
can reclaim the memory. Reads copy and verify the requested data. Use the
destination only after a successful read.

### Multithreaded and async caches

Starting with 0.1.2, for multithreaded or mixed sync+async workloads, use
`mad_cache::concurrent` instead of wrapping `HashCache` in a `Mutex`. All heavy
work — producing multi-megabyte objects, copying and verifying discardable
bytes, scanning sentinels, unmapping evicted entries, and running user
callbacks — executes outside cache locks, so a callback can look up other
keys in the same cache:

```toml
[dependencies]
# `concurrent::HashCache` and `concurrent::BTreeCache` need no extra features.
# Enable `dashmap` for sharded `concurrent::DashCache`:
mad-cache = { version = "0.2.0", features = ["dashmap"] }
```

```rust
use std::io;
use std::sync::Arc;
use mad_cache::Policy;
use mad_cache::concurrent::{HashCache, SyncCache};

let cache = Arc::new(HashCache::<String>::new(Policy::NoEviction));
let mut scratch = Vec::new();

// Full three-callback single-flight API:
// 1) `produce` fills a temporarily non-discardable OS mapping (zero copy).
// 2) `use_data` reads directly from that mapping across producer and waiters;
//    when the last pinned reader drops, the mapping becomes OS-discardable.
// 3) `alloc_buf` is called ONLY when the entry is already discardable, so
//    callers can reuse buffers or avoid allocating on the produce/waiter path.
let total = cache.get_or_try_insert_with_buf(
    "archive.cab",
    |alloc| {
        let mut buf = alloc.alloc(4096)?;
        buf.fill(7);
        Ok::<_, io::Error>(buf)
    },
    |data| Ok(data.iter().map(|&b| usize::from(b)).sum::<usize>()),
    |needed| {
        scratch.resize(needed, 0);
        Ok(scratch.as_mut_slice())
    },
).unwrap();
assert_eq!(total, 4096 * 7);
```

Simpler helpers are layered directly over `get_or_try_insert_with_buf` on both
sibling traits (`SyncCache` / `blocking::Cache` and `AsyncCache` /
`asynchronous::Cache`):

* `get_or_try_insert` and `get_or_insert` — 2 callbacks (`produce`, `use_data`)
  with a default `Vec<u8>` copy buffer on already-discardable hits.
* `get_or_try_fetch_with_buf`, `get_or_try_fetch`, and `get_or_fetch` — return
  a `Send + Sync` `CachedSlice` handle directly (for example to hand straight
  to `tokio::task::spawn_blocking` with zero extra copies).
* Direct `get`, `get_into`, `get_range`, `get_range_into`, `insert`,
  `insert_pinned`, and `try_insert_with`.

All these methods borrow the key, in any of its borrowed forms: a cache with
`String` keys takes a `&str` as well as a `&String`. A `get_or_*` hit needs
no owned key, and a miss or an insert makes one to store. Generic code names
the form that it passes in its bound: `C: SyncCache<str>` takes `&str`, and
`C: SyncCache<String>` takes `&String`.

The callbacks above always work on a whole entry. To take a small part out of
a large one, such as one file of an unpacked solid archive, use a range read
(`get_range_into_or_insert`, or `get_range_into_or_try_insert` for other error
types). A hit copies and verifies only the pages of that range. A miss
produces the entry once, however many callers wait for parts of it, and they
all copy their parts before it becomes discardable:

```rust
use mad_cache::Policy;
use mad_cache::concurrent::{HashCache, SyncCache};

let cache = HashCache::<String>::new(Policy::NoEviction);
let offset = 1_000_000;
let mut file = [0u8; 4];
cache
    .get_range_into_or_insert("setup.rar", offset, &mut file, |alloc| {
        // Runs only if the archive is not cached: unpack all of it.
        let mut unpacked = alloc.alloc(4 << 20)?;
        unpacked[offset..offset + 4].copy_from_slice(b"MZ\x90\0");
        Ok(unpacked)
    })
    .unwrap();
assert_eq!(&file, b"MZ\x90\0");
```

Concrete caches (`concurrent::HashCache`, `concurrent::BTreeCache`, and
optional `concurrent::DashCache` enabled via `--features dashmap`) implement
both `SyncCache` and `AsyncCache` on the same instance, and provide zero-cost
`.blocking()` and `.asynchronous()` views for mixed sync+async pipelines. See
[examples/recursive_archive.rs](examples/recursive_archive.rs) for a complete
mixed async-download + sync-unpack nested archive example, which unpacks whole
archives through the callbacks and takes single files out of them with range
reads, and
[examples/bisync2/main.rs](examples/bisync2/main.rs),
[examples/maybe_async/main.rs](examples/maybe_async/main.rs),
[examples/maybe_async_cfg2.rs](examples/maybe_async_cfg2.rs), or
[examples/async_generic.rs](examples/async_generic.rs) for writing shared
sync/async code with `bisync2`, `maybe-async`, `maybe-async-cfg2`, and
`async-generic`.

#### Key dependencies must not form a cycle

The cache holds no lock of its own while your callbacks run, but waiting for
another caller's result is still a dependency between keys. The `get_or_*`
and `get_range_into_or_*` methods wait while another caller's `produce` for
the same key is running, so that all callers share one result. Such waits can
deadlock:

* `produce` for key `A` that requests `A` again waits for itself.
* If `produce` for `X` requests `Y` while another thread's `produce` for `Y`
  requests `X`, each waits for the other.

The cache does not detect such cycles: blocked threads stay blocked, and
futures stay pending until one of them is dropped. Make sure that `produce`
never waits, directly or through other keys, for its own key. Dependencies
that only go one way are safe at any depth, as in
[examples/recursive_archive.rs](examples/recursive_archive.rs), where a file
needs its CAB, the CAB needs a floppy image, and the image needs a download.

Only a running `produce` makes other callers wait, and only those methods
wait for it. `get`, `get_into`, `get_range`, and `get_range_into` report a
miss for a key that is still being produced. The module documentation in
[src/concurrent.rs](src/concurrent.rs) covers the details, including what to
watch for in async code.

## Oversubscribing RAM (256 GiB stress test)

Inserting more data than physical RAM and swap combined **works safely on
default Linux (`vm.overcommit_memory = 0`), but running `Policy::NoEviction`
unbounded is not advised for large or unbounded key spaces.**

Tested with `cargo run --release --example stress_256gib` inserting `256 GiB`
(`16,384 × 16 MiB` chunks, `Policy::NoEviction`) on Linux 7.3 (`94.3 GiB` RAM +
`93.2 GiB` swap = `187.5 GiB`, `systemd-oomd` active):

* **What held up:** all `256 GiB` inserted with `0` errors and `0` OOM kills;
  `183.4 GiB` was cleanly discarded via `pglazyfreed` with **`0.0 MiB` process
  swap**; steady-state RSS stayed at `~73 GiB` (`MemAvailable` at `~81.5 GiB`);
  and all `4,526` surviving full hits (`70.7 GiB`) and `573` subslice hits
  verified bit-exact (`0` corruptions).
* **Why unbounded `Policy::NoEviction` is still not advised:**
  1. **Kernel page tables (`VmPTE`)** are not freed by `MADV_FREE` reclaim and
     grow at ~`2.0 MiB/GiB` (`513.3 MiB` at `256 GiB`) until dead entries are
     lazily detected or removed.
  2. **Sentinel metadata** in normal heap memory grows at `0.5 MiB/GiB` on
     4 KiB pages (`128 MiB` at `256 GiB`) until dead entries are removed.
  3. **Strict overcommit (`vm.overcommit_memory = 2`)** rejects `mmap` with
     `ENOMEM` once `Committed_AS` reaches `CommitLimit` (`Committed_AS` reached
     `280.3 GiB` vs `140.4 GiB` `CommitLimit` during the test).
  4. **VMA limits (`vm.max_map_count`)** default to `65,530` on many Linux
     hosts, capping total live mappings unless bounded by `Limits::entries`.
  5. **Host side effects:** `MADV_FREE` competes on the file LRU (displacing
     host disk cache from `75.0 GiB` to `8.8 GiB`) and under `swappiness = 60`
     caused `~523 MiB` of other idle processes' cold anonymous pages to swap
     out.

See [docs/research/overcommit-256gib.md](docs/research/overcommit-256gib.md) for
the full measurements. For workloads with unbounded distinct keys, prefer
`Policy::Sieve(Limits::both(...))` or `Policy::Lru(Limits::both(...))` — or
`Limits::entries(...)` when leaving physical RAM management to the OS.

## Supported platforms

`mad-cache` 0.2.0 supports the following backends:
* **Linux / Android:** `linux::madvise` (`MADV_FREE`), tested directly.
* **macOS:** both `macos::madvise` (`MADV_FREE_REUSABLE`, default) and
  `macos::mach` (`mach_vm_purgable_control`, opt-in via `--features
  macos-mach`), tested and benchmarked on macOS
  ([docs/research/macos-backends.md](docs/research/macos-backends.md)).
* **Windows (8.1+ / 10+):** both `windows::mem_reset` (`VirtualAlloc` +
  `MEM_RESET`, default) and `windows::offer` (`OfferVirtualMemory` /
  `ReclaimVirtualMemory`, opt-in via `--features windows-offer`), zero external
  dependencies by default, tested and benchmarked on Windows
  ([docs/research/windows-backends.md](docs/research/windows-backends.md)).

## Building and testing

`mad-cache` uses Rust edition 2024. The `rust-version` field in
[Cargo.toml](Cargo.toml) gives the oldest Rust release tested successfully
with this version of the crate. For development, use the latest stable Rust:

```sh
cargo test
```

## Documentation

* [CHANGELOG.md](CHANGELOG.md): release notes, including what's new in 0.2.0
  and how to upgrade from 0.1.
* [AGENTS.md](AGENTS.md): guide for contributors, both humans and AI agents.
* [docs/ideas.md](docs/ideas.md): design decisions, open questions, and ideas.
* [docs/plan.md](docs/plan.md): ordered development plan.
* [docs/research/eviction.md](docs/research/eviction.md): eviction strategy
  analysis.
* [docs/research/concurrent.md](docs/research/concurrent.md): concurrent
  sync/async cache design and lock hierarchy.
* [docs/research/macos-backends.md](docs/research/macos-backends.md): macOS
  50-round `madvise` vs Mach benchmark results.
* [docs/research/windows-backends.md](docs/research/windows-backends.md):
  Windows 50-round `MEM_RESET` vs `OfferVirtualMemory` benchmark results.
* [docs/research/overcommit-256gib.md](docs/research/overcommit-256gib.md):
  256 GiB oversubscription stress test and kernel measurements.

## License

Apache License 2.0, see [LICENSE](LICENSE).
