// Copyright (C) 2026 Igor Pavlychev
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

//! OS-reclaimable byte-slice cache backed by `madvise(MADV_FREE)` and
//! operating-system equivalents.
//!
//! Cached byte slices live in discardable virtual memory that the kernel may
//! reclaim under memory pressure, while book-keeping structures live in normal
//! memory. Reads copy the requested subslice and verify that the backing pages
//! were not reclaimed.
//!
//! Two cache containers are provided:
//! * [`HashCache`], backed by [`std::collections::HashMap`];
//! * [`BTreeCache`], backed by [`std::collections::BTreeMap`].
//!
//! Both accept a runtime [`Policy`] ([`Policy::NoEviction`], [`Policy::Sieve`],
//! or [`Policy::Lru`]) and support full-slice and subslice reads. All `unsafe`
//! OS calls are confined to the internal `sys` module; the cache and eviction
//! logic are `#![forbid(unsafe_code)]`.

mod cache;
mod evict;
mod sys;

pub use cache::{BTreeCache, HashCache};
pub use evict::{Limits, Policy};
pub use sys::OutOfBounds;
