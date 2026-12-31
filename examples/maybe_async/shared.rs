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

//! Shared sync/async cache trait and implementation transformed by
//! `#[maybe_async(AFIT)]` in `examples/maybe_async/main.rs`.

use std::io;

use mad_cache::concurrent::AccessError;

use super::{Cache, maybe_async};

const PAYLOAD_LEN: usize = 4096;

/// Unified trait using native Rust AFIT (`#[maybe_async(AFIT)]`) so neither
/// sync nor async mode needs `async-trait`.
#[maybe_async(AFIT)]
pub trait BlobStore {
    async fn load_decoded(&self, id: u8, scratch: &mut Vec<u8>) -> io::Result<(usize, bool)>;
    async fn load_chain(&self, depth: u8) -> io::Result<Vec<u8>>;
    async fn peek_chain(&self, depth: u8) -> Option<Vec<u8>>;
}

pub struct CachedStore<C> {
    cache: C,
}

impl<C> CachedStore<C> {
    pub fn new(cache: C) -> Self {
        Self { cache }
    }
}

#[maybe_async(AFIT)]
impl<C: Cache<String> + Copy> BlobStore for CachedStore<C> {
    async fn load_decoded(&self, id: u8, scratch: &mut Vec<u8>) -> io::Result<(usize, bool)> {
        let cache = self.cache;
        match cache
            .get_or_try_insert_with_buf(
                &format!("decoded:{id}"),
                |alloc| async move {
                    let raw = load_raw(cache, id).await?;
                    let mut buf = alloc.alloc(raw.len())?;
                    for (dst, &src) in buf.iter_mut().zip(raw.iter()) {
                        *dst = src ^ 0x5A;
                    }
                    Ok::<_, io::Error>(buf)
                },
                |slice| async move {
                    let sum = slice.iter().map(|&b| usize::from(b)).sum::<usize>();
                    Ok((sum, slice.is_pinned()))
                },
                |needed| async move {
                    if scratch.len() < needed {
                        scratch.resize(needed, 0);
                    }
                    Ok(&mut scratch[..needed])
                },
            )
            .await
        {
            Ok(res) => Ok(res),
            Err(AccessError::Callback(err)) => Err(err),
            Err(AccessError::BufferTooSmall { .. }) => {
                unreachable!("scratch was resized to at least `needed`")
            }
        }
    }

    async fn load_chain(&self, depth: u8) -> io::Result<Vec<u8>> {
        load_chain_impl(self.cache, depth).await
    }

    async fn peek_chain(&self, depth: u8) -> Option<Vec<u8>> {
        self.cache.get(&format!("chain:{depth}")).await
    }
}

#[maybe_async]
async fn load_raw<C: Cache<String> + Copy>(cache: C, id: u8) -> io::Result<Vec<u8>> {
    let slice = cache
        .get_or_fetch(&format!("raw:{id}"), |alloc| async move {
            let mut buf = alloc.alloc(PAYLOAD_LEN)?;
            for (i, byte) in buf.iter_mut().enumerate() {
                *byte = id.wrapping_mul(17).wrapping_add((i % 251) as u8);
            }
            Ok(buf)
        })
        .await?;
    Ok(slice.to_vec())
}

#[maybe_async]
async fn load_chain_impl<C: Cache<String> + Copy>(cache: C, depth: u8) -> io::Result<Vec<u8>> {
    cache
        .get_or_try_insert(
            &format!("chain:{depth}"),
            |alloc| async move {
                if depth == 0 {
                    return alloc.from_slice(&[0]);
                }
                let prev = recurse_chain(cache, depth - 1).await?;
                let mut buf = alloc.alloc(prev.len() + 1)?;
                buf[..prev.len()].copy_from_slice(&prev);
                buf[prev.len()] = depth;
                Ok(buf)
            },
            |slice| async move { Ok::<_, io::Error>(slice.to_vec()) },
        )
        .await
}

/// In async mode, boxes the recursive future as `Pin<Box<dyn Future + Send>>`.
/// In sync mode, `maybe-async` automatically rewrites the return type to
/// `io::Result<Vec<u8>>` and strips `Box::pin(async move { ... })`, producing
/// a direct stack call with zero heap allocation.
#[maybe_async]
fn recurse_chain<'a, C: Cache<String> + Copy + 'a>(
    cache: C,
    depth: u8,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
    Box::pin(async move { load_chain_impl(cache, depth).await })
}
