// SPDX-License-Identifier: GPL-2.0

//! Read the mode the compositor committed on an evdi card.
//!
//! evdi's mode-changed event carries only width, height and refresh, but the dock is programmed
//! with the full timing. The evdi client's file descriptor is an ordinary DRM fd, and
//! `MODE_GETRESOURCES`/`MODE_GETCRTC` need neither master nor authentication, so the exact mode is
//! read back from the card's one CRTC.

use kernel::drm::kms::modes::{DisplayMode, ModeFlags, ModeTimings};
use std::os::fd::RawFd;

#[repr(C)]
#[derive(Default)]
struct drm_mode_card_res {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct drm_mode_modeinfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    type_: u32,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct drm_mode_crtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: drm_mode_modeinfo,
}

const fn iowr(nr: u64, size: usize) -> u64 {
    (3 << 30) | ((size as u64) << 16) | ((b'd' as u64) << 8) | nr
}

const DRM_IOCTL_MODE_GETRESOURCES: u64 = iowr(0xa0, core::mem::size_of::<drm_mode_card_res>());
const DRM_IOCTL_MODE_GETCRTC: u64 = iowr(0xa1, core::mem::size_of::<drm_mode_crtc>());

const _: () = assert!(core::mem::size_of::<drm_mode_modeinfo>() == 68);
const _: () = assert!(core::mem::size_of::<drm_mode_crtc>() == 104);
const _: () = assert!(core::mem::size_of::<drm_mode_card_res>() == 64);

fn ioctl<T>(fd: RawFd, req: u64, arg: &mut T) -> std::io::Result<()> {
    loop {
        // SAFETY: `arg` is the struct `req` is defined for, valid for reads and writes.
        let r = unsafe { libc::ioctl(fd, req as _, arg as *mut T) };
        if r == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// The mode on the card's first CRTC, if one is set.
pub fn current_mode(fd: RawFd) -> std::io::Result<Option<DisplayMode>> {
    let mut res = drm_mode_card_res::default();
    ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res)?;
    if res.count_crtcs == 0 {
        return Ok(None);
    }
    let mut crtcs = vec![0u32; res.count_crtcs as usize];
    let mut res2 = drm_mode_card_res {
        crtc_id_ptr: crtcs.as_mut_ptr() as u64,
        count_crtcs: res.count_crtcs,
        ..Default::default()
    };
    ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res2)?;
    let mut crtc = drm_mode_crtc {
        crtc_id: crtcs[0],
        ..Default::default()
    };
    ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &mut crtc)?;
    if crtc.mode_valid == 0 {
        return Ok(None);
    }
    let m = crtc.mode;
    let mut flags = ModeFlags::default();
    for (bit, f) in [
        (1u32 << 0, ModeFlags::PHSYNC),
        (1 << 1, ModeFlags::NHSYNC),
        (1 << 2, ModeFlags::PVSYNC),
        (1 << 3, ModeFlags::NVSYNC),
        (1 << 4, ModeFlags::INTERLACE),
    ] {
        if m.flags & bit != 0 {
            flags = flags | f;
        }
    }
    Ok(DisplayMode::from_timings(ModeTimings {
        clock_khz: m.clock as i32,
        hdisplay: m.hdisplay,
        hsync_start: m.hsync_start,
        hsync_end: m.hsync_end,
        htotal: m.htotal,
        vdisplay: m.vdisplay,
        vsync_start: m.vsync_start,
        vsync_end: m.vsync_end,
        vtotal: m.vtotal,
        flags,
    })
    .ok())
}
