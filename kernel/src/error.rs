// SPDX-License-Identifier: GPL-2.0

//! Kernel-style errno errors.

use core::fmt;

/// A negative errno, as the kernel's `Error`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Error(i32);

/// `Result` with the kernel's defaults.
pub type Result<T = (), E = Error> = core::result::Result<T, E>;

impl Error {
    /// Builds an error from a negative errno. A non-negative value maps to `EINVAL`, as the
    /// kernel does.
    pub const fn from_errno(errno: i32) -> Self {
        if errno < 0 {
            Self(errno)
        } else {
            code::EINVAL
        }
    }

    /// The negative errno.
    pub const fn to_errno(self) -> i32 {
        self.0
    }

    /// The symbolic name, if known.
    pub fn name(self) -> Option<&'static str> {
        code::NAMES
            .iter()
            .find(|(e, _)| e.0 == self.0)
            .map(|(_, n)| *n)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(n) => f.write_str(n),
            None => write!(f, "Error({})", self.0),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for Error {}

impl From<core::num::TryFromIntError> for Error {
    fn from(_: core::num::TryFromIntError) -> Self {
        code::EINVAL
    }
}

impl From<core::array::TryFromSliceError> for Error {
    fn from(_: core::array::TryFromSliceError) -> Self {
        code::EINVAL
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        match e.raw_os_error() {
            Some(n) if n > 0 => Self(-n),
            _ => code::EIO,
        }
    }
}

/// Maps a C-style return value (`< 0` is an errno) to a `Result`.
pub fn to_result(ret: i32) -> Result {
    if ret < 0 {
        Err(Error::from_errno(ret))
    } else {
        Ok(())
    }
}

/// Errno constants.
pub mod code {
    use super::Error;

    macro_rules! codes {
        ($($name:ident = $val:expr),* $(,)?) => {
            $(pub const $name: Error = Error(-$val);)*
            pub(super) const NAMES: &[(Error, &str)] = &[$((Error(-$val), stringify!($name)),)*];
        };
    }

    codes! {
        EPERM = 1,
        ENOENT = 2,
        EINTR = 4,
        EIO = 5,
        ENXIO = 6,
        E2BIG = 7,
        EAGAIN = 11,
        ENOMEM = 12,
        EACCES = 13,
        EFAULT = 14,
        EBUSY = 16,
        EEXIST = 17,
        ENODEV = 19,
        EINVAL = 22,
        EFBIG = 27,
        ENOSPC = 28,
        EPIPE = 32,
        ERANGE = 34,
        ENOSYS = 38,
        ENODATA = 61,
        ETIME = 62,
        EPROTO = 71,
        EBADMSG = 74,
        EOVERFLOW = 75,
        EMSGSIZE = 90,
        EOPNOTSUPP = 95,
        ECONNRESET = 104,
        ESHUTDOWN = 108,
        ETIMEDOUT = 110,
        ECANCELED = 125,
        EKEYREJECTED = 129,
        ENOTSUPP = 524,
    }
}
