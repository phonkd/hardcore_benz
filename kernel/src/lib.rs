// SPDX-License-Identifier: GPL-2.0

//! A userspace stand-in for the subset of the Linux kernel's Rust API that Vino's protocol code
//! uses, so those modules compile here with as few edits as possible.
//!
//! Semantics follow the kernel where the protocol depends on them: `Delta` is signed, an
//! `Instant` difference can be negative, AES-CTR advances a big-endian 128-bit counter in place,
//! and the RSA primitive is the raw (unpadded) operation the kernel's `rsa` akcipher performs.

pub mod alloc;
pub mod crypto;
pub mod drm;
pub mod error;
pub mod print;
pub mod random;
pub mod str;
pub mod sync;
pub mod time;
pub mod usb;
pub mod xxhash;

pub use core::fmt;

/// Kernel-style prelude: the names Vino's modules expect in scope.
pub mod prelude {
    pub use crate::alloc::{flags::*, Flags, KBox, KVVec, KVec, VVec};
    pub use crate::error::{code::*, Error, Result};
    pub use crate::str::{CStr, CString};
    pub use crate::{build_assert, dev_dbg, dev_err, dev_info, dev_warn, fmt};
    pub use crate::{pr_debug, pr_err, pr_info, pr_notice, pr_warn};
    pub use core::pin::Pin;
}

/// `build_assert!` is a link-time assertion in the kernel; a runtime one is equivalent here.
#[macro_export]
macro_rules! build_assert {
    ($cond:expr $(,)?) => {
        assert!($cond)
    };
    ($cond:expr, $msg:expr $(,)?) => {
        assert!($cond, $msg)
    };
}

/// `fmt!` builds `core::fmt::Arguments`, as in the kernel.
#[macro_export]
macro_rules! fmt {
    ($($arg:tt)*) => {
        ::core::format_args!($($arg)*)
    };
}
