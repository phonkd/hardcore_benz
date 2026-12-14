// SPDX-License-Identifier: GPL-2.0

//! Quantiser and entropy coder. The block transform is withheld.

use super::*;

pub(crate) const DIM: usize = 8;
pub(crate) const PIXELS: usize = DIM * DIM;
pub(crate) const COEFFS: usize = 64;
#[cfg(test)]
pub(crate) const BLOCK: usize = PIXELS;
/// Vino colour transform, in the codec's 64x fixed point: `Cb = 64(R-G)`,
/// `Cr = 64(B-G)` (achromatic R=G=B -> Cb=Cr=0), and the reversible luma
///
/// ```text
///     Y = 64*G + 64*((Cb_raw + Cr_raw) >> 2)   where Cb_raw=R-G, Cr_raw=B-G
/// ```
///
/// The arithmetic shift rounds negative chroma contributions towards negative infinity.
///
/// Channels are `i32` rather than `u8` because the same transform carries a 10-bit surface
/// unchanged -- see [`Depth`]. Values are the framebuffer's own code words at whatever depth
/// the plane is in; this applies no transfer function and no matrix of its own.
pub(crate) fn colour(r: i32, g: i32, b: i32) -> (i32, i32, i32) {
    let (cb, cr) = (r - g, b - g);
    (64 * g + 64 * ((cb + cr) >> 2), 64 * cb, 64 * cr)
}
/// Wire position of level-1 detail `j` (0..16) within its band, as `(block_row, block_col)` in
/// 2x2-block units.
///
/// The order is a quadtree walk, not raster: bit 0 picks the left/right 4x4 quadrant, bit 1 the
/// top/bottom one, bit 2 the left/right 2x2 block inside it, bit 3 the top/bottom one. The
/// level-2 bands use the same convention one level up (bit 0 left/right, bit 1 top/bottom).
const fn level1_block(j: usize) -> (usize, usize) {
    (2 * ((j >> 1) & 1) + ((j >> 3) & 1), 2 * (j & 1) + ((j >> 2) & 1))
}

/// For each 2x2 block in raster order (`block_row * 4 + block_col`), its index within a level-1
/// band. The inverse of [`level1_block`].
const LEVEL1_SLOT: [usize; 16] = {
    let mut t = [0usize; 16];
    let mut j = 0;
    while j < 16 {
        let (br, bc) = level1_block(j);
        t[br * 4 + bc] = j;
        j += 1;
    }
    t
};

/// The 8x8 block transform: an unnormalised three-level 2-D Haar.
///
/// Checked bit-exact against the known-answer vectors in `testdata/`.
///
/// Every level splits each 2x2 group `[a b; c d]` into a sum and three differences with no
/// scaling or rounding:
///
/// ```text
///     L = a + b + c + d        H = (a + c) - (b + d)    left minus right
///     V = (a + b) - (c + d)    D = (a + d) - (b + c)    top minus bottom / diagonal
/// ```
///
/// Level 1 runs on the 16 2x2 pixel groups, level 2 on the 2x2 groups of their `L`, level 3 on
/// what is left. Coefficients are laid out as the quantiser tables expect:
///
/// ```text
///     0        DC (the sum of all 64 samples)
///     1, 2, 3  level 3: H, V, D
///     4..16    level 2: H x4, V x4, D x4   (quadrants TL, TR, BL, BR)
///     16..64   level 1: H x16, V x16, D x16 (see `level1_block`)
/// ```
///
/// Samples arrive in the codec's x64 fixed point ([`colour`] scales by 64), so every output is
/// floor-divided by 64 at the end; for colour-transformed input that division is exact and the
/// result is DLM's integer output, e.g. a flat luma block of value `v` has DC `64 * v`.
pub(crate) fn transform(block: &[i32; PIXELS]) -> Result<[i32; COEFFS]> {
    let mut out = haar(block);
    // Undo the x64 fixed point (floor, as the arithmetic shift does on negatives too).
    for v in &mut out {
        *v >>= 6;
    }
    Ok(out)
}

/// The block transform at unit scale: [`transform`] without the fixed-point division.
///
/// Every colour-transformed sample is a multiple of 64 and the transform only adds and
/// subtracts, so `transform(64 * x) == haar(x)` exactly; the fast path feeds unit-scale samples
/// straight in.
#[inline(always)]
pub(crate) fn haar(block: &[i32; PIXELS]) -> [i32; COEFFS] {
    let mut out = [0i32; COEFFS];

    // Level 1: 4x4 grid of 2x2 pixel groups.
    let mut l1 = [0i32; 16];
    for br in 0..4 {
        for bc in 0..4 {
            let p = (2 * br) * DIM + 2 * bc;
            let (a, b, c, d) = (block[p], block[p + 1], block[p + DIM], block[p + DIM + 1]);
            let slot = LEVEL1_SLOT[br * 4 + bc];
            l1[br * 4 + bc] = a + b + c + d;
            out[16 + slot] = (a + c) - (b + d);
            out[32 + slot] = (a + b) - (c + d);
            out[48 + slot] = (a + d) - (b + c);
        }
    }

    // Level 2: 2x2 grid of quadrants, each over a 2x2 group of level-1 sums.
    let mut l2 = [0i32; 4];
    for qr in 0..2 {
        for qc in 0..2 {
            let p = (2 * qr) * 4 + 2 * qc;
            let (a, b, c, d) = (l1[p], l1[p + 1], l1[p + 4], l1[p + 5]);
            let q = qr * 2 + qc;
            l2[q] = a + b + c + d;
            out[4 + q] = (a + c) - (b + d);
            out[8 + q] = (a + b) - (c + d);
            out[12 + q] = (a + d) - (b + c);
        }
    }

    // Level 3: the whole block.
    let (a, b, c, d) = (l2[0], l2[1], l2[2], l2[3]);
    out[0] = a + b + c + d;
    out[1] = (a + c) - (b + d);
    out[2] = (a + b) - (c + d);
    out[3] = (a + d) - (b + c);
    out
}

/// Vino entropy VLC, indexed by symbol as `(code, nbits)` and emitted least-significant bit
/// first.
/// Symbol 0 = the 1-bit code `0` (zero / most common); symbol 31 = the all-ones escape prefix.
#[cfg(test)]
pub(crate) const CODEBOOK: [(u32, u8); 32] = [
    (0, 1),
    (1, 3),
    (5, 3),
    (3, 5),
    (19, 5),
    (11, 5),
    (27, 5),
    (7, 7),
    (71, 7),
    (39, 7),
    (103, 7),
    (23, 7),
    (87, 7),
    (55, 7),
    (119, 7),
    (15, 8),
    (143, 8),
    (79, 8),
    (207, 8),
    (47, 8),
    (175, 8),
    (111, 8),
    (239, 8),
    (31, 8),
    (159, 8),
    (95, 8),
    (223, 8),
    (63, 8),
    (191, 8),
    (127, 8),
    (255, 9),
    (511, 9),
];

/// LSB-first VLC bit packer matching the dock (final byte padded with 1-bits -- a
/// truncated all-ones code required by the wire format).
#[cfg(test)]
pub(crate) struct Vlc {
    out: KVec<u8>,
    acc: u32,
    nbits: u32,
}
#[cfg(test)]
impl Vlc {
    pub(crate) fn new() -> Self {
        Self {
            out: KVec::new(),
            acc: 0,
            nbits: 0,
        }
    }

    /// Append one bit (LSB-first within each byte).
    fn bit(&mut self, b: u32) -> Result {
        self.acc |= (b & 1) << self.nbits;
        self.nbits += 1;
        if self.nbits == 8 {
            self.out.push((self.acc & 0xff) as u8, GFP_KERNEL)?;
            self.acc = 0;
            self.nbits = 0;
        }
        Ok(())
    }

    /// Emit codebook `sym`'s code, least-significant bit first.
    pub(crate) fn symbol(&mut self, sym: usize) -> Result {
        let (code, n) = CODEBOOK[sym];
        for k in 0..n as u32 {
            self.bit(code >> k)?;
        }
        Ok(())
    }

    /// Emit one quantized coefficient as a JPEG-SSSS-style magnitude code. A zero coefficient
    /// is the one-bit symbol 0. A nonzero
    /// `q` emits the unary category `c = bit_length(|q|)` (c ones + a 0 terminator), then the
    /// `(c-1)`-bit magnitude offset `|q| - 2^(c-1)` (MSB-first within the field), then a sign
    /// bit (`0` = negative). This helper is used for the luma codebook; the full-colour path
    /// uses [`Bits::esc`].
    /// This helper rejects categories >= 9 instead of silently mixing the two grammars.
    pub(crate) fn coeff(&mut self, q: i32) -> Result {
        if q == 0 {
            return self.symbol(0);
        }
        let c = mag_category(q); // bit_length(|q|)
        if c >= 9 {
            return Err(kernel::error::code::EOVERFLOW);
        }
        for _ in 0..c {
            self.bit(1)?; // unary category
        }
        self.bit(0)?; // terminator
        let offset = q.unsigned_abs() - (1 << (c - 1));
        for i in (0..c - 1).rev() {
            self.bit(offset >> i)?; // (c-1)-bit magnitude offset, MSB-first
        }
        self.bit(if q < 0 { 0 } else { 1 }) // sign bit (0 = negative)
    }

    /// Flush, padding the final byte with 1-bits (matches the dock's truncated all-ones code).
    pub(crate) fn finish(mut self) -> Result<KVec<u8>> {
        if self.nbits > 0 {
            while self.nbits < 8 {
                self.acc |= 1 << self.nbits;
                self.nbits += 1;
            }
            self.out.push((self.acc & 0xff) as u8, GFP_KERNEL)?;
        }
        Ok(self.out)
    }
}
/// Magnitude category of a quantized coefficient: `bit_length(|coeff|)`, or zero for zero.
pub(crate) fn mag_category(coeff: i32) -> u32 {
    coeff.unsigned_abs().checked_ilog2().map_or(0, |l| l + 1)
}
/// Maximum DC escape category at 8 bits per channel; the maximum category omits the unary
/// 0-terminator (a complete prefix code on categories `1..=SOLID_DC_CMAX`).
/// `|qY| <= 1020 => c <= 10`, `|qCb| <= 255`. See [`Depth::dc_cmax`] for the 10-bit ceiling.
pub(crate) const SOLID_DC_CMAX: u32 = 10;
/// Max LUMA AC magnitude category (the maximum category omits the unary 0-terminator).
pub(crate) const AC_CMAX: u32 = 9;
/// Maximum chroma AC magnitude category. It is higher than luma's, so a category-9 chroma
/// coefficient still carries the unary 0-terminator that luma's omits.
pub(crate) const CHROMA_AC_CMAX: u32 = 10;
/// Bits per colour channel in the surface being encoded.
///
/// This is the only thing that differs between an SDR and an HDR frame on this wire. Measured
/// against a DL7400 driven by Windows with HDR content: record framing, strip header,
/// significance tree, transform and quantiser are byte-identical across an HDR toggle, and the
/// colour maths is entirely host-side -- what arrives is an ordinary PQ-encoded 10-bit RGB
/// surface. So this is one codec parameterised by depth, not two codecs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Depth {
    /// 8 bits per channel: every mode on a Ridge dock, and a Navarro one outside HDR.
    Eight,
    /// 10 bits per channel, the DL-7000 "10bit profile".
    Ten,
}
impl Depth {
    /// Maximum escape category for a DC coefficient at this depth.
    ///
    /// A luma DC is four times the sample, so the largest magnitude is `4 * ((1 << bits) - 1)`
    /// -- 1020 at 8 bits (category 10) and 4092 at 10 bits (category 12). The ceiling is part
    /// of the wire format, not an implementation limit: at the maximum category `esc` omits
    /// the unary 0-terminator, so a decoder reading with the wrong ceiling silently
    /// desynchronises. Both values are measured, each uniquely, by decoding a captured PQ ramp
    /// under every candidate and keeping the one that stays monotonic.
    #[inline]
    pub(crate) fn dc_cmax(self) -> u32 {
        match self {
            Depth::Eight => SOLID_DC_CMAX,
            Depth::Ten => SOLID_DC_CMAX + 2,
        }
    }

    /// Maximum escape category for a luma AC coefficient at this depth.
    ///
    /// A coefficient is four times the sample, so every depth-sensitive ceiling gains two
    /// categories at 10 bits, not just the DC one, and the code table the dock is handed states
    /// the same rise. Coding to the eight-bit ceiling on a ten-bit link fails quietly, because an
    /// AC escape saturates rather than desynchronising: the category still fixes the field width,
    /// so the stream stays in step and only the largest coefficients come out wrong. Smooth
    /// gradients are perfect and every sharp edge is reconstructed from a truncated magnitude.
    #[inline]
    pub(crate) fn ac_cmax(self) -> u32 {
        match self {
            Depth::Eight => AC_CMAX,
            Depth::Ten => AC_CMAX + 2,
        }
    }

    /// Maximum escape category for a chroma AC coefficient at this depth.
    ///
    /// One category above luma's at either depth, so a coefficient at luma's ceiling still carries
    /// the unary 0-terminator on the chroma planes. See [`Self::ac_cmax`].
    #[inline]
    pub(crate) fn chroma_ac_cmax(self) -> u32 {
        match self {
            Depth::Eight => CHROMA_AC_CMAX,
            Depth::Ten => CHROMA_AC_CMAX + 2,
        }
    }

    /// The depth of a DRM pixel format, or `None` for one this codec cannot encode.
    ///
    /// Both layouts are four bytes per pixel, so they share the snapshot path and differ only
    /// in how `PixelSource` splits a word.
    #[inline]
    pub(crate) fn from_fourcc(fourcc: u32) -> Option<Self> {
        match fourcc {
            kernel::drm::fourcc::XRGB8888 => Some(Depth::Eight),
            kernel::drm::fourcc::XRGB2101010 => Some(Depth::Ten),
            _ => None,
        }
    }
}
/// LSB-first bit accumulator for the production AC-strip coder.
///
/// Codes are appended whole: a field of `n` bits goes in with one shift-or into a 64-bit word,
/// and the word is drained four bytes at a time. The byte stream is the same as appending the
/// field one bit at a time, least significant first. `out` is incomplete until [`Bits::finish`]
/// flushes the final zero-padded partial byte.
pub(crate) struct Bits {
    out: KVec<u8>,
    /// Pending bits, LSB-first, valid in the low `nacc` (always below 32 between calls).
    acc: u64,
    nacc: u32,
    /// Which dialect of the shared unary code to emit; see [`Bits::unary`].
    coding: super::super::video_arm::CodeTables,
}

/// Spread the low 16 bits of `v` to the odd bit positions (bit `i` -> bit `2i + 1`).
#[inline(always)]
const fn spread_odd(v: u32) -> u64 {
    let mut x = (v & 0xffff) as u64;
    x = (x | (x << 8)) & 0x00ff_00ff;
    x = (x | (x << 4)) & 0x0f0f_0f0f;
    x = (x | (x << 2)) & 0x3333_3333;
    x = (x | (x << 1)) & 0x5555_5555;
    x << 1
}

impl Bits {
    pub(crate) fn new(coding: super::super::video_arm::CodeTables) -> Self {
        let mut out = KVec::new();
        // A strip region is rarely above a kilobyte; avoid regrowing on the hot path.
        let _ = out.reserve(512, GFP_KERNEL);
        Self {
            out,
            acc: 0,
            nacc: 0,
            coding,
        }
    }

    /// Append the low `n` bits of `v` (`n <= 32`), least significant first.
    #[inline(always)]
    fn put(&mut self, v: u64, n: u32) -> Result {
        debug_assert!(n <= 32 && (n == 32 || v >> n == 0));
        self.acc |= v << self.nacc;
        self.nacc += n;
        if self.nacc >= 32 {
            self.drain();
        }
        // Infallible: userspace allocation aborts rather than failing, so the `Result` every
        // caller threads through is always `Ok` and folds away once this is inlined.
        Ok(())
    }

    /// Move the accumulator's complete low 32 bits to `out`. Once per 32 bits.
    #[inline(always)]
    fn drain(&mut self) {
        self.out
            .as_vec_mut()
            .extend_from_slice(&(self.acc as u32).to_le_bytes());
        self.acc >>= 32;
        self.nacc -= 32;
    }

    /// Append one bit.
    #[inline(always)]
    fn bit(&mut self, b: u32) -> Result {
        self.put(u64::from(b & 1), 1)
    }

    /// Append `n` zero bits.
    #[inline(always)]
    fn zeros(&mut self, mut n: u32) -> Result {
        while n > 0 {
            let k = n.min(32);
            self.put(0, k)?;
            n -= k;
        }
        Ok(())
    }

    /// Flush the accumulator and yield the packed bytes, zero-padding the final byte.
    pub(crate) fn finish(mut self) -> Result<KVec<u8>> {
        let nbytes = self.nacc.div_ceil(8) as usize;
        for k in 0..nbytes {
            self.out.push((self.acc >> (8 * k)) as u8, GFP_KERNEL)?;
        }
        Ok(self.out)
    }

    /// The one code every field in a strip is built from: a unary category of `count` ones, a
    /// `0` terminator unless the category is the codebook maximum, and exactly `count` payload
    /// bits.
    ///
    /// The dock generations differ in where the payload sits and in which end of it comes
    /// first. Ridge and the DL7400 group it after the terminator, most significant bit first.
    /// A DL-3x00 decoder expects one payload bit immediately after each unary one, terminator
    /// last, and reads that interleaved payload least significant bit first. Every
    /// spelling is the same length, so emitting the wrong one produces records of exactly the
    /// right size that decode to noise -- and a flat strip cannot tell them apart, because its
    /// payload is all zeroes.
    #[inline(always)]
    fn unary(&mut self, count: u32, terminate: bool, payload: u32) -> Result {
        let term = u32::from(terminate);
        if count == 0 {
            return if terminate { self.put(0, 1) } else { Ok(()) };
        }
        debug_assert!(count <= 15);
        let payload = payload & ((1u32 << count) - 1);
        match self.coding {
            super::super::video_arm::CodeTables::Wide => {
                // `count` ones, the terminator, then the payload most significant bit first --
                // which, LSB-first on the wire, is the payload bit-reversed within `count`.
                let ones = (1u64 << count) - 1;
                let rev = u64::from(payload.reverse_bits() >> (32 - count));
                self.put(ones | (rev << (count + term)), 2 * count + term)
            }
            super::super::video_arm::CodeTables::Narrow => {
                // `1, p0, 1, p1, ...` then the terminator: ones on the even bits, the payload
                // spread over the odd ones.
                let ones = 0x5555_5555u64 & ((1u64 << (2 * count)) - 1);
                self.put(ones | spread_odd(payload), 2 * count + term)
            }
        }
    }

    /// The shared escape value code: a 0 is one `0` bit; else a category of `c` carrying
    /// `offset(c-1) ++ sign(1=positive)` as its payload. `c = bit_length(|v|)`.
    #[inline(always)]
    pub(crate) fn esc(&mut self, v: i32, cmax: u32) -> Result {
        if v == 0 {
            return self.put(0, 1);
        }
        // Saturate a magnitude whose category exceeds the codebook maximum (`cmax`) to the
        // largest value that category `cmax` encodes. This keeps the unary prefix at most
        // `cmax` ones: a decoder that stops after `cmax` ones (the max-category escape, whose
        // 0-terminator is omitted) would otherwise read the (cmax+1)th one as an offset bit
        // and desync the rest of the strip.
        let c = mag_category(v).min(cmax);
        let off = v.unsigned_abs().min((1 << c) - 1) - (1 << (c - 1));
        // The payload is the offset with the sign bit below it, which is `c` bits: an offset
        // spans `c - 1` bits at category `c`.
        self.unary(c, c < cmax, (off << 1) | u32::from(v > 0))
    }

    /// Per-block luma significance, after the two zero root branches a present chroma plane
    /// replaces. For `k=floor(log2(64-last))` the category is `k` and the payload the `k`-bit
    /// value `(64-2^k)-last`; a flat block is the maximum category with an all-zero payload,
    /// which is why it reads as one fixed-width code rather than a position.
    fn sync_unit_after(&mut self, last: usize, skip: usize) -> Result {
        if skip < 2 {
            self.put(0, (2 - skip) as u32)?;
        }
        if last == 0 {
            self.unary(6, true, 0)
        } else {
            debug_assert!(last < COEFFS);
            let k = usize::BITS - 1 - (COEFFS - last).leading_zeros();
            let end = COEFFS - (1usize << k);
            self.unary(k, true, (end - last) as u32)
        }
    }

    fn sync_unit(&mut self, last: usize) -> Result {
        self.sync_unit_after(last, 0)
    }
}
/// Chroma AC quantizer. Coarse bands 1/2 and 4..11 use step 16; coefficient 3 and positions
/// 12..47 use step 32; the final HH band uses step 64. All use signed half-up rounding.
///
/// Shifts rather than divisions, for the reason given on [`step_bias`]; steps 16/32/64 are
/// shifts 4/5/6 and `step / 2` is `1 << (shift - 1)`.
pub(crate) fn quantize_chroma_ac(coeff: i32, i: usize) -> i32 {
    let shift = CHROMA_AC_SHIFT[i];
    (coeff + (1 << (shift - 1))) >> shift
}
/// Per-plane DC quantizer, round-half-up on the SIGNED value (toward +inf): luma (plane 0)
/// step 16, chroma step 64. `+224/64 = 3.5 -> 4`; `-8416/64 = -131.5 -> -131`.
pub(crate) fn quantize_dc_round(plane: usize, v: i32) -> i32 {
    let shift: u32 = if plane == 0 { 4 } else { 6 };
    (v + (1 << (shift - 1))) >> shift
}
impl Bits {
    /// Exact chroma last-position tree node. For `c=floor(log2(last+1))` the category is `c`
    /// and the payload the `c`-bit offset `last-(2^c-1)`.
    fn chroma_base(&mut self, last: usize) -> Result {
        debug_assert!(last > 0 && last < COEFFS);
        let c = usize::BITS - 1 - (last + 1).leading_zeros();
        self.unary(c, true, (last - ((1usize << c) - 1)) as u32)
    }

    /// One block's three-plane significance tree. The luma code begins with two
    /// zero root branches. A present Cr replaces the first with its chroma node; a present Cb
    /// replaces the second.
    pub(crate) fn colour_sync_unit(&mut self, lcr: usize, lcb: usize, ly: usize) -> Result {
        match (lcr != 0, lcb != 0) {
            (false, false) => self.sync_unit(ly),
            (true, false) => {
                self.chroma_base(lcr)?;
                self.sync_unit_after(ly, 1)
            }
            (false, true) => {
                self.bit(0)?;
                self.chroma_base(lcb)?;
                self.sync_unit_after(ly, 2)
            }
            (true, true) => {
                self.chroma_base(lcr)?;
                self.chroma_base(lcb)?;
                self.sync_unit_after(ly, 2)
            }
        }
    }

    /// One block's colour AC: present planes in (Cr, Cb, Y) order, positions `1..=last`,
    /// run-bit `0` for an insignificant coefficient else the magnitude escape. Chroma and luma
    /// use DIFFERENT codebook maxima (`CHROMA_AC_CMAX` / `AC_CMAX`) -- see `CHROMA_AC_CMAX`.
    pub(crate) fn colour_block_ac(
        &mut self,
        qcr: &[i32; COEFFS],
        qcb: &[i32; COEFFS],
        qy: &[i32; COEFFS],
        lcr: usize,
        lcb: usize,
        ly: usize,
        depth: Depth,
    ) -> Result {
        for &(q, last, cmax) in &[
            (qcr, lcr, depth.chroma_ac_cmax()),
            (qcb, lcb, depth.chroma_ac_cmax()),
            (qy, ly, depth.ac_cmax()),
        ] {
            // An insignificant coefficient is one `0` bit, so a run of them is a run of zero
            // bits: count it and advance once.
            let mut zeros = 0u32;
            for &v in &q[1..=last] {
                if v == 0 {
                    zeros += 1;
                } else {
                    if zeros != 0 {
                        self.zeros(zeros)?;
                        zeros = 0;
                    }
                    self.esc(v, cmax)?;
                }
            }
            if zeros != 0 {
                self.zeros(zeros)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The AC ceilings scale with the sample depth, exactly as the DC ceiling does.
    ///
    /// A ten-bit sample makes every coefficient four times larger, which is two categories. Held
    /// at their eight-bit values the escape saturates the bulk of the AC energy rather than just
    /// the extremes, and the picture breaks up into blocks. The vendor's own stress content states
    /// the same scaling: a two-pixel grating that is category 9 in SDR is category 11 in HDR.
    #[test]
    fn haar_depth_selects_the_ac_codebooks() {
        use Depth;
        assert_eq!(Depth::Eight.ac_cmax(), 9);
        assert_eq!(Depth::Ten.ac_cmax(), 11);
        assert_eq!(Depth::Eight.chroma_ac_cmax(), 10);
        assert_eq!(Depth::Ten.chroma_ac_cmax(), 12);
        // An AC ceiling left behind stays in step, because the category fixes the field width,
        // and reconstructs every sharp edge from a truncated magnitude instead.
        assert_eq!(Depth::Ten.ac_cmax(), Depth::Eight.ac_cmax() + 2);
        assert_eq!(
            Depth::Ten.chroma_ac_cmax(),
            Depth::Eight.chroma_ac_cmax() + 2
        );
        assert_eq!(Depth::Ten.dc_cmax(), Depth::Eight.dc_cmax() + 2);
        // Chroma stays one category above luma, so a coefficient at luma's ceiling still carries
        // the unary terminator on the chroma planes.
        assert_eq!(Depth::Eight.chroma_ac_cmax(), Depth::Eight.ac_cmax() + 1);
        assert_eq!(Depth::Ten.chroma_ac_cmax(), Depth::Ten.ac_cmax() + 1);
    }

    /// The escape codebook's ceiling is part of the wire format and follows the sample depth.
    ///
    /// Measured against a DL7400 driven by Windows in its 10-bit profile: a captured PQ ramp
    /// decodes monotonically at ceiling 12 and at no other value, and the SDR half of the same
    /// capture only at 10. Getting this wrong does not degrade the picture, it desynchronises the
    /// dock's decoder -- at the maximum category `esc` omits the unary 0-terminator, so the next
    /// value's first bit is read as an offset bit.
    #[test]
    fn haar_depth_selects_the_dc_codebook() {
        use Depth;
        assert_eq!(Depth::Eight.dc_cmax(), 10);
        assert_eq!(Depth::Ten.dc_cmax(), 12);
        // A luma DC is four times the sample, so each ceiling is exactly the category that holds
        // its depth's largest value: 4 x 255 = 1020 (c=10) and 4 x 1023 = 4092 (c=12).
        assert_eq!(mag_category(4 * 255), Depth::Eight.dc_cmax());
        assert_eq!(mag_category(4 * 1023), Depth::Ten.dc_cmax());
    }

    /// The depth comes from the committed framebuffer's fourcc, never from state of our own.
    #[test]
    fn haar_depth_from_fourcc() {
        use Depth;
        assert!(matches!(
            Depth::from_fourcc(kernel::drm::fourcc::XRGB8888),
            Some(Depth::Eight)
        ));
        assert!(matches!(
            Depth::from_fourcc(kernel::drm::fourcc::XRGB2101010),
            Some(Depth::Ten)
        ));
        assert!(Depth::from_fourcc(kernel::drm::fourcc::ARGB8888).is_none());
    }

    /// The quantisers divide by powers of two with arithmetic shifts, avoiding a runtime division
    /// for every coefficient.
    ///
    /// The rewrite is only valid because floor division by `2^k` IS an arithmetic right shift, for
    /// negative operands as well as positive. That identity is easy to state and easy to get wrong
    /// (a *truncating* `/` is not the same thing on negatives), and a coefficient off by one is a
    /// wire-visible codec change. So assert it directly, over the full coefficient range the
    /// transform can produce, against the equivalent division.
    #[test]
    fn quantiser_shifts_match_division() {
        use video::haar::{quantize, COEFFS};
        // 8-bit input in the codec's x64 fixed point, summed over an 8x8 block and floor-divided by
        // 64 by `transform`, bounds |coeff| well inside this; step past it on both signs anyway.
        const LIMIT: i32 = 200_000;
        // The luma table, restated here as DIVISORS so the test is not written against the same
        // shift constants it is checking.
        let step_bias = |i: usize| -> (i32, i32) {
            match i {
                0 | 1 | 2 => (16, 8),
                3 => (32, 16),
                4..=11 => (4, 2),
                12..=15 => (8, 4),
                16..=47 => (2, 0),
                _ => (4, 2),
            }
        };
        for i in 0..COEFFS {
            let (step, bias) = step_bias(i);
            for coeff in (-LIMIT..=LIMIT).step_by(37) {
                let want = if bias == 0 {
                    let q = coeff.abs() / step;
                    if coeff < 0 {
                        -q
                    } else {
                        q
                    }
                } else {
                    (coeff + bias).div_euclid(step)
                }
                .clamp(-2048, 2047);
                assert_eq!(quantize(coeff, i), want);
            }
        }
        // Boundary cases the stride above can step over: every exact multiple and half-step of the
        // coarsest divisor, on both signs, is where floor-vs-truncate actually differs.
        for i in 0..COEFFS {
            let (step, bias) = step_bias(i);
            for m in -4i32..=4 {
                for d in [-1, 0, 1, step / 2, -step / 2] {
                    let coeff = m * step + d;
                    let want = if bias == 0 {
                        let q = coeff.abs() / step;
                        if coeff < 0 {
                            -q
                        } else {
                            q
                        }
                    } else {
                        (coeff + bias).div_euclid(step)
                    }
                    .clamp(-2048, 2047);
                    assert_eq!(quantize(coeff, i), want);
                }
            }
        }
    }

    #[test]
    fn haar_vlc_codebook_byte_exact() -> Result {
        // The LSB-first entropy VLC is checked against independent golden output. Symbol 7 is the
        // AC code
        // 0b1110000 (LSB-first); four of them pack to the wire's per-block AC unit bytes, and the
        // final byte is padded with 1-bits (a truncated all-ones code), exactly as the dock emits.
        use Vlc;
        let mut w = Vlc::new();
        for _ in 0..4 {
            w.symbol(7)?;
        }
        assert_eq!(&w.finish()?[..], &[0x87, 0xc3, 0xe1, 0xf0]);
        // The full per-block AC unit `0 0 0 7 7 7 7` (idx1-3 zero, idx4-7 AC) -- matches the live
        // wire bytes `38 1c 0e ...` captured for vstripe2.
        let mut w = Vlc::new();
        for s in [0usize, 0, 0, 7, 7, 7, 7] {
            w.symbol(s)?;
        }
        assert_eq!(&w.finish()?[..4], &[0x38, 0x1c, 0x0e, 0x87]);
        // Symbol 0 (the 1-bit `0` code) alone -> one byte padded with seven 1-bits.
        let mut w = Vlc::new();
        w.symbol(0)?;
        assert_eq!(&w.finish()?[..], &[0xfe]);
        Ok(())
    }

    #[test]
    fn haar_coeff_magnitude_code() -> Result {
        // The AC magnitude-code emitter is checked against per-coefficient golden wire bits for
        // q-4, q-8, and q-16.
        use Vlc;
        // Four q-4 coefficients (category 3, zero offset) == four sym7 -- the per-block AC unit.
        let mut w = Vlc::new();
        for _ in 0..4 {
            w.coeff(-4)?;
        }
        assert_eq!(&w.finish()?[..], &[0x87, 0xc3, 0xe1, 0xf0]);
        // A zero coefficient is the 1-bit symbol 0 -> one byte padded with seven 1-bits.
        let mut w = Vlc::new();
        w.coeff(0)?;
        assert_eq!(&w.finish()?[..], &[0xfe]);
        // Within-category offset (q-6 = category 3, offset 2) and sign polarity (negative vs +).
        let mut w = Vlc::new();
        w.coeff(-6)?;
        assert_eq!(&w.finish()?[..], &[0x97]);
        let mut w = Vlc::new();
        w.coeff(6)?;
        assert_eq!(&w.finish()?[..], &[0xd7]); // same magnitude, sign bit flipped
                                               // Category 5 with offset (q-16) spans two bytes.
        let mut w = Vlc::new();
        w.coeff(-16)?;
        assert_eq!(&w.finish()?[..], &[0x1f, 0xf8]);
        // The unsupported long-form escape is rejected.
        let mut w = Vlc::new();
        assert!(w.coeff(-256).is_err());
        Ok(())
    }

    include!("testdata/dlm_kat.rs");

    /// The transform against DisplayLinkManager's own routine: XRGB8888 blocks through Vino's
    /// colour transform and this block transform must give DLM's Y, Cb and Cr coefficients
    /// exactly.
    #[test]
    fn transform_matches_dlm() -> Result {
        for (n, (pixels, want)) in KAT.iter().enumerate() {
            let mut planes = [[0i32; PIXELS]; 3];
            for (i, p) in pixels.iter().enumerate() {
                let (r, g, b) = ((p >> 16 & 0xff) as i32, (p >> 8 & 0xff) as i32, (p & 0xff) as i32);
                let (y, cb, cr) = colour(r, g, b);
                planes[0][i] = y;
                planes[1][i] = cb;
                planes[2][i] = cr;
            }
            for (k, plane) in planes.iter().enumerate() {
                assert_eq!(&transform(plane)?, &want[k], "block {n} plane {k}");
            }
        }
        Ok(())
    }

    /// Spot checks of the layout: DC is the block sum, and a single bright pixel lands in exactly
    /// one coefficient of each band of each level, with the documented signs.
    #[test]
    fn transform_layout() -> Result {
        let flat = [64 * 100; PIXELS];
        let t = transform(&flat)?;
        assert_eq!(t[0], 64 * 100);
        assert!(t[1..].iter().all(|&v| v == 0));

        // Pixel (row 2, col 5): level-1 block (1, 2) is slot 4 (bit 2 set: right half of its
        // quadrant? no -- col block 2 is the left 2x2 of the right quadrant: bit 0), see
        // `level1_block`.
        let mut one = [0i32; PIXELS];
        one[2 * DIM + 5] = 64;
        let t = transform(&one)?;
        let (br, bc) = (1, 2);
        let slot = (0..16).find(|&j| level1_block(j) == (br, bc)).unwrap();
        // Right column of its 2x2 (col 5 is odd), top row (row 2 is even).
        assert_eq!(t[16 + slot], -1);
        assert_eq!(t[32 + slot], 1);
        assert_eq!(t[48 + slot], -1);
        // Level 2: top-right quadrant (q = 1); col 5 is in the left half of cols 4..8, row 2 in
        // the bottom half of rows 0..4.
        assert_eq!((t[4 + 1], t[8 + 1], t[12 + 1]), (1, -1, -1));
        // Level 3: right half, top half.
        assert_eq!((t[0], t[1], t[2], t[3]), (1, -1, 1, -1));
        assert_eq!(t.iter().filter(|&&v| v != 0).count(), 1 + 3 + 3 + 3);
        Ok(())
    }

    #[test]
    fn haar_magnitude_category() {
        // Magnitude category is `bit_length(abs(coeff))`.
        use mag_category;
        assert_eq!(mag_category(0), 0);
        assert_eq!(mag_category(1), 1);
        assert_eq!(mag_category(-4), 3);
        assert_eq!(mag_category(7), 3);
        assert_eq!(mag_category(-8), 4);
        assert_eq!(mag_category(16), 5);
        assert_eq!(mag_category(-128), 8);
        assert_eq!(mag_category(255), 8);
    }
}
