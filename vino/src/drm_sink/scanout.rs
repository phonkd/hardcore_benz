// SPDX-License-Identifier: GPL-2.0

//! Turning a connector's surface into bytes on a video endpoint.
//!
//! hardcore_benz keeps one live [`Surface`] per connector. evdi copies only the rectangles the compositor
//! damaged into it, and only the strips those rectangles touch are re-hashed. A scanout pass then
//! compares every strip's hash with the content the dock last accepted, widens the strips that moved
//! to whole damage macro-tiles, charges them the profile's retransmit debt, and encodes only the
//! strips that still owe one -- re-using the encoded body of any strip whose pixels have not moved
//! since it was last encoded. The record framing and USB submission below are upstream Vino's.

use super::*;

/// Consecutive video stalls cleared before a connector is parked for a fresh mode-set.
const VIDEO_STALL_LIMIT: u64 = 4;

/// Maximum packet size of a SuperSpeed bulk endpoint. Only its role as a divisor matters: a
/// transfer that is a whole number of these ends on a full packet and so terminates nothing.
const BULK_MAX_PACKET: usize = 1024;

/// How much of a frame's last transfer is split off behind it so the frame ends short. A record
/// stride is a multiple of sixteen, so this keeps the split on a stride boundary.
const FRAME_TAIL_BYTES: usize = 16;

/// One connector's live surface, in the dock's strip grid.
///
/// `pixels` is the buffer registered with evdi: XRGB8888 (or XRGB2101010), `pitch == w * 4`, never
/// reallocated while registered. Strip hashes always describe `pixels` as it is now.
pub struct Surface {
    pub w: usize,
    pub h: usize,
    pub pitch: usize,
    pub pixels: Vec<u8>,
    hashes: Vec<u64>,
    strip_w_shift: u32,
    strip_h_shift: u32,
    tiles_x: usize,
    tiles_y: usize,
    /// Bits per channel of `pixels`.
    pub ten_bit: bool,
}

impl Surface {
    fn new(geometry: crate::video::haar::Geometry, w: usize, h: usize) -> Self {
        let (sw, sh) = (geometry.strip_w(), geometry.strip_h());
        let tiles_x = w.next_multiple_of(sw) / sw;
        let tiles_y = h.next_multiple_of(sh) / sh;
        let mut s = Self {
            w,
            h,
            pitch: w * 4,
            pixels: vec![0u8; w * h * 4],
            hashes: vec![0u64; tiles_x * tiles_y],
            strip_w_shift: geometry.strip_w_shift(),
            strip_h_shift: geometry.strip_h_shift(),
            tiles_x,
            tiles_y,
            ten_bit: false,
        };
        s.rehash_all();
        s
    }

    /// Strips across and down, padded to whole strips.
    pub fn tiles(&self) -> (usize, usize) {
        (self.tiles_x, self.tiles_y)
    }

    /// Hash one strip's pixels (the part inside the surface; padding is always black).
    fn hash_strip(&self, tx: usize, ty: usize) -> u64 {
        let sx = tx << self.strip_w_shift;
        let sy = ty << self.strip_h_shift;
        let x_end = (sx + (1 << self.strip_w_shift)).min(self.w);
        let y_end = (sy + (1 << self.strip_h_shift)).min(self.h);
        let mut hasher = xxhash_rust::xxh3::Xxh3::new();
        if sx < x_end {
            let bytes = (x_end - sx) * 4;
            for y in sy..y_end {
                let off = y * self.pitch + sx * 4;
                hasher.update(&self.pixels[off..off + bytes]);
            }
        }
        hasher.digest()
    }

    /// Re-hash every strip `rects` touches. `rects` are `(x1, y1, x2, y2)`, exclusive ends.
    pub fn rehash_rects(&mut self, rects: &[DamageRect]) {
        for &(x1, y1, x2, y2) in rects {
            let (x2, y2) = (x2.min(self.w), y2.min(self.h));
            if x1 >= x2 || y1 >= y2 {
                continue;
            }
            let (tx0, tx1) = (x1 >> self.strip_w_shift, (x2 - 1) >> self.strip_w_shift);
            let (ty0, ty1) = (y1 >> self.strip_h_shift, (y2 - 1) >> self.strip_h_shift);
            for ty in ty0..=ty1.min(self.tiles_y - 1) {
                for tx in tx0..=tx1.min(self.tiles_x - 1) {
                    self.hashes[ty * self.tiles_x + tx] = self.hash_strip(tx, ty);
                }
            }
        }
    }

    pub fn rehash_all(&mut self) {
        let r = [(0, 0, self.w, self.h)];
        self.rehash_rects(&r);
    }

    /// One output pixel as `(R, G, B)` at `depth`; black outside the surface (codec padding).
    #[inline(always)]
    fn px(&self, x: usize, y: usize, depth: crate::video::haar::Depth) -> (u16, u16, u16) {
        if x >= self.w || y >= self.h {
            return (0, 0, 0);
        }
        let off = y * self.pitch + x * 4;
        let p = u32::from_le_bytes([
            self.pixels[off],
            self.pixels[off + 1],
            self.pixels[off + 2],
            self.pixels[off + 3],
        ]);
        let (r, g, b) = if self.ten_bit {
            (
                ((p >> 20) & 0x3ff) as u16,
                ((p >> 10) & 0x3ff) as u16,
                (p & 0x3ff) as u16,
            )
        } else {
            (
                ((p >> 16) & 0xff) as u16,
                ((p >> 8) & 0xff) as u16,
                (p & 0xff) as u16,
            )
        };
        match (self.ten_bit, depth) {
            (false, crate::video::haar::Depth::Ten) => {
                (widen_8_to_10(r), widen_8_to_10(g), widen_8_to_10(b))
            }
            _ => (r, g, b),
        }
    }
}

/// Widen an eight-bit sample to ten bits, keeping black and full white exact.
#[inline]
fn widen_8_to_10(v: u16) -> u16 {
    (v << 2) | (v >> 6)
}

impl VinoDrmData {
    /// Make (or re-make, after a mode change) `connector`'s surface for a `w` x `h` mode.
    ///
    /// The previous surface's content is not carried over, so the dock's view of it is forgotten
    /// too: the next pass is a keyframe.
    pub fn reset_surface(&self, connector: u8, w: usize, h: usize, ten_bit: bool) {
        let connector_index = connector as usize;
        if connector_index >= MAX_CONNECTORS {
            return;
        }
        let mut surface = Surface::new(self.geometry(), w, h);
        surface.ten_bit = ten_bit;
        self.set_connector_depth(
            connector,
            if ten_bit {
                crate::video::haar::Depth::Ten
            } else {
                crate::video::haar::Depth::Eight
            },
        );
        *self.surfaces[connector_index].lock() = Some(surface);
        self.strip_hashes.lock()[connector_index] = None;
        self.dirty_ttl.lock()[connector_index] = None;
    }
}

/// Choose the strips a delta frame carries, and charge the moved ones their retransmit debt.
///
/// A strip has moved when its content hash differs from what the dock last accepted. The dock
/// rotates its buffers per damage macro-tile (`macro_tiles` strips square), so a moved strip puts
/// its whole macro-tile into the frame. Every strip of such a tile is charged `damage_frames`
/// transmissions, which covers each buffer the dock rotates through plus one; a strip stays
/// selected until [`pay_damage_debt`] has drained it. Returns the selected strip indices in raster
/// order (strip rows top to bottom, left to right within a row), which is the order the record
/// framing needs.
pub(crate) fn select_delta_strips(
    tiles_x: usize,
    tiles_y: usize,
    macro_tiles: (usize, usize),
    accepted: &[u64],
    current: &[u64],
    debt: &mut [u8],
    damage_frames: u8,
) -> (Vec<usize>, usize) {
    let (mw, mh) = (macro_tiles.0.max(1), macro_tiles.1.max(1));
    let macros_x = tiles_x.div_ceil(mw);
    let macros_y = tiles_y.div_ceil(mh);
    let mut touched = vec![false; macros_x * macros_y];
    let mut moved = 0usize;
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let i = ty * tiles_x + tx;
            if accepted[i] != current[i] {
                moved += 1;
                touched[(ty / mh) * macros_x + tx / mw] = true;
            }
        }
    }
    for my in 0..macros_y {
        for mx in 0..macros_x {
            if !touched[my * macros_x + mx] {
                continue;
            }
            for ty in my * mh..((my + 1) * mh).min(tiles_y) {
                for tx in mx * mw..((mx + 1) * mw).min(tiles_x) {
                    let d = &mut debt[ty * tiles_x + tx];
                    *d = (*d).max(damage_frames);
                }
            }
        }
    }
    let selected = (0..tiles_x * tiles_y).filter(|&i| debt[i] > 0).collect();
    (selected, moved)
}

/// Encode the strips at `coords` from `surface`, in order.
fn encode_coords(
    geometry: crate::video::haar::Geometry,
    surface: &Surface,
    coords: &[(usize, usize)],
) -> Result<Vec<KVec<u8>>> {
    let depth = geometry.depth();
    let direct = !surface.ten_bit && depth == crate::video::haar::Depth::Eight;
    let (sw, sh) = (geometry.strip_w(), geometry.strip_h());
    let mut out = Vec::with_capacity(coords.len());
    for &(sx, sy) in coords {
        // A strip wholly inside an 8-bit surface is read straight from the buffer; edge strips
        // (codec padding) and ten-bit surfaces go through the general sampler.
        let blocks = if direct && sx + sw <= surface.w && sy + sh <= surface.h {
            crate::video::haar::colour_strip_blocks_xrgb8(
                geometry,
                &surface.pixels,
                surface.pitch,
                sx,
                sy,
            )?
        } else {
            let mut px = |x: usize, y: usize| surface.px(x, y, depth);
            crate::video::haar::colour_strip_blocks(geometry, sx, sy, &mut px)?
        };
        out.push(crate::video::haar::colour_strip(
            geometry,
            &blocks,
            sx as u16,
            sy as u16,
        )?);
    }
    Ok(out)
}

/// Strips per parallel chunk. Below two chunks' worth a delta is encoded on the scanout thread.
const ENCODE_CHUNK_STRIPS: usize = 48;

/// The encoder pool: a few threads, created once. Strip encoding is pure compute, and a handful
/// of threads keeps a full keyframe short without fanning a small delta across every core.
fn encode_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .clamp(1, 6);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .thread_name(|i| format!("hb-encode{i}"))
            .build()
            .expect("encoder thread pool")
    })
}

/// Encode `coords`, across the pool when there are enough of them. Order is preserved: the
/// record framing groups strips per row band and needs them x-ordered within it.
fn encode_strips(
    geometry: crate::video::haar::Geometry,
    surface: &Surface,
    coords: &[(usize, usize)],
) -> Result<Vec<KVec<u8>>> {
    if coords.len() < 2 * ENCODE_CHUNK_STRIPS {
        return encode_coords(geometry, surface, coords);
    }
    use rayon::prelude::*;
    let chunks: Vec<Result<Vec<KVec<u8>>>> = encode_pool().install(|| {
        coords
            .par_chunks(ENCODE_CHUNK_STRIPS)
            .map(|c| encode_coords(geometry, surface, c))
            .collect()
    });
    let mut out = Vec::with_capacity(coords.len());
    for c in chunks {
        out.extend(c?);
    }
    Ok(out)
}

/// Compress and submit one scanout pass on the connector's worker.
pub(super) fn run_pending_scanout(
    dev: &BoundInterface<'_>,
    data: &VinoDrmData,
    frame: PendingScanout,
) {
    use core::sync::atomic::Ordering::Relaxed;

    let connector_index = frame.connector as usize;
    if data.modeset_requested[connector_index].load(Ordering::Acquire) == 0 {
        scanout_gate(frame.connector, "worker: connector has no mode-set requested");
        return;
    }
    let requested_geometry_matches = data.last_timing.lock()[connector_index]
        .is_some_and(|t| t.hactive as usize == frame.w && t.vactive as usize == frame.h);
    if !requested_geometry_matches {
        scanout_gate(frame.connector, "worker: surface size differs from the cached mode");
        return;
    }
    // Was this the mode-set's owed keyframe? Read before sending, since a successful send clears
    // the bit.
    let was_keyframe =
        data.keyframe_pending.load(Ordering::Acquire) & (1u32 << frame.connector) != 0;
    let settle_copy = was_keyframe.then(|| frame.clone());
    let result = encode_and_send_haar(dev, data, frame.connector, frame.w, frame.h);
    data.last_frame.lock()[connector_index] = Some(Instant::<Monotonic>::now());
    match result {
        Ok(()) => {
            data.last_presented.lock()[connector_index] = Some(frame.clone());
            let n = data.scanout_fails[connector_index].swap(0, Relaxed);
            data.scanout_skip[connector_index].store(0, Relaxed);
            if n > 0 {
                pr_info!("vino: connector {connector_index} scanout recovered after {n} failed frame(s)\n");
            }
            // Arm the one-shot settle repaint. A compositor that goes idle right after enabling an
            // output can otherwise remain on the initial keyframe indefinitely.
            if let Some(mut copy) = settle_copy {
                copy.clips[0] = (0, 0, copy.w, copy.h);
                copy.nclips = 1;
                // During the post-mode-set training window, repaint at frame cadence so the dock
                // receives the sustained stream needed to program the downstream pixel clock.
                // Outside that window, use the bounded settle repaint.
                let sustaining = data.sustain_until.lock()[connector_index]
                    .is_some_and(|until| (until - Instant::<Monotonic>::now()).as_millis() > 0);
                // Training repaints at the fast cadence and is exempt from the budget; everything
                // else charges one settle repaint against this connector's keyframe obligation and
                // stops when it runs out. See `SETTLE_REPAINTS` for the unbounded keyframe loop
                // that made a static desktop stream ~2.7 MB/s per connector. A dock that tears the
                // link down over a silent video endpoint has to be re-fed whether or not anything
                // changed, so its repaint is periodic and unbudgeted.
                let keepalive = data.video_keepalive();
                let unbudgeted = sustaining || keepalive;
                let charged = unbudgeted
                    || data.settle_budget[connector_index]
                        .try_update(Relaxed, Relaxed, |b| b.checked_sub(1))
                        .is_ok();
                if charged {
                    let delay = if sustaining {
                        data.frame_period_ms()
                    } else if keepalive {
                        NAVARRO_KEEPALIVE_MS
                    } else {
                        SETTLE_REPAINT_MS
                    };
                    // Only a repaint that exists to put bytes on the wire has to be a keyframe:
                    // training programs the downstream clock with them, and a keepalive dock tears
                    // its link down over a silent endpoint, so both need a frame whether or not
                    // anything changed. The ordinary settle repaint is there to replace whatever
                    // the compositor happened to have mapped when the mode set went out, and a
                    // keyframe has since reached every dock buffer -- so what it owes is the
                    // difference, which on a desktop that did not change is nothing at all.
                    // Sending a second full surface instead costs `dock_buffers` presentations of
                    // it, and on a dock that shares its control pipe that is the transfer the dock
                    // stops accepting.
                    let as_keyframe = sustaining || keepalive;
                    data.settle_repaint.lock()[connector_index] = Some((
                        Instant::<Monotonic>::now() + Delta::from_millis(delay),
                        copy,
                        as_keyframe,
                    ));
                }
            } else {
                // Repaint the same framebuffer while strips still have retransmit debt. This is a
                // delta, not a keyframe, and terminates after at most the profile's
                // `damage_frames` accepted submissions because each pass decrements the ledger.
                let owes = data.dirty_ttl.lock()[connector_index]
                    .as_ref()
                    .is_some_and(|debt| debt.iter().any(|&d| d > 0));
                if owes {
                    data.settle_repaint.lock()[connector_index] = Some((
                        Instant::<Monotonic>::now() + Delta::from_millis(data.frame_period_ms()),
                        frame.clone(),
                        false,
                    ));
                }
            }
        }
        Err(e) => {
            // Log at exponentially sparser points and back off future worker attempts. An error is
            // transport state, not a reason to stall the compositor's pageflip path.
            let n = data.scanout_fails[connector_index].fetch_add(1, Relaxed) + 1;
            if n == 1 || n.is_power_of_two() {
                pr_err!("vino: connector {connector_index} scanout frame failed ({e:?}) [x{n}] -- throttling\n");
            }
            data.scanout_skip[connector_index].store(core::cmp::min(n, 120), Relaxed);
            // The failed queue was synchronously retired at the exact `q.send()` error site while
            // that physical pipe was still owned. Give up after a few consecutive stalls and wait
            // for the next mode set rather than repeatedly driving a pipe the dock is refusing.
            if e == EPIPE || e == EPROTO {
                if n == VIDEO_STALL_LIMIT + 1 {
                    pr_err!(
                        "vino: connector {connector_index} stalled {n} times; parking it until the next mode set\n"
                    );
                    data.modeset_active[connector_index].store(0, Ordering::Release);
                    data.programmed_timing.lock()[connector_index] = None;
                }
            }
        }
    }
}


/// A frame that trips one of these is dropped between the compositor's update and the wire.
fn scanout_gate(connector: u8, reason: &str) {
    vino_debug!("vino: scanout connector={connector} deferred: {reason}\n");
}

#[inline(never)]
fn encode_and_send_haar(
    dev: &BoundInterface<'_>,
    data: &VinoDrmData,
    connector: u8,
    w: usize,
    h: usize,
) -> Result {
    let geometry = data.geometry_for_connector(connector);
    let connector_index = connector as usize;
    // The vendor sends the frames that open a stream without the steady-state record bit and
    // every frame after them with it, whether they carry a whole surface or one damaged strip.
    // The training window is that opening.
    let opening = data.sustain_until.lock()[connector_index]
        .is_some_and(|until| (until - Instant::<Monotonic>::now()).as_millis() > 0);
    let geometry = if opening {
        geometry.opening()
    } else {
        geometry
    };
    // Gate video on the matching mode-set reaching the dock.
    let want = data.modeset_requested[connector_index].load(core::sync::atomic::Ordering::Acquire);
    if want == 0 {
        scanout_gate(connector, "no mode-set requested (modeset_requested == 0)");
        return Ok(());
    }
    if !data.reports_presence() && !data.connector_has_edid(connector_index) {
        scanout_gate(connector, "no monitor has described this socket");
        return Ok(());
    }
    let cached = data.last_timing.lock()[connector_index];
    if !cached.is_some_and(|t| {
        timing_key(&t) == want && t.hactive as usize == w && t.vactive as usize == h
    }) {
        scanout_gate(
            connector,
            "cached timing does not match the requested mode generation",
        );
        return Ok(());
    }
    if data.modeset_active[connector_index].load(core::sync::atomic::Ordering::Acquire) != want {
        // A failed command-worker activation leaves the desired generation intact. Retry the same
        // transaction before submitting.
        let timing = cached.ok_or(EINVAL)?;
        data.activate_head(dev, connector, &timing, want)?;
        if data.modeset_active[connector_index].load(core::sync::atomic::Ordering::Acquire) != want
        {
            scanout_gate(
                connector,
                "mode-set not active and the inline re-send did not land",
            );
            return Ok(());
        }
    }
    let seq0 = data.scanout_seq.lock()[connector_index];
    let kf_bit = 1u32 << connector_index;
    // The codec operates on complete strips. Pad non-aligned modes to the next strip boundary;
    // the mode-set retains the visible dimensions and the sampler supplies black outside them.
    let padded_width = (w + geometry.strip_w() - 1) & !(geometry.strip_w() - 1);
    let padded_height = (h + geometry.strip_h() - 1) & !(geometry.strip_h() - 1);
    let tiles_x = padded_width >> geometry.strip_w_shift();
    let tiles_y = padded_height >> geometry.strip_h_shift();
    let ntiles = tiles_x * tiles_y;
    // What the encoded bytes depend on besides the strip pixels: only the sample depth here (hardcore_benz
    // applies no gamma or rotation; the compositor already has).
    let encode_tag = u64::from(matches!(geometry.depth(), crate::video::haar::Depth::Ten))
        * 0x9e37_79b9_7f4a_7c15;
    let keyframe_owed = data.keyframe_pending.load(Ordering::Acquire) & kf_bit != 0;
    let damage_frames = data.frame_delivery().damage_frames;
    let macro_tiles = (
        geometry.macro_w() >> geometry.strip_w_shift(),
        geometry.macro_h() >> geometry.strip_h_shift(),
    );

    // Select and encode under the surface lock, so evdi cannot write the strips being read.
    let (full, current, coords, strips, moved) = {
        let surface_guard = data.surfaces[connector_index].lock();
        let Some(surface) = surface_guard.as_ref() else {
            scanout_gate(connector, "no surface for this connector yet");
            return Ok(());
        };
        if surface.w != w || surface.h != h {
            scanout_gate(connector, "surface size differs from the mode");
            return Ok(());
        }
        let current: Vec<u64> = surface.hashes.clone();
        if current.len() != ntiles {
            return Err(EINVAL);
        }
        let state = data.strip_hashes.lock();
        let usable = state[connector_index].as_ref().filter(|c| {
            c.padded_width == padded_width
                && c.padded_height == padded_height
                && c.tag == encode_tag
                && c.hashes.len() == ntiles
        });
        let full = keyframe_owed || usable.is_none();
        let mut moved = ntiles;
        let selected: Vec<usize> = match usable {
            Some(accepted) if !full => {
                let mut ttl = data.dirty_ttl.lock();
                let debt = ttl[connector_index].get_or_insert_with(KVVec::new);
                if debt.len() != ntiles {
                    debt.clear();
                    debt.resize(ntiles, 0, GFP_KERNEL)?;
                }
                let (selected, m) = select_delta_strips(
                    tiles_x,
                    tiles_y,
                    macro_tiles,
                    &accepted.hashes,
                    &current,
                    debt,
                    damage_frames,
                );
                moved = m;
                selected
            }
            _ => (0..ntiles).collect(),
        };
        if selected.is_empty() {
            scanout_gate(connector, "no keyframe owed and no strip content changed");
            return Ok(());
        }
        let coords: Vec<(usize, usize)> = selected
            .iter()
            .map(|&i| {
                (
                    (i % tiles_x) << geometry.strip_w_shift(),
                    (i / tiles_x) << geometry.strip_h_shift(),
                )
            })
            .collect();
        // Re-use a strip body while its pixels are what they were when it was encoded.
        let mut reuse: Vec<Option<KVec<u8>>> = Vec::with_capacity(coords.len());
        let mut misses: Vec<(usize, usize)> = Vec::new();
        for (&i, &c) in selected.iter().zip(&coords) {
            let hit = usable.and_then(|a| {
                let body = a.bodies.get(i)?;
                (a.hashes[i] == current[i] && !body.is_empty()).then(|| body.clone())
            });
            if hit.is_none() {
                misses.push(c);
            }
            reuse.push(hit);
        }
        drop(state);
        let fresh = encode_strips(geometry, surface, &misses)?;
        drop(surface_guard);
        if fresh.len() != misses.len() {
            return Err(ENOMEM);
        }
        let mut next = fresh.into_iter();
        let mut strips: Vec<KVec<u8>> = Vec::with_capacity(coords.len());
        for slot in reuse {
            strips.push(match slot {
                Some(body) => body,
                None => next.next().ok_or(EINVAL)?,
            });
        }
        vino_debug!(
            "vino: scanout connector={} {} {}/{} strips, {} moved, {} encoded\n",
            connector,
            if full { "keyframe" } else { "delta" },
            coords.len(),
            ntiles,
            moved,
            misses.len()
        );
        (full, current, coords, strips, moved)
    };
    let _ = moved;
    let frames = if full && geometry.connector_selector_shift != 0 {
        crate::video::haar::frame_records_navarro_ordinary(geometry, &strips, connector)?
    } else {
        crate::video::haar::frame_records(geometry, &strips, connector)?
    };
    let content_hashes: Option<KVVec<u64>> = Some(KVVec::from_vec(current));
    let encoded: Option<(Vec<(usize, usize)>, Vec<KVec<u8>>)> = Some((coords, strips));
    if frames.is_empty() {
        scanout_gate(connector, "encoder produced zero records");
        return Ok(());
    }
    if data.shutting_down.load(Ordering::Acquire)
        || data.modeset_requested[connector_index].load(Ordering::Acquire) != want
        || data.modeset_active[connector_index].load(Ordering::Acquire) != want
    {
        scanout_gate(
            connector,
            "mode generation changed between encode and submit",
        );
        return Ok(());
    }
    // A frame is one continuous bulk stream: intermediate transfers end on a full 1024-byte packet
    // and only the final transfer is short. A short packet at a record boundary terminates the
    // frame early and desynchronises the dock. The first frame after a mode set also prepends the
    // connector's ten-record arm burst; clear that obligation only after a successful submission.
    let connector_bit = 1u32 << connector;
    // The 2560-byte arm burst appears only on frame zero after a mode set. Later frames begin
    // directly with video records.
    let arm = if data
        .arm_prefix_pending
        .load(core::sync::atomic::Ordering::Acquire)
        & connector_bit
        != 0
    {
        Some(data.build_stream_prefix_buf(connector_index)?)
    } else {
        None
    };
    let arm_len = arm.as_ref().map_or(0, |a| a.len());
    // Revalidate at the actual wire boundary too. The encoded bytes and ARM prefix are specific to
    // this mode generation; submitting them after a concurrent disable/re-enable poisons the next
    // stream even though every USB URB can still complete successfully.
    if data.shutting_down.load(Ordering::Acquire)
        || data.modeset_requested[connector_index].load(Ordering::Acquire) != want
        || data.modeset_active[connector_index].load(Ordering::Acquire) != want
    {
        vino_debug!(
            "vino: scanout connector={} superseded before video submit; frame discarded\n",
            connector
        );
        return Ok(());
    }
    // Preserve the last readiness-to-video adjacency from the VINO session that lit both panels.
    // These are real CP status transactions (with EP84 replies drained by `send_cp`), paced at the
    // required cadence, and only run for frame zero while the ARM prefix is present.
    if arm.is_some() {
        for _ in 0..VinoDrmData::PREWRITE_POLLS {
            data.poll_status(dev)?;
            fsleep(Delta::from_millis(VinoDrmData::PREWRITE_POLL_MS as i64));
        }
        vino_debug!(
            "vino: inline pre-write paced poll ({}x @{}ms) before first video connector={}\n",
            VinoDrmData::PREWRITE_POLLS,
            VinoDrmData::PREWRITE_POLL_MS,
            connector
        );
    }
    // Frame zero starts with an arm record; later frames start with video records. Record fragments
    // are allocation boundaries only and are joined into exact 64-KiB transfers below without a
    // whole-frame coalescing allocation.
    let frame_count = frames.len();
    let image_len: usize = frames.iter().take(frame_count).map(|f| f.len()).sum();
    // The DL7400's per-strip parameter map. DLM and Windows both include it in frame zero after
    // at least some image records; the deterministic image-then-map ordering is used below. Ridge
    // has no equivalent record and gets an empty slice.
    let params: KVec<u8> = if geometry.connector_selector_shift == 0 {
        KVec::new()
    } else {
        crate::video::haar::navarro_strip_params(
            geometry,
            connector,
            padded_width,
            padded_height,
            &frames,
            &mut data.strip_classes.lock()[connector_index],
        )?
    };
    vino_debug!(
        "vino: connector={} shift={} params={} B ({}x{} pad)\n",
        connector,
        geometry.connector_selector_shift,
        params.len(),
        padded_width,
        padded_height
    );
    if arm.is_some() {
        data.send_stream_open(dev, connector_index)?;
    }
    let startup = arm.is_some();
    // A cold link requires a bounded back-to-back full-frame burst until the downstream clock is
    // programmed. Reuse the encoded image and advance only its frame trailer and per-frame control
    // sync. The arm prefix remains exclusive to presentation zero.
    let training = full
        && data.sustain_until.lock()[connector_index]
            .is_some_and(|until| (until - Instant::<Monotonic>::now()).as_millis() > 0);
    // A dock that shares its control pipe cannot be given the training window's presentation
    // count: a whole-surface keyframe is 1.88 MB there, and eight back-to-back copies of it are
    // 15 MB in one scanout against a dock DLM feeds at 0.86 MB/s. Measured, the dock accepts
    // three such frames and then stops answering the control plane entirely. Every buffer still
    // gets the keyframe; it just does not get it eight times.
    // A keyframe has to initialise every buffer before its content shadow can become authoritative.
    // Ordinary updates are different: DLM sends one Ella presentation per logical frame and lets
    // successive frames walk the ring.  The profile keeps those two requirements separate and the
    // damage ledger schedules later logical frames if the compositor becomes idle.
    let repeat_count = frame_presentation_count(
        data.frame_delivery(),
        full,
        training,
        data.video_on_ctrl_pipe(),
    );
    let first_opener_len = data
        .build_frame_opener(connector, seq0, startup)
        .as_ref()
        .map_or(0, |o| o.len());
    // Every ordinary Navarro presentation pairs its frame-sub records with one authenticated
    // report on the stream sub. Build presentation zero once here so the diagnostic length and
    // the bytes submitted below refer to the same live counter reservation. The prologue itself
    // has no report; presentation one will allocate its own inside the loop.
    let mut first_report = if startup {
        None
    } else {
        data.build_stream_report_buf(connector_index, seq0)?
    };
    let first_report_len = first_report.as_ref().map_or(0, |r| r.len());
    let first_wire_len = arm_len
        + first_opener_len
        + first_report_len
        + params.len()
        + image_len
        + data.build_frame_trailer(connector, seq0).len();
    let (rec_count, max_stride, max_strip) =
        crate::video::haar::record_stats(&frames[..frame_count]);
    vino_debug!(
        "vino: connector={} chunks={} arm={} first={} presentations={} records={} max_stride={} max_strip={}\n",
        connector,
        frame_count,
        arm_len,
        first_wire_len,
        repeat_count,
        rec_count,
        max_stride,
        max_strip
    );
    // Split at 65536-byte boundaries, a multiple of the endpoint's 1024-byte maximum packet size,
    // so only the final transfer terminates short. Submit through a persistent eight-deep queue to
    // keep the frame continuous across transfer boundaries. Do not flush between frames: slot reuse
    // reaps completions without introducing a pipeline gap.
    const XFER: usize = VIDEO_XFER;
    let pipe_i = dev.video_pipe_index(connector_index)?;
    let mut last_wire_len = 0usize;
    // Presentations that named a ring slot, which is what the frame counter counts. See
    // `names_ring_slot`.
    let mut named = 0u32;
    for repeat in 0..repeat_count {
        // Pace the copies apart on a dock whose control plane shares this endpoint. Back-to-back
        // presentations hold it for as long as it takes to push several megabytes, which is
        // exactly when the dock has to be able to answer, and it stops answering at all.
        if repeat > 0 && data.video_on_ctrl_pipe() {
            fsleep(Delta::from_millis(data.frame_period_ms()));
        }
        // A compositor mode change can arrive while the presentation is in flight. Never let the
        // old frame cross the new mode generation.
        if data.shutting_down.load(Ordering::Acquire)
            || data.modeset_requested[connector_index].load(Ordering::Acquire) != want
            || data.modeset_active[connector_index].load(Ordering::Acquire) != want
        {
            vino_debug!(
                "vino: scanout connector={} superseded during presentation; stopped at {}/{}\n",
                connector,
                repeat,
                repeat_count
            );
            return Ok(());
        }

        let repeat_seq = seq0.wrapping_add(named);
        let frame_trailer = data.build_frame_trailer(connector, repeat_seq);
        // Prefix ARM only to presentation zero. Every later presentation starts directly at the
        // image records and carries a freshly advanced three-record frame trailer.
        let arm_slice: &[u8] = if repeat == 0 {
            arm.as_ref().map_or(&[], |a| &a[..])
        } else {
            &[]
        };
        let prologue_frame = startup && repeat == 0;
        let frame_opener = data.build_frame_opener(connector, repeat_seq, prologue_frame);
        let opener_slice: &[u8] = frame_opener.as_ref().map_or(&[], |o| &o[..]);
        if super::names_ring_slot(opener_slice, &frame_trailer) {
            named = named.wrapping_add(1);
        }
        let report = if prologue_frame {
            None
        } else if repeat == 0 {
            first_report.take()
        } else {
            data.build_stream_report_buf(connector_index, repeat_seq)?
        };
        let report_slice: &[u8] = report.as_ref().map_or(&[], |r| &r[..]);
        let wire_len = arm_slice.len()
            + opener_slice.len()
            + report_slice.len()
            + params.len()
            + image_len
            + frame_trailer.len();
        last_wire_len = wire_len;
        {
            // Take this connector's staging buffer while submitting, then restore it. The queue
            // mutex stays locked for the complete frame: two connectors that address the same
            // physical endpoint must never submit their record streams concurrently.
            let mut staging = match data.video_staging.lock()[connector_index].take() {
                Some(s) => s,
                None => {
                    let mut s = KVec::new();
                    s.resize(XFER, 0, GFP_KERNEL)?;
                    s
                }
            };
            let submitted = {
                // One writer owns a shared pipe for the whole frame; see `own_pipe`.
                let _pipe = data.own_pipe();
                // A shared-pipe queue failure is terminal for its complete control/video session.
                // It may have happened while this worker waited behind its sibling, so recheck
                // under pipe ownership before recreating or touching the canonical queue.
                if data.video_on_ctrl_pipe() && !data.cp_link_alive() {
                    data.video_staging.lock()[connector_index] = Some(staging);
                    return Err(ENODEV);
                }
                let mut queue_slot = data.video_q[pipe_i].lock();
                if queue_slot.is_none() {
                    match dev.video_queue(connector_index, 8, XFER) {
                        Ok(q) => {
                            *queue_slot = Some(q);
                            vino_debug!(
                                "vino: connector={} endpoint={:#04x} persistent video queue opened (depth=8, {} B URBs)\n",
                                connector,
                                dev.endpoints.video[connector_index].address(),
                                XFER
                            );
                        }
                        // Nothing was taken from the shared pipe slot, but return this connector's
                        // staging allocation before propagating the open error.
                        Err(e) => {
                            data.video_staging.lock()[connector_index] = Some(staging);
                            return Err(e);
                        }
                    }
                }
                // Keep both borrows inside the mutex scope. Dropping the queue or unlocking it
                // mid-frame would permit a second connector to interleave URBs on this endpoint.
                let submit = |staging: &mut KVec<u8>, q: &mut crate::usb::BulkOutQueue| -> Result {
                    let staging = &mut staging[..];
                    let q = &mut *q;
                    // Scatter/gather cursor over
                    // [optional ARM][optional Navarro opener][authenticated stream report]
                    // [record chunks, with the parameter map among them][trailer]. Join only one
                    // transfer at a time in the reusable bounded staging allocation, avoiding a
                    // contiguous allocation spanning the complete frame.
                    let arm_parts = usize::from(!arm_slice.is_empty());
                    let opener_parts = usize::from(!opener_slice.is_empty());
                    let report_parts = usize::from(!report_slice.is_empty());
                    let param_parts = usize::from(!params.is_empty());
                    let trailer_parts = 1usize;
                    let opener_end = arm_parts + opener_parts;
                    let lead = opener_end + report_parts;
                    // The map describes the records around it and goes where the vendor puts it,
                    // part-way through them; see `param_map_chunk_split`. A dock with no map has
                    // no split to make.
                    let param_after = if param_parts == 0 {
                        frame_count
                    } else {
                        super::param_map_chunk_split(&frames[..frame_count])
                    };
                    let param_end = lead + param_after + param_parts;
                    let part_count = lead + frame_count + param_parts + trailer_parts;
                    let mut part_i = 0usize;
                    let split_tail = data.split_full_packet_frame();
                    let mut part_off = 0usize;
                    let mut wire_off = 0usize;
                    while wire_off < wire_len {
                        let mut data_len = (wire_len - wire_off).min(XFER);
                        // The dock delimits a frame by the short packet its last transfer ends on.
                        // A frame whose length is a whole number of maximum-size packets ends on a
                        // full one, delimits nothing, and is read as running into the next frame.
                        // Split one short tail off it so there is always a boundary; a record may
                        // span transfers, so where the split falls does not matter.
                        if split_tail
                            && data_len == wire_len - wire_off
                            && data_len % BULK_MAX_PACKET == 0
                        {
                            data_len -= FRAME_TAIL_BYTES;
                        }
                        let dst = &mut staging[..data_len];
                        let mut dst_off = 0usize;
                        while dst_off < dst.len() && part_i < part_count {
                            let part: &[u8] = if part_i < arm_parts {
                                arm_slice
                            } else if part_i < opener_end {
                                opener_slice
                            } else if part_i < lead {
                                report_slice
                            } else if part_i < lead + param_after {
                                &frames[part_i - lead][..]
                            } else if part_i < param_end {
                                &params[..]
                            } else if part_i < part_count - trailer_parts {
                                &frames[part_i - lead - param_parts][..]
                            } else {
                                &frame_trailer[..]
                            };
                            let n = (part.len() - part_off).min(dst.len() - dst_off);
                            dst[dst_off..dst_off + n]
                                .copy_from_slice(&part[part_off..part_off + n]);
                            dst_off += n;
                            part_off += n;
                            if part_off == part.len() {
                                part_i += 1;
                                part_off = 0;
                            }
                        }
                        if let Err(e) = q.send(dev.io(), dst, crate::timeout()) {
                            // The queue is eight URBs deep and `send` reaps a completion when its
                            // slot is reused, so this offset is where the error surfaced, not
                            // where the dock objected -- that was about eight transfers earlier.
                            // Report the frame's shape instead: a dock refuses a malformed record
                            // by halting the endpoint, which arrives here as a transport error and
                            // gets blamed on the transport.
                            let (records, max_stride, max_strip) =
                                crate::video::haar::record_stats(&frames[..frame_count]);
                            pr_warn!(
                                "vino: scanout connector={} pipeline submit at off={}/{} failed; frame has {} records, largest stride {}, largest strip {}\n",
                                connector,
                                wire_off,
                                wire_len,
                                records,
                                max_stride,
                                max_strip
                            );
                            return Err(e);
                        }
                        wire_off += data_len;
                    }
                    Ok(())
                };
                let submitted = {
                    let mut queue = queue_slot.as_mut().ok_or(ENODEV)?;
                    submit(&mut staging, &mut queue)
                };
                match submitted {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        // Stay inside the existing physical-pipe and canonical-queue guards.  The
                        // queue drop kills and drains every later URB before halt-clear, so neither
                        // this connector's unframed tail nor a sibling's new frame can race
                        // recovery.
                        let clear_halt = (e == EPIPE || e == EPROTO)
                            && data.scanout_fails[connector_index].load(Ordering::Relaxed)
                                < VIDEO_STALL_LIMIT;
                        if let Err(recovery) = data.retire_failed_video_queue(
                            dev,
                            connector_index,
                            &mut *queue_slot,
                            e,
                            clear_halt,
                        ) {
                            pr_err!(
                                "vino: connector {connector_index} video queue recovery failed ({recovery:?})\n"
                            );
                        }
                        Err(e)
                    }
                }
            };
            // Restore the per-connector staging allocation after the endpoint transaction.
            data.video_staging.lock()[connector_index] = Some(staging);
            submitted?;
        }

        // The ARM burst was delivered with presentation zero. Clear it immediately rather than
        // after the whole replay: if a later copy fails, retrying ARM would corrupt a pipe that is
        // already armed.
        if repeat == 0 && startup {
            data.arm_prefix_pending
                .fetch_and(!connector_bit, core::sync::atomic::Ordering::Release);
            // The cold-link requirement is measured from the start of continuous VIDEO, not from
            // the earlier mode-set. Refresh the complete training window here so modeset bracket
            // latency, cross-connector serialization, and encoder time cannot make it
            // intermittently too short. Subsequent cadence-selected compositor flips and idle
            // settle repaints are both promoted to full keyframes while this deadline is live.
            // Re-armed from the first frame the dock actually received, but only where
            // `sustain_window` granted one: a dock that shares its control pipe is granted none.
            {
                let mut sustain = data.sustain_until.lock();
                if sustain[connector_index].is_some() {
                    sustain[connector_index] =
                        Some(Instant::<Monotonic>::now() + Delta::from_millis(3000));
                }
            }
            vino_debug!(
                "vino: scanout connector={} initial ARM+keyframe accepted ({} B on the wire)\n",
                connector,
                wire_len
            );
            // The dock expects two stream-commit messages on EP02 immediately after accepting the
            // video arm burst.
            for _ in 0..2 {
                match data.send_cp(dev, 0x16, 0, |ctr| crate::cp::stream_commit(ctr, connector)) {
                    Ok(()) => vino_debug!("vino: stream-commit connector={} ok\n", connector),
                    Err(e) => pr_warn!(
                        "vino: stream-commit connector={} failed ({e:?})\n",
                        connector
                    ),
                }
            }
        }

        // A dedicated video endpoint can cheaply sample status after streaming.  On a shared
        // pipe, the long-lived keepalive already owns this same poll and DLM permits long runs of
        // pixels without an inline CP transaction.  Duplicating it here increases EP02 pressure
        // and blocks the scanout worker waiting for a reply from the endpoint it just filled.
        if !data.video_on_ctrl_pipe() {
            let due = {
                let mut last = data.last_status_poll.lock();
                let due = last.is_none_or(|t| t.elapsed().as_millis() >= STATUS_POLL_MIN_MS);
                if due {
                    *last = Some(Instant::<Monotonic>::now());
                }
                due
            };
            if due {
                if let Err(e) =
                    data.send_cp(dev, 0x14, 0, |ctr| crate::cp::device_query_req(ctr, 0x000c))
                {
                    vino_debug!(
                        "vino: scanout connector={} CP status poll failed ({e:?})\n",
                        connector
                    );
                }
            }
        }
        // Do not drain here. The eight-URB ring spans frame boundaries; `send()` reaps a
        // completion when its slot is reused, so transport errors surface after the ring wraps
        // without introducing a per-frame pipeline bubble.
    }
    // Publish the new codec sequence only after every URB for this frame was submitted. A stale
    // generation or transport failure above leaves the old sequence intact for the next keyframe.
    //
    data.scanout_seq.lock()[connector_index] = seq0.wrapping_add(named);
    // The USB path accepted the complete image. Publish its content shadow only now; every early
    // return and transport error above deliberately leaves the previous dock-visible state intact.
    // The frame reached the dock, so every strip it carried has paid one transmission. A full
    // keyframe is presented twice and rewrites the whole surface, so it clears the ledger outright.
    {
        let mut ttl = data.dirty_ttl.lock();
        if let Some(debt) = ttl[connector_index].as_mut() {
            pay_damage_debt(debt, full);
        }
    }
    // Publish the content shadow, and with it the encoded body of every strip this frame carried,
    // so the retransmissions `damage_frames` owes can re-use the bytes instead of re-running the
    // codec (see `StripHashState::bodies`). Bodies for strips this frame did not touch are carried
    // forward from the previous state -- they are still what the dock holds, and a later debt pass
    // may select them. Best-effort throughout: a failed allocation costs a cache miss, never a
    // frame, so the hashes are published either way.
    {
        let mut state = data.strip_hashes.lock();
        let carried = state[connector_index]
            .take()
            .filter(|c| {
                c.padded_width == padded_width
                    && c.padded_height == padded_height
                    && c.tag == encode_tag
            })
            .map(|c| (c.bodies, c.hashes));
        state[connector_index] = content_hashes.map(|hashes| {
            let (mut bodies, old) = match carried {
                Some((b, h)) => (b, Some(h)),
                None => (KVec::new(), None),
            };
            // A carried body is only still valid if that strip's content has not moved since it
            // was encoded. Every strip whose hash changes IS selected for this frame and so is
            // overwritten below -- but do not rely on that invariant holding as the selection
            // logic evolves: a body left paired with a newer hash would be served as a cache hit
            // and paint stale pixels the dock would then keep, with nothing scheduled to repair
            // it. Cheap to make airtight, and the failure it prevents is permanent corruption.
            if let Some(old) = &old {
                if old.len() == bodies.len() && old.len() == hashes.len() {
                    for i in 0..bodies.len() {
                        if old[i] != hashes[i] {
                            bodies[i] = KVec::new();
                        }
                    }
                }
            }
            if bodies.len() != hashes.len() {
                bodies = KVec::new();
                let _ = bodies.reserve(hashes.len(), GFP_KERNEL);
                while bodies.len() < hashes.len() && bodies.push(KVec::new(), GFP_KERNEL).is_ok() {}
            }
            if bodies.len() == hashes.len() {
                if let Some((coords, strips)) = encoded {
                    let tiles_x = padded_width >> geometry.strip_w_shift();
                    for (&(sx, sy), body) in coords.iter().zip(strips) {
                        let idx = (sy >> geometry.strip_h_shift()) * tiles_x
                            + (sx >> geometry.strip_w_shift());
                        if let Some(slot) = bodies.get_mut(idx) {
                            *slot = body;
                        }
                    }
                }
            }
            StripHashState {
                padded_width,
                padded_height,
                hashes,
                bodies,
                tag: encode_tag,
            }
        });
    }
    // A full keyframe was accepted -- this connector may now send damage deltas until the next
    // mode-set.
    if full {
        data.keyframe_pending
            .fetch_and(!kf_bit, core::sync::atomic::Ordering::Release);
    }

    // Charge every presentation, not the frame once: each one is a separate copy on the wire and
    // the dock decodes all of them.
    data.charge_stream_budget(last_wire_len.saturating_mul(repeat_count as usize));

    vino_debug!(
        "vino: scanout connector={} frame ok ({} presentation(s), {} B final write)\n",
        connector,
        repeat_count,
        last_wire_len
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widening_an_eight_bit_sample_keeps_the_endpoints() {
        assert_eq!(widen_8_to_10(0), 0);
        assert_eq!(widen_8_to_10(255), 1023);
        assert_eq!(widen_8_to_10(128), 514);
    }

    /// 8x4 strips, 4x4-strip macro tiles: two macro tiles side by side.
    const TX: usize = 8;
    const TY: usize = 4;

    #[test]
    fn an_unchanged_surface_with_no_debt_selects_nothing() {
        let h = vec![7u64; TX * TY];
        let mut debt = vec![0u8; TX * TY];
        let (sel, moved) = select_delta_strips(TX, TY, (4, 4), &h, &h, &mut debt, 3);
        assert!(sel.is_empty());
        assert_eq!(moved, 0);
    }

    #[test]
    fn a_moved_strip_selects_its_whole_macro_tile_and_nothing_else() {
        let accepted = vec![0u64; TX * TY];
        let mut current = accepted.clone();
        current[2 * TX + 5] = 1; // row 2, column 5: the right-hand macro tile
        let mut debt = vec![0u8; TX * TY];
        let (sel, moved) = select_delta_strips(TX, TY, (4, 4), &accepted, &current, &mut debt, 3);
        assert_eq!(moved, 1);
        let want: Vec<usize> = (0..TY).flat_map(|y| (4..8).map(move |x| y * TX + x)).collect();
        assert_eq!(sel, want);
        assert!(want.iter().all(|&i| debt[i] == 3));
        assert!((0..TY).all(|y| (0..4).all(|x| debt[y * TX + x] == 0)));
    }

    #[test]
    fn a_tile_stays_selected_for_damage_frames_accepted_frames() {
        let accepted = vec![0u64; TX * TY];
        let mut current = accepted.clone();
        current[0] = 9;
        let mut debt = vec![0u8; TX * TY];
        let mut frames = 0;
        // First pass sees the move; later passes see it already accepted.
        let (mut sel, _) = select_delta_strips(TX, TY, (4, 4), &accepted, &current, &mut debt, 3);
        while !sel.is_empty() {
            frames += 1;
            super::super::pay_damage_debt(&mut debt, false);
            sel = select_delta_strips(TX, TY, (4, 4), &current, &current, &mut debt, 3).0;
        }
        assert_eq!(frames, 3);
    }

    #[test]
    fn a_new_change_recharges_a_tile_still_paying_off() {
        let base = vec![0u64; TX * TY];
        let mut debt = vec![0u8; TX * TY];
        let mut a = base.clone();
        a[0] = 1;
        select_delta_strips(TX, TY, (4, 4), &base, &a, &mut debt, 3);
        super::super::pay_damage_debt(&mut debt, false);
        assert_eq!(debt[0], 2);
        let mut b = a.clone();
        b[1] = 1;
        select_delta_strips(TX, TY, (4, 4), &a, &b, &mut debt, 3);
        assert_eq!(debt[0], 3);
        assert_eq!(debt[3 * TX + 3], 3);
    }

    #[test]
    fn edge_macro_tiles_are_clipped_to_the_strip_grid() {
        // 40 x 90 strips is 2560 x 1440 on Ridge: the last macro-tile row is two strips tall.
        let (tx, ty) = (40usize, 90usize);
        let accepted = vec![0u64; tx * ty];
        let mut current = accepted.clone();
        current[(ty - 1) * tx + (tx - 1)] = 1;
        let mut debt = vec![0u8; tx * ty];
        let (sel, _) = select_delta_strips(tx, ty, (4, 4), &accepted, &current, &mut debt, 3);
        // Rows 88..90 (90 = 22*4 + 2) and columns 36..40.
        assert_eq!(sel.len(), 2 * 4);
        assert!(sel.iter().all(|&i| i / tx >= 88 && i % tx >= 36));
    }

    #[test]
    fn rehashing_a_rect_only_moves_the_strips_it_covers() {
        let g = crate::video::haar::RIDGE_GEOMETRY;
        let mut s = Surface::new(g, 200, 40); // 4 x 3 strips (64x16), last ones partial
        let before = s.hashes.clone();
        // Paint inside strip (1, 1) only, then rehash a rect that also covers strip (2, 1).
        for y in 16..20 {
            for x in 70..80 {
                s.pixels[y * s.pitch + x * 4 + 1] = 0xff;
            }
        }
        s.rehash_rects(&[(64, 16, 140, 20)]);
        let (tx, _) = s.tiles();
        for i in 0..before.len() {
            assert_eq!(s.hashes[i] != before[i], i == tx + 1, "strip {i}");
        }
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// `cargo test --release -p vino bench_encode -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_encode() {
        let g = crate::video::haar::RIDGE_GEOMETRY;
        let (w, h) = (2560usize, 1440usize);
        let mut s = Surface::new(g, w, h);
        // A desktop-ish frame: flat panels, gradients, and a block of pseudo-text.
        let mut seed = 1u32;
        for y in 0..h {
            for x in 0..w {
                let off = y * s.pitch + x * 4;
                let (r, gg, b) = if y < 40 {
                    (40, 44, 52)
                } else if x < 300 {
                    ((x / 2) as u8, (y / 6) as u8, 128)
                } else if (y / 18) % 2 == 0 && (x / 7) % 3 != 0 {
                    seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                    let v = if (seed >> 16) & 3 == 0 { 30 } else { 235 };
                    (v, v, v)
                } else {
                    (250, 250, 250)
                };
                s.pixels[off] = b;
                s.pixels[off + 1] = gg;
                s.pixels[off + 2] = r;
            }
        }
        s.rehash_all();
        let (tx, ty) = s.tiles();
        let coords: Vec<(usize, usize)> = (0..ty)
            .flat_map(|y| (0..tx).map(move |x| (x << g.strip_w_shift(), y << g.strip_h_shift())))
            .collect();
        // Warm up.
        let strips = encode_coords(g, &s, &coords).unwrap();
        let bytes: usize = strips.iter().map(|b| b.len()).sum();
        let max = strips.iter().map(|b| b.len()).max().unwrap();
        let n = 5;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(encode_coords(g, &s, &coords).unwrap());
        }
        let serial = t.elapsed() / n;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(encode_strips(g, &s, &coords).unwrap());
        }
        let par = t.elapsed() / n;
        let t = std::time::Instant::now();
        for _ in 0..n {
            s.rehash_all();
        }
        let hash = t.elapsed() / n;
        // Stage split: gather+colour+transform+quantise vs entropy coding.
        let depth = g.depth();
        let t = std::time::Instant::now();
        let mut all_blocks = Vec::new();
        for _ in 0..n {
            all_blocks.clear();
            for &(sx, sy) in &coords {
                let mut px = |x: usize, y: usize| s.px(x, y, depth);
                all_blocks.push(crate::video::haar::colour_strip_blocks(g, sx, sy, &mut px).unwrap());
            }
        }
        let front = t.elapsed() / n;
        let t = std::time::Instant::now();
        for _ in 0..n {
            for (b, &(sx, sy)) in all_blocks.iter().zip(&coords) {
                std::hint::black_box(crate::video::haar::colour_strip(g, b, sx as u16, sy as u16).unwrap());
            }
        }
        let back = t.elapsed() / n;
        println!("stages: blocks (gather+colour+transform+quantise) {front:?}, entropy {back:?}");
        println!(
            "1440p keyframe: {} strips, {} KB, largest strip {} B; serial encode {:?} ({:.1} ns/px), pool encode {:?}, full rehash {:?}",
            coords.len(),
            bytes / 1024,
            max,
            serial,
            serial.as_nanos() as f64 / (w * h) as f64,
            par,
            hash
        );
    }
}
