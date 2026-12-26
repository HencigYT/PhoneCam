//! Receives the phones: UDP beacons advertise the PC, every phone connects over
//! TCP (Wi-Fi, or USB through `adb reverse`) and sends its picture and reports.

use std::collections::VecDeque;
use std::io::{self, BufReader, Read};
use std::net::{IpAddr, Ipv4Addr, Shutdown, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use phonecam_core::info::PhoneInfo;
use phonecam_core::nv12::Picture;
use phonecam_core::protocol::{self, Config, Hello, pc, phone};

use crate::platform::{self, CAMERAS, Outputs, Video};

/// The phone talks all the time, so silence means it is gone.
const SILENCE: Duration = Duration::from_secs(5);
/// A phone that does not take our small messages for this long is gone too.
const STUCK: Duration = Duration::from_secs(2);
const KEY_REQUEST_EVERY: Duration = Duration::from_millis(300);
const PREVIEW_EVERY: Duration = Duration::from_millis(66);
const PREVIEW_WIDTH: usize = 640;
const RECEIVE_BUFFER: usize = 4 << 20;
/// Far more than anyone has phones; stops a flood of connections.
const MAX_CONNECTIONS: usize = 32;

/// A thread that panicked must not take the rest of the program with it.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Microseconds on this program's own clock.
fn now_us() -> i64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_micros() as i64
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub config: Option<Config>,
    pub fps: f64,
    pub mbps: f64,
    pub decode_ms: f64,
    pub latency_ms: Option<f64>,
    pub rtt_ms: Option<f64>,
    pub hardware: bool,
    /// Why there is no picture, in the window's language.
    pub error: String,
}

/// A connected phone as the window shows it.
#[derive(Debug, Clone)]
pub struct Phone {
    /// Unique among the connected phones.
    pub name: String,
    /// `None` when it is connected with a USB cable.
    pub address: Option<IpAddr>,
    pub stats: Stats,
    pub info: Option<PhoneInfo>,
}

struct Session {
    /// The name the phone gave; `name` may have a number after it.
    given_name: String,
    name: String,
    address: Option<IpAddr>,
    /// The same phone connected again; this connection is on its way out.
    replaced: AtomicBool,
    stream: TcpStream,
    sending: Mutex<()>,
    stats: Mutex<Stats>,
    info: Mutex<Option<PhoneInfo>>,
}

impl Session {
    fn send(&self, kind: u8, payload: &[u8]) -> bool {
        let _one_at_a_time = lock(&self.sending);
        let sent = protocol::write_message(&mut &self.stream, kind, &[payload]).is_ok();
        if !sent {
            // Half a message may be out, nothing sensible can follow it.
            self.close();
        }
        sent
    }

    fn close(&self) {
        // Fails only when the connection is already gone.
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn live(&self) -> bool {
        !self.replaced.load(Relaxed)
    }
}

/// The last preview image.
#[derive(Default)]
pub struct Preview {
    image: Mutex<(Vec<u8>, [usize; 2])>,
    serial: AtomicU64,
    /// Tells the window that there is a new image.
    pub notify: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Preview {
    pub fn set(&self, rgba: Vec<u8>, size: [usize; 2]) {
        *lock(&self.image) = (rgba, size);
        self.serial.fetch_add(1, Relaxed);
        if let Some(notify) = self.notify.get() {
            notify();
        }
    }

    /// Hands out the image if it is newer than `serial`.
    pub fn newer<T>(
        &self,
        serial: &mut u64,
        read: impl FnOnce(&[u8], [usize; 2]) -> T,
    ) -> Option<T> {
        let current = self.serial.load(Relaxed);
        if current == *serial {
            return None;
        }
        *serial = current;
        let image = lock(&self.image);
        Some(read(&image.0, image.1))
    }
}

/// What the user chose in the window.
#[derive(Default)]
pub struct Options {
    pub mirror: AtomicBool,
    pub flip: AtomicBool,
    pub preview: AtomicBool,
    pub usb: AtomicBool,
}

impl Options {
    /// (horizontal, vertical) flips for a phone held at `rotation` degrees.
    pub fn flips(&self, rotation: u16) -> (bool, bool) {
        let rotate = (rotation == 180) != self.flip.load(Relaxed);
        (rotate != self.mirror.load(Relaxed), rotate)
    }
}

#[derive(Default)]
struct Choices {
    /// The phone each camera shows; `None` is the first connected phone.
    cameras: [Option<String>; CAMERAS],
    preview: Option<String>,
}

pub struct Shared {
    pub options: Options,
    pub preview: Arc<Preview>,
    pub outputs: Outputs,
    /// Connected phones in connection order.
    sessions: Mutex<Vec<Arc<Session>>>,
    choices: Mutex<Choices>,
    addresses: Mutex<Vec<String>>,
    codecs: u8,
    port: u16,
    running: AtomicBool,
}

impl Shared {
    pub fn phones(&self) -> Vec<Phone> {
        let sessions = lock(&self.sessions);
        sessions
            .iter()
            .filter(|s| s.live())
            .map(|s| Phone {
                name: s.name.clone(),
                address: s.address,
                stats: lock(&s.stats).clone(),
                info: lock(&s.info).clone(),
            })
            .collect()
    }

    /// Sends "key=value" lines to the phone; false if it is not connected.
    pub fn send_settings(&self, phone: &str, settings: &str) -> bool {
        let session = self.find(Some(phone));
        session.is_some_and(|s| s.send(pc::SET, settings.as_bytes()))
    }

    #[cfg_attr(
        target_os = "linux",
        expect(dead_code, reason = "one camera, one phone")
    )]
    pub fn set_camera_phone(&self, camera: usize, phone: Option<String>) {
        lock(&self.choices).cameras[camera] = phone;
    }

    pub fn set_preview_phone(&self, phone: Option<String>) {
        lock(&self.choices).preview = phone;
    }

    /// The addresses to type into the phone, with the network's name.
    pub fn addresses(&self) -> Vec<String> {
        lock(&self.addresses).clone()
    }

    #[cfg(all(test, windows))]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Bit 0: H.264, bit 1: H.265.
    pub fn codecs(&self) -> u8 {
        self.codecs
    }

    fn find(&self, wanted: Option<&str>) -> Option<Arc<Session>> {
        let sessions = lock(&self.sessions);
        sessions
            .iter()
            .find(|s| s.live() && wanted.is_none_or(|w| s.name == w))
            .cloned()
    }

    fn camera_session(&self, camera: usize) -> Option<Arc<Session>> {
        let wanted = lock(&self.choices).cameras[camera].clone();
        self.find(wanted.as_deref())
    }

    /// Adds a phone, replacing its own earlier connection.
    fn join(&self, hello: Hello, stream: TcpStream) -> io::Result<Arc<Session>> {
        let given_name = if hello.name.is_empty() {
            "Phone".to_owned()
        } else {
            hello.name
        };
        // adb connects from this computer; a phone on the network must not pass
        // for the one on the cable.
        let address = Some(stream.peer_addr()?.ip()).filter(|ip| !(hello.usb && ip.is_loopback()));
        let mut sessions = lock(&self.sessions);
        for old in sessions.iter().filter(|s| s.live()) {
            if platform::ONE_PHONE || (old.given_name == given_name && old.address == address) {
                old.replaced.store(true, Relaxed);
                old.close();
            }
        }
        let taken = |name: &str| sessions.iter().any(|s| s.live() && s.name == name);
        let name = std::iter::once(given_name.clone())
            .chain((2..).map(|n| format!("{given_name} ({n})")))
            .find(|name| !taken(name))
            .unwrap_or_default();
        let session = Arc::new(Session {
            given_name,
            name,
            address,
            replaced: AtomicBool::new(false),
            stream,
            sending: Mutex::default(),
            stats: Mutex::default(),
            info: Mutex::default(),
        });
        sessions.push(session.clone());
        Ok(session)
    }

    fn serve(&self, stream: TcpStream) -> io::Result<()> {
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(STUCK))?;
        // Only makes stalls less likely, a smaller buffer works too.
        let _ = socket2::SockRef::from(&stream).set_recv_buffer_size(RECEIVE_BUFFER);
        let hello = Hello::read(&mut Until(&stream, Instant::now() + SILENCE))?;
        stream.set_read_timeout(Some(SILENCE))?;
        let mut reader = BufReader::with_capacity(1 << 16, stream.try_clone()?);
        // The phone waits for this before anything else, so it goes out before
        // the window can send settings.
        let name = platform::computer_name();
        protocol::write_message(&mut &stream, pc::CAPS, &[&[self.codecs], name.as_bytes()])?;

        let session = self.join(hello, stream)?;
        let result = self.receive(&session, &mut reader);
        session.close();
        lock(&self.sessions).retain(|s| !Arc::ptr_eq(s, &session));
        result
    }

    fn receive(&self, session: &Arc<Session>, reader: &mut impl Read) -> io::Result<()> {
        // Dropped when this function ends, which stops the thread at once.
        let (_connected, disconnected) = mpsc::channel::<()>();
        let pinged = session.clone();
        thread::spawn(move || {
            while pinged.send(pc::PING, &now_us().to_be_bytes())
                && disconnected.recv_timeout(Duration::from_secs(1))
                    == Err(RecvTimeoutError::Timeout)
            {}
        });

        let mut video = Video::new(self);
        let mut config: Option<Config> = None;
        let mut need_key = true;
        let mut key_requested: Option<Instant> = None;
        let mut request_key = |again_at_once: bool| {
            if again_at_once || key_requested.is_none_or(|at| at.elapsed() > KEY_REQUEST_EVERY) {
                key_requested = Some(Instant::now());
                session.send(pc::REQUEST_KEY, &[]);
            }
        };
        let mut view = View::default();
        let mut meter = Meter::new();
        let mut buf = Vec::new();

        while self.running.load(Relaxed) {
            let kind = protocol::read_from_phone(reader, &mut buf)?;
            match kind {
                phone::CONFIG => {
                    let Some(new) = Config::parse(&buf) else {
                        continue;
                    };
                    let started = video.configure(&new);
                    {
                        let mut stats = lock(&session.stats);
                        stats.hardware = video.hardware();
                        stats.error = started.err().unwrap_or_default();
                        stats.config = Some(new);
                    }
                    config = Some(new);
                    need_key = true;
                    request_key(true);
                }
                phone::FRAME => {
                    let (Some(config), Some((&flags, rest))) = (&config, buf.split_first()) else {
                        continue;
                    };
                    let Some((pts, data)) = rest.split_at_checked(8) else {
                        continue;
                    };
                    let pts = protocol::be_i64(pts).unwrap_or_default();
                    let key = flags & 1 != 0;
                    meter.received(buf.len());
                    if video.outdated(config) {
                        need_key = true;
                        lock(&session.stats).error =
                            video.configure(config).err().unwrap_or_default();
                    }
                    if !video.ready() {
                        continue;
                    }
                    if need_key && !key {
                        request_key(false);
                        continue;
                    }
                    need_key = false;
                    let start = Instant::now();
                    let mut shown = Duration::ZERO;
                    let decoded = video.push(key, pts, data, &mut |picture, pts| {
                        let start = Instant::now();
                        self.show(session, config, &mut view, picture, pts);
                        shown += start.elapsed();
                    });
                    meter.decoded(start.elapsed().saturating_sub(shown));
                    if let Err(error) = decoded {
                        // Start over from the next key frame.
                        let restarted = video.configure(config);
                        lock(&session.stats).error = restarted.err().unwrap_or(error);
                        need_key = true;
                        request_key(false);
                    } else if key {
                        lock(&session.stats).error.clear();
                    }
                }
                phone::PONG => {
                    let (Some(sent), Some(phone)) = (
                        protocol::be_i64(&buf),
                        buf.get(8..).and_then(protocol::be_i64),
                    ) else {
                        continue;
                    };
                    let rtt = view.pong(sent, phone, now_us());
                    lock(&session.stats).rtt_ms = Some(rtt);
                }
                phone::ORIENT => {
                    if let (Some(config), Some(rotation)) = (&mut config, protocol::be_u16(&buf)) {
                        config.rotation = rotation;
                        lock(&session.stats).config = Some(*config);
                    }
                }
                phone::INFO => {
                    *lock(&session.info) = Some(PhoneInfo::parse(&String::from_utf8_lossy(&buf)));
                }
                _ => {} // from a newer phone app
            }
            meter.report(&mut lock(&session.stats), view.latency);
        }
        Ok(())
    }

    /// Sends a decoded picture to the cameras and the preview.
    fn show(
        &self,
        session: &Arc<Session>,
        config: &Config,
        view: &mut View,
        picture: &Picture,
        pts: i64,
    ) {
        let (flip_h, flip_v) = self.options.flips(config.rotation);
        for camera in 0..CAMERAS {
            // Only cameras that a program reads get frames, idle ones cost nothing.
            if self.outputs.client(camera).is_some()
                && self
                    .camera_session(camera)
                    .is_some_and(|s| Arc::ptr_eq(&s, session))
            {
                self.outputs
                    .publish(camera, picture, config.fps, flip_h, flip_v);
            }
        }
        view.shown(pts, now_us());

        if self.options.preview.load(Relaxed)
            && view
                .previewed
                .is_none_or(|at| at.elapsed() >= PREVIEW_EVERY)
        {
            let wanted = lock(&self.choices).preview.clone();
            if self
                .find(wanted.as_deref())
                .is_some_and(|s| Arc::ptr_eq(&s, session))
            {
                view.previewed = Some(Instant::now());
                let (rgba, size) = preview_image(picture, flip_h, flip_v);
                self.preview.set(rgba, size);
            }
        }
    }

    /// Sleeps in short steps; false when the program is closing.
    fn pause(&self, time: Duration) -> bool {
        let end = Instant::now() + time;
        while self.running.load(Relaxed) && Instant::now() < end {
            thread::sleep(Duration::from_millis(50).min(time));
        }
        self.running.load(Relaxed)
    }

    fn beacon_loop(&self) {
        let message = protocol::beacon(self.port, &platform::computer_name());
        let mut socket = None;
        loop {
            let (addresses, mut targets) = networks();
            *lock(&self.addresses) = addresses;
            targets.push(Ipv4Addr::BROADCAST);
            targets.sort();
            targets.dedup();
            if socket.is_none() {
                socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok();
            }
            if let Some(socket) = &socket
                && socket.set_broadcast(true).is_ok()
            {
                for target in targets {
                    // A network that just went away; the next round has a new list.
                    let _ = socket.send_to(message.as_bytes(), (target, protocol::DISCOVERY_PORT));
                }
            }
            if !self.pause(Duration::from_secs(1)) {
                return;
            }
        }
    }

    fn output_loop(&self) {
        loop {
            self.outputs
                .tick(|camera| self.camera_session(camera).is_some());
            if !self.pause(Duration::from_millis(500)) {
                return;
            }
        }
    }

    /// `adb reverse` lets a phone on a USB cable reach this PC as 127.0.0.1.
    fn adb_loop(&self) {
        let Some(adb) = platform::adb() else { return };
        loop {
            if self.options.usb.load(Relaxed) && !adb.reverse(self.port) {
                return; // no adb on this computer
            }
            if !self.pause(Duration::from_secs(3)) {
                return;
            }
        }
    }
}

/// What one connection knows about its clock and its last pictures.
#[derive(Default)]
struct View {
    previewed: Option<Instant>,
    /// Phone clock minus PC clock in µs, with the round trip it was measured in.
    clock: Option<(i64, i64, Instant)>,
    round_trips: VecDeque<i64>,
    latency: Option<f64>,
}

impl View {
    /// Returns the round trip time to show, in ms.
    fn pong(&mut self, sent: i64, phone: i64, now: i64) -> f64 {
        let rtt = now.saturating_sub(sent).max(0);
        self.round_trips.push_back(rtt);
        if self.round_trips.len() > 5 {
            self.round_trips.pop_front();
        }
        // The fastest answers tell the clock difference best; an old one drifts.
        if self.clock.is_none_or(|(_, best, at)| {
            rtt <= best + 1500 || at.elapsed() > Duration::from_secs(10)
        }) {
            self.clock = Some((
                phone.saturating_sub(sent.saturating_add(rtt / 2)),
                rtt,
                Instant::now(),
            ));
        }
        let mut sorted: Vec<_> = self.round_trips.iter().copied().collect();
        sorted.sort_unstable();
        sorted[sorted.len() / 2] as f64 / 1000.0
    }

    fn shown(&mut self, pts: i64, now: i64) {
        let Some((offset, ..)) = self.clock else {
            return;
        };
        let latency = now.saturating_sub(pts.saturating_sub(offset)) as f64 / 1000.0;
        if latency > -20.0 && latency < 5000.0 {
            self.latency = Some(
                self.latency
                    .map_or(latency, |average| average * 0.9 + latency * 0.1),
            );
        }
    }
}

/// Counts for the statistics that change every second.
struct Meter {
    since: Instant,
    frames: u32,
    bytes: usize,
    decoding: Duration,
    decoded: u32,
}

impl Meter {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            bytes: 0,
            decoding: Duration::ZERO,
            decoded: 0,
        }
    }

    fn received(&mut self, bytes: usize) {
        self.frames += 1;
        self.bytes += bytes;
    }

    fn decoded(&mut self, time: Duration) {
        self.decoded += 1;
        self.decoding += time;
    }

    fn report(&mut self, stats: &mut Stats, latency: Option<f64>) {
        let seconds = self.since.elapsed().as_secs_f64();
        if seconds < 1.0 {
            return;
        }
        stats.fps = f64::from(self.frames) / seconds;
        stats.mbps = self.bytes as f64 * 8.0 / seconds / 1e6;
        stats.decode_ms = self.decoding.as_secs_f64() * 1000.0 / f64::from(self.decoded.max(1));
        stats.latency_ms = latency;
        *self = Self::new();
    }
}

/// This PC's IPv4 addresses as text, and the broadcast address of each network.
fn networks() -> (Vec<String>, Vec<Ipv4Addr>) {
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    interfaces
        .iter()
        .filter(|i| i.is_oper_up() && !i.is_loopback() && !i.is_link_local())
        .filter_map(|i| match &i.addr {
            if_addrs::IfAddr::V4(v4) => {
                let broadcast = v4
                    .broadcast
                    .unwrap_or(Ipv4Addr::from(u32::from(v4.ip) | !u32::from(v4.netmask)));
                Some((format!("{} ({})", v4.ip, i.name), broadcast))
            }
            if_addrs::IfAddr::V6(_) => None,
        })
        .unzip()
}

/// A small RGBA copy of the picture.
fn preview_image(picture: &Picture, flip_h: bool, flip_v: bool) -> (Vec<u8>, [usize; 2]) {
    let (w, h) = (picture.width, picture.height);
    let out_w = w.min(PREVIEW_WIDTH);
    let out_h = (h * out_w / w.max(1)).max(2);
    let mut rgba = Vec::with_capacity(out_w * out_h * 4);
    for row in 0..out_h {
        let y = row * h / out_h;
        let y = if flip_v { h - 1 - y } else { y };
        let luma = &picture.y[y * picture.y_pitch..];
        let chroma = &picture.uv[y / 2 * picture.uv_pitch..];
        for column in 0..out_w {
            let x = column * w / out_w;
            let x = if flip_h { w - 1 - x } else { x };
            let (u, v) = (
                i32::from(chroma[x & !1]) - 128,
                i32::from(chroma[(x & !1) + 1]) - 128,
            );
            let y = i32::from(luma[x]);
            // BT.709, as phones encode HD video.
            let (r, g, b) = if picture.full_range {
                let c = y * 256;
                (
                    (c + 403 * v) >> 8,
                    (c - 48 * u - 120 * v) >> 8,
                    (c + 475 * u) >> 8,
                )
            } else {
                let c = (y - 16) * 298;
                (
                    (c + 459 * v + 128) >> 8,
                    (c - 55 * u - 136 * v + 128) >> 8,
                    (c + 541 * u + 128) >> 8,
                )
            };
            rgba.extend([r, g, b].map(|c| c.clamp(0, 255) as u8));
            rgba.push(255);
        }
    }
    (rgba, [out_w, out_h])
}

/// Reads until a moment, however slowly the other side sends.
struct Until<'a>(&'a TcpStream, Instant);

impl Read for Until<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.1.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.0.set_read_timeout(Some(left))?;
        self.0.read(buf)
    }
}

/// The running server; dropping it frees the port.
pub struct Server {
    pub shared: Arc<Shared>,
    /// The ones that hold the port and the cameras.
    threads: Vec<JoinHandle<()>>,
}

impl Server {
    /// `announce`: tell the phones about this PC (off in tests).
    pub fn start(
        port: u16,
        announce: bool,
        options: Options,
        outputs: Outputs,
        preview: Arc<Preview>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))?;
        let shared = Arc::new(Shared {
            options,
            preview,
            outputs,
            sessions: Mutex::default(),
            choices: Mutex::default(),
            addresses: Mutex::default(),
            codecs: platform::codecs(),
            port: listener.local_addr()?.port(),
            running: AtomicBool::new(true),
        });
        let run = |work: fn(&Shared)| {
            let shared = shared.clone();
            thread::spawn(move || work(&shared))
        };
        if announce {
            run(Shared::beacon_loop);
            run(Shared::adb_loop);
        }
        let outputs = run(Shared::output_loop);
        let accepting = shared.clone();
        let accept = thread::spawn(move || accept_loop(&listener, &accepting));
        Ok(Self {
            shared,
            threads: vec![outputs, accept],
        })
    }
}

fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    let connections = Arc::new(());
    while shared.running.load(Relaxed) {
        let Ok((stream, _)) = listener.accept() else {
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        if !shared.running.load(Relaxed) || Arc::strong_count(&connections) > MAX_CONNECTIONS {
            continue;
        }
        let (shared, connection) = (shared.clone(), connections.clone());
        thread::spawn(move || {
            // Every way a connection ends is an error here; the window just
            // shows that the phone is gone.
            let _ = shared.serve(stream);
            drop(connection);
        });
    }
    for session in lock(&shared.sessions).iter() {
        session.close();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.running.store(false, Relaxed);
        // Wakes the accept call.
        let _ = TcpStream::connect_timeout(
            &(Ipv4Addr::LOCALHOST, self.shared.port).into(),
            Duration::from_secs(1),
        );
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        self.shared.outputs.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::Adb;

    fn start(port: u16) -> Server {
        // A file as output, so that Linux needs no camera.
        let outputs = Outputs::new(&[
            "--output".to_owned(),
            std::env::temp_dir()
                .join("phonecam-test")
                .display()
                .to_string(),
        ]);
        Server::start(port, false, Options::default(), outputs, Arc::default())
            .expect("the port is free")
    }

    fn connect(server: &Server, name: &str) -> TcpStream {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.shared.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Hello {
            name: name.to_owned(),
            usb: false,
        }
        .write(&mut stream)
        .unwrap();
        let mut data = Vec::new();
        assert_eq!(
            protocol::read_message(&mut stream, &mut data, 1000).unwrap(),
            pc::CAPS
        );
        stream
    }

    fn names(server: &Server) -> Vec<String> {
        server.shared.phones().into_iter().map(|p| p.name).collect()
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(5), "{what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// PhoneCam could not start again after it was closed: adb's background
    /// process had inherited the port.
    #[test]
    fn port_is_free_after_closing() {
        let server = start(0);
        let port = server.shared.port;
        // Like adb, this leaves a process behind that holds what it inherited.
        let started = Instant::now();
        if cfg!(windows) {
            Adb("cmd".into())
                .run(&["/c", "start /b ping -n 9 127.0.0.1"])
                .unwrap();
        } else {
            Adb("sh".into()).run(&["-c", "sleep 8 &"]).unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "waited for the background process"
        );
        // A connected phone must not keep the port busy either.
        let _phone = connect(&server, "A");
        wait_until("the phone is listed", || names(&server) == ["A"]);
        drop(server);
        drop(start(port));
    }

    #[test]
    fn a_phone_that_reconnects_replaces_itself() {
        let server = start(0);
        let mut old = connect(&server, "A");
        wait_until("the phone is listed", || names(&server) == ["A"]);
        let _new = connect(&server, "A");
        let mut data = Vec::new();
        wait_until("the old connection is closed", || {
            protocol::read_message(&mut &old, &mut Vec::new(), 1000).is_err()
        });
        assert!(protocol::read_message(&mut old, &mut data, 1000).is_err());
        wait_until("one phone is left", || names(&server) == ["A"]);
    }

    #[test]
    fn settings_reach_the_chosen_phone() {
        let server = start(0);
        let mut phone = connect(&server, "A");
        wait_until("the phone is listed", || names(&server) == ["A"]);
        assert!(!server.shared.send_settings("B", "zoom=2"));
        assert!(server.shared.send_settings("A", "zoom=2"));
        let mut data = Vec::new();
        while protocol::read_message(&mut phone, &mut data, 1000).unwrap() != pc::SET {}
        assert_eq!(data, b"zoom=2");
    }

    #[test]
    fn garbage_is_turned_away() {
        let server = start(0);
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.shared.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        io::Write::write_all(&mut stream, b"GET / HTTP/1.1\r\nHost: pc\r\n\r\n").unwrap();
        // Closed or reset, but never an answer.
        assert!(matches!(
            io::Read::read(&mut stream, &mut [0; 16]),
            Ok(0) | Err(_)
        ));
        assert!(names(&server).is_empty());
    }
}
