// SPDX-License-Identifier: GPL-2.0

//! The DRM types Vino's protocol modules name: fourcc codes, HDCP 2.2 message identifiers and
//! lengths (`include/drm/display/drm_hdcp.h`), display modes, and colour-management entries.

/// Pixel formats.
pub mod fourcc {
    const fn code(a: u8, b: u8, c: u8, d: u8) -> u32 {
        (a as u32) | (b as u32) << 8 | (c as u32) << 16 | (d as u32) << 24
    }
    pub const XRGB8888: u32 = code(b'X', b'R', b'2', b'4');
    pub const ARGB8888: u32 = code(b'A', b'R', b'2', b'4');
    pub const XRGB2101010: u32 = code(b'X', b'R', b'3', b'0');
}

pub mod display {
    /// HDCP 2.2, from `drm_hdcp.h`.
    pub mod hdcp {
        pub const RTX_LEN: usize = 8;
        pub const RRX_LEN: usize = 8;
        pub const RSA_MODULUS_LEN: usize = 128;
        pub const RSA_EXPONENT_LEN: usize = 3;
        pub const ENCRYPTED_MASTER_KEY_LEN: usize = 128;
        pub const H_PRIME_LEN: usize = 32;
        pub const RN_LEN: usize = 8;
        pub const L_PRIME_LEN: usize = 32;
        pub const ENCRYPTED_SESSION_KEY_LEN: usize = 16;
        pub const RIV_LEN: usize = 8;
        pub const V_PRIME_HALF_LEN: usize = L_PRIME_LEN / 2;

        /// An HDCP 2.2 message identifier.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct MessageId(u8);

        impl MessageId {
            pub const NULL: Self = Self(1);
            pub const AKE_INIT: Self = Self(2);
            pub const AKE_SEND_CERT: Self = Self(3);
            pub const AKE_NO_STORED_KM: Self = Self(4);
            pub const AKE_STORED_KM: Self = Self(5);
            pub const AKE_SEND_H_PRIME: Self = Self(7);
            pub const AKE_SEND_PAIRING_INFO: Self = Self(8);
            pub const LC_INIT: Self = Self(9);
            pub const LC_SEND_L_PRIME: Self = Self(10);
            pub const SKE_SEND_EKS: Self = Self(11);
            pub const REPEATERAUTH_SEND_RECEIVERID_LIST: Self = Self(12);
            pub const REPEATERAUTH_SEND_ACK: Self = Self(15);
            pub const REPEATERAUTH_STREAM_MANAGE: Self = Self(16);
            pub const REPEATERAUTH_STREAM_READY: Self = Self(17);

            pub const fn as_u8(self) -> u8 {
                self.0
            }
        }

        impl From<MessageId> for u8 {
            fn from(m: MessageId) -> u8 {
                m.0
            }
        }
    }
}

pub mod kms {
    pub mod modes {
        use crate::error::{code::EINVAL, Result};

        /// `DRM_MODE_FLAG_*` sync polarity bits.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct ModeFlags(u32);

        impl ModeFlags {
            pub const PHSYNC: Self = Self(1 << 0);
            pub const NHSYNC: Self = Self(1 << 1);
            pub const PVSYNC: Self = Self(1 << 2);
            pub const NVSYNC: Self = Self(1 << 3);
            pub const INTERLACE: Self = Self(1 << 4);

            pub const fn bits(self) -> u32 {
                self.0
            }
            pub const fn from_bits(b: u32) -> Self {
                Self(b)
            }
            pub const fn contains(self, o: Self) -> bool {
                self.0 & o.0 == o.0
            }
        }

        impl core::ops::BitOr for ModeFlags {
            type Output = Self;
            fn bitor(self, o: Self) -> Self {
                Self(self.0 | o.0)
            }
        }

        /// The timings an owned mode is built from.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct ModeTimings {
            /// Pixel clock in kHz.
            pub clock_khz: i32,
            pub hdisplay: u16,
            pub hsync_start: u16,
            pub hsync_end: u16,
            pub htotal: u16,
            pub vdisplay: u16,
            pub vsync_start: u16,
            pub vsync_end: u16,
            pub vtotal: u16,
            pub flags: ModeFlags,
        }

        /// A display mode.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct DisplayMode(ModeTimings);

        impl DisplayMode {
            pub fn from_timings(t: ModeTimings) -> Result<Self> {
                if t.clock_khz <= 0 || t.htotal == 0 || t.vtotal == 0 {
                    return Err(EINVAL);
                }
                Ok(Self(t))
            }
            pub fn timings(&self) -> &ModeTimings {
                &self.0
            }
            pub fn hdisplay(&self) -> u16 {
                self.0.hdisplay
            }
            pub fn hsync_start(&self) -> u16 {
                self.0.hsync_start
            }
            pub fn hsync_end(&self) -> u16 {
                self.0.hsync_end
            }
            pub fn htotal(&self) -> u16 {
                self.0.htotal
            }
            pub fn vdisplay(&self) -> u16 {
                self.0.vdisplay
            }
            pub fn vsync_start(&self) -> u16 {
                self.0.vsync_start
            }
            pub fn vsync_end(&self) -> u16 {
                self.0.vsync_end
            }
            pub fn vtotal(&self) -> u16 {
                self.0.vtotal
            }
            pub fn clock(&self) -> i32 {
                self.0.clock_khz
            }
            pub fn flags(&self) -> ModeFlags {
                self.0.flags
            }
            /// `drm_mode_vrefresh`: refresh rate rounded to the nearest Hz.
            pub fn vrefresh(&self) -> i32 {
                let num = i64::from(self.0.clock_khz) * 1000;
                let den = i64::from(self.0.htotal) * i64::from(self.0.vtotal);
                if den == 0 {
                    return 0;
                }
                ((num + den / 2) / den) as i32
            }
            /// `drm_match_cea_mode` for the CTA-861 timings a DisplayLink dock is likely to be
            /// asked for; zero when the mode is not one of them.
            pub fn cea_vic(&self) -> u8 {
                const CTA: &[(u8, i32, [u16; 8], u32)] = &[
                    // vic, clock, [hd, hss, hse, ht, vd, vss, vse, vt], flags (P=+ N=-)
                    (1, 25175, [640, 656, 752, 800, 480, 490, 492, 525], 0b1010),
                    (2, 27000, [720, 736, 798, 858, 480, 489, 495, 525], 0b1010),
                    (4, 74250, [1280, 1390, 1430, 1650, 720, 725, 730, 750], 0b0101),
                    (16, 148500, [1920, 2008, 2052, 2200, 1080, 1084, 1089, 1125], 0b0101),
                    (19, 74250, [1280, 1720, 1760, 1980, 720, 725, 730, 750], 0b0101),
                    (31, 148500, [1920, 2448, 2492, 2640, 1080, 1084, 1089, 1125], 0b0101),
                    (34, 74250, [1920, 2008, 2052, 2200, 1080, 1084, 1089, 1125], 0b0101),
                    (63, 297000, [1920, 2008, 2052, 2200, 1080, 1084, 1089, 1125], 0b0101),
                    (64, 297000, [1920, 2448, 2492, 2640, 1080, 1084, 1089, 1125], 0b0101),
                    (95, 297000, [3840, 4016, 4104, 4400, 2160, 2168, 2178, 2250], 0b0101),
                    (97, 594000, [3840, 4016, 4104, 4400, 2160, 2168, 2178, 2250], 0b0101),
                ];
                let t = &self.0;
                let mine = [
                    t.hdisplay, t.hsync_start, t.hsync_end, t.htotal, t.vdisplay, t.vsync_start,
                    t.vsync_end, t.vtotal,
                ];
                CTA.iter()
                    .find(|(_, clock, timings, _)| {
                        *timings == mine && (t.clock_khz - clock).abs() <= clock / 1000 + 1
                    })
                    .map_or(0, |(vic, ..)| *vic)
            }
        }
    }

    pub mod crtc {
        /// One `GAMMA_LUT` entry.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct ColorLut {
            r: u16,
            g: u16,
            b: u16,
        }

        impl ColorLut {
            pub const fn new(r: u16, g: u16, b: u16) -> Self {
                Self { r, g, b }
            }
            pub fn red(&self) -> u16 {
                self.r
            }
            pub fn green(&self) -> u16 {
                self.g
            }
            pub fn blue(&self) -> u16 {
                self.b
            }
        }

        /// A `CTM` blob: nine S31.32 sign-magnitude coefficients, row-major.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct ColorCtm([u64; 9]);

        impl ColorCtm {
            pub const fn from_raw(m: [u64; 9]) -> Self {
                Self(m)
            }
            /// Coefficient `i` (row-major) decoded from sign-magnitude, or `None` out of range.
            pub fn coefficient(&self, i: usize) -> Option<i64> {
                (i < 9).then(|| self.coefficients()[i])
            }

            /// Coefficients decoded from sign-magnitude into two's complement S31.32.
            pub fn coefficients(&self) -> [i64; 9] {
                let mut out = [0i64; 9];
                for (o, v) in out.iter_mut().zip(self.0) {
                    let mag = (v & !(1u64 << 63)) as i64;
                    *o = if v >> 63 != 0 { -mag } else { mag };
                }
                out
            }
        }
    }
}
