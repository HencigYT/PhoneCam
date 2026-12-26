//! A phone without a phone, for trying the computer's program:
//! `fake_phone 127.0.0.1:47901 "Fake A" clip.h264 60 20` sends the clip in a loop
//! for 20 seconds. The clip needs access unit delimiters and repeated headers:
//! `ffmpeg -f lavfi -i testsrc2=s=1920x1080:r=60 -t 5 -pix_fmt yuv420p -c:v libx264
//! -bf 0 -g 60 -x264-params aud=1:repeat-headers=1 -f h264 clip.h264`

use std::io;
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use phonecam_core::info::{PhoneCamera, PhoneInfo};
use phonecam_core::protocol::{
    Config, Hello, MAX_FROM_PC, key_values, pc, phone, read_message, write_message,
};

fn camera(id: &str, label: &str, resolutions: &[(u32, u32)], fps: &[u32]) -> PhoneCamera {
    PhoneCamera {
        id: id.into(),
        label: label.into(),
        resolutions: resolutions.into(),
        fps: fps.into(),
    }
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, address, name, clip, fps, seconds] = &args[..] else {
        eprintln!("usage: fake_phone <address:port> <name> <clip.h264> <fps> <seconds>");
        return Ok(());
    };
    let number = |text: &str| text.parse::<u32>().map_err(io::Error::other);
    let (fps, seconds) = (number(fps)?, number(seconds)?);
    let clip = std::fs::read(clip)?;
    // Every picture starts with an access unit delimiter.
    let mut starts: Vec<usize> = clip
        .windows(5)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 0, 1, 9])
        .map(|(i, _)| i)
        .collect();
    starts.push(clip.len());
    let frames: Vec<&[u8]> = starts.windows(2).map(|w| &clip[w[0]..w[1]]).collect();
    assert!(!frames.is_empty(), "the clip has no access unit delimiters");

    let clock = Instant::now();
    let now_us = move || clock.elapsed().as_micros() as i64;
    let info = PhoneInfo {
        battery: Some(87),
        charging: true,
        camera: "0".into(),
        width: 1920,
        height: 1080,
        fps,
        has_flash: true,
        zoom_min: 0.6,
        zoom_max: 10.0,
        cameras: vec![
            camera(
                "0",
                "Hátsó #0, 6.3 mm",
                &[(3840, 2160), (1920, 1080), (1280, 720)],
                &[60, 30],
            ),
            camera("1", "Előlapi #1", &[(1920, 1080)], &[30]),
        ],
        ..PhoneInfo::default()
    };

    let mut stream = TcpStream::connect(address)?;
    stream.set_nodelay(true)?;
    Hello {
        name: name.clone(),
        usb: false,
    }
    .write(&mut stream)?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let send = |kind, parts: &[&[u8]]| write_message(&mut *writer.lock().unwrap(), kind, parts);
    let config = Config {
        codec: 0,
        width: 1920,
        height: 1080,
        fps,
        bitrate: 20_000_000,
        rotation: 0,
        realtime_clock: true,
    };
    send(phone::CONFIG, &[&config.encode()])?;
    send(phone::INFO, &[info.to_text().as_bytes()])?;

    let answers = writer.clone();
    thread::spawn(move || -> io::Result<()> {
        let mut info = info;
        let mut data = Vec::new();
        loop {
            match read_message(&mut stream, &mut data, MAX_FROM_PC)? {
                pc::PING => {
                    let now = now_us().to_be_bytes();
                    write_message(&mut *answers.lock().unwrap(), phone::PONG, &[&data, &now])?;
                }
                pc::CAPS => println!("computer: {}", String::from_utf8_lossy(&data[1..])),
                pc::SET => {
                    let text = String::from_utf8_lossy(&data).into_owned();
                    for (key, value) in key_values(&text) {
                        println!("set {key}={value}");
                        match key {
                            "camera" => info.camera = value.into(),
                            "torch" => info.torch = value == "1",
                            "stab" => info.stabilization = value == "1",
                            "zoom" => info.zoom = value.parse().unwrap_or(1.0),
                            _ => {}
                        }
                    }
                    write_message(
                        &mut *answers.lock().unwrap(),
                        phone::INFO,
                        &[info.to_text().as_bytes()],
                    )?;
                }
                other => println!("message {other}"),
            }
        }
    });

    for (i, frame) in frames
        .iter()
        .cycle()
        .take((seconds * fps) as usize)
        .enumerate()
    {
        let due = Duration::from_secs_f64(i as f64 / f64::from(fps));
        thread::sleep(due.saturating_sub(clock.elapsed()));
        // SPS, the first part of a key frame, has type 7.
        let key = frame
            .windows(4)
            .any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1F == 7);
        send(
            phone::FRAME,
            &[&[u8::from(key)], &now_us().to_be_bytes(), frame],
        )?;
    }
    println!("sent");
    Ok(())
}
