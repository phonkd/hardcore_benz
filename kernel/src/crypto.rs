// SPDX-License-Identifier: GPL-2.0

//! The library crypto Vino uses, on RustCrypto, with the kernel bindings' signatures.

use crate::alloc::{Flags, KVec};
use crate::error::{code::*, Result};
use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
use core::ops::{Deref, DerefMut};
use hmac::Mac;
use sha2::Digest;

pub const SHA256_DIGEST_SIZE: usize = 32;
pub const AES128_BLOCK_SIZE: usize = 16;

/// Overwrite `bytes` with zeroes in a way the optimiser keeps.
pub fn zeroize(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, exclusive reference to a byte.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

pub fn sha256(data: &[u8]) -> [u8; SHA256_DIGEST_SIZE] {
    sha2::Sha256::digest(data).into()
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; SHA256_DIGEST_SIZE] {
    let mut m = <hmac::Hmac<sha2::Sha256> as Mac>::new_from_slice(key).expect("HMAC takes any key");
    m.update(data);
    m.finalize().into_bytes().into()
}

pub fn aes_cmac(key: &[u8; AES128_BLOCK_SIZE], data: &[u8]) -> [u8; AES128_BLOCK_SIZE] {
    let mut m = <cmac::Cmac<aes::Aes128> as Mac>::new_from_slice(key).expect("16-byte key");
    m.update(data);
    m.finalize().into_bytes().into()
}

/// An expanded AES-128 encryption key.
pub struct Aes128(aes::Aes128);

impl Aes128 {
    pub fn new(key: &[u8; AES128_BLOCK_SIZE]) -> Result<Self> {
        Ok(Self(aes::Aes128::new(GenericArray::from_slice(key))))
    }

    pub fn encrypt_block(&self, block: &[u8; AES128_BLOCK_SIZE]) -> [u8; AES128_BLOCK_SIZE] {
        let mut b = GenericArray::clone_from_slice(block);
        self.0.encrypt_block(&mut b);
        b.into()
    }

    /// AES-CTR over `data` in place, as the kernel's `aes_ctr()`: the 128-bit counter is
    /// big-endian, each 16-byte (or final partial) block consumes one counter value, and
    /// `counter` is left at the next unused value.
    pub fn ctr(&self, counter: &mut [u8; AES128_BLOCK_SIZE], data: &mut [u8]) {
        for chunk in data.chunks_mut(AES128_BLOCK_SIZE) {
            let ks = self.encrypt_block(counter);
            for (d, k) in chunk.iter_mut().zip(ks) {
                *d ^= k;
            }
            for byte in counter.iter_mut().rev() {
                *byte = byte.wrapping_add(1);
                if *byte != 0 {
                    break;
                }
            }
        }
    }
}

/// A fixed-size secret that is zeroed on drop.
pub struct Secret<const N: usize>([u8; N]);

impl<const N: usize> Secret<N> {
    pub const fn new(bytes: [u8; N]) -> Self {
        Self(bytes)
    }
    pub const fn zeroed() -> Self {
        Self([0; N])
    }
    pub fn raw(&self) -> &[u8; N] {
        &self.0
    }
}

impl<const N: usize> Deref for Secret<N> {
    type Target = [u8; N];
    fn deref(&self) -> &[u8; N] {
        &self.0
    }
}

impl<const N: usize> DerefMut for Secret<N> {
    fn deref_mut(&mut self) -> &mut [u8; N] {
        &mut self.0
    }
}

impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        zeroize(&mut self.0);
    }
}

/// Raw RSA public-key encryption with RSAES-OAEP-SHA256 encoding done here, as the kernel
/// binding does.
pub mod rsa {
    use super::*;
    use num_bigint::BigUint;

    pub struct RsaPublicKey {
        n: BigUint,
        e: BigUint,
        size: usize,
    }

    impl RsaPublicKey {
        pub fn new(modulus: &[u8], exponent: &[u8], _flags: Flags) -> Result<Self> {
            let n = BigUint::from_bytes_be(modulus);
            let e = BigUint::from_bytes_be(exponent);
            if n.bits() == 0 || e.bits() == 0 {
                return Err(EINVAL);
            }
            let size = (n.bits() as usize).div_ceil(8);
            Ok(Self { n, e, size })
        }

        /// Modulus size in bytes.
        pub fn size(&self) -> usize {
            self.size
        }

        fn encrypt(&mut self, encoded: &[u8], out: &mut [u8]) -> Result {
            if encoded.len() != self.size || out.len() != self.size {
                return Err(EINVAL);
            }
            let m = BigUint::from_bytes_be(encoded);
            if m >= self.n {
                return Err(EINVAL);
            }
            let c = m.modpow(&self.e, &self.n).to_bytes_be();
            out.fill(0);
            out[self.size - c.len()..].copy_from_slice(&c);
            Ok(())
        }

        /// RSAES-OAEP with SHA-256 and an empty label; `seed` is the caller's random seed.
        pub fn oaep_sha256_encrypt(
            &mut self,
            message: &[u8],
            seed: &[u8; SHA256_DIGEST_SIZE],
            out: &mut [u8],
            flags: Flags,
        ) -> Result {
            let overhead = 2 * SHA256_DIGEST_SIZE + 2;
            if out.len() != self.size || self.size < overhead || message.len() > self.size - overhead {
                return Err(EINVAL);
            }
            let mut encoded = KVec::from_elem(0u8, self.size, flags)?;
            let result = (|| {
                encoded[1..1 + SHA256_DIGEST_SIZE].copy_from_slice(seed);
                let db = &mut encoded[1 + SHA256_DIGEST_SIZE..];
                db[..SHA256_DIGEST_SIZE].copy_from_slice(&sha256(&[]));
                let separator = db.len() - message.len() - 1;
                db[separator] = 1;
                db[separator + 1..].copy_from_slice(message);
                mgf1_sha256_xor(seed, db, flags)?;
                let (seed_block, masked_db) = encoded[1..].split_at_mut(SHA256_DIGEST_SIZE);
                mgf1_sha256_xor(masked_db, seed_block, flags)?;
                self.encrypt(&encoded, out)
            })();
            zeroize(&mut encoded);
            result
        }
    }

    fn mgf1_sha256_xor(seed: &[u8], output: &mut [u8], flags: Flags) -> Result {
        let mut input = KVec::with_capacity(seed.len() + 4, flags)?;
        let mut counter = 0u32;
        for chunk in output.chunks_mut(SHA256_DIGEST_SIZE) {
            input.clear();
            input.extend_from_slice(seed, flags)?;
            input.extend_from_slice(&counter.to_be_bytes(), flags)?;
            let digest = sha256(&input);
            for (byte, mask) in chunk.iter_mut().zip(digest) {
                *byte ^= mask;
            }
            counter = counter.checked_add(1).ok_or(EOVERFLOW)?;
        }
        zeroize(&mut input);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_ecb_fips197() {
        let key = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f, 0x3c,
        ];
        let pt = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93, 0x17, 0x2a,
        ];
        assert_eq!(
            Aes128::new(&key).unwrap().encrypt_block(&pt),
            [0x3a, 0xd7, 0x7b, 0xb4, 0x0d, 0x7a, 0x36, 0x60, 0xa8, 0x9e, 0xca, 0xf3, 0x24, 0x66, 0xef, 0x97]
        );
    }

    #[test]
    fn aes_ctr_sp800_38a() {
        // NIST SP 800-38A F.5.1 CTR-AES128.Encrypt, first two blocks plus a partial third.
        let key = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f, 0x3c,
        ];
        let mut ctr = [
            0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd, 0xfe, 0xff,
        ];
        let mut data = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93, 0x17, 0x2a,
            0xae, 0x2d, 0x8a, 0x57, 0x1e, 0x03, 0xac, 0x9c, 0x9e, 0xb7, 0x6f, 0xac, 0x45, 0xaf, 0x8e, 0x51,
            0x30, 0xc8,
        ];
        Aes128::new(&key).unwrap().ctr(&mut ctr, &mut data);
        assert_eq!(
            &data[..],
            &[
                0x87, 0x4d, 0x61, 0x91, 0xb6, 0x20, 0xe3, 0x26, 0x1b, 0xef, 0x68, 0x64, 0x99, 0x0d, 0xb6, 0xce,
                0x98, 0x06, 0xf6, 0x6b, 0x79, 0x70, 0xfd, 0xff, 0x86, 0x17, 0x18, 0x7b, 0xb9, 0xff, 0xfd, 0xff,
                0x5a, 0xe4,
            ][..]
        );
        // Two full blocks and one partial consumed three counter values: ..fe ff -> ..ff 02.
        assert_eq!(ctr[15], 0x02);
        assert_eq!(ctr[14], 0xff);
        assert_eq!(ctr[13], 0xfd);
    }

    #[test]
    fn cmac_rfc4493() {
        let key = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f, 0x3c,
        ];
        assert_eq!(
            aes_cmac(&key, &[]),
            [0xbb, 0x1d, 0x69, 0x29, 0xe9, 0x59, 0x37, 0x28, 0x7f, 0xa3, 0x7d, 0x12, 0x9b, 0x75, 0x67, 0x46]
        );
    }
}
