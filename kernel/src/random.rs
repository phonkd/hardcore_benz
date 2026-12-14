// SPDX-License-Identifier: GPL-2.0

//! `get_random_bytes`, from the kernel CSPRNG via `getrandom(2)`.

/// Fill `buf` from the kernel CSPRNG. Blocks until the pool is initialised, as at boot.
pub fn fill_bytes(buf: &mut [u8]) {
    let mut done = 0;
    while done < buf.len() {
        // SAFETY: the pointer and length describe the unfilled tail of `buf`.
        let n = unsafe {
            libc_getrandom(buf[done..].as_mut_ptr(), buf.len() - done)
        };
        if n > 0 {
            done += n as usize;
        } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            panic!("getrandom failed: {}", std::io::Error::last_os_error());
        }
    }
}

extern "C" {
    #[link_name = "getrandom"]
    fn getrandom_raw(buf: *mut u8, len: usize, flags: u32) -> isize;
}

unsafe fn libc_getrandom(buf: *mut u8, len: usize) -> isize {
    // SAFETY: forwarded from the caller.
    unsafe { getrandom_raw(buf, len, 0) }
}
