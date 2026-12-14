// SPDX-License-Identifier: GPL-2.0

//! C strings.

pub use std::ffi::CStr;

use crate::error::{code::EINVAL, Result};

/// The kernel's owned C string, with `try_from_fmt`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CString(std::ffi::CString);

impl CString {
    pub fn try_from_fmt(args: core::fmt::Arguments<'_>) -> Result<Self> {
        std::ffi::CString::new(std::fmt::format(args))
            .map(Self)
            .map_err(|_| EINVAL)
    }
}

impl core::ops::Deref for CString {
    type Target = CStr;
    fn deref(&self) -> &CStr {
        &self.0
    }
}

impl core::fmt::Debug for CString {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}
