# Changelog

## 0.2.0

Every method that takes a key now borrows it. A cache never takes a key away
from its caller, and it makes its own copy of the key when it stores an entry.
To upgrade from 0.1, pass `&key` where you passed `key`. One case compiles
unchanged with a different meaning: a cache whose key type is inferred from
`cache.insert("name", data)` is now keyed by `String`, not `&'static str`.

* **Breaking:** the single-flight methods of `concurrent::SyncCache` and
  `concurrent::AsyncCache` (`get_or_try_insert_with_buf`, `get_or_try_insert`,
  `get_or_insert`, `get_or_try_fetch_with_buf`, `get_or_try_fetch`, and
  `get_or_fetch`) borrow the key instead of taking it by value, as the range
  reads do. A hit no longer needs an owned key, and a miss makes one to store
  it. The provided methods of `AsyncCache` no longer require `K: Send`.
* **Breaking:** `insert`, `insert_pinned`, and `try_insert_with` of the
  concurrent caches borrow the key as well. The inherent `insert` and
  `insert_pinned` of `concurrent::HashCache`, `concurrent::BTreeCache`, and
  `concurrent::DashCache` take `&Q` with `Q: ToOwned<Owned = K>`, so a
  `String`-keyed cache accepts `cache.insert("name", data)`. The cache stores
  its own copy of the key. The asynchronous `try_insert_with` requires the
  borrowed key to be `Sync` instead of `K: Send`.
* **Breaking:** the type parameter of `concurrent::SyncCache` and
  `concurrent::AsyncCache` is now the type that their methods borrow the key
  as, and it may be unsized. A cache with keys of type `K` implements the
  traits for `K` and for every `Q` with `K: Borrow<Q>` and
  `Q: ToOwned<Owned = K>`. A view or an `Arc` of a `String`-keyed cache thus
  takes a `&str` as well as a `&String`, and generic code asks for `&str`
  keys with `C: SyncCache<str>`. A bound such as `C: SyncCache<String>` keeps
  its meaning. The key type no longer fixes the type of the argument: write
  `view.get("name")` where `view.get(&"name".into())` compiled.
* **Breaking:** `concurrent::ConcurrentCache` keeps only the operations that
  take no key (`policy`, `len`, `is_empty`, `logical_bytes`, `mapped_bytes`,
  `clear`, `alloc_buf`, and the `Backend` type) and no longer has a type
  parameter. `contains_key`, `slice_len`, `remove`, `insert`, and
  `insert_pinned` moved to the new `concurrent::KeyedCache`, which takes the
  same type parameter as `SyncCache` and `AsyncCache` and is their
  supertrait. Bounds on the sibling traits need no change. Import
  `KeyedCache` to call the moved methods on a view or an `Arc`.
* **Breaking:** `insert`, `insert_with`, and `try_insert_with` of `HashCache`
  and `BTreeCache` take the key as `&Q` with `K: Borrow<Q>` and
  `Q: ToOwned<Owned = K>`, as the lookups take `&Q`. Pass `&key`, or a `&str`
  for a `String` key. A cache keyed by `&'static str` takes `&"name"`. The
  cache stores `key.to_owned()` with a new entry and keeps the key it already
  holds when it replaces one.
* **Breaking:** `insert`, `insert_with`, and `try_insert_with` of
  `typed::HashCache` and `typed::BTreeCache` take the key as `&Q` in the same
  way, for sized values and for slice DSTs.

## 0.1.2

* Added the `#![forbid(unsafe_code)]` `concurrent` module with unified
  sync+async `concurrent::HashCache` and `concurrent::BTreeCache` (zero extra
  dependencies) and optional sharded `concurrent::DashCache` behind the
  `dashmap` Cargo feature.
* Added a three-callback single-flight protocol
  (`get_or_try_insert_with_buf`) with `PinnedBuf` / `Allocator`, `CachedSlice`,
  and `AccessError`: metadata locks are never held across callbacks, copies,
  OS mapping calls, or waits, so callbacks can look up other keys in the same
  cache, and waiters share temporarily non-discardable OS mappings until the
  last consumer seals them into discardable memory. Dependencies between keys
  must not form a cycle: a `produce` callback that waits, directly or through
  other keys, for its own key deadlocks.
* Added simpler convenience helpers layered over the three-callback core
  (`get_or_try_insert`, `get_or_insert`, `get_or_try_fetch_with_buf`,
  `get_or_try_fetch`, and `get_or_fetch`) plus direct non-producing reads and
  writes.
* Added single-flight range reads (`get_range_into_or_try_insert` and
  `get_range_into_or_insert`, with `RangeError`) that copy part of an entry
  into a caller's slice. A hit copies and verifies only the pages of that
  range and a miss produces the whole entry once, so a small file can be taken
  out of a large cached archive without copying the rest.
* Added mirror sibling traits `concurrent::SyncCache` (`blocking::Cache`) and
  `concurrent::AsyncCache` (`asynchronous::Cache`) with `.blocking()` and
  `.asynchronous()` zero-cost views, along with runnable examples for mixed
  sync+async recursive archives (`recursive_archive`) and shared sync/async
  code using `bisync2`, `maybe-async`, `maybe-async-cfg2`, and `async-generic`.
* Kept minimum supported Rust version at 1.88 (edition 2024) with zero new
  dependencies in default builds.

## 0.1.1

* `HashCache` and `BTreeCache` now support `insert_with` and
  `try_insert_with` on every backend. Both let a callback write directly into
  the cache's zeroed mapping before it becomes reclaimable, avoiding a
  temporary buffer and a copy. Use `try_insert_with` for fallible operations
  such as `Read::read_exact`. An error leaves no partial value in the cache.
* The optional `typed` feature adds `typed::HashCache` and `typed::BTreeCache`
  for fixed-size values, slices, and structs with a trailing slice. Construct
  values in place and read individual tail elements or ranges by index.
  The feature uses `zerocopy`; default builds gain no new dependencies.
* All backends now require a power-of-two OS page size from 4 to 64 KiB.
* The minimum supported Rust version is now 1.88, down from 1.99. The crate
  still uses Rust edition 2024.

## 0.1.0

Initial release with OS-reclaimable byte slices on Linux, Android, macOS, and
Windows, verified subslice reads, and optional SIEVE and LRU eviction.
