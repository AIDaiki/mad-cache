// Copyright (C) 2026 The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Typed caches for fixed-size values, slices and slice-tailed structs.
//!
//! Enable `typed` and, for custom structs, enable the `derive` feature of
//! `zerocopy` in your application. Values must have no padding or drop glue
//! and accept every bit pattern: a destination can temporarily contain
//! reclaimed bytes before verification. Only initializers borrow the mapping;
//! reads always copy into independently owned memory.
//!
//! For a slice DST, lengths, indices and ranges count **tail elements**.
//! Whole-value reads include the header. Memory accounting stays in bytes.
//!
//! ```
//! use mad_cache::{Policy, typed::HashCache};
//! use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, SplitAt};
//!
//! #[derive(FromBytes, IntoBytes, Immutable, KnownLayout, SplitAt)]
//! #[repr(C)]
//! struct Samples {
//!     rate: u32,
//!     values: [f32],
//! }
//!
//! let mut cache = HashCache::<String, Samples>::new(Policy::NoEviction);
//! cache.insert_with("left", 1024, |samples| {
//!     samples.rate = 48000;
//!     samples.values[42] = 0.5;
//! })?;
//! let samples: Box<Samples> = cache.get("left").unwrap();
//! assert_eq!(samples.rate, 48000);
//! assert_eq!(cache.get_element("left", 42)?, Some(0.5));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Every method borrows the key, as in the byte caches: `"left"` above is a
//! `&str` for a `String` key.
//!
//! Fixed-size values omit the element count. Slices have no header:
//!
//! ```
//! use mad_cache::{Policy, typed::BTreeCache};
//! let mut fixed = BTreeCache::<u32, u64>::new(Policy::NoEviction);
//! fixed.insert_with(&1, |v| *v = 42)?;
//! assert_eq!(fixed.get(&1), Some(42));
//! let mut slices = BTreeCache::<u32, [u16]>::new(Policy::NoEviction);
//! slices.insert(&1, &[10, 20, 30])?;
//! assert_eq!(slices.get_range(&1, 1..), Ok(Some(vec![20, 30])));
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! Construction rejects zero-sized values and tail elements at compile
//! time. Empty slices of nonzero-sized elements are supported.
//!
//! ```compile_fail,E0080
//! use mad_cache::{Policy, typed::HashCache};
//! let _ = HashCache::<u8, ()>::new(Policy::NoEviction);
//! ```
//!
//! ```compile_fail,E0080
//! use mad_cache::{Policy, typed::BTreeCache};
//! let _ = BTreeCache::<u8, [()]>::new(Policy::NoEviction);
//! ```
//!
//! Sized values and tail elements must not require alignment above 4 KiB.
//! A stricter alignment on a DST header is checked when inserting the value.
//!
//! ```compile_fail,E0080
//! use mad_cache::{Policy, typed::HashCache};
//! use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};
//! #[derive(FromBytes, Immutable, IntoBytes, KnownLayout)]
//! #[repr(C, align(8192))]
//! struct TooAligned([u8; 8192]);
//! let _ = HashCache::<u8, TooAligned>::new(Policy::NoEviction);
//! ```

#![forbid(unsafe_code)]

use std::borrow::Borrow;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash};
use std::io;
use std::marker::PhantomData;
use std::mem::{align_of_val, needs_drop, size_of_val};
use std::ops::RangeBounds;

use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes, KnownLayout, SplitAt};

use crate::sys::MIN_PAGE_SIZE;
use crate::{Backend, DefaultBackend, OutOfBounds, Policy, cache};

/// A byte-safe value. Automatically implemented for sized values and for
/// slice DSTs implementing [`SplitAt`]. The metadata is `()` or `usize`,
/// respectively. Derive the zerocopy traits, not this trait.
pub trait CacheValue<M>:
    KnownLayout<PointerMetadata = M> + FromBytes + IntoBytes + Immutable
{
    /// The value itself for a sized type, or the trailing slice's element.
    type Unit;
}

impl<T: KnownLayout<PointerMetadata = ()> + FromBytes + IntoBytes + Immutable> CacheValue<()>
    for T
{
    type Unit = T;
}

impl<T: ?Sized + SplitAt + FromBytes + IntoBytes + Immutable> CacheValue<usize> for T {
    type Unit = T::Elem;
}

/// A typed hash cache. `V` may be a sized value, `[T]`, or a slice DST.
pub type HashCache<K, V, S = RandomState, B = DefaultBackend> =
    Cache<cache::HashCache<K, S, B>, V, <V as KnownLayout>::PointerMetadata>;

/// A typed ordered cache with the same value support as [`HashCache`].
pub type BTreeCache<K, V, B = DefaultBackend> =
    Cache<cache::BTreeCache<K, B>, V, <V as KnownLayout>::PointerMetadata>;

/// Common implementation of [`HashCache`] and [`BTreeCache`]. The metadata
/// parameter selects sized or slice-DST methods without per-entry overhead.
pub struct Cache<C, V: ?Sized, M> {
    inner: C,
    value: PhantomData<(Box<V>, M)>,
}

impl<C, V: ?Sized + CacheValue<M>, M> Cache<C, V, M> {
    fn wrap(inner: C) -> Self {
        const {
            assert!(
                size_of::<V::Unit>() > 0,
                "zero-sized values and elements are unsupported"
            );
            assert!(
                align_of::<V::Unit>() <= MIN_PAGE_SIZE,
                "alignment exceeds 4096 bytes"
            );
            assert!(!needs_drop::<V>(), "cached values must not need drop");
        }
        Self {
            inner,
            value: PhantomData,
        }
    }
}

impl<K, V: ?Sized + CacheValue<M>, M, B: Backend> Cache<cache::HashCache<K, RandomState, B>, V, M> {
    /// Creates an empty hash cache with the given eviction policy.
    pub fn new(policy: Policy) -> Self {
        Self::wrap(cache::HashCache::new(policy))
    }

    /// Reserves space for at least `capacity` keys.
    pub fn with_capacity(policy: Policy, capacity: usize) -> Self {
        Self::wrap(cache::HashCache::with_capacity(policy, capacity))
    }
}

impl<K, V: ?Sized + CacheValue<M>, M, S, B> Cache<cache::HashCache<K, S, B>, V, M> {
    /// Creates a hash cache with a custom hash builder.
    pub fn with_hasher(policy: Policy, hasher: S) -> Self {
        Self::wrap(cache::HashCache::with_hasher(policy, hasher))
    }

    /// Reserves space for at least `capacity` keys with a custom hash builder.
    pub fn with_capacity_and_hasher(policy: Policy, capacity: usize, hasher: S) -> Self {
        Self::wrap(cache::HashCache::with_capacity_and_hasher(
            policy, capacity, hasher,
        ))
    }
}

impl<K, V: ?Sized + CacheValue<M>, M, B> Cache<cache::BTreeCache<K, B>, V, M> {
    /// Creates an empty ordered cache with the given eviction policy.
    pub fn new(policy: Policy) -> Self {
        Self::wrap(cache::BTreeCache::new(policy))
    }
}

// A mapping is page-aligned. For zero bytes there is no mapping and the
// byte cache's empty slice need only be aligned to one byte.
#[cold]
fn with_aligned_empty<R>(f: impl FnOnce(&mut [u8]) -> R) -> R {
    #[repr(C, align(4096))]
    struct AlignedEmpty([u8; 0]);
    f(&mut AlignedEmpty([]).0)
}

fn initialize<V: ?Sized + FromBytes + IntoBytes + KnownLayout>(
    bytes: &mut [u8],
    init: impl FnOnce(&mut V) -> io::Result<()>,
) -> io::Result<()> {
    let populate = |dst: &mut [u8]| {
        let value = V::mut_from_bytes(dst).map_err(|_| io::ErrorKind::InvalidInput)?;
        // The header can require stricter alignment than the tail. On
        // stable Rust only a value exposes the full alignment of a DST.
        if align_of_val(value) > MIN_PAGE_SIZE {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        init(value)
    };
    if bytes.is_empty() {
        with_aligned_empty(populate)
    } else {
        populate(bytes)
    }
}

// IntoBytes rules out both fixed and length-dependent padding. Thus the
// zero-tail size is the header size, and the byte length determines the
// element count uniquely, without a second map or an in-band length word.
fn tail_len<V: ?Sized + SplitAt>(bytes: usize) -> Option<usize> {
    let tail = bytes.checked_sub(V::size_for_metadata(0)?)?;
    tail.checked_div(size_of::<V::Elem>())
}

// The two maps differ only in key bounds and the optional hash builder.
// Keep typed operations on top of the byte API so eviction and verification
// always take the same path as untyped reads and writes.
macro_rules! cache_api {
    ($map:ident $(<$s:ident>)?, $($bound:tt)+) => {
        impl<K, V: ?Sized + CacheValue<M>, M, $($s: BuildHasher,)? B: Backend>
            Cache<cache::$map<K, $($s,)? B>, V, M>
        where
            K: $($bound)+,
        {
            /// Returns the eviction policy.
            pub fn policy(&self) -> Policy {
                self.inner.policy()
            }

            /// Counts tracked entries, including unobserved discards.
            pub fn len(&self) -> usize {
                self.inner.len()
            }

            /// Returns whether there are no tracked entries.
            pub fn is_empty(&self) -> bool {
                self.inner.is_empty()
            }

            /// Returns the total logical size in bytes, including headers.
            pub fn logical_bytes(&self) -> usize {
                self.inner.logical_bytes()
            }

            /// Returns the total page-rounded mapping size in bytes.
            pub fn mapped_bytes(&self) -> usize {
                self.inner.mapped_bytes()
            }

            /// Drops all entries and releases their mappings.
            pub fn clear(&mut self) {
                self.inner.clear();
            }

            /// Checks metadata without touching pages or updating recency.
            pub fn contains_key<Q: ?Sized + $($bound)+>(&self, key: &Q) -> bool
            where
                K: Borrow<Q>,
            {
                self.inner.contains_key(key)
            }

            /// Removes an entry, returning whether the key was present.
            pub fn remove<Q: ?Sized + $($bound)+>(&mut self, key: &Q) -> bool
            where
                K: Borrow<Q>,
            {
                self.inner.remove(key)
            }

            /// Copies the whole value, including any header. Removes the old
            /// value first. Policy rejection returns `Ok(false)`. The key is
            /// borrowed, and stored as in the byte caches.
            pub fn insert<Q: ?Sized + $($bound)+ + ToOwned<Owned = K>>(
                &mut self,
                key: &Q,
                value: &V,
            ) -> io::Result<bool>
            where
                K: Borrow<Q> + Clone,
            {
                if align_of_val(value) > MIN_PAGE_SIZE {
                    self.inner.remove(key);
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                self.inner.insert(key, value.as_bytes())
            }

            /// Reads the whole value into a destination of exactly the same
            /// size. Returns false on size mismatch, miss or discard. Only use
            /// the destination's contents on success.
            pub fn get_into<Q: ?Sized + $($bound)+>(&mut self, key: &Q, dst: &mut V) -> bool
            where
                K: Borrow<Q>,
            {
                self.inner.slice_len(key) == Some(size_of_val(dst))
                    && self.inner.get_range_into(key, 0, dst.as_mut_bytes()) == Ok(true)
            }
        }

        impl<K, V: CacheValue<()>, $($s: BuildHasher,)? B: Backend>
            Cache<cache::$map<K, $($s,)? B>, V, ()>
        where
            K: $($bound)+,
        {
            /// Initializes a zeroed value directly in the cache mapping.
            /// Policy rejection returns `Ok(false)` without calling `init`.
            pub fn insert_with<Q: ?Sized + $($bound)+ + ToOwned<Owned = K>>(
                &mut self,
                key: &Q,
                init: impl FnOnce(&mut V),
            ) -> io::Result<bool>
            where
                K: Borrow<Q> + Clone,
            {
                self.try_insert_with(key, |value| {
                    init(value);
                    Ok(())
                })
            }

            /// Fallible in-place insertion. An error releases the mapping;
            /// replacement and any preceding evictions are not rolled back.
            pub fn try_insert_with<Q: ?Sized + $($bound)+ + ToOwned<Owned = K>>(
                &mut self,
                key: &Q,
                init: impl FnOnce(&mut V) -> io::Result<()>,
            ) -> io::Result<bool>
            where
                K: Borrow<Q> + Clone,
            {
                self.inner.try_insert_with(key, size_of::<V>(), |dst| initialize(dst, init))
            }

            /// Returns a verified value without heap allocation.
            pub fn get<Q: ?Sized + $($bound)+>(&mut self, key: &Q) -> Option<V>
            where
                K: Borrow<Q>,
            {
                let mut out = V::new_zeroed();
                self.inner.get_range_into(key, 0, out.as_mut_bytes()).ok()?
                    .then_some(out)
            }
        }

        impl<K, V: ?Sized + CacheValue<usize> + SplitAt, $($s: BuildHasher,)? B: Backend>
            Cache<cache::$map<K, $($s,)? B>, V, usize>
        where
            K: $($bound)+,
        {
            /// Returns the trailing element count without checking residency.
            pub fn slice_len<Q: ?Sized + $($bound)+>(&self, key: &Q) -> Option<usize>
            where
                K: Borrow<Q>,
            {
                tail_len::<V>(self.inner.slice_len(key)?)
            }

            /// Initializes a zeroed header and `count` tail elements in place.
            /// For `[T]`, the header is empty. A zero count is valid.
            pub fn insert_with<Q: ?Sized + $($bound)+ + ToOwned<Owned = K>>(
                &mut self,
                key: &Q,
                count: usize,
                init: impl FnOnce(&mut V),
            ) -> io::Result<bool>
            where
                K: Borrow<Q> + Clone,
            {
                self.try_insert_with(key, count, |value| {
                    init(value);
                    Ok(())
                })
            }

            /// Like `insert_with`, but forwards initializer errors. Invalid
            /// sizes remove the old key without calling the initializer.
            pub fn try_insert_with<Q: ?Sized + $($bound)+ + ToOwned<Owned = K>>(
                &mut self,
                key: &Q,
                count: usize,
                init: impl FnOnce(&mut V) -> io::Result<()>,
            ) -> io::Result<bool>
            where
                K: Borrow<Q> + Clone,
            {
                let Some(len) = V::size_for_metadata(count) else {
                    self.inner.remove(key);
                    return Err(io::ErrorKind::InvalidInput.into());
                };
                self.inner.try_insert_with(key, len, |dst| initialize(dst, init))
            }

            /// Returns the verified header and tail in one aligned allocation.
            /// A miss, discard or allocation failure returns `None`.
            pub fn get<Q: ?Sized + $($bound)+>(&mut self, key: &Q) -> Option<Box<V>>
            where
                K: Borrow<Q>,
            {
                let mut out = V::new_box_zeroed_with_elems(self.slice_len(key)?).ok()?;
                self.inner.get_range_into(key, 0, out.as_mut_bytes()).ok()?
                    .then_some(out)
            }

            /// Copies only `dst.len()` tail elements starting at `offset`.
            /// Only use `dst` on `Ok(true)`. Bounds errors are in elements.
            pub fn get_range_into<Q: ?Sized + $($bound)+>(
                &mut self,
                key: &Q,
                offset: usize,
                dst: &mut [V::Elem],
            ) -> Result<bool, OutOfBounds>
            where
                K: Borrow<Q>,
                V::Elem: FromBytes + IntoBytes,
            {
                // An overflow cannot be in bounds: mappings fit in isize::MAX.
                // Delegate even that case so a missing key is still a miss and
                // a successful lookup only hashes or searches once.
                let start = V::size_for_metadata(offset).unwrap_or(usize::MAX);
                self.inner.get_range_into(key, start, dst.as_mut_bytes())
                    .map_err(|err| OutOfBounds {
                        offset,
                        len: dst.len(),
                        slice_len: tail_len::<V>(err.slice_len).unwrap_or(0),
                    })
            }

            /// Returns the tail element at `index` on a verified hit.
            pub fn get_element<Q: ?Sized + $($bound)+>(
                &mut self,
                key: &Q,
                index: usize,
            ) -> Result<Option<V::Elem>, OutOfBounds>
            where
                K: Borrow<Q>,
                V::Elem: FromBytes + IntoBytes,
            {
                let mut out = V::Elem::new_zeroed();
                let hit = self.get_range_into(key, index, std::slice::from_mut(&mut out))?;
                Ok(hit.then_some(out))
            }

            /// Returns a verified range of tail elements. Bounds are in
            /// elements. A miss, discard or allocation failure yields `None`.
            pub fn get_range<Q: ?Sized + $($bound)+>(
                &mut self,
                key: &Q,
                range: impl RangeBounds<usize>,
            ) -> Result<Option<Vec<V::Elem>>, OutOfBounds>
            where
                K: Borrow<Q>,
                V::Elem: FromBytes + IntoBytes,
            {
                let Some(count) = self.slice_len(key) else {
                    return Ok(None);
                };
                let (offset, len) = cache::resolve_range(range, count)?;
                let Ok(mut out) = V::Elem::new_vec_zeroed(len) else {
                    return Ok(None);
                };
                let hit = self.get_range_into(key, offset, &mut out)?;
                Ok(hit.then_some(out))
            }
        }
    };
}

cache_api!(HashCache<S>, Eq + Hash);
cache_api!(BTreeCache, Ord);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;
    use crate::sys::{Madvise, sealed::Storage};
    use std::hash::{BuildHasherDefault, DefaultHasher};

    #[repr(C)]
    #[derive(FromBytes, IntoBytes, Immutable, KnownLayout, SplitAt)]
    struct Packet {
        sequence: u32,
        words: [u32],
    }

    #[repr(C, align(4096))]
    #[derive(FromBytes, IntoBytes, Immutable, KnownLayout)]
    struct Page([u8; 4096]);

    #[test]
    fn sized_and_maximally_aligned_values() {
        let policy = Policy::Lru(Limits::entries(1));
        let mut cache = HashCache::<String, Page>::with_capacity(policy, 2);
        assert_eq!(cache.policy(), policy);
        let stored = cache.insert_with("a", |page| {
            assert_eq!(std::ptr::from_ref(page).addr() % MIN_PAGE_SIZE, 0);
            assert!(page.0.iter().all(|&byte| byte == 0));
            page.0[4095] = 42;
        });
        assert!(stored.unwrap());
        let mut out = Page::new_zeroed();
        assert!(cache.get_into("a", &mut out));
        assert_eq!(out.0[4095], 42);
        assert!(cache.insert("b", &out).unwrap());
        assert!(!cache.contains_key("a"));
        assert_eq!(cache.get("b").unwrap().0[4095], 42);
        assert_eq!(cache.logical_bytes(), 4096);
        assert!(cache.remove("b"));
        assert!(cache.is_empty());
    }

    #[test]
    fn slices_are_counted_in_elements_including_empty_slices() {
        let mut cache = BTreeCache::<u32, [Page]>::new(Policy::NoEviction);
        let stored = cache.insert_with(&1, 0, |pages| assert!(pages.is_empty()));
        assert!(stored.unwrap());
        assert_eq!(cache.slice_len(&1), Some(0));
        assert_eq!(cache.mapped_bytes(), 0);
        assert!(cache.get(&1).unwrap().is_empty());
        assert_eq!(cache.get_range_into(&1, 0, &mut []), Ok(true));
        assert!(cache.get_range_into(&1, 1, &mut []).is_err());
        assert!(cache.insert_with(&1, 1, |pages| pages[0].0[1] = 9).unwrap());
        assert_eq!(cache.get_element(&1, 0).unwrap().unwrap().0[1], 9);
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert_eq!(cache.logical_bytes(), 0);
        assert_eq!(cache.get_range_into(&1, usize::MAX, &mut []), Ok(false));
    }

    #[test]
    fn dst_header_tail_and_whole_value_roundtrip() {
        let mut cache = HashCache::<String, Packet, BuildHasherDefault<DefaultHasher>>::with_hasher(
            Policy::NoEviction,
            BuildHasherDefault::default(),
        );
        let stored = cache.try_insert_with("first", 3, |p| {
            assert_eq!(p.sequence, 0);
            assert_eq!(p.words, [0; 3]);
            p.sequence = 17;
            p.words.copy_from_slice(&[40, 50, 60]);
            Ok(())
        });
        assert!(stored.unwrap());
        assert_eq!(cache.slice_len("first"), Some(3));
        assert_eq!(cache.logical_bytes(), 16);
        assert_eq!(cache.get_element("first", 0), Ok(Some(40)));
        assert_eq!(cache.get_range("first", 1..=2), Ok(Some(vec![50, 60])));
        let mut dst = [0; 2];
        assert_eq!(cache.get_range_into("first", 1, &mut dst), Ok(true));
        assert_eq!(dst, [50, 60]);
        assert_eq!(cache.get_range("first", 3..), Ok(Some(vec![])));
        let err = cache.get_range_into("first", 2, &mut dst).unwrap_err();
        assert_eq!((err.offset, err.len, err.slice_len), (2, 2, 3));
        assert_eq!(dst, [50, 60]);
        assert!(cache.get_element("first", usize::MAX).is_err());
        assert!(cache.get_range("first", ..=usize::MAX).is_err());

        let mut boxed = cache.get("first").unwrap();
        assert_eq!(boxed.sequence, 17);
        assert_eq!(boxed.words, [40, 50, 60]);
        assert!(cache.insert("copy", &boxed).unwrap());
        boxed.sequence = 0;
        assert!(cache.get_into("copy", &mut boxed));
        assert_eq!(boxed.sequence, 17);
        let mut wrong = Packet::new_box_zeroed_with_elems(1).unwrap();
        assert!(!cache.get_into("copy", &mut wrong));
        assert_eq!(wrong.sequence, 0);
        let stored = cache.insert_with("copy", 0, |p| p.sequence = 33);
        assert!(stored.unwrap());
        assert_eq!(cache.slice_len("copy"), Some(0));
        let empty = cache.get("copy").unwrap();
        assert_eq!(empty.sequence, 33);
        assert!(empty.words.is_empty());
    }

    #[test]
    fn dst_failures_never_install_partial_or_stale_values() {
        let ps = Madvise::mapped_len_for(1).unwrap();
        let mut cache = BTreeCache::<u32, Packet>::new(Policy::Sieve(Limits::bytes(ps)));
        assert!(cache.insert_with(&1, 0, |p| p.sequence = 8).unwrap());
        let rejected = cache.insert_with(&2, ps / 4, |_| panic!("header exceeds budget"));
        assert!(!rejected.unwrap());
        assert!(cache.contains_key(&1));
        let overflow = cache.insert_with(&1, usize::MAX, |_| panic!("overflow"));
        assert_eq!(overflow.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(cache.is_empty());
        let error = cache.try_insert_with(&1, 1, |p| {
            p.words[0] = 123;
            Err(io::ErrorKind::UnexpectedEof.into())
        });
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(cache.mapped_bytes(), 0);
        assert!(cache.get(&1).is_none());
    }

    #[test]
    fn dst_reads_only_verify_pages_containing_requested_elements() {
        let ps = Madvise::mapped_len_for(1).unwrap();
        let mut cache = BTreeCache::<u32, Packet, Madvise>::new(Policy::NoEviction);
        let count = ps / size_of::<u32>();
        let stored = cache.insert_with(&7, count, |p| {
            p.sequence = 9;
            p.words.fill(2);
            p.words[count - 1] = 8;
        });
        assert!(stored.unwrap());
        assert_eq!(cache.mapped_bytes(), ps * 2);
        assert!(cache.inner.force_discard_page(&7, 0));
        assert_eq!(cache.get_element(&7, count - 1), Ok(Some(8)));
        assert_eq!(cache.get_range(&7, count - 2..), Ok(None));
        assert!(!cache.contains_key(&7));
        assert_eq!(cache.logical_bytes(), 0);
        assert_eq!(cache.mapped_bytes(), 0);
    }

    #[test]
    fn over_aligned_dst_header_is_rejected_even_if_the_mapping_is_aligned() {
        #[repr(C, align(8192))]
        #[derive(FromBytes, IntoBytes, Immutable, KnownLayout, SplitAt)]
        struct LargeHeader {
            header: [u8; 8192],
            tail: [[u8; 8192]],
        }

        let mut cache = HashCache::<u8, LargeHeader>::new(Policy::NoEviction);
        let result = cache.insert_with(&0, 1, |_| panic!("unsupported alignment"));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let value = LargeHeader::new_box_zeroed_with_elems(0).unwrap();
        let err = cache.insert(&1, &value).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(cache.is_empty());
    }

    #[test]
    fn whole_value_miss_after_reclamation() {
        let mut cache = HashCache::<u32, [u64]>::new(Policy::NoEviction);
        assert!(cache.insert(&1, &[1, 2, 3]).unwrap());
        assert!(cache.inner.force_discard(&1));
        assert!(cache.get(&1).is_none());
        assert!(cache.is_empty());
    }

    #[test]
    fn inserts_borrow_the_key_like_the_byte_caches() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Any borrowed form of the key will do, for sized values...
        let mut fixed = HashCache::<String, u64>::new(Policy::NoEviction);
        let owned = String::from("b");
        assert!(fixed.insert("a", &1).unwrap());
        assert!(fixed.insert(&owned, &2).unwrap());
        assert!(fixed.insert_with("c", |value| *value = 3).unwrap());
        let stored = fixed.try_insert_with(owned.as_str(), |value| {
            *value = 4;
            Ok(())
        });
        assert!(stored.unwrap());
        assert_eq!(fixed.len(), 3);
        assert_eq!(fixed.get("a"), Some(1));
        assert_eq!(fixed.get("b"), Some(4));
        assert_eq!(fixed.get("c"), Some(3));

        // ...and for slices and slice DSTs.
        let policy = Policy::Lru(Limits::entries(4));
        let mut tails = BTreeCache::<Vec<u8>, [u16]>::new(policy);
        assert!(tails.insert(b"a".as_slice(), &[1, 2]).unwrap());
        assert!(
            tails
                .insert_with(&b"b"[..], 2, |tail| tail.fill(7))
                .unwrap()
        );
        let stored = tails.try_insert_with(&vec![b'c'], 1, |tail| {
            tail[0] = 9;
            Ok(())
        });
        assert!(stored.unwrap());
        assert_eq!(tails.get_range(b"a".as_slice(), ..), Ok(Some(vec![1, 2])));
        assert_eq!(tails.get_range(b"b".as_slice(), ..), Ok(Some(vec![7, 7])));
        assert_eq!(tails.get_element(b"c".as_slice(), 0), Ok(Some(9)));

        // The byte cache underneath keeps the stored key on replacement.
        static CLONES: AtomicUsize = AtomicUsize::new(0);
        #[derive(PartialEq, Eq, Hash)]
        struct CountedKey(u32);
        impl Clone for CountedKey {
            fn clone(&self) -> Self {
                CLONES.fetch_add(1, Ordering::SeqCst);
                Self(self.0)
            }
        }
        let mut counted = HashCache::<CountedKey, u8>::new(Policy::NoEviction);
        let key = CountedKey(1);
        assert!(counted.insert(&key, &1).unwrap());
        assert_eq!(CLONES.swap(0, Ordering::SeqCst), 1);
        assert!(counted.insert(&key, &2).unwrap());
        assert!(counted.insert_with(&key, |value| *value = 3).unwrap());
        assert_eq!(CLONES.load(Ordering::SeqCst), 0);
        assert_eq!(counted.get(&key), Some(3));
    }
}
