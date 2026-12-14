// SPDX-License-Identifier: GPL-2.0

//! Fallible-looking allocation types. Userspace allocation aborts on OOM rather than failing,
//! so every "fallible" call here returns `Ok`; the signatures stay kernel-shaped so Vino's call
//! sites compile unchanged.

use crate::error::Result;
use core::ops::{Deref, DerefMut};

/// Allocation flags. Ignored in userspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags(u32);

/// The kernel's GFP flags.
pub mod flags {
    use super::Flags;
    pub const GFP_KERNEL: Flags = Flags(0);
    pub const GFP_ATOMIC: Flags = Flags(1);
    pub const GFP_NOWAIT: Flags = Flags(2);
    pub const GFP_NOIO: Flags = Flags(3);
    pub const __GFP_ZERO: Flags = Flags(0x100);
}

impl core::ops::BitOr for Flags {
    type Output = Flags;
    fn bitor(self, rhs: Flags) -> Flags {
        Flags(self.0 | rhs.0)
    }
}

/// The kernel's `KVec`: a `Vec` whose growth methods take allocation flags.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KVec<T>(Vec<T>);

/// vmalloc-backed and kvmalloc-backed vectors are the same thing here.
pub type VVec<T> = KVec<T>;
pub type KVVec<T> = KVec<T>;

impl<T> KVec<T> {
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    pub fn with_capacity(n: usize, _f: Flags) -> Result<Self> {
        Ok(Self(Vec::with_capacity(n)))
    }

    pub fn push(&mut self, v: T, _f: Flags) -> Result {
        self.0.push(v);
        Ok(())
    }

    pub fn reserve(&mut self, n: usize, _f: Flags) -> Result {
        self.0.reserve(n);
        Ok(())
    }

    pub fn insert(&mut self, i: usize, v: T, _f: Flags) -> Result {
        self.0.insert(i, v);
        Ok(())
    }

    pub fn into_vec(self) -> Vec<T> {
        self.0
    }

    pub fn from_vec(v: Vec<T>) -> Self {
        Self(v)
    }

    pub fn as_vec(&self) -> &Vec<T> {
        &self.0
    }

    pub fn as_vec_mut(&mut self) -> &mut Vec<T> {
        &mut self.0
    }
}

impl<T: Clone> KVec<T> {
    pub fn extend_from_slice(&mut self, s: &[T], _f: Flags) -> Result {
        self.0.extend_from_slice(s);
        Ok(())
    }

    pub fn resize(&mut self, n: usize, v: T, _f: Flags) -> Result {
        self.0.resize(n, v);
        Ok(())
    }

    pub fn from_elem(v: T, n: usize, _f: Flags) -> Result<Self> {
        Ok(Self(vec![v; n]))
    }
}

impl<T> Default for KVec<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Deref for KVec<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Vec<T> {
        &self.0
    }
}

impl<T> DerefMut for KVec<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        &mut self.0
    }
}

impl<T: core::fmt::Debug> core::fmt::Debug for KVec<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

impl<T> IntoIterator for KVec<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a KVec<T> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut KVec<T> {
    type Item = &'a mut T;
    type IntoIter = core::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter_mut()
    }
}

impl<T> FromIterator<T> for KVec<T> {
    fn from_iter<I: IntoIterator<Item = T>>(it: I) -> Self {
        Self(it.into_iter().collect())
    }
}

impl<T> From<Vec<T>> for KVec<T> {
    fn from(v: Vec<T>) -> Self {
        Self(v)
    }
}

impl<T> AsRef<[T]> for KVec<T> {
    fn as_ref(&self) -> &[T] {
        &self.0
    }
}

impl<T> core::borrow::Borrow<[T]> for KVec<T> {
    fn borrow(&self) -> &[T] {
        &self.0
    }
}

impl<T: PartialEq> PartialEq<[T]> for KVec<T> {
    fn eq(&self, other: &[T]) -> bool {
        self.0[..] == *other
    }
}

impl<T: PartialEq, const N: usize> PartialEq<[T; N]> for KVec<T> {
    fn eq(&self, other: &[T; N]) -> bool {
        self.0[..] == other[..]
    }
}

/// The kernel's `KBox`.
pub struct KBox<T: ?Sized>(Box<T>);

impl<T> KBox<T> {
    pub fn new(v: T, _f: Flags) -> Result<Self> {
        Ok(Self(Box::new(v)))
    }

    pub fn into_inner(b: Self) -> T {
        *b.0
    }
}

impl<T: ?Sized> Deref for KBox<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: ?Sized> DerefMut for KBox<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}
