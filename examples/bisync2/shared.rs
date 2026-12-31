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

//! Shared sync/async cache logic compiled twice by `examples/bisync2/main.rs`.

use std::io;

use mad_cache::concurrent::AccessError;

use super::{Cache, bisync, only_async, only_sync};

#[only_async]
use std::future::Future;
#[only_async]
use std::pin::Pin;

const PAYLOAD_LEN: usize = 4096;

/// Fetches or generates a raw payload using the 1-callback `get_or_fetch` API.
#[bisync]
async fn load_raw<C: Cache<String>>(cache: &C, id: u8) -> io::Result<Vec<u8>> {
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

/// Decodes a payload using the full 3-callback `get_or_try_insert_with_buf`
/// API:
/// 1. `produce` recursively queries `"raw:{id}"` from the **same** cache.
/// 2. `use_data` computes a checksum over the verified `CachedSlice`.
/// 3. `alloc_buf` reuses `scratch` only when the entry is already discardable.
#[bisync]
pub async fn load_decoded<C: Cache<String>>(
    cache: &C,
    id: u8,
    scratch: &mut Vec<u8>,
) -> io::Result<(usize, bool)> {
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

/// Self-recursive cache lookup: `chain:N` depends on `chain:(N-1)` in the same
/// cache. Sync calls directly on the stack (no `Box`); async boxes only the
/// recursive future.
#[bisync]
pub async fn load_chain<C: Cache<String> + Copy>(cache: C, depth: u8) -> io::Result<Vec<u8>> {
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

#[only_sync]
fn recurse_chain<C: Cache<String> + Copy>(cache: C, depth: u8) -> io::Result<Vec<u8>> {
    load_chain(cache, depth)
}

#[only_async]
fn recurse_chain<'a, C: Cache<String> + Copy + 'a>(
    cache: C,
    depth: u8,
) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
    Box::pin(load_chain(cache, depth))
}

/// Direct read helper demonstrating `Cache::get` parity.
#[bisync]
pub async fn peek_chain<C: Cache<String>>(cache: &C, depth: u8) -> Option<Vec<u8>> {
    cache.get(&format!("chain:{depth}")).await
}
