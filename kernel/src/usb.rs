// SPDX-License-Identifier: GPL-2.0

//! Vino's typed USB I/O, on `nusb` (usbfs) instead of URBs.
//!
//! Semantics kept from the kernel bindings:
//! * one-shot `bulk_send`/`bulk_recv` submit a single transfer and cancel it on timeout
//!   (`ETIMEDOUT`), as `usb_bulk_msg` kills its URB;
//! * [`BulkInQueue`] keeps `depth` IN transfers posted at all times and re-posts each one as
//!   soon as its data has been copied out;
//! * [`BulkOutQueue`] pipelines up to `depth` OUT transfers, blocking only to reap the slot it
//!   is about to reuse;
//! * [`IoWindow::close`] stops new I/O; queues and one-shots then fail with `ENODEV`.
//!
//! An endpoint is claimed from usbfs once and lent out: either to one queue for the queue's
//! lifetime, or to a one-shot call for its duration. Vino never mixes the two on one endpoint for
//! the Ridge dock, so a conflicting use fails with `EBUSY` instead of being multiplexed.

use crate::alloc::Flags;
use crate::error::{code::*, Error, Result};
use crate::sync::{Arc, Mutex};
use crate::time::Delta;
use core::marker::PhantomData;
use nusb::transfer::{Buffer, Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient, TransferError};
use nusb::MaybeFuture;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn map_transfer_err(e: TransferError) -> Error {
    match e {
        TransferError::Cancelled => ETIMEDOUT,
        TransferError::Stall => EPIPE,
        TransferError::Disconnected => ENODEV,
        TransferError::Fault => EPROTO,
        TransferError::InvalidArgument => EINVAL,
        TransferError::Unknown(_) => EIO,
    }
}

fn map_nusb_err(e: nusb::Error) -> Error {
    let io: std::io::Error = e.into();
    io.into()
}

/// Endpoint kinds.
pub trait EndpointKind: private::Sealed {
    const IN: bool;
}
mod private {
    pub trait Sealed {}
}
pub enum BulkIn {}
pub enum BulkOut {}
impl private::Sealed for BulkIn {}
impl private::Sealed for BulkOut {}
impl EndpointKind for BulkIn {
    const IN: bool = true;
}
impl EndpointKind for BulkOut {
    const IN: bool = false;
}

/// A validated endpoint: an address plus its max packet size.
pub struct Endpoint<K: EndpointKind> {
    address: u8,
    max_packet: usize,
    _k: PhantomData<K>,
}
impl<K: EndpointKind> Endpoint<K> {
    pub fn address(&self) -> u8 {
        self.address
    }
    pub fn max_packet_size(&self) -> usize {
        self.max_packet
    }
}
impl<K: EndpointKind> Clone for Endpoint<K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<K: EndpointKind> Copy for Endpoint<K> {}

/// What the device says about itself.
#[derive(Clone, Debug, Default)]
pub struct DeviceSummary {
    pub vendor_id: u16,
    pub product_id: u16,
    pub bcd_device: u16,
    pub bcd_usb: u16,
    pub speed: &'static str,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
    pub bus: u8,
    pub address: u8,
    /// The kernel's name for the device's port, e.g. `5-1.2`.
    pub port_path: String,
}

/// The claimed interface and its device.
pub struct Interface {
    device: nusb::Device,
    intf: nusb::Interface,
    number: u8,
    summary: DeviceSummary,
}

impl Interface {
    pub fn number(&self) -> Option<u8> {
        Some(self.number)
    }
    pub fn summary(&self) -> &DeviceSummary {
        &self.summary
    }
    pub fn device(&self) -> &nusb::Device {
        &self.device
    }

    /// Ask for a USB port reset of the whole device, as `usb_queue_reset_device`. The dock
    /// re-enumerates; the daemon notices the session is gone and starts over.
    pub fn queue_reset_device(&self) {
        let dev = self.device.clone();
        std::thread::spawn(move || {
            if let Err(e) = dev.reset().wait() {
                crate::pr_warn!("hardcore_benz: USB reset failed: {e}\n");
            }
        });
    }
}

impl crate::print::Named for Interface {
    fn log_name(&self) -> String {
        format!(
            "usb {}-{} {:04x}:{:04x}",
            self.summary.bus, self.summary.address, self.summary.vendor_id, self.summary.product_id
        )
    }
}

/// One endpoint shared by every user, as a kernel endpoint is shared by every URB queued on it.
///
/// Transfers complete in submission order. Each submission gets a ticket; whoever waits drains
/// completions in order and files each under its ticket, so a one-off transfer and a queue's
/// transfers can be outstanding on the same endpoint at once.
struct Shared<D: nusb::transfer::EndpointDirection> {
    ep: nusb::Endpoint<Bulk, D>,
    pending: VecDeque<u64>,
    done: HashMap<u64, nusb::transfer::Completion>,
    next: u64,
}

type SharedEp<D> = std::sync::Arc<std::sync::Mutex<Shared<D>>>;

impl<D: nusb::transfer::EndpointDirection> Shared<D> {
    fn new(ep: nusb::Endpoint<Bulk, D>) -> Self {
        Self {
            ep,
            pending: VecDeque::new(),
            done: HashMap::new(),
            next: 1,
        }
    }

    fn submit(&mut self, buf: Buffer) -> u64 {
        let t = self.next;
        self.next += 1;
        self.ep.submit(buf);
        self.pending.push_back(t);
        t
    }

    /// Wait until ticket `t` completes or `deadline` passes.
    fn take(&mut self, t: u64, deadline: Instant) -> Option<nusb::transfer::Completion> {
        loop {
            if let Some(c) = self.done.remove(&t) {
                return Some(c);
            }
            let now = Instant::now();
            let wait = deadline.saturating_duration_since(now);
            if self.ep.pending() == 0 {
                return None;
            }
            match self.ep.wait_next_complete(wait) {
                Some(c) => {
                    let owner = self.pending.pop_front().unwrap_or(0);
                    self.done.insert(owner, c);
                }
                None => return None,
            }
        }
    }

    /// Cancel everything outstanding (nusb cannot cancel one transfer) and file the results.
    fn cancel_and_drain(&mut self) {
        self.ep.cancel_all();
        while self.ep.pending() > 0 {
            match self.ep.wait_next_complete(Duration::from_secs(1)) {
                Some(c) => {
                    let owner = self.pending.pop_front().unwrap_or(0);
                    self.done.insert(owner, c);
                }
                None => break,
            }
        }
    }
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The I/O-permitted window for one claimed interface.
pub struct IoWindow {
    iface: Interface,
    open: AtomicBool,
    users: AtomicUsize,
    ins: Mutex<HashMap<u8, SharedEp<In>>>,
    outs: Mutex<HashMap<u8, SharedEp<Out>>>,
    queues: AtomicUsize,
}

impl IoWindow {
    /// Open the first device matching `vid:pid` and claim `interface`.
    pub fn open(vid: u16, pid: Option<u16>, interface: u8) -> Result<Arc<Self>> {
        let info = nusb::list_devices()
            .wait()
            .map_err(map_nusb_err)?
            .find(|d| d.vendor_id() == vid && pid.is_none_or(|p| d.product_id() == p))
            .ok_or(ENODEV)?;
        let device = info.open().wait().map_err(map_nusb_err)?;
        let intf = device
            .detach_and_claim_interface(interface)
            .wait()
            .map_err(map_nusb_err)?;
        let desc = device.device_descriptor();
        let speed = match device.speed() {
            Some(nusb::Speed::Low) => "1.5 Mb/s",
            Some(nusb::Speed::Full) => "12 Mb/s",
            Some(nusb::Speed::High) => "480 Mb/s",
            Some(nusb::Speed::Super) => "5 Gb/s",
            Some(nusb::Speed::SuperPlus) => "10 Gb/s",
            _ => "unknown",
        };
        let summary = DeviceSummary {
            vendor_id: desc.vendor_id(),
            product_id: desc.product_id(),
            bcd_device: desc.device_version(),
            bcd_usb: desc.usb_version(),
            speed,
            manufacturer: info.manufacturer_string().map(str::to_owned),
            product: info.product_string().map(str::to_owned),
            serial: info.serial_number().map(str::to_owned),
            bus: info.busnum(),
            address: info.device_address(),
            port_path: info
                .sysfs_path()
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        Arc::new(
            Self {
                iface: Interface {
                    device,
                    intf,
                    number: interface,
                    summary,
                },
                open: AtomicBool::new(true),
                users: AtomicUsize::new(0),
                ins: Mutex::new(HashMap::new()),
                outs: Mutex::new(HashMap::new()),
                queues: AtomicUsize::new(0),
            },
            crate::alloc::flags::GFP_KERNEL,
        )
    }

    /// Take an I/O token, or `ENODEV` once closed.
    pub fn enter(&self) -> Result<Io<'_>> {
        if !self.open.load(Ordering::Acquire) {
            return Err(ENODEV);
        }
        self.users.fetch_add(1, Ordering::AcqRel);
        Ok(Io { window: self })
    }

    /// Refuse new I/O. Queues notice on their next call.
    pub fn close(&self) {
        self.open.store(false, Ordering::Release);
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    pub fn interface(&self) -> &Interface {
        &self.iface
    }

    pub fn altsetting(&self) -> Result<Altsetting<'_>> {
        Ok(Altsetting { window: self })
    }

    fn ep_in(&self, addr: u8) -> Result<SharedEp<In>> {
        let mut m = self.ins.lock();
        if let Some(e) = m.get(&addr) {
            return Ok(e.clone());
        }
        let ep = self.iface.intf.endpoint::<Bulk, In>(addr).map_err(|_| EBUSY)?;
        let e = std::sync::Arc::new(std::sync::Mutex::new(Shared::new(ep)));
        m.insert(addr, e.clone());
        Ok(e)
    }

    fn ep_out(&self, addr: u8) -> Result<SharedEp<Out>> {
        let mut m = self.outs.lock();
        if let Some(e) = m.get(&addr) {
            return Ok(e.clone());
        }
        let ep = self.iface.intf.endpoint::<Bulk, Out>(addr).map_err(|_| EBUSY)?;
        let e = std::sync::Arc::new(std::sync::Mutex::new(Shared::new(ep)));
        m.insert(addr, e.clone());
        Ok(e)
    }
}

/// Proof that I/O is permitted.
pub struct Io<'a> {
    window: &'a IoWindow,
}

impl Drop for Io<'_> {
    fn drop(&mut self) {
        self.window.users.fetch_sub(1, Ordering::AcqRel);
    }
}

fn check_open(w: &IoWindow) -> Result {
    if w.open.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err(ENODEV)
    }
}

fn control_parts(request_type: u8) -> (ControlType, Recipient) {
    let ty = match (request_type >> 5) & 3 {
        0 => ControlType::Standard,
        1 => ControlType::Class,
        _ => ControlType::Vendor,
    };
    let rcpt = match request_type & 0x1f {
        0 => Recipient::Device,
        1 => Recipient::Interface,
        2 => Recipient::Endpoint,
        _ => Recipient::Other,
    };
    (ty, rcpt)
}

impl<'a> Io<'a> {
    pub fn interface(&self) -> &Interface {
        &self.window.iface
    }

    /// One bulk OUT transfer, queued behind anything already outstanding on the endpoint, as
    /// `usb_bulk_msg`. On timeout the endpoint's transfers are cancelled (nusb cannot cancel one).
    pub fn bulk_send(&self, ep: &Endpoint<BulkOut>, data: &[u8], timeout: Delta, _f: Flags) -> Result<usize> {
        check_open(self.window)?;
        let shared = self.window.ep_out(ep.address)?;
        let mut s = lock(&shared);
        let mut buf = Buffer::new(data.len());
        buf.extend_from_slice(data);
        let t = s.submit(buf);
        let c = match s.take(t, Instant::now() + timeout.to_std()) {
            Some(c) => c,
            None => {
                s.cancel_and_drain();
                let _ = s.done.remove(&t);
                return Err(ETIMEDOUT);
            }
        };
        c.status.map_err(map_transfer_err)?;
        Ok(c.actual_len)
    }

    /// One bulk IN transfer, as `usb_bulk_msg`.
    pub fn bulk_recv(&self, ep: &Endpoint<BulkIn>, data: &mut [u8], timeout: Delta, _f: Flags) -> Result<usize> {
        check_open(self.window)?;
        let shared = self.window.ep_in(ep.address)?;
        let mut s = lock(&shared);
        let mps = s.ep.max_packet_size().max(1);
        let req = data.len().div_ceil(mps) * mps;
        let t = s.submit(Buffer::new(req.max(mps)));
        let c = match s.take(t, Instant::now() + timeout.to_std()) {
            Some(c) => c,
            None => {
                s.cancel_and_drain();
                let _ = s.done.remove(&t);
                return Err(ETIMEDOUT);
            }
        };
        c.status.map_err(map_transfer_err)?;
        let n = c.actual_len.min(data.len());
        data[..n].copy_from_slice(&c.buffer[..n]);
        Ok(n)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn control_send(
        &self,
        request: u8,
        request_type: u8,
        value: u16,
        index: u16,
        data: &[u8],
        timeout: Delta,
        _f: Flags,
    ) -> Result {
        check_open(self.window)?;
        let (control_type, recipient) = control_parts(request_type);
        self.window
            .iface
            .device
            .control_out(
                ControlOut {
                    control_type,
                    recipient,
                    request,
                    value,
                    index,
                    data,
                },
                timeout.to_std(),
            )
            .wait()
            .map_err(map_transfer_err)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn control_recv(
        &self,
        request: u8,
        request_type: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
        timeout: Delta,
        _f: Flags,
    ) -> Result {
        check_open(self.window)?;
        let (control_type, recipient) = control_parts(request_type);
        let v = self
            .window
            .iface
            .device
            .control_in(
                ControlIn {
                    control_type,
                    recipient,
                    request,
                    value,
                    index,
                    length: data.len() as u16,
                },
                timeout.to_std(),
            )
            .wait()
            .map_err(map_transfer_err)?;
        let n = v.len().min(data.len());
        data[..n].copy_from_slice(&v[..n]);
        // The kernel's `usb_control_msg_recv` insists on the full length.
        if n != data.len() {
            return Err(EREMOTEIO);
        }
        Ok(())
    }

    /// Full `usb_clear_halt`: CLEAR_FEATURE plus the host-side toggle reset.
    pub fn clear_halt<K: EndpointKind>(&self, ep: &Endpoint<K>) -> Result {
        check_open(self.window)?;
        if K::IN {
            let shared = self.window.ep_in(ep.address)?;
            let mut s = lock(&shared);
            s.ep.clear_halt().wait().map_err(map_nusb_err)
        } else {
            let shared = self.window.ep_out(ep.address)?;
            let mut s = lock(&shared);
            s.ep.clear_halt().wait().map_err(map_nusb_err)
        }
    }

    pub fn set_alternate_setting(&self, alternate: u8) -> Result {
        check_open(self.window)?;
        if self.window.queues.load(Ordering::Acquire) != 0 {
            return Err(EBUSY);
        }
        // Claimed endpoints belong to the old setting.
        self.window.ins.lock().clear();
        self.window.outs.lock().clear();
        self.window
            .iface
            .intf
            .set_alt_setting(alternate)
            .wait()
            .map_err(map_nusb_err)
    }
}

/// `-EREMOTEIO`, a short control read.
pub const EREMOTEIO: Error = Error::from_errno(-121);

/// The active alternate setting, for endpoint validation.
pub struct Altsetting<'a> {
    window: &'a IoWindow,
}

impl Altsetting<'_> {
    /// Validate that `addr` exists in the active setting as a bulk endpoint of kind `K`.
    pub fn endpoint<K: EndpointKind>(&self, addr: u8) -> Result<Endpoint<K>> {
        if (addr & 0x80 != 0) != K::IN {
            return Err(EINVAL);
        }
        let desc = self.window.iface.intf.descriptor().ok_or(ENODEV)?;
        let ep = desc.endpoints().find(|e| e.address() == addr).ok_or(ENODEV)?;
        if ep.transfer_type() != nusb::descriptors::TransferType::Bulk {
            return Err(EINVAL);
        }
        Ok(Endpoint {
            address: addr,
            max_packet: ep.max_packet_size(),
            _k: PhantomData,
        })
    }
}

/// A persistently posted bulk IN reader.
pub struct BulkInQueue {
    window: Arc<IoWindow>,
    shared: SharedEp<In>,
    tickets: VecDeque<u64>,
    buf_len: usize,
}

impl BulkInQueue {
    pub fn new(window: &Arc<IoWindow>, io: &Io<'_>, endpoint: &Endpoint<BulkIn>, depth: usize, buf_len: usize) -> Result<Self> {
        check_open(io.window)?;
        let shared = window.ep_in(endpoint.address)?;
        let mut tickets = VecDeque::new();
        let buf_len = {
            let mut s = lock(&shared);
            let mps = s.ep.max_packet_size().max(1);
            let buf_len = buf_len.div_ceil(mps) * mps;
            for _ in 0..depth.max(1) {
                let b = s.ep.allocate(buf_len);
                tickets.push_back(s.submit(b));
            }
            buf_len
        };
        window.queues.fetch_add(1, Ordering::AcqRel);
        Ok(Self {
            window: window.clone(),
            shared,
            tickets,
            buf_len,
        })
    }

    /// `Ok(Some(n))` for a completed transfer (re-posted before returning), `Ok(None)` on
    /// timeout with the transfer still posted.
    pub fn recv(&mut self, io: &Io<'_>, out: &mut [u8], timeout: Delta) -> Result<Option<usize>> {
        check_open(io.window)?;
        let Some(&t) = self.tickets.front() else {
            return Err(ENODEV);
        };
        let mut s = lock(&self.shared);
        let Some(c) = s.take(t, Instant::now() + timeout.to_std()) else {
            return Ok(None);
        };
        self.tickets.pop_front();
        let n = c.actual_len.min(out.len());
        out[..n].copy_from_slice(&c.buffer[..n]);
        let status = c.status;
        let mut buf = c.buffer;
        buf.clear();
        buf.set_requested_len(self.buf_len);
        self.tickets.push_back(s.submit(buf));
        status.map_err(map_transfer_err)?;
        Ok(Some(n))
    }
}

impl Drop for BulkInQueue {
    fn drop(&mut self) {
        let mut s = lock(&self.shared);
        s.cancel_and_drain();
        for t in self.tickets.drain(..) {
            let _ = s.done.remove(&t);
        }
        drop(s);
        self.window.queues.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A pipelined bulk OUT writer.
pub struct BulkOutQueue {
    window: Arc<IoWindow>,
    shared: SharedEp<Out>,
    tickets: VecDeque<u64>,
    depth: usize,
    buf_len: usize,
    spare: Vec<Buffer>,
}

impl BulkOutQueue {
    pub fn new(window: &Arc<IoWindow>, io: &Io<'_>, endpoint: &Endpoint<BulkOut>, depth: usize, buf_len: usize) -> Result<Self> {
        check_open(io.window)?;
        let shared = window.ep_out(endpoint.address)?;
        let depth = depth.max(1);
        let spare = {
            let s = lock(&shared);
            (0..depth).map(|_| s.ep.allocate(buf_len)).collect()
        };
        window.queues.fetch_add(1, Ordering::AcqRel);
        Ok(Self {
            window: window.clone(),
            shared,
            tickets: VecDeque::new(),
            depth,
            buf_len,
            spare,
        })
    }

    /// Wait for this queue's oldest transfer; `ETIMEDOUT` leaves it outstanding.
    fn reap_one(&mut self, deadline: Instant) -> Result {
        let Some(&t) = self.tickets.front() else {
            return Ok(());
        };
        let Some(c) = lock(&self.shared).take(t, deadline) else {
            return Err(ETIMEDOUT);
        };
        self.tickets.pop_front();
        let status = c.status;
        let mut b = c.buffer;
        b.clear();
        self.spare.push(b);
        status.map_err(map_transfer_err)
    }

    /// Queue `data` without waiting for it; blocks only while every slot is in flight.
    pub fn send(&mut self, io: &Io<'_>, data: &[u8], timeout: Delta) -> Result {
        check_open(io.window)?;
        if data.len() > self.buf_len {
            return Err(EMSGSIZE);
        }
        if self.spare.is_empty() {
            self.reap_one(Instant::now() + timeout.to_std())?;
        }
        let mut b = self.spare.pop().unwrap_or_else(|| Buffer::new(self.buf_len));
        b.clear();
        b.extend_from_slice(data);
        let t = lock(&self.shared).submit(b);
        self.tickets.push_back(t);
        Ok(())
    }

    /// Whether `count` more transfers can be queued without blocking. Reaps whatever has
    /// already completed.
    pub fn can_send_n(&mut self, io: &Io<'_>, count: usize) -> Result<bool> {
        check_open(io.window)?;
        while !self.tickets.is_empty() {
            match self.reap_one(Instant::now()) {
                Ok(()) => {}
                Err(ETIMEDOUT) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(self.spare.len() >= count.min(self.depth))
    }

    /// Wait for every outstanding transfer; returns the first error.
    pub fn flush(&mut self, io: &Io<'_>, timeout: Delta) -> Result {
        check_open(io.window)?;
        let deadline = Instant::now() + timeout.to_std();
        let mut first = Ok(());
        while !self.tickets.is_empty() {
            match self.reap_one(deadline) {
                Err(ETIMEDOUT) => return Err(ETIMEDOUT),
                Err(e) if first.is_ok() => first = Err(e),
                _ => {}
            }
        }
        first
    }

    pub fn in_flight(&self) -> usize {
        self.tickets.len()
    }
}

impl Drop for BulkOutQueue {
    fn drop(&mut self) {
        // Let queued data finish rather than truncating a frame mid-record.
        let deadline = Instant::now() + Duration::from_millis(500);
        while !self.tickets.is_empty() {
            if self.reap_one(deadline) == Err(ETIMEDOUT) {
                let mut s = lock(&self.shared);
                s.cancel_and_drain();
                for t in self.tickets.drain(..) {
                    let _ = s.done.remove(&t);
                }
                break;
            }
        }
        self.window.queues.fetch_sub(1, Ordering::AcqRel);
    }
}
