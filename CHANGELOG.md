# Changelog

## Unreleased

* `HashCache` and `BTreeCache` now support `insert_with` and
  `try_insert_with` on every backend. Both let a callback write directly into
  the cache's zeroed mapping before it becomes reclaimable, avoiding a
  temporary buffer and a copy. Use `try_insert_with` for fallible operations
  such as `Read::read_exact`. An error leaves no partial value in the cache.
* The minimum supported Rust version is now 1.88, down from 1.99. The crate
  still uses Rust edition 2024. No dependencies or default features changed.

## 0.1.0

Initial release with OS-reclaimable byte slices on Linux, Android, macOS, and
Windows, verified subslice reads, and optional SIEVE and LRU eviction.
