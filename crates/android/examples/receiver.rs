//! A stand-in for the PC app, for trying the phone app on an emulator or over USB:
//! `adb reverse tcp:47801 tcp:47801`, then
//! `cargo run -p phonecam-android --example receiver -- OUT SECONDS [AT:key=value]...`
//! Every CONFIG starts a new file OUT.N.h264 (or .h265); `AT:key=value` sends a SET line
//! AT seconds after the start.

use phonecam_core::protocol::{self, Config, Hello, be_i64, pc, phone};
use std::fs::File;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Count {
    frames: u32,
    keys: u32,
    bytes: u64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let out = args
        .next()
        .ok_or("usage: receiver OUT SECONDS [AT:key=value]...")?;
    let seconds: u64 = args.next().ok_or("how many seconds?")?.parse()?;
    let sets: Vec<(u64, String)> = args
        .filter_map(|a| {
            a.split_once(':')
                .and_then(|(at, line)| Some((at.parse().ok()?, line.to_string())))
        })
        .collect();

    // Loopback only: adb reverse ends here, and the firewall stays out of it.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, protocol::STREAM_PORT))?;
    let started = Instant::now();
    let phone: Arc<Mutex<Option<TcpStream>>> = Arc::default();

    let sender = phone.clone();
    thread::spawn(move || {
        let mut sets = sets;
        for tick in 0..seconds * 10 {
            thread::sleep(Duration::from_millis(100));
            let mut stream = sender.lock().unwrap();
            let Some(stream) = stream.as_mut() else {
                continue;
            };
            sets.retain(|(at, line)| {
                let due = started.elapsed().as_secs() >= *at;
                if due {
                    println!("[{:5.1}] SET {line}", started.elapsed().as_secs_f32());
                    _ = protocol::write_message(stream, pc::SET, &[line.as_bytes()]);
                }
                !due
            });
            if tick % 50 == 0 {
                let now = started.elapsed().as_micros() as i64;
                _ = protocol::write_message(stream, pc::PING, &[&now.to_be_bytes()]);
            }
        }
        println!("done");
        std::process::exit(0);
    });

    let mut files = 0;
    for stream in listener.incoming() {
        let mut stream = stream?;
        // The port check of adb or a probe: not a phone.
        let Ok(hello) = Hello::read(&mut stream) else {
            continue;
        };
        let at = || started.elapsed().as_secs_f32();
        println!("[{:5.1}] phone \"{}\" usb={}", at(), hello.name, hello.usb);
        protocol::write_message(&mut stream, pc::CAPS, &[&[3], b"receiver"])?;
        *phone.lock().unwrap() = Some(stream.try_clone()?);

        let mut buf = Vec::new();
        let mut file: Option<File> = None;
        let mut count = Count::default();
        let mut report = Instant::now();
        while let Ok(kind) = protocol::read_message(&mut stream, &mut buf, protocol::MAX_FROM_PHONE)
        {
            match kind {
                phone::CONFIG => {
                    let Some(config) = Config::parse(&buf) else {
                        println!("BAD CONFIG");
                        break;
                    };
                    files += 1;
                    let kind = if config.codec == protocol::CODEC_HEVC {
                        "h265"
                    } else {
                        "h264"
                    };
                    let name = format!("{out}.{files}.{kind}");
                    println!("[{:5.1}] CONFIG {config:?} -> {name}", at());
                    file = Some(File::create(name)?);
                    count = Count::default();
                }
                phone::FRAME if buf.len() > 9 => {
                    let Some(file) = &mut file else {
                        println!("BAD: a frame before any CONFIG");
                        continue;
                    };
                    if count.frames == 0 {
                        println!("[{:5.1}] first frame, key={}", at(), buf[0] & 1);
                    }
                    count.frames += 1;
                    count.keys += u32::from(buf[0] & 1);
                    count.bytes += buf.len() as u64 - 9;
                    file.write_all(&buf[9..])?;
                    if report.elapsed() >= Duration::from_secs(5) {
                        report = Instant::now();
                        println!(
                            "[{:5.1}] {} frames, {} key, {} bytes",
                            at(),
                            count.frames,
                            count.keys,
                            count.bytes
                        );
                    }
                }
                phone::INFO => println!("[{:5.1}] INFO\n{}", at(), String::from_utf8_lossy(&buf)),
                phone::ORIENT => println!("[{:5.1}] ORIENT {:?}", at(), protocol::be_u16(&buf)),
                phone::PONG => {
                    if let Some(sent) = be_i64(&buf) {
                        let trip = started.elapsed().as_micros() as i64 - sent;
                        println!(
                            "[{:5.1}] PONG after {} ms, {} frames so far",
                            at(),
                            trip / 1000,
                            count.frames
                        );
                    }
                }
                other => println!("[{:5.1}] unknown message {other}", at()),
            }
        }
        *phone.lock().unwrap() = None;
        println!(
            "[{:5.1}] disconnected: {} frames, {} key",
            at(),
            count.frames,
            count.keys
        );
    }
    Ok(())
}
