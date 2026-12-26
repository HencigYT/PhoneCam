//! Wire protocol (big endian). The phone connects to the PC over TCP.
//! Every message after the hello is `type u8, length u32, payload`.

use std::io::{self, Read, Write};

/// UDP beacons, PC to phone.
pub const DISCOVERY_PORT: u16 = 47800;
/// TCP stream, phone to PC.
pub const STREAM_PORT: u16 = 47801;
/// Used by the self tests, away from real phones.
pub const TEST_STREAM_PORT: u16 = 47901;

const MAGIC: u32 = 0x5043_414D; // "PCAM"
const VERSION: u16 = 1;

/// Largest video frame the PC accepts from a phone.
pub const MAX_FROM_PHONE: usize = 8 << 20;
/// Largest payload of every other message from a phone.
const MAX_SMALL: usize = 64 << 10;
/// Largest name in a hello, in bytes; the 1.x apps did not cut theirs.
const MAX_NAME: usize = 1024;
/// Largest payload the phone accepts from the PC.
pub const MAX_FROM_PC: usize = 1 << 20;

/// Message types, phone to PC.
pub mod phone {
    pub const CONFIG: u8 = 1;
    /// flags u8 (1 = key frame), ptsUs i64, data
    pub const FRAME: u8 = 2;
    /// pcTimeUs i64, phoneTimeUs i64
    pub const PONG: u8 = 3;
    /// rotation u16
    pub const ORIENT: u8 = 4;
    /// See [`crate::info::PhoneInfo`].
    pub const INFO: u8 = 5;
}

/// Message types, PC to phone.
pub mod pc {
    pub const REQUEST_KEY: u8 = 1;
    /// pcTimeUs i64
    pub const PING: u8 = 2;
    /// codec mask u8 (1 = H.264, 2 = H.265), PC name UTF-8
    pub const CAPS: u8 = 3;
    /// UTF-8 "key=value" lines: camera, width, height, fps, codec, bitrate, stab, torch, zoom
    pub const SET: u8 = 4;
}

pub const CODEC_H264: u8 = 0;
pub const CODEC_HEVC: u8 = 1;

fn bad(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// The first thing the phone sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub name: String,
    pub usb: bool,
}

impl Hello {
    pub fn write(&self, w: &mut impl Write) -> io::Result<()> {
        let mut len = self.name.len().min(200);
        while !self.name.is_char_boundary(len) {
            len -= 1;
        }
        let mut b = Vec::with_capacity(len + 9);
        b.extend(MAGIC.to_be_bytes());
        b.extend(VERSION.to_be_bytes());
        b.extend((len as u16).to_be_bytes());
        b.extend(&self.name.as_bytes()[..len]);
        b.push(self.usb as u8);
        w.write_all(&b)
    }

    pub fn read(r: &mut impl Read) -> io::Result<Self> {
        let mut head = [0; 8];
        r.read_exact(&mut head)?;
        if head[..4] != MAGIC.to_be_bytes() {
            return Err(bad("not a PhoneCam phone"));
        }
        let len = usize::from(u16::from_be_bytes([head[6], head[7]]));
        if len > MAX_NAME {
            return Err(bad("name too long"));
        }
        let mut name = vec![0; len];
        r.read_exact(&mut name)?;
        let mut usb = [0];
        r.read_exact(&mut usb)?;
        Ok(Self {
            // It is shown in the window and saved with the settings.
            name: String::from_utf8_lossy(&name)
                .chars()
                .filter(|c| !c.is_control())
                .take(100)
                .collect(),
            usb: usb[0] == 1,
        })
    }
}

/// Parameters of the video stream; a new one resets the decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Config {
    pub codec: u8,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    /// Rotation the PC has to apply (0 or 180).
    pub rotation: u16,
    pub realtime_clock: bool,
}

impl Config {
    pub fn encode(&self) -> [u8; 20] {
        let mut b = [0; 20];
        b[0] = self.codec;
        b[1..5].copy_from_slice(&self.width.to_be_bytes());
        b[5..9].copy_from_slice(&self.height.to_be_bytes());
        b[9..13].copy_from_slice(&self.fps.to_be_bytes());
        b[13..17].copy_from_slice(&self.bitrate.to_be_bytes());
        b[17..19].copy_from_slice(&self.rotation.to_be_bytes());
        b[19] = self.realtime_clock as u8;
        b
    }

    /// `None` when it is too short or no phone could have sent these numbers.
    pub fn parse(p: &[u8]) -> Option<Self> {
        let u32_at = |i: usize| Some(u32::from_be_bytes(p.get(i..i + 4)?.try_into().ok()?));
        let c = Self {
            codec: *p.first()?,
            width: u32_at(1)?,
            height: u32_at(5)?,
            fps: u32_at(9)?,
            bitrate: u32_at(13)?,
            rotation: be_u16(p.get(17..)?)?,
            realtime_clock: *p.get(19)? != 0,
        };
        let sane = c.codec <= CODEC_HEVC
            && (16..=8192).contains(&c.width)
            && (16..=8192).contains(&c.height)
            && (1..=960).contains(&c.fps);
        sane.then_some(c)
    }
}

pub fn be_u16(p: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(p.get(..2)?.try_into().ok()?))
}

pub fn be_i64(p: &[u8]) -> Option<i64> {
    Some(i64::from_be_bytes(p.get(..8)?.try_into().ok()?))
}

/// Writes one message; `parts` are sent back to back as the payload.
pub fn write_message(w: &mut impl Write, kind: u8, parts: &[&[u8]]) -> io::Result<()> {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    let mut head = [kind, 0, 0, 0, 0];
    head[1..].copy_from_slice(
        &u32::try_from(len)
            .map_err(|_| bad("message too long"))?
            .to_be_bytes(),
    );
    w.write_all(&head)?;
    for p in parts {
        w.write_all(p)?;
    }
    w.flush()
}

/// Reads one message from a phone, like [`read_message`]. Anyone on the network
/// can connect, so only frames may be large.
pub fn read_from_phone(r: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<u8> {
    read_limited(r, buf, |kind| match kind {
        phone::FRAME => MAX_FROM_PHONE,
        _ => MAX_SMALL,
    })
}

/// Reads one message into `buf` (resized to the payload) and returns its type.
pub fn read_message(r: &mut impl Read, buf: &mut Vec<u8>, max: usize) -> io::Result<u8> {
    read_limited(r, buf, |_| max)
}

fn read_limited(r: &mut impl Read, buf: &mut Vec<u8>, max: impl Fn(u8) -> usize) -> io::Result<u8> {
    let mut head = [0; 5];
    r.read_exact(&mut head)?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > max(head[0]) {
        return Err(bad("message too long"));
    }
    buf.resize(len, 0);
    r.read_exact(buf)?;
    Ok(head[0])
}

/// The text the PC broadcasts so phones can find it.
pub fn beacon(port: u16, pc_name: &str) -> String {
    format!("PHONECAM1 {port} {pc_name}")
}

/// Port and PC name from a beacon.
pub fn parse_beacon(text: &str) -> Option<(u16, &str)> {
    let rest = text.strip_prefix("PHONECAM1 ")?;
    let (port, name) = rest.split_once(' ').unwrap_or((rest, ""));
    Some((port.parse().ok()?, name))
}

/// The "key=value" lines of SET and INFO messages.
pub fn key_values(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines().filter_map(|l| l.split_once('='))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_round_trip_and_layout() {
        let h = Hello {
            name: "Teszt telefon é".into(),
            usb: true,
        };
        let mut b = Vec::new();
        h.write(&mut b).unwrap();
        assert_eq!(&b[..8], [0x50, 0x43, 0x41, 0x4D, 0, 1, 0, 16]);
        assert_eq!(Hello::read(&mut &b[..]).unwrap(), h);
        b[0] = 0;
        assert!(Hello::read(&mut &b[..]).is_err());
    }

    #[test]
    fn long_name_is_cut_at_a_character() {
        let mut b = Vec::new();
        Hello {
            name: format!("a{}", "é".repeat(200)),
            usb: false,
        }
        .write(&mut b)
        .unwrap();
        assert_eq!(Hello::read(&mut &b[..]).unwrap().name.len(), 199);
    }

    #[test]
    fn hostile_names_and_sizes() {
        let hello = |name: &[u8]| {
            let mut b = [&MAGIC.to_be_bytes()[..], &[0, 1]].concat();
            b.extend((name.len() as u16).to_be_bytes());
            b.extend(name);
            b.push(0);
            Hello::read(&mut &b[..])
        };
        assert_eq!(hello(b"a\0b\nc").unwrap().name, "abc");
        assert!(hello(&[b'a'; 1025]).is_err());

        let large = |kind| {
            let mut b = vec![kind];
            b.extend((MAX_SMALL as u32 + 1).to_be_bytes());
            b.resize(5 + MAX_SMALL + 1, 0);
            read_from_phone(&mut &b[..], &mut Vec::new()).is_ok()
        };
        assert!(large(phone::FRAME));
        assert!(!large(phone::INFO));
    }

    #[test]
    fn config_round_trip_and_limits() {
        let c = Config {
            codec: 1,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 20_000_000,
            rotation: 180,
            realtime_clock: true,
        };
        let b = c.encode();
        assert_eq!(&b[..5], [1, 0, 0, 7, 128]);
        assert_eq!(Config::parse(&b), Some(c));
        assert_eq!(Config::parse(&b[..19]), None);
        assert_eq!(Config::parse(&Config { width: 0, ..c }.encode()), None);
        assert_eq!(
            Config::parse(
                &Config {
                    height: 1 << 30,
                    ..c
                }
                .encode()
            ),
            None
        );
        assert_eq!(Config::parse(&Config { codec: 9, ..c }.encode()), None);
    }

    #[test]
    fn messages() {
        let mut b = Vec::new();
        write_message(&mut b, phone::FRAME, &[&[1], &[2, 3]]).unwrap();
        assert_eq!(b, [2, 0, 0, 0, 3, 1, 2, 3]);
        let mut p = Vec::new();
        assert_eq!(read_message(&mut &b[..], &mut p, 3).unwrap(), phone::FRAME);
        assert_eq!(p, [1, 2, 3]);
        assert!(read_message(&mut &b[..], &mut p, 2).is_err());
        assert!(read_message(&mut &b[..6], &mut p, 3).is_err());
    }

    #[test]
    fn beacons() {
        assert_eq!(
            parse_beacon(&beacon(47801, "DESKTOP 1")),
            Some((47801, "DESKTOP 1"))
        );
        assert_eq!(parse_beacon("PHONECAM1 47801"), Some((47801, "")));
        assert_eq!(parse_beacon("PHONECAM1 x y"), None);
        assert_eq!(parse_beacon("OTHER 1 y"), None);
    }
}
