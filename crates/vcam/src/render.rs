//! Reads the pictures PhoneCam.exe publishes and renders them in the size and
//! format the camera client negotiated.

use phonecam_core::nv12;
use phonecam_shm::{AppState, Channel, ticks};
use std::ffi::c_void;
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::core::w;

pub struct FrameReader {
    camera: usize,
    channel: Option<Channel>,
    last_open_try: Option<i64>,
    seen: i64,
    /// Copy of the shared picture.
    picture: Vec<u8>,
    /// NV12 on its way to YUY2.
    scratch: Vec<u8>,
    columns: Vec<(usize, usize, i32)>,
    /// Luma plane, chroma is neutral.
    placeholder: Vec<u8>,
    placeholder_key: Option<(usize, usize, AppState)>,
}

impl FrameReader {
    pub fn new(camera: usize) -> Self {
        Self {
            camera,
            channel: None,
            last_open_try: None,
            seen: 0,
            picture: Vec::new(),
            scratch: Vec::new(),
            columns: Vec::new(),
            placeholder: Vec::new(),
            placeholder_key: None,
        }
    }

    fn open(&mut self) -> Option<&Channel> {
        if self.channel.is_none() && self.last_open_try.is_none_or(|t| ticks() - t >= 500) {
            self.last_open_try = Some(ticks());
            self.channel = Channel::open(self.camera).ok();
            self.seen = self.channel.as_ref().map_or(0, Channel::frame_count);
        }
        self.channel.as_ref()
    }

    /// True once a picture newer than the last rendered one is there.
    pub fn wait_for_new_frame(&mut self, timeout_ms: u32) -> bool {
        let deadline = ticks() + i64::from(timeout_ms);
        loop {
            let seen = self.seen;
            if self
                .open()
                .is_some_and(|c| c.frame_count() != seen && c.is_live())
            {
                return true;
            }
            let left = deadline - ticks();
            if left <= 0 {
                return false;
            }
            let wait = left.min(20) as u32;
            match &self.channel {
                Some(channel) => channel.wait(wait),
                None => std::thread::sleep(std::time::Duration::from_millis(wait.into())),
            }
        }
    }

    /// Marks the newest picture as used without rendering it.
    pub fn skip_current(&mut self) {
        if let Some(channel) = &self.channel {
            self.seen = channel.frame_count();
        }
    }

    /// Size and frame rate of the phone's picture, if there has been one.
    pub fn source_format(&mut self) -> Option<(usize, usize, u32)> {
        self.open()?
            .source_format()
            .filter(|&(w, h, _)| w >= 64 && h >= 64)
    }

    pub fn source_fps(&mut self) -> u32 {
        self.open().map_or(0, Channel::source_fps)
    }

    /// Fills `dst` with `rows` rows of `pitch` bytes (the last one may end with
    /// its last pixel). `width` and `height` are even, `dst` comes from [`plane_len`].
    pub fn render(
        &mut self,
        dst: &mut [u8],
        pitch: usize,
        width: usize,
        height: usize,
        yuy2: bool,
    ) {
        if !yuy2 {
            self.render_nv12(dst, pitch, width, height);
            return;
        }
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.resize(nv12::size(width, height), 0);
        self.render_nv12(&mut scratch, width, width, height);
        nv12_to_yuy2(&scratch, width, height, dst, pitch);
        self.scratch = scratch;
    }

    fn render_nv12(&mut self, dst: &mut [u8], pitch: usize, width: usize, height: usize) {
        self.open();
        if let Some(channel) = &self.channel {
            channel.set_client(width as u32, height as u32);
            let count = channel.frame_count();
            if channel.is_live() {
                self.seen = count;
                if let Some((sw, sh)) = channel.read(&mut self.picture) {
                    scale_nv12(
                        &self.picture,
                        sw,
                        sh,
                        dst,
                        pitch,
                        width,
                        height,
                        &mut self.columns,
                    );
                    return;
                }
            }
        }
        self.fill_placeholder(dst, pitch, width, height);
    }

    fn fill_placeholder(&mut self, dst: &mut [u8], pitch: usize, width: usize, height: usize) {
        let state = self
            .channel
            .as_ref()
            .map_or(AppState::NotRunning, Channel::app_state);
        let key = Some((width, height, state));
        if self.placeholder_key != key {
            self.placeholder = build_placeholder(width, height, state);
            self.placeholder_key = key;
        }
        let (luma, chroma) = dst.split_at_mut(pitch * height);
        for (d, s) in luma
            .chunks_mut(pitch)
            .zip(self.placeholder.chunks_exact(width))
        {
            d[..width].copy_from_slice(s);
        }
        for d in chroma.chunks_mut(pitch).take(height / 2) {
            d[..width].fill(128);
        }
    }
}

/// Bytes a locked 2D buffer must offer at its first row for `rows` rows of
/// `row` bytes, or None if what Media Foundation reported does not hold them.
pub fn plane_len(
    offset: isize,
    length: usize,
    pitch: i32,
    row: usize,
    rows: usize,
) -> Option<usize> {
    let offset = usize::try_from(offset).ok()?;
    let pitch = usize::try_from(pitch)
        .ok()
        .filter(|&p| p >= row && row > 0)?;
    let needed = pitch.checked_mul(rows.checked_sub(1)?)?.checked_add(row)?;
    (offset.checked_add(needed)? <= length).then_some(needed)
}

/// Dark card with a message, drawn with GDI and kept as luma.
fn build_placeholder(width: usize, height: usize, state: AppState) -> Vec<u8> {
    let mut luma = vec![20; width * height];
    let (w, h) = (width as i32, height as i32);
    // Not running: both languages, the language setting is unknown.
    let (line1, line2) = match state {
        AppState::NotRunning => (
            "A PhoneCam program nem fut ezen a gépen",
            "PhoneCam is not running on this PC",
        ),
        AppState::Waiting { english: false } => (
            "Várakozás a telefonra…",
            "Indítsd el a PhoneCam appot a telefonon",
        ),
        AppState::Waiting { english: true } => (
            "Waiting for the phone…",
            "Start the PhoneCam app on your phone",
        ),
    };
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let rgb = |r: u32, g: u32, b: u32| COLORREF(r | g << 8 | b << 16);
    let rows = |from: i32, to: i32| RECT {
        left: 0,
        top: h * from / 100,
        right: w,
        bottom: h * to / 100,
    };

    // SAFETY: every object is created here, used while selected into `dc` and
    // deleted after it is selected out; `bits` holds `width * height` BGRA
    // pixels for as long as the bitmap lives.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return luma;
        }
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        let Some(bitmap) = bitmap.ok().filter(|_| !bits.is_null()) else {
            _ = DeleteDC(dc);
            return luma;
        };
        let old_bitmap = SelectObject(dc, bitmap.into());
        let background = CreateSolidBrush(rgb(17, 19, 24));
        FillRect(
            dc,
            &RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            background,
        );
        _ = DeleteObject(background.into());
        SetBkMode(dc, TRANSPARENT);

        let font = |size: i32, weight: FONT_WEIGHT| {
            CreateFontW(
                -size,
                0,
                0,
                0,
                weight.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                0,
                w!("Segoe UI"),
            )
        };
        let big = font(h / 9, FW_SEMIBOLD);
        let small = font(h / 26, FW_NORMAL);
        let draw = |text: &str, color: COLORREF, mut rect: RECT| {
            let mut text: Vec<u16> = text.encode_utf16().collect();
            SetTextColor(dc, color);
            DrawTextW(
                dc,
                &mut text,
                &mut rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        };
        let old_font = SelectObject(dc, big.into());
        draw("PhoneCam", rgb(235, 238, 242), rows(30, 48));
        SelectObject(dc, small.into());
        draw(line1, rgb(200, 204, 210), rows(52, 59));
        draw(line2, rgb(130, 136, 145), rows(60, 67));
        _ = GdiFlush();

        let pixels = std::slice::from_raw_parts(bits.cast::<u8>(), width * height * 4);
        for (l, px) in luma.iter_mut().zip(pixels.as_chunks::<4>().0) {
            let (b, g, r) = (u32::from(px[0]), u32::from(px[1]), u32::from(px[2]));
            *l = (16 + ((66 * r + 129 * g + 25 * b + 128) >> 8)) as u8;
        }

        SelectObject(dc, old_font);
        SelectObject(dc, old_bitmap);
        _ = DeleteObject(big.into());
        _ = DeleteObject(small.into());
        _ = DeleteObject(bitmap.into());
        _ = DeleteDC(dc);
    }
    luma
}

fn nv12_to_yuy2(src: &[u8], width: usize, height: usize, dst: &mut [u8], pitch: usize) {
    let (luma, chroma) = src.split_at(width * height);
    for (y, (row, d)) in luma
        .chunks_exact(width)
        .zip(dst.chunks_mut(pitch))
        .enumerate()
    {
        let uv = &chroma[y / 2 * width..][..width];
        for ((d, y), uv) in d[..width * 2]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(row.as_chunks::<2>().0)
            .zip(uv.as_chunks::<2>().0)
        {
            *d = [y[0], uv[0], y[1], uv[1]];
        }
    }
}

/// `src` is a packed NV12 picture of `sw` x `sh`; all four sizes are even and at least 2.
#[expect(clippy::too_many_arguments)]
fn scale_nv12(
    src: &[u8],
    sw: usize,
    sh: usize,
    dst: &mut [u8],
    pitch: usize,
    dw: usize,
    dh: usize,
    columns: &mut Vec<(usize, usize, i32)>,
) {
    let (luma, chroma) = src.split_at(sw * sh);
    let (dst_luma, dst_chroma) = dst.split_at_mut(pitch * dh);
    if (sw, sh) == (dw, dh) {
        for (d, s) in dst_luma.chunks_mut(pitch).zip(luma.chunks_exact(sw)) {
            d[..dw].copy_from_slice(s);
        }
        for (d, s) in dst_chroma.chunks_mut(pitch).zip(chroma.chunks_exact(sw)) {
            d[..dw].copy_from_slice(s);
        }
        return;
    }

    // Center-crop the source to the output aspect ratio, then scale.
    let (mut cw, mut ch) = (sw, sh);
    if sw * dh > dw * sh {
        cw = (sh * dw / dh) & !1;
    } else if sw * dh < dw * sh {
        ch = (sw * dh / dw) & !1;
    }
    // A tiny source could crop to nothing (the C++ version then read outside it).
    let (cw, ch) = (cw.max(2), ch.max(2));
    let (cx, cy) = (((sw - cw) / 2) & !1, ((sh - ch) / 2) & !1);

    scale_plane::<1>(
        &luma[cy * sw + cx..],
        sw,
        (cw, ch),
        dst_luma,
        pitch,
        (dw, dh),
        columns,
    );
    scale_plane::<2>(
        &chroma[cy / 2 * sw + cx..],
        sw,
        (cw / 2, ch / 2),
        dst_chroma,
        pitch,
        (dw / 2, dh / 2),
        columns,
    );
}

/// Bilinear scaling of an 8-bit plane; `C` = 2 for interleaved UV.
fn scale_plane<const C: usize>(
    src: &[u8],
    src_pitch: usize,
    (sw, sh): (usize, usize),
    dst: &mut [u8],
    dst_pitch: usize,
    (dw, dh): (usize, usize),
    columns: &mut Vec<(usize, usize, i32)>,
) {
    // The two source samples around an output position and the weight of the second in 1/256.
    let sample = |i: usize, from: usize, to: usize| {
        let pos = ((i as f64 + 0.5) * from as f64 / to as f64 - 0.5).max(0.0);
        let (mut first, mut frac) = (pos as usize, ((pos - (pos as usize) as f64) * 256.0) as i32);
        if first >= from - 1 {
            (first, frac) = (from - 1, 0);
        }
        (first, (first + 1).min(from - 1), frac)
    };
    columns.clear();
    columns.extend((0..dw).map(|x| {
        let (a, b, frac) = sample(x, sw, dw);
        (a * C, b * C, frac)
    }));
    for (y, d) in dst.chunks_mut(dst_pitch).take(dh).enumerate() {
        let (y0, y1, fy) = sample(y, sh, dh);
        let r0 = &src[y0 * src_pitch..][..sw * C];
        let r1 = &src[y1 * src_pitch..][..sw * C];
        for (d, &(a, b, fx)) in d[..dw * C]
            .as_chunks_mut::<C>()
            .0
            .iter_mut()
            .zip(columns.iter())
        {
            for (c, d) in d.iter_mut().enumerate() {
                let top = i32::from(r0[a + c]) * (256 - fx) + i32::from(r0[b + c]) * fx;
                let bottom = i32::from(r1[a + c]) * (256 - fx) + i32::from(r1[b + c]) * fx;
                *d = ((top * (256 - fy) + bottom * fy + 32768) >> 16) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_layout_is_checked() {
        assert_eq!(plane_len(0, 24, 4, 4, 6), Some(24));
        assert_eq!(plane_len(0, 46, 8, 6, 6), Some(46));
        for (offset, length, pitch, row, rows) in [
            (0, 23, 4, 4, 6),
            (1, 24, 4, 4, 6),
            (-1, 99, 4, 4, 6),
            (0, 99, -4, 4, 6),
            (0, 99, 3, 4, 6),
            (0, 99, 4, 0, 6),
            (0, 99, 4, 4, 0),
        ] {
            assert_eq!(plane_len(offset, length, pitch, row, rows), None);
        }
    }

    #[test]
    fn tiny_pictures_and_odd_shapes_stay_inside() {
        let mut columns = Vec::new();
        for (sw, sh) in [(2, 2), (2, 4), (4, 2), (64, 2), (2, 64), (640, 360)] {
            for (dw, dh) in [(2, 2), (64, 36), (36, 64), (2, 36), (36, 2)] {
                let src = vec![7; nv12::size(sw, sh)];
                let pitch = dw + 6;
                let mut dst = vec![0; pitch * (dh * 3 / 2 - 1) + dw];
                scale_nv12(&src, sw, sh, &mut dst, pitch, dw, dh, &mut columns);
                assert!(
                    dst.chunks(pitch).all(|r| r[..dw].iter().all(|&b| b == 7)),
                    "{sw}x{sh} to {dw}x{dh}"
                );
            }
        }
    }
}
