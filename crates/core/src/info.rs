//! What the phone reports about itself, so the PC can show and change its settings.

use crate::protocol::key_values;
use std::fmt::Write;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PhoneCamera {
    pub id: String,
    pub label: String,
    pub resolutions: Vec<(u32, u32)>,
    pub fps: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PhoneInfo {
    /// Percent; `None` when the phone did not say.
    pub battery: Option<u8>,
    pub charging: bool,
    /// Id of the camera in use.
    pub camera: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: u8,
    /// Mbit/s, 0 = automatic.
    pub bitrate: u32,
    pub stabilization: bool,
    pub torch: bool,
    pub has_flash: bool,
    pub zoom: f32,
    pub zoom_min: f32,
    pub zoom_max: f32,
    pub cameras: Vec<PhoneCamera>,
}

impl Default for PhoneInfo {
    fn default() -> Self {
        Self {
            battery: None,
            charging: false,
            camera: String::new(),
            width: 0,
            height: 0,
            fps: 0,
            codec: 0,
            bitrate: 0,
            stabilization: false,
            torch: false,
            has_flash: false,
            zoom: 1.0,
            zoom_min: 1.0,
            zoom_max: 1.0,
            cameras: Vec::new(),
        }
    }
}

fn set<T: std::str::FromStr>(field: &mut T, value: &str) {
    if let Ok(v) = value.trim().parse() {
        *field = v;
    }
}

fn set_zoom(field: &mut f32, value: &str) {
    if let Ok(v) = value.trim().parse::<f32>()
        && v.is_finite()
        && v > 0.0
    {
        *field = v;
    }
}

impl PhoneInfo {
    /// Unknown keys and unreadable values are skipped, so newer phones still work.
    pub fn parse(text: &str) -> Self {
        let mut i = Self::default();
        for (key, value) in key_values(text) {
            match key {
                "battery" => i.battery = value.trim().parse().ok(),
                "charging" => i.charging = value.trim() == "1",
                "camera" => i.camera = value.into(),
                "width" => set(&mut i.width, value),
                "height" => set(&mut i.height, value),
                "fps" => set(&mut i.fps, value),
                "codec" => set(&mut i.codec, value),
                "bitrate" => set(&mut i.bitrate, value),
                "stab" => i.stabilization = value.trim() == "1",
                "torch" => i.torch = value.trim() == "1",
                "flash" => i.has_flash = value.trim() == "1",
                "zoom" => set_zoom(&mut i.zoom, value),
                "zoommin" => set_zoom(&mut i.zoom_min, value),
                "zoommax" => set_zoom(&mut i.zoom_max, value),
                "cam" => i.cameras.extend(PhoneCamera::parse(value)),
                _ => {}
            }
        }
        i
    }

    pub fn to_text(&self) -> String {
        let mut s = String::new();
        if let Some(b) = self.battery {
            _ = writeln!(s, "battery={b}");
        }
        _ = write!(
            s,
            "charging={}\ncamera={}\nwidth={}\nheight={}\nfps={}\ncodec={}\nbitrate={}\nstab={}\ntorch={}\nflash={}\nzoom={:.2}\nzoommin={:.2}\nzoommax={:.2}\n",
            self.charging as u8,
            self.camera,
            self.width,
            self.height,
            self.fps,
            self.codec,
            self.bitrate,
            self.stabilization as u8,
            self.torch as u8,
            self.has_flash as u8,
            self.zoom,
            self.zoom_min,
            self.zoom_max,
        );
        for c in &self.cameras {
            let sizes: Vec<_> = c
                .resolutions
                .iter()
                .map(|(w, h)| format!("{w}x{h}"))
                .collect();
            let fps: Vec<_> = c.fps.iter().map(u32::to_string).collect();
            let label = c.label.replace(['|', '\n', '\r'], "/");
            _ = writeln!(
                s,
                "cam={}|{label}|{}|{}",
                c.id,
                sizes.join(","),
                fps.join(",")
            );
        }
        s
    }

    pub fn current_camera(&self) -> Option<&PhoneCamera> {
        self.cameras
            .iter()
            .find(|c| c.id == self.camera)
            .or(self.cameras.first())
    }
}

impl PhoneCamera {
    fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split('|');
        let (id, label, sizes, fps) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        Some(Self {
            id: id.into(),
            label: label.into(),
            resolutions: sizes
                .split(',')
                .filter_map(|s| {
                    let (w, h) = s.split_once('x')?;
                    Some((w.parse().ok()?, h.parse().ok()?))
                })
                .collect(),
            fps: fps
                .split(',')
                .filter_map(|f| f.parse().ok())
                .filter(|f| *f > 0)
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let info = PhoneInfo {
            battery: Some(81),
            charging: true,
            camera: "0".into(),
            width: 1920,
            height: 1080,
            fps: 60,
            codec: 1,
            bitrate: 20,
            has_flash: true,
            zoom: 1.5,
            zoom_min: 0.5,
            zoom_max: 10.0,
            cameras: vec![PhoneCamera {
                id: "0".into(),
                label: "Hátlapi (széles)".into(),
                resolutions: vec![(3840, 2160), (1920, 1080)],
                fps: vec![60, 30],
            }],
            ..Default::default()
        };
        assert_eq!(PhoneInfo::parse(&info.to_text()), info);
    }

    #[test]
    fn broken_lines_are_skipped() {
        let i = PhoneInfo::parse(
            "battery=x\nnonsense\nzoom=NaN\nzoommax=-1\ncam=0|a|b\ncam=1|Front|1280x720,x,9x|30,,0\nnew=1",
        );
        assert_eq!((i.battery, i.zoom, i.zoom_max), (None, 1.0, 1.0));
        assert_eq!(i.cameras.len(), 1);
        assert_eq!(
            (
                i.cameras[0].resolutions.as_slice(),
                i.cameras[0].fps.as_slice()
            ),
            (&[(1280, 720)][..], &[30][..])
        );
        assert_eq!(i.current_camera().unwrap().id, "1");
    }
}
