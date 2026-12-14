// SPDX-License-Identifier: GPL-2.0
//! Dock firmware: identity and package parsing. (Upstream also flashes over USB DFU; hardcore_benz does not.)
//!
//! A DisplayLink dock carries its firmware version in a vendor descriptor rather than in
//! `bcdDevice`, which does not change across an update. The shipped `*-release.spkg` packages carry
//! theirs in a tagged table. Comparing the two says whether an update is due; the transfer itself
//! is textbook USB DFU 1.1 on the dock's DFU interface.

use kernel::prelude::*;
use kernel::time::Delta;
use kernel::usb;

/// The dock's DFU interface: `bInterfaceClass 0xfe`, `bInterfaceSubClass 1`, and the interface
/// number every DFU class request is addressed to.
pub(crate) const DFU_INTERFACE: u8 = 1;

/// Vendor descriptor carrying the platform name and running firmware version.
///
/// `bcdDevice` does not change when a dock is updated, so it cannot answer "is an update due".
/// This descriptor can: it is 16 bytes, `[len, 0x40, major, minor, patch, ..., name(8)]`, and the
/// name selects the package that targets this hardware.
pub(crate) const DESCRIPTOR_IDENTITY: u8 = 0x40;
const IDENTITY_LEN: usize = 16;
const IDENTITY_NAME: usize = 8;

/// A dock's platform name and the firmware version it is running.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) version: Version,
    name: [u8; IDENTITY_NAME],
}

/// A three-part firmware version, ordered major-minor-patch.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Version(pub(crate) u8, pub(crate) u8, pub(crate) u8);

impl kernel::fmt::Display for Version {
    fn fmt(&self, f: &mut kernel::fmt::Formatter<'_>) -> kernel::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

impl Identity {
    /// Parse the identity descriptor out of a device's raw configuration descriptors.
    pub(crate) fn parse(raw: &[u8]) -> Option<Self> {
        let mut i = 0usize;
        while i + 2 <= raw.len() {
            let len = usize::from(raw[i]);
            if len < 2 || i + len > raw.len() {
                return None;
            }
            if raw[i + 1] == DESCRIPTOR_IDENTITY && len >= IDENTITY_LEN {
                let d = &raw[i..i + IDENTITY_LEN];
                let mut name = [0u8; IDENTITY_NAME];
                name.copy_from_slice(&d[8..16]);
                return Some(Self {
                    version: Version(d[2], d[3], d[4]),
                    name,
                });
            }
            i += len;
        }
        None
    }

    /// The platform name, trimmed of its padding.
    pub(crate) fn platform(&self) -> &[u8] {
        let end = self
            .name
            .iter()
            .position(|&c| c == 0 || c == b' ')
            .unwrap_or(IDENTITY_NAME);
        &self.name[..end]
    }

    /// Which dock family this is.
    pub(crate) fn family(&self) -> Option<Family> {
        Family::from_identity(self.platform())
    }

    /// The firmware file that targets this platform, under `/lib/firmware`.
    pub(crate) fn firmware_name(&self) -> Option<&'static CStr> {
        Some(self.family()?.firmware_name())
    }
}

impl kernel::fmt::Display for Identity {
    /// Names the hardware the way its documentation does, falling back to the raw identity tag
    /// for a device this driver does not recognise.
    fn fmt(&self, f: &mut kernel::fmt::Formatter<'_>) -> kernel::fmt::Result {
        match self.family() {
            Some(family) => write!(f, "{}", family.description()),
            None => match core::str::from_utf8(self.platform()) {
                Ok(name) => write!(f, "unrecognised device {name}"),
                Err(_) => write!(f, "unrecognised device {:02x?}", self.platform()),
            },
        }
    }
}

/// A dock family: the hardware a firmware package targets.
///
/// Only `NavaDock` has been read off real hardware; the spellings for the other three come from
/// the vendor's firmware packages and are unverified.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    /// DL-3x00 dock, e.g. the HP 3005pr.
    Ella,
    /// DL-6xxx dock, e.g. the Dell D6000.
    Ridge,
    /// DL-7400 quad dock.
    Navarro,
    /// Firefly monitor.
    Firefly,
}

impl Family {
    /// From the device's identity descriptor name.
    pub(crate) fn from_identity(name: &[u8]) -> Option<Self> {
        match name {
            b"NavaDock" => Some(Self::Navarro),
            b"Ridge" | b"RidgeDoc" => Some(Self::Ridge),
            b"Ella" | b"EllaDock" => Some(Self::Ella),
            b"Firefly" | b"FflyMoni" => Some(Self::Firefly),
            _ => None,
        }
    }

    /// How this family is described in a log line, including what kind of device it is.
    ///
    /// The device's own identity string is an eight-character tag -- "NavaDock", "FflyMoni" --
    /// which is not what the hardware is called anywhere else.
    fn description(self) -> &'static str {
        match self {
            Self::Navarro => "Navarro dock",
            Self::Ridge => "Ridge dock",
            Self::Ella => "Ella dock",
            Self::Firefly => "Firefly monitor",
        }
    }

    /// The file that carries this family's firmware, under `/lib/firmware`.
    ///
    /// Named after the package DisplayLink ships for the platform, so a distribution can drop the
    /// vendor's own file in unmodified.
    pub(crate) fn firmware_name(self) -> &'static CStr {
        match self {
            Self::Navarro => c"vino/navarro-dock-release.spkg",
            Self::Ridge => c"vino/ridge-dock-release.spkg",
            Self::Ella => c"vino/ella-dock-release.spkg",
            Self::Firefly => c"vino/firefly-monitor-release.spkg",
        }
    }

    /// From a package's `RD` tag.
    pub(crate) fn from_package(rd: &[u8]) -> Option<Self> {
        Self::from_identity(rd)
    }
}

/// The dock family a package targets, from its `RD` tag.
///
/// This is what stops a Ridge image being written to a Navarro dock: the package says who it is
/// for, so an image pushed in by hand can be checked without trusting the filename.
pub(crate) fn package_family(image: &[u8]) -> Option<Family> {
    const TAG: [u8; 4] = [b'R', b'D', 8, 0];
    let w = image
        .windows(TAG.len() + 8)
        .find(|w| w[..TAG.len()] == TAG)?;
    let name = &w[4..12];
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Family::from_package(&name[..end])
}

/// Standard `GET_DESCRIPTOR` for the configuration descriptor, which the identity blob rides in.
const GET_DESCRIPTOR: u8 = 6;
const DEVICE_TO_HOST_STANDARD: u8 = 0x80;
const DESCRIPTOR_CONFIG: u16 = 0x0200;
/// Enough for any configuration this hardware reports; the dock's is well under 1 KiB.
const CONFIG_DESCRIPTOR_MAX: usize = 1024;

/// Read the dock's identity by walking its configuration descriptor.
///
/// The blob is a vendor descriptor inside the configuration, not a separately addressable one, so
/// the whole configuration is fetched and walked. `usb_device::rawdescriptors` holds the same bytes
/// already, but no binding exposes them and one standard control read costs nothing on probe.
pub(crate) fn read_identity(io: &usb::Io<'_>) -> Result<Identity> {
    let mut connector = [0u8; 9];
    io.control_recv(
        GET_DESCRIPTOR,
        DEVICE_TO_HOST_STANDARD,
        DESCRIPTOR_CONFIG,
        0,
        &mut connector,
        XFER_TIMEOUT,
        GFP_KERNEL,
    )?;
    let total = usize::from(u16::from_le_bytes([connector[2], connector[3]]));
    if total < connector.len() || total > CONFIG_DESCRIPTOR_MAX {
        return Err(EINVAL);
    }
    let mut all = KVec::with_capacity(total, GFP_KERNEL)?;
    all.resize(total, 0u8, GFP_KERNEL)?;
    io.control_recv(
        GET_DESCRIPTOR,
        DEVICE_TO_HOST_STANDARD,
        DESCRIPTOR_CONFIG,
        0,
        &mut all,
        XFER_TIMEOUT,
        GFP_KERNEL,
    )?;
    Identity::parse(&all).ok_or(ENODEV)
}

/// The version a `.spkg` will install.
///
/// The package is a tagged table: a two-byte ASCII tag, a `u16` length, then the value. `VE` holds
/// the three version bytes. Its offset differs per package -- 100 in one shipped image and 24574 in
/// another -- so it is searched for rather than assumed.
pub(crate) fn package_version(image: &[u8]) -> Option<Version> {
    const TAG: [u8; 4] = [b'V', b'E', 3, 0];
    image
        .windows(TAG.len() + 3)
        .find(|w| w[..TAG.len()] == TAG)
        .map(|w| Version(w[4], w[5], w[6]))
}

/// `.spkg` container magic, checked before anything is written to a dock.
const PACKAGE_MAGIC: &[u8; 4] = b"ELLA";

/// Whether `image` is a firmware package at all.
pub(crate) fn is_package(image: &[u8]) -> bool {
    image.len() > 8 && &image[..4] == PACKAGE_MAGIC
}


// hardcore_benz never writes dock firmware: upstream's DFU flashing and the firmware-upload interface
// are deliberately not carried over. Only identity reading and package parsing remain.

/// Control-transfer timeout for the identity descriptor read.
const XFER_TIMEOUT: Delta = Delta::from_secs(5);
