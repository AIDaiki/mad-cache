# Borrowed Keys Research

Research behind decisions D23 and D24 in [../ideas.md](../ideas.md),
conducted on 2026-12-31 for `mad-cache` `0.2.0`.

## Problem

Through `0.1.2`, a method borrows the key if it only looks an entry up and
takes the key by value if it may store one:

* The byte caches (`HashCache` and `BTreeCache`) and the `typed` caches take
  `&Q` with `K: Borrow<Q>` in `get*`, `contains_key`, `slice_len`, and
  `remove`, and `K` in `insert`, `insert_with`, and `try_insert_with`.
* The `concurrent` traits take `&K` in `get*`, `contains_key`, `slice_len`,
  `remove`, and, since D22, `get_range_into_or_*`. They take `K` in `insert`,
  `insert_pinned`, `try_insert_with`, and the six `get_or_*` methods.

A `get_or_*` call is a lookup first. A useful cache is hit far more often
than it is filled, and a hit only compares the key. Taking `K` by value still
makes the caller build an owned key for every call, such as a `String` or a
`PathBuf`, only to have it dropped. The range reads of D22 borrow the key for
this reason, which left the traits with two conventions for the same kind of
call.

`insert*` is different. It keeps the key, so a caller that has an owned key
and no further use for it loses nothing by handing it over. That is why
`HashMap::insert` takes the key by value, and so do the `insert` methods of
the `moka` and `quick_cache` crates. Callers of a cache often do need the key
again, though: they looked it up before producing the data, or they read the
entry back afterwards. For them a by-value key moves the clone to the call
site instead of saving it. Replacing an entry needs no new key at all, and a
by-value key cannot take advantage of that.

## Options

1. **Keep `K` and add borrowing twins**, as `moka` does with `get_with` and
   `get_with_by_ref`. This is compatible, but it doubles six `get_or_*`
   methods on two traits and keeps the slower form as the default one.
2. **Borrow the key in `get_or_*` only.** This fixes the hit path. The API
   keeps two conventions, and callers have to remember which methods want
   `key` and which want `&key`.
3. **Borrow the key everywhere.** One rule covers the API: a method never
   takes a key away from its caller, and the cache makes its own copy of the
   key when it stores an entry.

**Decision (D23):** Option 3. The byte caches have been published with a
by-value `insert` since `0.1.0`, so this is a breaking change and it is made
in `0.2.0`.

## Form of the borrowed key

Inherent methods take `&Q` with `K: Borrow<Q>`, as the lookups of the byte
caches always have. A method that may store the key also needs
`Q: ToOwned<Owned = K>`, to make an owned key out of the borrowed one:

```rust
pub fn insert<Q>(&mut self, key: &Q, data: &[u8]) -> io::Result<bool>
where
    K: Borrow<Q> + Clone,
    Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
```

`quick_cache::sync::Cache::get_or_insert_with` and
`moka::sync::Cache::get_with_by_ref` have the same `ToOwned<Owned = K>`
bound. A probe with this signature showed how it behaves at call sites:

* `cache.insert("name", data)` works for `String` keys and
  `cache.insert(&key, data)` for any `K: Clone`, because `K` borrows as
  itself.
* The key type is still inferred from the first call: `"name"` makes the
  cache `String`-keyed, and `&1` makes it `i32`-keyed.
* A cache keyed by `&'static str` needs `cache.insert(&"name", data)`,
  because `str::to_owned` returns a `String`. Its lookups keep accepting
  `"name"`.

At this point the sibling traits `SyncCache<K>` and `AsyncCache<K>` took `&K`,
as their lookups did. `Q` needs `Hash + Eq` in the hash caches and `Ord` in
the ordered one, and a trait method can state only one set of bounds.
[Borrowed forms in the sibling traits](#borrowed-forms-in-the-sibling-traits)
describes how they came to take other forms of the key as well.

## Costs

* **One key copy per stored entry.** `to_owned` runs where `0.1` moved the
  key in. Storing an entry also maps memory, copies the entry's bytes, and,
  under `Sieve` and `Lru`, makes the copy of the key that the eviction list
  has always kept, so one more key copy does not change the cost of an
  insert.
* **No new key on replacement in the byte caches.** They take the old entry
  out of the map together with its key and store that key again, so
  `to_owned` runs only for a key that is not in the cache.
* **`K: Sync` instead of `K: Send` in async code.** A future now holds `&K`
  where it used to hold `K`. The concurrent caches already require
  `K: Send + Sync`, so this changes nothing for them. The provided methods
  of `AsyncCache` lose their `K: Send` bound, except `try_insert_with`,
  which needs `K: Sync` in its place.

## Borrowed forms in the sibling traits

D23 left the sibling traits with `&K`. A cache keyed by `String` takes a
`&str` through its inherent methods, but only a `&String` through a view, an
`Arc`, or generic code over `SyncCache<String>` (idea API-2). A trait method
cannot take `&Q` the way an inherent method does: `Q` needs `Hash + Eq` in
the hash caches and `Ord` in the ordered one, and a trait method states one
set of bounds for every implementation.

1. **Require `Hash + Eq + Ord` of every `Q`.** One set of bounds, but keys
   that are only hashable or only ordered could no longer be used through
   the traits at all.
2. **Separate traits for hashed and for ordered caches**, each with its own
   bounds on a method-level `Q`. Generic code names no `Q`, but it has to
   pick a kind of cache, and every sibling trait, alias, and view exists
   twice.
3. **Make the trait parameter the borrowed form.** Since D23 the traits use
   their type parameter only behind a reference, so it need not be the key
   type of the cache, and it need not be sized. A cache keyed by `K`
   implements `SyncCache<Q>` for every `Q` with `K: Borrow<Q>` and
   `Q: ToOwned<Owned = K>`, which includes `K` itself. The bounds on `Q`
   belong to each implementation, where they are free to differ.

**Decision (D24):** Option 3. Code that is written against the traits today
needs no change: `C: SyncCache<String>` still means that the methods take
`&String`. `C: SyncCache<str>` asks for `&str`, and a view or an `Arc` of a
concrete cache takes either without naming anything.

A cache then implements each trait once for every `Q`, and a method that
takes no key, such as `len`, would leave `Q` undetermined when it is called
on a concrete cache. So the traits are split by whether a method takes a
key:

* `ConcurrentCache` keeps the cache-wide operations (`policy`, `len`,
  `is_empty`, `logical_bytes`, `mapped_bytes`, `clear`, `alloc_buf`, and the
  `Backend` type) and loses its type parameter.
* `KeyedCache<Q>` takes over the operations on one key that never wait
  (`contains_key`, `slice_len`, `remove`, `insert`, and `insert_pinned`). It
  is the common supertrait of `SyncCache<Q>` and `AsyncCache<Q>`, as
  `ConcurrentCache` was, so that these calls stay unambiguous where both
  sibling traits are in scope.

A probe with these traits and two toy caches confirmed the call sites:

* Existing bounds compile unchanged, and a function can ask for several
  forms at once (`C: SyncCache<String> + SyncCache<str>`): the argument
  picks the form.
* `C::Backend` stays unambiguous, because it comes from the one trait
  without a parameter.
* Integer literals still resolve (`view.get(&1)` for `u32` keys), and keys
  that are only `Hash + Eq` or only `Ord` work with their own kind of cache.
* The futures of the async trait are `Send` for every `Q: Sync`.

Costs:

* **An import.** Code that calls `insert`, `remove`, `contains_key`, and the
  like through the traits on a concrete receiver imports `KeyedCache` where
  it imported `ConcurrentCache`.
* **`ToOwned` for lookups, too.** One implementation per `Q` covers a whole
  trait, so a form that cannot make a key, such as `&str` for `Arc<str>`
  keys, is not accepted even by `get`. Such a cache takes `&K` through the
  traits, as before.
* **Less to infer from.** The key type no longer fixes the argument type, so
  `view.get(&"name".into())` needs a type, where `view.get("name")` now
  works.

The implementation (plan steps 4.8 to 4.10) bore the probe out. The examples,
which are written against `Cache<String>` and `Cache<ArchiveKey>`, compiled
without a change, and so did the tests, except for calls of the
`view.get(&"name".into())` kind. On a miss, `to_owned` of the borrowed form
runs where `clone` of the key ran before, which is under the metadata lock in
the mutex-based caches, so it must not use the cache either.
