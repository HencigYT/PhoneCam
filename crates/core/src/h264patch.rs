//! Rewrites the H.264 SPS in an Annex-B access unit so it declares
//! `max_num_reorder_frames = 0`. Without it the decoder keeps a frame back for
//! possible reordering (one full frame of extra delay). The phone encodes
//! without B-frames, so this is safe.

struct BitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    /// `None` past the end.
    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            let byte = *self.bytes.get(self.pos >> 3)?;
            v = v << 1 | u32::from(byte >> (7 - (self.pos & 7)) & 1);
            self.pos += 1;
        }
        Some(v)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.u(zeros)?)
    }
}

#[derive(Default)]
struct BitWriter {
    out: Vec<u8>,
    bits: u32,
}

impl BitWriter {
    fn u(&mut self, v: u32, n: u32) {
        for i in (0..n).rev() {
            if self.bits.is_multiple_of(8) {
                self.out.push(0);
            }
            if v >> i & 1 == 1
                && let Some(last) = self.out.last_mut()
            {
                *last |= 0x80 >> (self.bits % 8);
            }
            self.bits += 1;
        }
    }

    fn ue(&mut self, v: u32) {
        // Values come from `BitReader::ue`, which stays below u32::MAX.
        let x = v + 1;
        let len = x.ilog2();
        self.u(0, len);
        self.u(x, len + 1);
    }

    fn finish(mut self) -> Vec<u8> {
        self.u(1, 1); // rbsp_stop_one_bit, the rest of the byte is already zero
        self.out
    }
}

/// Reads from the original SPS while writing an identical copy.
struct Copier<'a> {
    r: BitReader<'a>,
    w: BitWriter,
}

impl Copier<'_> {
    fn u(&mut self, n: u32) -> Option<u32> {
        let v = self.r.u(n)?;
        self.w.u(v, n);
        Some(v)
    }

    fn ue(&mut self) -> Option<u32> {
        let v = self.r.ue()?;
        self.w.ue(v);
        Some(v)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.u(1)? == 1)
    }

    fn hrd(&mut self) -> Option<()> {
        let count = self.ue()?;
        self.u(8)?;
        for _ in 0..=count {
            self.ue()?;
            self.ue()?;
            self.u(1)?;
        }
        self.u(20)?;
        Some(())
    }

    fn scaling_matrix(&mut self, chroma: u32) -> Option<()> {
        for i in 0..if chroma != 3 { 8 } else { 12 } {
            if !self.flag()? {
                continue;
            }
            let (mut last, mut next) = (8i64, 8i64);
            for _ in 0..if i < 6 { 16 } else { 64 } {
                if next != 0 {
                    let k = i64::from(self.ue()?); // delta_scale as se(v)
                    let delta = if k & 1 == 1 { (k + 1) / 2 } else { -(k / 2) };
                    next = (last + delta + 256) % 256;
                }
                if next != 0 {
                    last = next;
                }
            }
        }
        Some(())
    }
}

fn unescape(p: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(p.len());
    let mut zeros = 0;
    for &b in p {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

fn append_escaped(out: &mut Vec<u8>, rbsp: &[u8]) {
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
}

/// The payload of the new SPS (without the NAL header byte); `None` if it cannot be read.
fn rewrite_sps(payload: &[u8]) -> Option<Vec<u8>> {
    let rbsp = unescape(payload);
    let mut c = Copier {
        r: BitReader {
            bytes: &rbsp,
            pos: 0,
        },
        w: BitWriter::default(),
    };

    let profile = c.u(8)?;
    c.u(16)?; // constraint flags, level
    c.ue()?;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = c.ue()?;
        if chroma == 3 {
            c.u(1)?;
        }
        c.ue()?;
        c.ue()?;
        c.u(1)?;
        if c.flag()? {
            c.scaling_matrix(chroma)?;
        }
    }
    c.ue()?; // log2_max_frame_num_minus4
    match c.ue()? {
        0 => {
            c.ue()?;
        }
        1 => {
            c.u(1)?;
            c.ue()?;
            c.ue()?;
            for _ in 0..c.ue()? {
                c.ue()?;
            }
        }
        _ => {}
    }
    let ref_frames = c.ue()?;
    c.u(1)?;
    c.ue()?;
    c.ue()?;
    // frame_mbs_only_flag
    if !c.flag()? {
        c.u(1)?;
    }
    c.u(1)?;
    // frame_cropping_flag
    if c.flag()? {
        for _ in 0..4 {
            c.ue()?;
        }
    }

    // VUI: keep everything (colour info matters), replace bitstream_restriction.
    let vui = c.r.u(1)?;
    c.w.u(1, 1);
    let (mut mv_over, mut bytes_denom, mut bits_denom, mut mv_h, mut mv_v) = (1, 2, 1, 16, 16);
    if vui == 1 {
        if c.flag()? && c.u(8)? == 255 {
            c.u(32)?;
        }
        if c.flag()? {
            c.u(1)?;
        }
        if c.flag()? {
            c.u(4)?;
            if c.flag()? {
                c.u(24)?;
            }
        }
        if c.flag()? {
            c.ue()?;
            c.ue()?;
        }
        if c.flag()? {
            c.u(32)?;
            c.u(32)?;
            c.u(1)?;
        }
        let nal_hrd = c.flag()?;
        if nal_hrd {
            c.hrd()?;
        }
        let vcl_hrd = c.flag()?;
        if vcl_hrd {
            c.hrd()?;
        }
        if nal_hrd || vcl_hrd {
            c.u(1)?;
        }
        c.u(1)?; // pic_struct_present_flag
        if c.r.u(1)? == 1 {
            mv_over = c.r.u(1)?;
            bytes_denom = c.r.ue()?;
            bits_denom = c.r.ue()?;
            mv_h = c.r.ue()?;
            mv_v = c.r.ue()?;
            c.r.ue()?;
            c.r.ue()?;
        }
    } else {
        c.w.u(0, 8); // no aspect, overscan, signal, chroma loc, timing, HRDs, pic_struct
    }
    c.w.u(1, 1); // bitstream_restriction_flag
    c.w.u(mv_over, 1);
    for v in [
        bytes_denom,
        bits_denom,
        mv_h,
        mv_v,
        0, /* reorder frames */
        ref_frames.max(1),
    ] {
        c.w.ue(v);
    }

    let mut out = Vec::with_capacity(payload.len() + 16);
    append_escaped(&mut out, &c.w.finish());
    Some(out)
}

/// The access unit with every readable SPS rewritten, or `None` if nothing was changed.
pub fn no_reorder(data: &[u8]) -> Option<Vec<u8>> {
    const SPS: u8 = 7;
    // (start code, payload) offsets of the NAL units.
    let mut nals = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            nals.push((if i > 0 && data[i - 1] == 0 { i - 1 } else { i }, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let is_sps = |p: usize| data.get(p).is_some_and(|b| b & 0x1F == SPS);
    if !nals.iter().any(|&(_, p)| is_sps(p)) {
        return None;
    }

    let mut out = Vec::with_capacity(data.len() + 16);
    out.extend_from_slice(&data[..nals[0].0]);
    let mut changed = false;
    for (k, &(start, payload)) in nals.iter().enumerate() {
        let end = nals.get(k + 1).map_or(data.len(), |n| n.0).max(payload);
        out.extend_from_slice(&data[start..payload]);
        if payload < end
            && is_sps(payload)
            && let Some(sps) = rewrite_sps(&data[payload + 1..end])
        {
            out.push(data[payload]);
            out.extend_from_slice(&sps);
            changed = true;
        } else {
            out.extend_from_slice(&data[payload..end]);
        }
    }
    changed.then_some(out)
}
