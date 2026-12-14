// SPDX-License-Identifier: GPL-2.0

//! Upstream exposes device state, a keyframe trigger and the session keys under debugfs. hardcore_benz keeps
//! only the hooks the protocol code calls; the session keys are never recorded.

use super::*;

pub(super) struct KeyHistory;

impl KeyHistory {
    pub(super) const fn new() -> Self {
        Self
    }
}

impl VinoDrmData {
    /// Upstream records the control key for `trace_crypto`. hardcore_benz does not keep keys.
    pub(crate) fn note_control_key(&self, _key: &crate::cp::SessionKey, _riv: &[u8; 8]) {}

    /// Upstream records the video keys for `trace_crypto`. hardcore_benz does not keep keys.
    pub(super) fn note_video_keys(&self, _keys: &[kernel::crypto::Secret<32>]) {}
}
