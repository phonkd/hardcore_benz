// SPDX-License-Identifier: GPL-2.0

//! Kernel time types: a signed `Delta` and a monotonic `Instant` whose difference may be
//! negative (Vino compares deadlines that way).

use core::marker::PhantomData;
use core::ops::{Add, AddAssign, Neg, Sub, SubAssign};
use std::sync::OnceLock;

/// A signed span of time in nanoseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Delta {
    nanos: i64,
}

impl Delta {
    pub const ZERO: Self = Self { nanos: 0 };

    pub const fn from_nanos(n: i64) -> Self {
        Self { nanos: n }
    }
    pub const fn from_micros(us: i64) -> Self {
        Self {
            nanos: us.saturating_mul(1_000),
        }
    }
    pub const fn from_millis(ms: i64) -> Self {
        Self {
            nanos: ms.saturating_mul(1_000_000),
        }
    }
    pub const fn from_secs(s: i64) -> Self {
        Self {
            nanos: s.saturating_mul(1_000_000_000),
        }
    }
    pub const fn as_nanos(self) -> i64 {
        self.nanos
    }
    /// Truncating, as the kernel's `as_micros`/`as_millis` (`ktime_to_us`/`ktime_to_ms`).
    pub const fn as_micros(self) -> i64 {
        self.nanos / 1_000
    }
    pub const fn as_millis(self) -> i64 {
        self.nanos / 1_000_000
    }
    pub const fn as_secs(self) -> i64 {
        self.nanos / 1_000_000_000
    }
    /// Microseconds rounded up, as the kernel's `as_micros_ceil`.
    pub const fn as_micros_ceil(self) -> i64 {
        self.nanos.saturating_add(999) / 1_000
    }
    pub const fn is_zero(self) -> bool {
        self.nanos == 0
    }
    pub const fn is_negative(self) -> bool {
        self.nanos < 0
    }
    /// A `std::time::Duration`, clamped at zero.
    pub fn to_std(self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.nanos.max(0) as u64)
    }
}

impl Add for Delta {
    type Output = Delta;
    fn add(self, o: Delta) -> Delta {
        Delta::from_nanos(self.nanos.saturating_add(o.nanos))
    }
}
impl Sub for Delta {
    type Output = Delta;
    fn sub(self, o: Delta) -> Delta {
        Delta::from_nanos(self.nanos.saturating_sub(o.nanos))
    }
}
impl AddAssign for Delta {
    fn add_assign(&mut self, o: Delta) {
        *self = *self + o;
    }
}
impl SubAssign for Delta {
    fn sub_assign(&mut self, o: Delta) {
        *self = *self - o;
    }
}
impl Neg for Delta {
    type Output = Delta;
    fn neg(self) -> Delta {
        Delta::from_nanos(-self.nanos)
    }
}

/// Clock sources.
pub trait ClockSource {}
/// `CLOCK_MONOTONIC`.
#[derive(Clone, Copy, Debug)]
pub struct Monotonic;
impl ClockSource for Monotonic {}

fn base() -> std::time::Instant {
    static BASE: OnceLock<std::time::Instant> = OnceLock::new();
    *BASE.get_or_init(std::time::Instant::now)
}

/// A point on clock `C`, in nanoseconds since this process first read the clock.
pub struct Instant<C: ClockSource> {
    nanos: i64,
    _c: PhantomData<C>,
}

impl<C: ClockSource> Clone for Instant<C> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<C: ClockSource> Copy for Instant<C> {}
impl<C: ClockSource> PartialEq for Instant<C> {
    fn eq(&self, o: &Self) -> bool {
        self.nanos == o.nanos
    }
}
impl<C: ClockSource> Eq for Instant<C> {}
impl<C: ClockSource> PartialOrd for Instant<C> {
    fn partial_cmp(&self, o: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl<C: ClockSource> Ord for Instant<C> {
    fn cmp(&self, o: &Self) -> core::cmp::Ordering {
        self.nanos.cmp(&o.nanos)
    }
}
impl<C: ClockSource> core::fmt::Debug for Instant<C> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Instant({}ns)", self.nanos)
    }
}

impl Instant<Monotonic> {
    pub fn now() -> Self {
        let b = base();
        Self {
            nanos: std::time::Instant::now().duration_since(b).as_nanos() as i64,
            _c: PhantomData,
        }
    }
    pub fn elapsed(&self) -> Delta {
        Self::now() - *self
    }
    /// The clock's zero: when this process first read it.
    pub fn origin() -> Self {
        let _ = base();
        Self {
            nanos: 0,
            _c: PhantomData,
        }
    }
}

impl<C: ClockSource> Sub for Instant<C> {
    type Output = Delta;
    fn sub(self, o: Self) -> Delta {
        Delta::from_nanos(self.nanos - o.nanos)
    }
}
impl<C: ClockSource> Add<Delta> for Instant<C> {
    type Output = Instant<C>;
    fn add(self, d: Delta) -> Self {
        Self {
            nanos: self.nanos.saturating_add(d.nanos),
            _c: PhantomData,
        }
    }
}
impl<C: ClockSource> Sub<Delta> for Instant<C> {
    type Output = Instant<C>;
    fn sub(self, d: Delta) -> Self {
        Self {
            nanos: self.nanos.saturating_sub(d.nanos),
            _c: PhantomData,
        }
    }
}

/// Sleeping helpers.
pub mod delay {
    use super::Delta;

    /// Sleep for at least `d`. The kernel's `fsleep` picks udelay/usleep_range/msleep by length;
    /// userspace `nanosleep` covers all of them.
    pub fn fsleep(d: Delta) {
        if d.as_nanos() > 0 {
            std::thread::sleep(d.to_std());
        }
    }

    /// Busy-wait `d`. Short in every caller, so spin on the monotonic clock.
    pub fn udelay(d: Delta) {
        let end = std::time::Instant::now() + d.to_std();
        while std::time::Instant::now() < end {
            core::hint::spin_loop();
        }
    }
}

/// Jiffies at `HZ=1000`, so one jiffy is one millisecond.
pub type Jiffies = u64;

pub fn msecs_to_jiffies(ms: u32) -> Jiffies {
    u64::from(ms)
}

/// Seconds since the epoch, as `ktime_get_real_seconds`.
pub fn ktime_get_real_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
