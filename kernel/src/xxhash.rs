// SPDX-License-Identifier: GPL-2.0

//! xxh64, as the kernel's `lib/xxhash`.

use crate::error::Result;

pub struct Xxh64(xxhash_rust::xxh64::Xxh64);

impl Xxh64 {
    pub fn new(seed: u64) -> Self {
        Self(xxhash_rust::xxh64::Xxh64::new(seed))
    }
    pub fn update(&mut self, data: &[u8]) -> Result {
        self.0.update(data);
        Ok(())
    }
    pub fn digest(&self) -> u64 {
        self.0.digest()
    }
}

pub fn xxh64(data: &[u8], seed: u64) -> u64 {
    xxhash_rust::xxh64::xxh64(data, seed)
}
