// SPDX-License-Identifier: GPL-2.0
// SPDX-FileCopyrightText: Copyright (C) 2026 Mike Lothian

//! Vino's DisplayLink DL3 protocol modules, built in userspace against the `kernel` shim.
//!
//! This is the crate-root half of upstream `vino.rs`: the shared items every protocol module
//! reaches through `use super::*`. The kernel USB/DRM driver registration that file also holds is
//! replaced by the `hardcore_benz` daemon.

#![allow(dead_code, clippy::all)]

#[allow(unused_imports)]
use kernel::{
    alloc::flags::GFP_KERNEL,
    alloc::Flags,
    drm::display::hdcp as drm_hdcp,
    error::code::{EBUSY, EINVAL, ENODEV, EPROTO, ETIMEDOUT},
    prelude::*,
    sync::{aref::ARef, Arc, Mutex},
    time::{
        delay::{fsleep, udelay},
        Delta, Instant, Monotonic,
    },
    usb,
};

/// Load-time parameters of the kernel module, as process-wide settings.
pub mod module_parameters {
    use core::sync::atomic::{AtomicI32, Ordering};

    pub struct Param(AtomicI32);
    impl Param {
        const fn new(v: i32) -> Self {
            Self(AtomicI32::new(v))
        }
        pub fn value(&self) -> i32 {
            self.0.load(Ordering::Relaxed)
        }
        pub fn set(&self, v: i32) {
            self.0.store(v, Ordering::Relaxed)
        }
    }

    #[allow(non_upper_case_globals)]
    pub static debug: Param = Param::new(0);
    #[allow(non_upper_case_globals)]
    pub static rtc_utc_offset_minutes: Param = Param::new(0);
    /// Never set: hardcore_benz does not write dock firmware.
    #[allow(non_upper_case_globals)]
    pub static force_flash: Param = Param::new(0);
    #[allow(non_upper_case_globals)]
    pub static edid_override: Param = Param::new(0);
}

/// Whether verbose protocol and scanout diagnostics were requested.
pub(crate) fn debug_enabled() -> bool {
    crate::module_parameters::debug.value() != 0
}

/// Emit a driver diagnostic only when debugging is enabled.
macro_rules! vino_debug {
    ($($arg:tt)*) => {
        if crate::debug_enabled() {
            kernel::pr_info!($($arg)*);
        }
    };
}

/// Device-prefixed counterpart to [`vino_debug`].
macro_rules! vino_dev_debug {
    ($dev:expr, $($arg:tt)*) => {
        if crate::debug_enabled() {
            kernel::dev_info!($dev, $($arg)*);
        }
    };
}

/// A byte slice on one line, as `08 0a 08 0a`.
pub(crate) struct HexList<'a>(pub(crate) &'a [u8]);

impl kernel::fmt::Display for HexList<'_> {
    fn fmt(&self, f: &mut kernel::fmt::Formatter<'_>) -> kernel::fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            write!(f, "{}{byte:02x}", if i == 0 { "" } else { " " })?;
        }
        Ok(())
    }
}

/// DisplayLink vendor id.
pub const VID_DISPLAYLINK: u16 = 0x17e9;
/// Dell Universal Dock D6000 (DL3 family) product id.
const PID_D6000: u16 = 0x6006;
/// WAVLINK DL7400 and relatives.
const PID_DL7400: u16 = 0x7000;

/// Dock identification and the per-dock parameters the rest of the driver reads.
pub mod profile;
/// USB endpoint resolution and the I/O handle transfers go through.
pub mod usb_link;

pub(crate) use profile::{DockProfile, EP_CTRL_IN, EP_CTRL_OUT};
pub(crate) use usb_link::{Endpoints, UsbLink, EP84_BUF};

/// USB transfer timeout used during session setup.
fn timeout() -> Delta {
    Delta::from_millis(1000)
}

/// Short timeout for draining a per-message control reply after a runtime `send_cp`.
pub(crate) fn cp_reply_timeout() -> Delta {
    Delta::from_millis(8)
}

/// Time allowed for the downstream receiver to calculate H' during repeater authentication.
const HDCP_HPRIME_WAIT_US: i64 = 220_000;

/// How long a connector's EDID fetch waits for the dock's asynchronous reply.
const EDID_REPLY_WAIT: Delta = Delta::from_secs(2);

/// Wait until `anchor` is at least `target_us` old.
fn hold_until(anchor: Instant<Monotonic>, target_us: i64) {
    const SPIN_MARGIN_US: i64 = 400;
    let now = anchor.elapsed().as_micros_ceil();
    if now >= target_us {
        return;
    }
    if target_us - now > SPIN_MARGIN_US {
        fsleep(Delta::from_micros(target_us - now - SPIN_MARGIN_US));
    }
    let now = anchor.elapsed().as_micros_ceil();
    if now < target_us {
        udelay(Delta::from_micros(target_us - now));
    }
}

pub mod ake;
pub mod color;
pub mod cp;
pub mod crypto;
pub mod firmware;
pub mod hdcp;
pub mod proto;
pub mod rng;
pub mod video;
pub mod video_arm;

/// The state a completed HDCP 2.2 AKE leaves for control-plane setup.
pub struct Session {
    /// The control-plane key, expanded once: every sealed message on the session uses it.
    pub ks: cp::SessionKey,
    pub riv: [u8; drm_hdcp::RIV_LEN],
    /// Next inner sequence counter after the AKE messages sent by [`run_ake`].
    pub next_ctr: u16,
    /// Receiver key retained for each downstream repeater authentication.
    rsa: kernel::crypto::rsa::RsaPublicKey,
    rxid_list: KVec<u8>,
    /// Downstream port selector each display head is bound to; see [`port_map`].
    pub ports: [u8; drm_sink::MAX_CONNECTORS],
}

/// How many downstream port selectors a dock is asked about when its heads are bound to ports.
pub(crate) const DOWNSTREAM_PORTS: u8 = 4;

/// Bind display heads to downstream ports from each port's probe status.
///
/// A dock's display heads (what a mode set, stream and video record name) need not sit on the
/// downstream port with the same number. The D6000 has them coincide; the HP USB-C Universal Dock
/// (DL-6950) answers on port 0 for its first DisplayPort, port 1 for its HDMI socket and port 2
/// for its second DisplayPort, and DLM drives a monitor on that second DisplayPort as head 1. Bit 0
/// of probe status byte 24 is the port's hot-plug detect, so heads are bound to the ports with a
/// sink attached, in port order; heads left over take the remaining ports in order, so a monitor
/// plugged in later still has a port watched for it. With no status at all the map is identity.
pub(crate) fn port_map(status: &[Option<u32>], heads: usize) -> [u8; drm_sink::MAX_CONNECTORS] {
    let mut map: [u8; drm_sink::MAX_CONNECTORS] = core::array::from_fn(|i| i as u8);
    if status.iter().all(Option::is_none) {
        return map;
    }
    let hpd = |p: usize| status.get(p).copied().flatten().is_some_and(|s| s & 0x0001_0000 != 0);
    let mut order: KVec<u8> = KVec::new();
    for p in 0..status.len() {
        if hpd(p) {
            let _ = order.push(p as u8, GFP_KERNEL);
        }
    }
    for p in 0..status.len() {
        if !hpd(p) {
            let _ = order.push(p as u8, GFP_KERNEL);
        }
    }
    for (h, slot) in map.iter_mut().enumerate().take(heads) {
        if let Some(&p) = order.get(h) {
            *slot = p;
        }
    }
    map
}

/// Tally of one [`drain_ep84`](VinoDriver::drain_ep84) sweep.
#[derive(Default, Clone, Copy)]
struct Ep84Drain {
    reads: usize,
    acks: usize,
    rejects: usize,
    /// Sticky EDID-readiness result across combined sweeps.
    edid_ready: bool,
    /// Inner counter echoed by a per-connector display-capability reply.
    display_cap_ctr: Option<u16>,
    /// Fresh per-connector `rrx` used by downstream repeater authentication.
    per_connector_rrx: Option<[u8; drm_hdcp::RRX_LEN]>,
    /// Bit `msg_id` is set for every downstream-HDCP push observed in this sweep.
    per_connector_seen: u32,
    per_connector_repeater: Option<bool>,
    per_connector_hprime: Option<[u8; drm_hdcp::H_PRIME_LEN]>,
    per_connector_lprime: Option<[u8; drm_hdcp::L_PRIME_LEN]>,
    /// Navarro's receiver-list payload is nine authenticated list-header bytes followed by V'.
    per_connector_v: Option<([u8; 9], [u8; drm_hdcp::V_PRIME_HALF_LEN])>,
    per_connector_auth_status: Option<u8>,
    per_connector_mprime: Option<[u8; drm_hdcp::H_PRIME_LEN]>,
    /// Status word (inner bytes 22..26) of the last downstream probe reply.
    probe_status: Option<u32>,
}

impl Ep84Drain {
    /// Fold another sweep's counts into this running total.
    fn add(&mut self, o: Ep84Drain) {
        self.reads += o.reads;
        self.acks += o.acks;
        self.rejects += o.rejects;
        self.edid_ready |= o.edid_ready;
        self.display_cap_ctr = self.display_cap_ctr.or(o.display_cap_ctr);
        self.per_connector_rrx = self.per_connector_rrx.or(o.per_connector_rrx);
        self.per_connector_seen |= o.per_connector_seen;
        self.per_connector_repeater = self.per_connector_repeater.or(o.per_connector_repeater);
        self.per_connector_hprime = self.per_connector_hprime.or(o.per_connector_hprime);
        self.per_connector_lprime = self.per_connector_lprime.or(o.per_connector_lprime);
        self.per_connector_v = self.per_connector_v.or(o.per_connector_v);
        self.per_connector_auth_status = self
            .per_connector_auth_status
            .or(o.per_connector_auth_status);
        self.per_connector_mprime = self.per_connector_mprime.or(o.per_connector_mprime);
        self.probe_status = o.probe_status.or(self.probe_status);
    }

    fn observe_perhead(&mut self, push: cp::PerheadHdcpPush) {
        if push.msg_id < 32 {
            self.per_connector_seen |= 1u32 << push.msg_id;
        }
        match push.msg_id {
            // AKE_Send_Cert: the first vendor payload byte is the repeater flag.
            0x03 if push.payload_len >= 1 => {
                self.per_connector_repeater = Some(push.payload[0] != 0);
            }
            0x06 if push.payload_len >= drm_hdcp::RRX_LEN => {
                let mut v = [0u8; drm_hdcp::RRX_LEN];
                v.copy_from_slice(&push.payload[..drm_hdcp::RRX_LEN]);
                self.per_connector_rrx = Some(v);
            }
            0x07 if push.payload_len >= drm_hdcp::H_PRIME_LEN => {
                let mut v = [0u8; drm_hdcp::H_PRIME_LEN];
                v.copy_from_slice(&push.payload[..drm_hdcp::H_PRIME_LEN]);
                self.per_connector_hprime = Some(v);
            }
            0x0a if push.payload_len >= drm_hdcp::L_PRIME_LEN => {
                let mut v = [0u8; drm_hdcp::L_PRIME_LEN];
                v.copy_from_slice(&push.payload[..drm_hdcp::L_PRIME_LEN]);
                self.per_connector_lprime = Some(v);
            }
            // ReceiverID_List: RxInfo/seq/list header (9 bytes), V' (16 bytes), padding.
            0x0c if push.payload_len >= 9 + drm_hdcp::V_PRIME_HALF_LEN => {
                let mut list = [0u8; 9];
                let mut vprime = [0u8; drm_hdcp::V_PRIME_HALF_LEN];
                list.copy_from_slice(&push.payload[..9]);
                vprime.copy_from_slice(&push.payload[9..9 + drm_hdcp::V_PRIME_HALF_LEN]);
                self.per_connector_v = Some((list, vprime));
            }
            // DisplayLink prefixes ReceiverAuthStatus with one vendor status byte.
            0x12 if push.payload_len >= 2 => {
                self.per_connector_auth_status = Some(push.payload[1]);
            }
            0x11 if push.payload_len >= drm_hdcp::H_PRIME_LEN => {
                let mut v = [0u8; drm_hdcp::H_PRIME_LEN];
                v.copy_from_slice(&push.payload[..drm_hdcp::H_PRIME_LEN]);
                self.per_connector_mprime = Some(v);
            }
            _ => {}
        }
    }

    fn saw_perhead(&self, msg_id: u8) -> bool {
        msg_id < 32 && self.per_connector_seen & (1u32 << msg_id) != 0
    }
}

/// The runtime device state. Upstream this is the DRM device's private data; hardcore_benz drives it
/// from evdi instead of KMS callbacks.
pub mod drm_sink;

/// Session bring-up and keepalive.
pub mod bringup;

/// Control-session bring-up: plaintext init, link AKE, and the sealed per-connector setup.
pub mod session;

/// The protocol driver. Stateless: bring-up runs as associated functions on a [`UsbLink`].
pub struct VinoDriver;

#[cfg(test)]
mod port_map_tests {
    use super::*;

    /// Status words as the HP USB-C Universal Dock reports them: DP1 and DP2 with sinks (byte 24
    /// `0x61`), the HDMI socket and the fourth selector empty (`0x60`).
    #[test]
    fn heads_bind_to_the_ports_with_a_sink() {
        let st = [Some(0x0061_0105), Some(0x0060_0103), Some(0x0061_0105), Some(0x0060_0103)];
        assert_eq!(port_map(&st, 2)[..2], [0, 2]);
        // One monitor, on the second DisplayPort: head 0 drives it.
        let st = [Some(0x0060_0105), Some(0x0060_0103), Some(0x0061_0105), Some(0x0060_0103)];
        assert_eq!(port_map(&st, 2)[..2], [2, 0]);
        // No answers at all: identity, as upstream.
        assert_eq!(port_map(&[None; 4], 2), [0, 1, 2, 3]);
    }
}
