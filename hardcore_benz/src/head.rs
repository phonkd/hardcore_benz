// SPDX-License-Identifier: GPL-2.0

//! One dock connector as an evdi virtual output.
//!
//! The thread owns one evdi card. It connects the card with the monitor's EDID once the dock has
//! described it, and turns evdi's events into what upstream's KMS callbacks did: a mode change
//! re-makes the connector's surface and asks for a mode set, an update grabs the damaged pixels
//! into the surface and wakes the scanout worker, DPMS and CRTC state enable or blank the
//! connector, and the cursor plane drives the dock's own cursor.

use crate::evdi::*;
use kernel::drm::kms::modes::DisplayMode;
use std::ffi::{c_int, c_void};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use vino::drm_sink::VinoDrmData;

/// The only buffer id hardcore_benz registers per card.
const BUFFER_ID: c_int = 1;

/// `DRM_FORMAT_XRGB2101010`.
const XRGB2101010: u32 = u32::from_le_bytes(*b"XR30");

pub struct Head {
    connector: u8,
    data: Arc<VinoDrmData>,
    handle: evdi_handle,
    fd: RawFd,
    /// The EDID the card is connected with, if any.
    connected: Option<Vec<u8>>,
    /// The mode the compositor set, and whether its buffer is registered with evdi.
    mode: Option<DisplayMode>,
    registered: bool,
    /// Whether the compositor has the output on (CRTC active and DPMS on).
    crtc_on: bool,
    dpms_on: bool,
    /// An update request is outstanding (evdi will raise update-ready).
    update_requested: bool,
    cursor_pos: (i32, i32),
    cursor_visible: bool,
    cursor_epoch: u32,
    cursor_image: Option<(u16, u16, Vec<u8>)>,
}

// SAFETY: the evdi handle is used only from the head's own thread.
unsafe impl Send for Head {}

impl Head {
    /// Open the next unused evdi card attached to the dock's USB device `usb_path` (`5-1.2`).
    pub fn open(data: Arc<VinoDrmData>, connector: u8, usb_path: &str) -> Option<Self> {
        let parent = format!("usb:{usb_path}");
        // SAFETY: `parent` is a valid buffer of the given length.
        let handle = unsafe { evdi_open_attached_to_fixed(parent.as_ptr().cast(), parent.len()) };
        if handle.is_null() {
            kernel::pr_err!(
                "hardcore_benz: socket {} has no evdi card for {parent} (is the evdi module loaded?)\n",
                connector + 1
            );
            return None;
        }
        // SAFETY: valid handle.
        let fd = unsafe { evdi_get_event_ready(handle) };
        Some(Self {
            connector,
            data,
            handle,
            fd,
            connected: None,
            mode: None,
            registered: false,
            crtc_on: false,
            dpms_on: true,
            update_requested: false,
            cursor_pos: (0, 0),
            cursor_visible: false,
            cursor_epoch: 0,
            cursor_image: None,
        })
    }

    fn socket(&self) -> usize {
        self.connector as usize + 1
    }

    /// Connect or disconnect the card to match what the dock says is plugged in.
    fn sync_topology(&mut self) {
        let want = if self.data.connector_connected(self.connector as usize) {
            self.data.edid(self.connector as usize)
        } else {
            None
        };
        if want == self.connected {
            return;
        }
        match &want {
            Some(edid) => {
                let (clock_khz, _) = self.data.mode_limits();
                kernel::pr_info!(
                    "hardcore_benz: socket {} connected ({} byte EDID)\n",
                    self.socket(),
                    edid.len()
                );
                // SAFETY: valid handle and EDID buffer.
                unsafe {
                    if self.connected.is_some() {
                        evdi_disconnect(self.handle);
                    }
                    evdi_connect2(
                        self.handle,
                        edid.as_ptr(),
                        edid.len() as u32,
                        // Largest area: 4096 x 2304. The dock's own limits prune the rest.
                        4096 * 2304,
                        clock_khz.saturating_mul(1000),
                    );
                    if self.data.has_hw_cursor() {
                        evdi_enable_cursor_events(self.handle, true);
                    }
                }
            }
            None => {
                kernel::pr_info!("hardcore_benz: socket {} disconnected\n", self.socket());
                self.teardown_mode();
                // SAFETY: valid handle.
                unsafe { evdi_disconnect(self.handle) };
            }
        }
        self.connected = want;
    }

    fn teardown_mode(&mut self) {
        if self.registered {
            // SAFETY: valid handle; the buffer was registered under this id.
            unsafe { evdi_unregister_buffer(self.handle, BUFFER_ID) };
            self.registered = false;
        }
        self.update_requested = false;
        if self.mode.take().is_some() {
            self.data.disable_connector(self.connector);
        }
    }

    fn active(&self) -> bool {
        self.mode.is_some() && self.registered && self.crtc_on && self.dpms_on
    }

    fn on_mode_changed(&mut self, m: evdi_mode) {
        kernel::pr_info!(
            "hardcore_benz: socket {} mode {}x{}@{} ({} bpp)\n",
            self.socket(),
            m.width,
            m.height,
            m.refresh_rate,
            m.bits_per_pixel
        );
        self.teardown_mode();
        if m.width <= 0 || m.height <= 0 {
            return;
        }
        let mode = match crate::drmmode::current_mode(self.fd) {
            Ok(Some(mode))
                if i32::from(mode.hdisplay()) == m.width && i32::from(mode.vdisplay()) == m.height =>
            {
                mode
            }
            other => {
                kernel::pr_err!(
                    "hardcore_benz: socket {}: cannot read the committed mode back ({:?}); not driving it\n",
                    self.socket(),
                    other.map(|m| m.map(|m| (m.hdisplay(), m.vdisplay())))
                );
                return;
            }
        };
        let (w, h) = (m.width as usize, m.height as usize);
        let ten_bit = m.pixel_format == XRGB2101010;
        self.data.reset_surface(self.connector, w, h, ten_bit);
        let ptr = self.data.with_surface(self.connector as usize, |s| {
            s.map(|s| s.pixels.as_mut_ptr())
        });
        let Some(ptr) = ptr else {
            return;
        };
        // SAFETY: the surface's pixel buffer is `w * h * 4` bytes and is not reallocated until
        // the next `reset_surface`, which only happens after this registration is dropped.
        unsafe {
            evdi_register_buffer(
                self.handle,
                evdi_buffer {
                    id: BUFFER_ID,
                    buffer: ptr.cast(),
                    width: m.width,
                    height: m.height,
                    stride: m.width * 4,
                    rects: std::ptr::null_mut(),
                    rect_count: 0,
                },
            )
        };
        self.registered = true;
        self.mode = Some(mode);
        // A mode change implies an enabled CRTC.
        self.crtc_on = true;
        self.enable();
    }

    fn enable(&mut self) {
        let Some(mode) = self.mode else {
            return;
        };
        if !self.active() {
            return;
        }
        if let Err(e) = self.data.enable_connector(self.connector, &mode) {
            kernel::pr_err!("hardcore_benz: socket {} mode set refused ({e:?})\n", self.socket());
            return;
        }
        // The whole surface is new to the dock.
        self.data.with_surface(self.connector as usize, |s| {
            if let Some(s) = s {
                s.rehash_all();
            }
        });
        self.request_update();
    }

    fn set_power(&mut self, crtc_on: Option<bool>, dpms_on: Option<bool>) {
        let was = self.active();
        if let Some(c) = crtc_on {
            self.crtc_on = c;
        }
        if let Some(d) = dpms_on {
            self.dpms_on = d;
        }
        let now = self.active();
        if was && !now {
            kernel::pr_info!("hardcore_benz: socket {} off\n", self.socket());
            self.update_requested = false;
            self.data.disable_connector(self.connector);
        } else if !was && now {
            kernel::pr_info!("hardcore_benz: socket {} on\n", self.socket());
            self.enable();
        }
    }

    fn request_update(&mut self) {
        if !self.active() || self.update_requested {
            return;
        }
        // SAFETY: valid handle; BUFFER_ID is registered while active.
        let now = unsafe { evdi_request_update(self.handle, BUFFER_ID) };
        self.update_requested = true;
        if now {
            self.grab();
        }
    }

    /// Copy the damaged rectangles into the surface, re-hash what they touch, wake scanout.
    fn grab(&mut self) {
        self.update_requested = false;
        if !self.active() {
            return;
        }
        let handle = self.handle;
        let rects = self
            .data
            .with_surface(self.connector as usize, |s| {
                let s = s?;
                let mut raw = [evdi_rect::default(); MAX_DIRTS];
                let mut n: c_int = MAX_DIRTS as c_int;
                // SAFETY: valid handle; `raw` holds `n` rects; evdi writes into the registered
                // buffer, which is this surface's pixels, under the surface lock held here.
                unsafe { evdi_grab_pixels(handle, raw.as_mut_ptr(), &mut n) };
                let rects: Vec<_> = raw[..(n.max(0) as usize).min(MAX_DIRTS)]
                    .iter()
                    .map(|r| {
                        (
                            r.x1.max(0) as usize,
                            r.y1.max(0) as usize,
                            r.x2.max(0) as usize,
                            r.y2.max(0) as usize,
                        )
                    })
                    .collect();
                s.rehash_rects(&rects);
                Some((s.w, s.h, rects))
            });
        if let Some((w, h, rects)) = rects {
            if !rects.is_empty() {
                self.data.queue_scanout(self.connector, w, h, &rects);
            }
        }
        self.request_update();
    }

    fn on_cursor_set(&mut self, c: evdi_cursor_set) {
        let image = if c.enabled != 0 && !c.buffer.is_null() {
            let (w, h) = (c.width.min(vino::drm_sink::MAX_CURSOR), c.height.min(vino::drm_sink::MAX_CURSOR));
            let stride = (c.stride as usize).max(w as usize * 4);
            let need = stride * h as usize;
            if (c.buffer_length as usize) >= need && w > 0 && h > 0 {
                // SAFETY: libevdi hands over a malloc'd copy of `buffer_length` bytes.
                let src = unsafe { std::slice::from_raw_parts(c.buffer.cast::<u8>(), c.buffer_length as usize) };
                let mut argb = Vec::with_capacity(w as usize * h as usize * 4);
                for y in 0..h as usize {
                    argb.extend_from_slice(&src[y * stride..y * stride + w as usize * 4]);
                }
                Some((w as u16, h as u16, argb))
            } else {
                None
            }
        } else {
            None
        };
        if !c.buffer.is_null() {
            // SAFETY: libevdi allocated it with malloc and passes ownership to the handler.
            unsafe { libc::free(c.buffer.cast()) };
        }
        self.cursor_visible = image.is_some();
        self.cursor_image = image;
        self.push_cursor();
    }

    fn push_cursor(&mut self) {
        if !self.active() {
            return;
        }
        let (x, y) = self.cursor_pos;
        self.cursor_epoch = self.data.cursor_epoch(self.connector as usize);
        match &self.cursor_image {
            Some((w, h, argb)) if self.cursor_visible => {
                self.data.cursor_set(self.connector, Some((*w, *h, argb)), x, y)
            }
            _ => self.data.cursor_set(self.connector, None, x, y),
        }
    }

    fn on_cursor_move(&mut self, m: evdi_cursor_move) {
        self.cursor_pos = (m.x, m.y);
        if self.cursor_visible && self.active() {
            // A mode set discards the dock's cursor bitmap; re-send it before moving.
            if self.data.cursor_epoch(self.connector as usize) != self.cursor_epoch {
                self.push_cursor();
            } else {
                self.data.cursor_move(self.connector, m.x, m.y);
            }
        }
    }

    /// Serve the card until `stop`.
    pub fn run(mut self, stop: Arc<AtomicBool>) {
        let mut ctx = evdi_event_context {
            dpms_handler: Some(on_dpms),
            mode_changed_handler: Some(on_mode),
            update_ready_handler: Some(on_update),
            crtc_state_handler: Some(on_crtc),
            cursor_set_handler: Some(on_cursor_set),
            cursor_move_handler: Some(on_cursor_move),
            ddcci_data_handler: None,
            user_data: std::ptr::null_mut(),
        };
        self.sync_topology();
        while !stop.load(Ordering::Acquire) {
            self.sync_topology();
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            let n = unsafe { libc::poll(&mut pfd, 1, 50) };
            if n > 0 && pfd.revents & libc::POLLIN != 0 {
                ctx.user_data = (&mut self as *mut Head).cast();
                // SAFETY: valid handle; the handlers only run inside this call, while `self` is
                // borrowed through `user_data` and nothing else touches it.
                unsafe { evdi_handle_events(self.handle, &mut ctx) };
            }
            // A connector whose request was swallowed (e.g. by a mode change) asks again.
            if self.active() && !self.update_requested {
                self.request_update();
            }
        }
        self.teardown_mode();
        // SAFETY: valid handle, closed once.
        unsafe {
            evdi_disconnect(self.handle);
            evdi_close(self.handle);
        }
    }
}

fn head<'a>(user: *mut c_void) -> &'a mut Head {
    // SAFETY: `user_data` is the `Head` that called `evdi_handle_events`.
    unsafe { &mut *user.cast::<Head>() }
}

extern "C" fn on_mode(m: evdi_mode, user: *mut c_void) {
    head(user).on_mode_changed(m);
}
extern "C" fn on_update(_buf: c_int, user: *mut c_void) {
    head(user).grab();
}
extern "C" fn on_dpms(mode: c_int, user: *mut c_void) {
    head(user).set_power(None, Some(mode == DPMS_ON));
}
extern "C" fn on_crtc(state: c_int, user: *mut c_void) {
    head(user).set_power(Some(state == DPMS_ON), None);
}
extern "C" fn on_cursor_set(c: evdi_cursor_set, user: *mut c_void) {
    head(user).on_cursor_set(c);
}
extern "C" fn on_cursor_move(m: evdi_cursor_move, user: *mut c_void) {
    head(user).on_cursor_move(m);
}
