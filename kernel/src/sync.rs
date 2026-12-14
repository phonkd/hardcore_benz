// SPDX-License-Identifier: GPL-2.0

//! Kernel-shaped synchronisation on std: `Arc::new` takes allocation flags, `Mutex::lock` and
//! `SpinLock::lock` return a guard directly (no poisoning), and `SetOnce` is a write-once cell.

use crate::alloc::Flags;
use crate::error::Result;
use core::ops::{Deref, DerefMut};

/// The kernel's `Arc`: `std::sync::Arc` whose constructor takes flags.
pub struct Arc<T: ?Sized>(std::sync::Arc<T>);

impl<T> Arc<T> {
    pub fn new(v: T, _f: Flags) -> Result<Self> {
        Ok(Self(std::sync::Arc::new(v)))
    }
    pub fn from_std(a: std::sync::Arc<T>) -> Self {
        Self(a)
    }
}

impl<T: ?Sized> Arc<T> {
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        std::sync::Arc::ptr_eq(&a.0, &b.0)
    }
    pub fn as_std(&self) -> &std::sync::Arc<T> {
        &self.0
    }
}

impl<T: ?Sized> Clone for Arc<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: ?Sized> Deref for Arc<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

/// Reference-counted handle; the same thing as `Arc` here.
pub mod aref {
    pub type ARef<T> = super::Arc<T>;
}
pub use aref::ARef;

/// A sleeping lock. `lock()` cannot fail: a panic while holding it is a bug, and the data is
/// still handed to the next locker, as in the kernel.
pub struct Mutex<T: ?Sized>(std::sync::Mutex<T>);

/// A spinning lock in the kernel; the same sleeping lock here.
pub type SpinLock<T> = Mutex<T>;

pub struct Guard<'a, T: ?Sized>(std::sync::MutexGuard<'a, T>);

impl<T> Mutex<T> {
    pub const fn new(v: T) -> Self {
        Self(std::sync::Mutex::new(v))
    }
    pub fn into_inner(self) -> T {
        self.0.into_inner().unwrap_or_else(|e| e.into_inner())
    }
}

impl<T: ?Sized> Mutex<T> {
    pub fn lock(&self) -> Guard<'_, T> {
        Guard(self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
    pub fn try_lock(&self) -> Option<Guard<'_, T>> {
        match self.0.try_lock() {
            Ok(g) => Some(Guard(g)),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(Guard(e.into_inner())),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
}

impl<T: Default> Default for Mutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: ?Sized> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: ?Sized> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

/// A condition variable paired with [`Mutex`].
#[derive(Default)]
pub struct CondVar(std::sync::Condvar);

impl CondVar {
    pub const fn new() -> Self {
        Self(std::sync::Condvar::new())
    }
    /// Wait until notified. The guard is reacquired before returning.
    pub fn wait<'a, T>(&self, g: &mut Guard<'a, T>) {
        replace_guard(g, |inner| self.0.wait(inner).unwrap_or_else(|e| e.into_inner()));
    }
    /// Wait until notified or `timeout` passes; returns `true` on timeout.
    pub fn wait_timeout<'a, T>(&self, g: &mut Guard<'a, T>, timeout: crate::time::Delta) -> bool {
        let mut timed_out = false;
        replace_guard(g, |inner| {
            let (inner, r) = self
                .0
                .wait_timeout(inner, timeout.to_std())
                .unwrap_or_else(|e| e.into_inner());
            timed_out = r.timed_out();
            inner
        });
        timed_out
    }
    pub fn notify_one(&self) {
        self.0.notify_one();
    }
    pub fn notify_all(&self) {
        self.0.notify_all();
    }
}

fn replace_guard<'a, T>(
    g: &mut Guard<'a, T>,
    f: impl FnOnce(std::sync::MutexGuard<'a, T>) -> std::sync::MutexGuard<'a, T>,
) {
    // SAFETY: the guard is moved out and a valid guard for the same mutex is written back before
    // anything can observe `g`; `f` does not unwind in practice (std's wait only panics on
    // misuse, which would abort the process via the double-drop guard below).
    unsafe {
        let inner = core::ptr::read(&g.0);
        let abort = AbortOnUnwind;
        let inner = f(inner);
        core::mem::forget(abort);
        core::ptr::write(&mut g.0, inner);
    }
}

struct AbortOnUnwind;
impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        std::process::abort();
    }
}

/// A value set at most once.
pub struct SetOnce<T>(std::sync::OnceLock<T>);

impl<T> SetOnce<T> {
    pub const fn new() -> Self {
        Self(std::sync::OnceLock::new())
    }
    /// Store `v` if nothing is stored yet; returns whether it was stored.
    pub fn populate(&self, v: T) -> bool {
        self.0.set(v).is_ok()
    }
    pub fn as_ref(&self) -> Option<&T> {
        self.0.get()
    }
}

impl<T> Default for SetOnce<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// A one-shot event, as the kernel's `Completion`.
#[derive(Default)]
pub struct Completion {
    done: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
}

impl Completion {
    pub const fn new() -> Self {
        Self {
            done: std::sync::Mutex::new(false),
            cv: std::sync::Condvar::new(),
        }
    }
    pub fn complete_all(&self) {
        *self.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cv.notify_all();
    }
    pub fn reinit(&self) {
        *self.done.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
    /// Wait up to `timeout`; returns whether the completion fired.
    pub fn wait_timeout(&self, timeout: crate::time::Delta) -> bool {
        let g = self.done.lock().unwrap_or_else(|e| e.into_inner());
        let (g, _) = self
            .cv
            .wait_timeout_while(g, timeout.to_std(), |d| !*d)
            .unwrap_or_else(|e| e.into_inner());
        *g
    }
}
