// SPDX-License-Identifier: GPL-2.0

//! What a display frontend tells the device: the counterparts of upstream's KMS callbacks.
//!
//! Upstream, the CRTC's `atomic_enable`/`atomic_disable` and the planes' `atomic_update` publish
//! desired state and wake the workers. hardcore_benz's evdi frontend calls these instead, with the same
//! effects: none of them touch USB, all of them only record what the dock should be doing.

use super::*;

/// Most cursor width or height the dock is handed. evdi forwards whatever the compositor's cursor
/// plane holds; larger bitmaps are not sent (the compositor's software cursor still draws them).
pub const MAX_CURSOR: u32 = 256;

impl VinoDrmData {
    /// The dock's cached EDID for `connector`, if a monitor has described itself.
    pub fn edid(&self, connector: usize) -> Option<Vec<u8>> {
        self.cached_edids
            .lock()
            .get(connector)
            .and_then(Option::as_ref)
            .map(|b| b.to_vec())
    }

    /// Whether `connector` should be offered to the compositor, as upstream's `detect()`.
    pub fn connector_connected(&self, connector: usize) -> bool {
        if connector >= self.connector_count() || !self.kms_activation_ready() {
            return false;
        }
        if !self.reports_presence() {
            return self.connector_has_edid(connector);
        }
        self.connector_has_edid(connector) || self.connector_present(connector)
    }

    /// Whether this dock composites a cursor bitmap of its own.
    pub fn has_hw_cursor(&self) -> bool {
        self.hw_cursor()
    }

    /// Highest per-connector pixel clock (kHz) and dock-wide pixel rate (pixels/s; 0 = unknown).
    pub fn mode_limits(&self) -> (u32, u32) {
        (self.max_connector_clock_khz(), self.dock_budget())
    }

    /// Whether the dock can drive `mode` on one connector at all (upstream's `mode_valid`).
    pub fn mode_acceptable(&self, mode: &DisplayMode) -> bool {
        mode.clock() >= 0
            && (mode.clock() as u32) <= self.max_connector_clock_khz()
            && self.refresh_within_limit(mode.vrefresh())
            && crate::cp::mode_supported(mode)
    }

    /// The compositor enabled `connector` at `mode` (upstream: `VinoCrtc::atomic_enable`).
    ///
    /// The surface must already have been reset for this mode with [`Self::reset_surface`].
    pub fn enable_connector(&self, connector: u8, mode: &DisplayMode) -> Result {
        let connector_index = connector as usize;
        if connector_index >= MAX_CONNECTORS {
            return Err(EINVAL);
        }
        if !self.mode_acceptable(mode) {
            pr_warn!(
                "vino: socket {socket} mode {}x{}@{} is not one this dock drives\n",
                mode.hdisplay(),
                mode.vdisplay(),
                mode.vrefresh(),
                socket = connector_index + 1
            );
            return Err(EINVAL);
        }
        // SDR only: evdi carries no HDR metadata or `max bpc` request.
        self.set_connector_st2084(connector, false);
        self.set_connector_max_bpc(connector, 0);
        self.set_connector_ten_bit_denied(connector, false);
        self.update_color(connector_index, None, None);
        self.set_self_blanked(connector_index, false);
        let ten_bit = self.connector_is_ten_bit(connector_index);
        let mut timing = crate::cp::timing_from_drm_mode(mode, self.allocation(), ten_bit)?;
        timing.st2084 = self.connector_is_st2084(connector_index);
        timing.dual_nivo = self.endpoint_is_shared(connector_index);
        vino_debug!(
            "vino: enable -- connector {} mode {}x{}@{} {} bpc\n",
            connector,
            timing.hactive,
            timing.vactive,
            timing.refresh_hz,
            if timing.ten_bit { 10 } else { 8 }
        );
        let mode_key = timing_key(&timing);
        self.last_timing.lock()[connector_index] = Some(timing);
        self.modeset_requested[connector_index].store(mode_key, Ordering::Release);
        self.queue_cmd(self, KmsCmd::ModeSet { connector, timing });
        Ok(())
    }

    /// The compositor disabled `connector` (upstream: `VinoCrtc::atomic_disable`).
    pub fn disable_connector(&self, connector: u8) {
        let connector_index = connector as usize;
        if connector_index >= MAX_CONNECTORS {
            return;
        }
        if self.modeset_requested[connector_index].load(Ordering::Acquire) == 0
            && self.modeset_active[connector_index].load(Ordering::Acquire) == 0
        {
            return;
        }
        self.update_color(connector_index, None, None);
        self.modeset_requested[connector_index].store(0, Ordering::Release);
        self.modeset_active[connector_index].store(0, Ordering::Release);
        self.programmed_timing.lock()[connector_index] = None;
        self.pending_scanout.lock()[connector_index] = None;
        self.settle_repaint.lock()[connector_index] = None;
        self.settle_budget[connector_index].store(0, Ordering::Relaxed);
        self.sustain_until.lock()[connector_index] = None;
        self.strip_hashes.lock()[connector_index] = None;
        self.dirty_ttl.lock()[connector_index] = None;
        vino_debug!(
            "vino: disable -- socket {socket} display OFF\n",
            socket = connector_index + 1
        );
        // The dock goes on scanning out whatever it last received; take it down.
        self.queue_cmd(self, KmsCmd::Blank { connector });
    }

    /// The compositor's cursor image or visibility changed (upstream: the cursor plane's
    /// `atomic_update`). `argb` is `w * h` ARGB8888 pixels, row-major; `None` hides the cursor.
    pub fn cursor_set(&self, connector: u8, image: Option<(u16, u16, &[u8])>, x: i32, y: i32) {
        let connector_index = connector as usize;
        if connector_index >= MAX_CONNECTORS || !self.cp_engaged.load(Ordering::SeqCst) {
            return;
        }
        let Some((w, h, argb)) = image else {
            self.queue_cmd(
                self,
                KmsCmd::CursorMove {
                    connector,
                    x: 0,
                    y: 0,
                    visible: false,
                },
            );
            return;
        };
        if self.cursor_geometry.lock()[connector_index].replace((w, h)) != Some((w, h)) {
            self.queue_cmd(self, KmsCmd::CursorCreate { connector, w, h });
        }
        let mut bgra = KVec::new();
        if bgra.extend_from_slice(argb, GFP_KERNEL).is_err() {
            return;
        }
        self.queue_cmd(
            self,
            KmsCmd::CursorImage {
                connector,
                w,
                h,
                bgra,
            },
        );
        self.cursor_move(connector, x, y);
    }

    /// The cursor moved. `x`/`y` are the bitmap's top-left (hotspot already applied); the wire
    /// coordinates are unsigned, so the pointer stops at the panel's top and left edges.
    pub fn cursor_move(&self, connector: u8, x: i32, y: i32) {
        if connector as usize >= MAX_CONNECTORS || !self.cp_engaged.load(Ordering::SeqCst) {
            return;
        }
        let (Ok(x), Ok(y)) = (u16::try_from(x.max(0)), u16::try_from(y.max(0))) else {
            return;
        };
        self.queue_cmd(
            self,
            KmsCmd::CursorMove {
                connector,
                x,
                y,
                visible: true,
            },
        );
    }

    /// The cursor epoch, bumped whenever a mode set discards the dock's cursor bitmap.
    pub fn cursor_epoch(&self, connector: usize) -> u32 {
        self.cursor_epoch
            .get(connector)
            .map_or(0, |e| e.load(Ordering::Acquire))
    }

    /// Run `f` on `connector`'s surface under its lock (evdi grabs into it from here).
    pub fn with_surface<R>(&self, connector: usize, f: impl FnOnce(Option<&mut Surface>) -> R) -> R {
        let mut g = self.surfaces[connector].lock();
        f(g.as_mut())
    }
}

impl VinoDrmData {
    /// Diagnostics: ask the dock about downstream selectors `0..4`, whatever the profile says,
    /// and log each answer's status word.
    pub fn debug_scan_sockets(&self) {
        let Ok(link) = crate::UsbLink::open(&self.io, self.endpoints) else {
            return;
        };
        for selector in 0..4u8 {
            let present = self.send_presence_probe(&link, selector, selector);
            let cell = self.presence_reply[selector as usize].load(Ordering::Relaxed);
            pr_info!(
                "hardcore_benz: selector {selector}: present={present:?} id={:#x} status={:#06x}\n",
                cell >> 16,
                cell & 0xffff
            );
        }
    }
}
