// SPDX-License-Identifier: GPL-2.0

//! `pr_*!` / `dev_*!` logging to stderr (journald when run as a service). Kernel format strings
//! carry their own trailing newline, so these print without adding one.

use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};

/// Lowest level printed: 3 err, 4 warn, 5 notice, 6 info, 7 debug.
pub static LEVEL: AtomicU8 = AtomicU8::new(6);

#[doc(hidden)]
pub fn __emit(level: u8, prefix: Option<&dyn core::fmt::Display>, args: core::fmt::Arguments<'_>) {
    if level > LEVEL.load(Ordering::Relaxed) {
        return;
    }
    let mut s = String::new();
    use core::fmt::Write as _;
    // journald understands "<N>" priority prefixes on stderr lines.
    let _ = write!(s, "<{level}>");
    // Seconds since the process first logged or read the clock, as dmesg's timestamps.
    let t = crate::time::Instant::<crate::time::Monotonic>::now() - crate::time::Instant::<crate::time::Monotonic>::origin();
    let _ = write!(s, "[{:>4}.{:03}] ", t.as_millis() / 1000, t.as_millis() % 1000);
    if let Some(p) = prefix {
        let _ = write!(s, "{p}: ");
    }
    let _ = s.write_fmt(args);
    if !s.ends_with('\n') {
        s.push('\n');
    }
    let _ = std::io::stderr().lock().write_all(s.as_bytes());
}

#[macro_export]
macro_rules! pr_err { ($($a:tt)*) => { $crate::print::__emit(3, None, ::core::format_args!($($a)*)) }; }
#[macro_export]
macro_rules! pr_warn { ($($a:tt)*) => { $crate::print::__emit(4, None, ::core::format_args!($($a)*)) }; }
#[macro_export]
macro_rules! pr_notice { ($($a:tt)*) => { $crate::print::__emit(5, None, ::core::format_args!($($a)*)) }; }
#[macro_export]
macro_rules! pr_info { ($($a:tt)*) => { $crate::print::__emit(6, None, ::core::format_args!($($a)*)) }; }
#[macro_export]
macro_rules! pr_debug { ($($a:tt)*) => { $crate::print::__emit(7, None, ::core::format_args!($($a)*)) }; }

#[macro_export]
macro_rules! dev_err { ($d:expr, $($a:tt)*) => { $crate::print::__emit(3, Some(&$crate::print::DevName(&$d)), ::core::format_args!($($a)*)) }; }
#[macro_export]
macro_rules! dev_warn { ($d:expr, $($a:tt)*) => { $crate::print::__emit(4, Some(&$crate::print::DevName(&$d)), ::core::format_args!($($a)*)) }; }
#[macro_export]
macro_rules! dev_info { ($d:expr, $($a:tt)*) => { $crate::print::__emit(6, Some(&$crate::print::DevName(&$d)), ::core::format_args!($($a)*)) }; }
#[macro_export]
macro_rules! dev_dbg { ($d:expr, $($a:tt)*) => { $crate::print::__emit(7, Some(&$crate::print::DevName(&$d)), ::core::format_args!($($a)*)) }; }

/// Anything that can name itself in a log line.
pub trait Named {
    fn log_name(&self) -> String;
}

impl<T: Named + ?Sized> Named for &T {
    fn log_name(&self) -> String {
        (**self).log_name()
    }
}

#[doc(hidden)]
pub struct DevName<'a, T: Named + ?Sized>(pub &'a T);

impl<T: Named + ?Sized> core::fmt::Display for DevName<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0.log_name())
    }
}
