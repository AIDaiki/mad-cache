# Changelog

## Unreleased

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
