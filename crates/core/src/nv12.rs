//! Copying decoded NV12 pictures: mirroring and full to limited range.

/// A decoded picture; `y` and `uv` may have padding at the end of every row.
#[derive(Clone, Copy)]
pub struct Picture<'a> {
    pub y: &'a [u8],
    pub y_pitch: usize,
    pub uv: &'a [u8],
    pub uv_pitch: usize,
    /// Even numbers.
    pub width: usize,
    pub height: usize,
    pub full_range: bool,
}

/// Bytes of a tightly packed NV12 picture.
pub const fn size(width: usize, height: usize) -> usize {
    width * height * 3 / 2
}

static LUMA: [u8; 256] = lut(16, 0, 219, 127);
static CHROMA: [u8; 256] = lut(128, 128, 224, 0);

const fn lut(base: i32, center: i32, range: i32, round: i32) -> [u8; 256] {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = (base + ((i as i32 - center) * range + round) / 255) as u8;
        i += 1;
    }
    t
}

impl Picture<'_> {
    /// Whether the planes are as long as the size and pitches say.
    pub fn is_complete(&self) -> bool {
        let fits = |plane: &[u8], pitch: usize, rows: usize| {
            pitch >= self.width && rows > 0 && plane.len() >= pitch * (rows - 1) + self.width
        };
        self.width >= 2
            && self.width.is_multiple_of(2)
            && self.height.is_multiple_of(2)
            && fits(self.y, self.y_pitch, self.height)
            && fits(self.uv, self.uv_pitch, self.height / 2)
    }

    /// Writes the picture tightly packed and in limited range to `dst`.
    ///
    /// Panics unless it [`is_complete`](Self::is_complete) and `dst` holds [`size`] bytes.
    pub fn copy_to(&self, dst: &mut [u8], flip_h: bool, flip_v: bool) {
        let (dst_y, dst_uv) =
            dst[..size(self.width, self.height)].split_at_mut(self.width * self.height);
        let row = |plane: &'_ [u8], pitch: usize, rows: usize, i: usize| {
            let start = if flip_v { rows - 1 - i } else { i } * pitch;
            start..(start + self.width).min(plane.len())
        };
        for (i, d) in dst_y.chunks_exact_mut(self.width).enumerate() {
            let s = &self.y[row(self.y, self.y_pitch, self.height, i)];
            if flip_h {
                d.iter_mut().zip(s.iter().rev()).for_each(|(d, s)| *d = *s);
            } else {
                d.copy_from_slice(s);
            }
            if self.full_range {
                d.iter_mut().for_each(|b| *b = LUMA[*b as usize]);
            }
        }
        for (i, d) in dst_uv.chunks_exact_mut(self.width).enumerate() {
            let s = &self.uv[row(self.uv, self.uv_pitch, self.height / 2, i)];
            if flip_h {
                d.as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(s.as_chunks::<2>().0.iter().rev())
                    .for_each(|(d, s)| *d = *s);
            } else {
                d.copy_from_slice(s);
            }
            if self.full_range {
                d.iter_mut().for_each(|b| *b = CHROMA[*b as usize]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIC: Picture = Picture {
        y: &[1, 2, 3, 4, 0, 5, 6, 7, 8],
        y_pitch: 5,
        uv: &[10, 11, 12, 13],
        uv_pitch: 9,
        width: 4,
        height: 2,
        full_range: false,
    };

    fn copy(p: Picture, h: bool, v: bool) -> Vec<u8> {
        assert!(p.is_complete());
        let mut d = vec![0; size(p.width, p.height)];
        p.copy_to(&mut d, h, v);
        d
    }

    #[test]
    fn flips() {
        assert_eq!(
            copy(PIC, false, false),
            [1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 12, 13]
        );
        assert_eq!(
            copy(PIC, true, false),
            [4, 3, 2, 1, 8, 7, 6, 5, 12, 13, 10, 11]
        );
        assert_eq!(
            copy(PIC, false, true),
            [5, 6, 7, 8, 1, 2, 3, 4, 10, 11, 12, 13]
        );
    }

    #[test]
    fn full_range_ends() {
        let p = Picture {
            y: &[0, 255, 0, 255],
            y_pitch: 2,
            uv: &[0, 255],
            uv_pitch: 2,
            width: 2,
            full_range: true,
            ..PIC
        };
        assert_eq!(copy(p, false, false), [16, 235, 16, 235, 16, 239]);
    }

    #[test]
    fn short_planes_are_refused() {
        assert!(
            !Picture {
                y: &PIC.y[..8],
                ..PIC
            }
            .is_complete()
        );
        assert!(!Picture { width: 0, ..PIC }.is_complete());
        assert!(!Picture { uv: &[], ..PIC }.is_complete());
    }
}
