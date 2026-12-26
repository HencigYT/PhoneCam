//! Finds the PC, streams to it and reads its commands. The PC is not trusted.

use phonecam_core::protocol::{
    self, Config, DISCOVERY_PORT, Hello, MAX_FROM_PC, STREAM_PORT, pc, phone,
};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::collections::VecDeque;
use std::io::{self, BufReader, BufWriter};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const MAX_QUEUED_FRAMES: usize = 4;

#[derive(Debug, PartialEq)]
pub enum Event {
    /// No PC answers.
    Searching,
    Connected {
        name: String,
        usb: bool,
        codecs: u8,
    },
    /// The connection broke; reconnecting.
    Lost,
    KeyFrameRequested,
    /// The PC's "key=value" lines.
    Settings(String),
}

pub struct Options {
    pub device_name: String,
    /// Port of the PC app on the cable (`adb reverse`) and the typed address.
    pub port: u16,
    pub discovery_port: u16,
}

impl Options {
    pub fn new(device_name: String) -> Self {
        Self {
            device_name,
            port: STREAM_PORT,
            discovery_port: DISCOVERY_PORT,
        }
    }
}

#[derive(Default)]
pub struct Stats {
    pub sent_frames: AtomicU32,
    pub sent_bytes: AtomicU64,
    pub dropped_frames: AtomicU32,
}

struct Frame {
    pts_us: i64,
    key: bool,
    data: Vec<u8>,
}

struct Link {
    id: u64,
    socket: TcpStream,
    /// At most one message of each type, so a PC that stops reading cannot grow it.
    control: VecDeque<(u8, Vec<u8>)>,
    frames: VecDeque<Frame>,
    waiting_for_key: bool,
}

impl Link {
    fn queue(&mut self, kind: u8, data: Vec<u8>) {
        self.control.retain(|m| m.0 != kind);
        // The answer to a ping goes first, it measures the delay.
        if kind == phone::PONG {
            self.control.push_front((kind, data));
        } else {
            self.control.push_back((kind, data));
        }
    }
}

#[derive(Default)]
struct State {
    config: Option<Config>,
    /// Counts the configs, so frames of an older one are never sent after a newer one.
    epoch: u64,
    link: Option<Link>,
}

struct Shared {
    options: Options,
    running: AtomicBool,
    state: Mutex<State>,
    ready: Condvar,
    manual_ip: Mutex<String>,
    beacon: Mutex<Option<(SocketAddr, Instant)>>,
    events: Box<dyn Fn(Event) + Send + Sync>,
    clock_us: Box<dyn Fn() -> i64 + Send + Sync>,
    stats: Stats,
}

/// A panic elsewhere must not take the network down with it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stops when dropped. `events` runs on the network threads and must not block.
pub struct Client(Arc<Shared>);

impl Client {
    pub fn start(
        options: Options,
        manual_ip: &str,
        clock_us: impl Fn() -> i64 + Send + Sync + 'static,
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            options,
            running: AtomicBool::new(true),
            state: Mutex::default(),
            ready: Condvar::new(),
            manual_ip: Mutex::new(manual_ip.trim().to_string()),
            beacon: Mutex::new(None),
            events: Box::new(events),
            clock_us: Box::new(clock_us),
            stats: Stats::default(),
        });
        let client = Self(shared.clone());
        let s = shared.clone();
        thread::Builder::new()
            .name("discovery".into())
            .spawn(move || s.discover())?;
        thread::Builder::new()
            .name("connect".into())
            .spawn(move || shared.connect_loop())?;
        Ok(client)
    }

    pub fn stats(&self) -> &Stats {
        &self.0.stats
    }

    pub fn set_manual_ip(&self, ip: &str) {
        *lock(&self.0.manual_ip) = ip.trim().to_string();
    }

    pub fn is_connected(&self) -> bool {
        lock(&self.0.state).link.is_some()
    }

    /// New stream parameters. Returns the number frames of this stream have to be sent with.
    pub fn set_config(&self, config: Config) -> u64 {
        let mut s = lock(&self.0.state);
        s.config = Some(config);
        s.epoch += 1;
        if let Some(link) = &mut s.link {
            link.frames.clear();
            link.waiting_for_key = true;
            link.queue(phone::CONFIG, config.encode().to_vec());
        }
        self.0.ready.notify_all();
        s.epoch
    }

    pub fn send_orientation(&self, rotation: u16) {
        let mut s = lock(&self.0.state);
        if let Some(config) = &mut s.config {
            config.rotation = rotation;
        }
        self.0
            .queue(&mut s, phone::ORIENT, rotation.to_be_bytes().to_vec());
    }

    pub fn send_info(&self, info: String) {
        self.0
            .queue(&mut lock(&self.0.state), phone::INFO, info.into_bytes());
    }

    pub fn send_frame(&self, epoch: u64, pts_us: i64, key: bool, data: Vec<u8>) {
        let mut s = lock(&self.0.state);
        if s.epoch != epoch {
            return;
        }
        let Some(link) = &mut s.link else { return };
        if link.waiting_for_key && !key {
            return;
        }
        link.waiting_for_key = false;
        if link.frames.len() >= MAX_QUEUED_FRAMES {
            // The network is behind: skip ahead instead of letting delay pile up.
            let mut dropped = link.frames.len();
            link.frames.clear();
            if !key {
                link.waiting_for_key = true;
                dropped += 1;
            }
            self.0
                .stats
                .dropped_frames
                .fetch_add(dropped as u32, Ordering::Relaxed);
            if !key {
                drop(s);
                (self.0.events)(Event::KeyFrameRequested);
                return;
            }
        }
        link.frames.push_back(Frame { pts_us, key, data });
        self.0.ready.notify_all();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::SeqCst);
        if let Some(link) = lock(&self.0.state).link.take() {
            _ = link.socket.shutdown(Shutdown::Both);
        }
        self.0.ready.notify_all();
    }
}

impl Shared {
    fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    fn emit(&self, event: Event) {
        if self.running() {
            (self.events)(event);
        }
    }

    fn queue(&self, s: &mut State, kind: u8, data: Vec<u8>) {
        if let Some(link) = &mut s.link {
            link.queue(kind, data);
            self.ready.notify_all();
        }
    }

    fn discover(&self) {
        let mut buf = [0; 512];
        while self.running() {
            let Ok(socket) = discovery_socket(self.options.discovery_port) else {
                thread::sleep(Duration::from_secs(1));
                continue;
            };
            while self.running() {
                match socket.recv_from(&mut buf) {
                    Ok((len, from)) => {
                        let text = String::from_utf8_lossy(&buf[..len]);
                        if let Some((port, _)) = protocol::parse_beacon(&text) {
                            *lock(&self.beacon) =
                                Some((SocketAddr::new(from.ip(), port), Instant::now()));
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => {
                        thread::sleep(Duration::from_secs(1));
                        break;
                    }
                }
            }
        }
    }

    fn connect_loop(self: Arc<Self>) {
        let mut id = 0;
        let mut announced = false;
        let mut lost_at: Option<Instant> = None;
        while self.running() {
            id += 1;
            if let Some(socket) = self.connect_any(id) {
                self.serve(id, socket);
                if self.running() {
                    self.emit(Event::Lost);
                }
                (announced, lost_at) = (false, Some(Instant::now()));
                continue;
            }
            // "Connection lost" stays readable for a moment before it becomes "searching".
            if !announced && lost_at.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
                self.emit(Event::Searching);
                announced = true;
            }
            thread::sleep(Duration::from_millis(700));
        }
    }

    /// The cable first, then the typed address, then a PC seen on the network.
    fn connect_any(self: &Arc<Self>, id: u64) -> Option<TcpStream> {
        let port = self.options.port;
        let usb = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        if let Ok(s) = self.connect(id, usb, Duration::from_millis(300), true) {
            return Some(s);
        }
        let slow = Duration::from_millis(1500);
        let ip = lock(&self.manual_ip).clone();
        let typed = (!ip.is_empty()).then(|| (ip.as_str(), port).to_socket_addrs().ok()?.next());
        if let Some(Some(addr)) = typed
            && let Ok(s) = self.connect(id, addr, slow, false)
        {
            return Some(s);
        }
        let beacon = *lock(&self.beacon);
        let (addr, seen) = beacon?;
        if seen.elapsed() > Duration::from_secs(5) {
            return None;
        }
        self.connect(id, addr, slow, false).ok()
    }

    /// Hello, the PC's answer, then the link is published with the current config first in line.
    fn connect(
        &self,
        id: u64,
        addr: SocketAddr,
        timeout: Duration,
        usb: bool,
    ) -> io::Result<TcpStream> {
        let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
        socket.set_tcp_nodelay(true)?;
        socket.set_send_buffer_size(512 * 1024)?;
        // DSCP CS5: the Wi-Fi video queue. Not every network stack lets us.
        _ = socket.set_tos_v4(0xA0);
        socket.connect_timeout(&SockAddr::from(addr), timeout)?;
        let mut stream = TcpStream::from(socket);
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        Hello {
            name: self.options.device_name.clone(),
            usb,
        }
        .write(&mut stream)?;

        // Anything but the capabilities means this is not our PC.
        let mut caps = Vec::new();
        let kind = protocol::read_message(&mut stream, &mut caps, 1024)?;
        let (Some(&codecs), true) = (caps.first(), kind == pc::CAPS) else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        // The PC pings all the time; silence means the link is gone.
        stream.set_read_timeout(Some(Duration::from_secs(8)))?;
        let name: String = String::from_utf8_lossy(&caps[1..])
            .chars()
            .take(64)
            .collect();
        let name = if name.is_empty() {
            addr.ip().to_string()
        } else {
            name
        };

        {
            let mut s = lock(&self.state);
            if !self.running() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut link = Link {
                id,
                socket: stream.try_clone()?,
                control: VecDeque::new(),
                frames: VecDeque::new(),
                waiting_for_key: true,
            };
            if let Some(config) = s.config {
                link.queue(phone::CONFIG, config.encode().to_vec());
            }
            s.link = Some(link);
        }
        self.emit(Event::Connected { name, usb, codecs });
        self.emit(Event::KeyFrameRequested);
        Ok(stream)
    }

    /// Runs one connection until it breaks.
    fn serve(self: &Arc<Self>, id: u64, socket: TcpStream) {
        let shared = self.clone();
        let writer = socket.try_clone().and_then(|out| {
            thread::Builder::new()
                .name("net-writer".into())
                .spawn(move || shared.write_loop(id, out))
        });
        if writer.is_ok() {
            _ = self.read_loop(&socket);
        }
        _ = socket.shutdown(Shutdown::Both);
        {
            let mut s = lock(&self.state);
            if s.link.as_ref().is_some_and(|l| l.id == id) {
                s.link = None;
            }
        }
        self.ready.notify_all();
        if let Ok(writer) = writer {
            _ = writer.join();
        }
    }

    fn read_loop(&self, socket: &TcpStream) -> io::Result<()> {
        let mut input = BufReader::new(socket);
        let mut data = Vec::new();
        while self.running() {
            match protocol::read_message(&mut input, &mut data, MAX_FROM_PC)? {
                pc::REQUEST_KEY => self.emit(Event::KeyFrameRequested),
                pc::SET => self.emit(Event::Settings(String::from_utf8_lossy(&data).into_owned())),
                pc::PING if data.len() >= 8 => {
                    let mut pong = data[..8].to_vec();
                    pong.extend((self.clock_us)().to_be_bytes());
                    self.queue(&mut lock(&self.state), phone::PONG, pong);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn write_loop(&self, id: u64, socket: TcpStream) {
        enum Next {
            Control(u8, Vec<u8>),
            Frame(Frame),
        }
        let mut out = BufWriter::with_capacity(64 * 1024, &socket);
        loop {
            let next = {
                let mut s = lock(&self.state);
                loop {
                    let Some(link) = s.link.as_mut().filter(|l| l.id == id) else {
                        return;
                    };
                    if let Some((kind, data)) = link.control.pop_front() {
                        break Next::Control(kind, data);
                    }
                    if let Some(frame) = link.frames.pop_front() {
                        break Next::Frame(frame);
                    }
                    s = self.ready.wait(s).unwrap_or_else(PoisonError::into_inner);
                }
            };
            let written = match &next {
                Next::Control(kind, data) => protocol::write_message(&mut out, *kind, &[data]),
                Next::Frame(f) => {
                    let parts: [&[u8]; 3] = [&[f.key as u8], &f.pts_us.to_be_bytes(), &f.data];
                    protocol::write_message(&mut out, phone::FRAME, &parts).inspect(|()| {
                        self.stats.sent_frames.fetch_add(1, Ordering::Relaxed);
                        self.stats
                            .sent_bytes
                            .fetch_add(f.data.len() as u64 + 14, Ordering::Relaxed);
                    })
                }
            };
            if written.is_err() {
                // Wakes the reader, which cleans up.
                _ = socket.shutdown(Shutdown::Both);
                return;
            }
        }
    }
}

fn discovery_socket(port: u16) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    socket.bind(&SockAddr::from(SocketAddr::from((
        Ipv4Addr::UNSPECIFIED,
        port,
    ))))?;
    Ok(socket.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};

    const WAIT: Duration = Duration::from_secs(10);

    struct FakePc {
        stream: TcpStream,
        buf: Vec<u8>,
    }

    impl FakePc {
        fn accept(listener: &TcpListener) -> Self {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let hello = Hello::read(&mut stream).unwrap();
            assert_eq!((hello.name.as_str(), hello.usb), ("test", true));
            protocol::write_message(&mut stream, pc::CAPS, &[&[3], b"PC"]).unwrap();
            Self {
                stream,
                buf: Vec::new(),
            }
        }

        fn next(&mut self) -> (u8, Vec<u8>) {
            let kind = protocol::read_message(&mut self.stream, &mut self.buf, 1 << 24).unwrap();
            (kind, self.buf.clone())
        }

        fn send(&mut self, kind: u8, data: &[u8]) {
            protocol::write_message(&mut self.stream, kind, &[data]).unwrap();
        }
    }

    fn start() -> (TcpListener, Client, Receiver<Event>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let options = Options {
            port: listener.local_addr().unwrap().port(),
            discovery_port: 0,
            ..Options::new("test".into())
        };
        let (tx, rx) = channel();
        let client = Client::start(options, "", || 42, move |e| _ = tx.send(e)).unwrap();
        (listener, client, rx)
    }

    fn config(width: u32) -> Config {
        Config {
            width,
            height: 720,
            fps: 30,
            ..Default::default()
        }
    }

    fn expect(rx: &Receiver<Event>, wanted: Event) {
        loop {
            if rx.recv_timeout(WAIT).expect("event") == wanted {
                return;
            }
        }
    }

    #[test]
    fn streams_config_first_and_reconnects() {
        let (listener, client, rx) = start();
        let epoch = client.set_config(config(1280));
        let mut pc_side = FakePc::accept(&listener);
        expect(
            &rx,
            Event::Connected {
                name: "PC".into(),
                usb: true,
                codecs: 3,
            },
        );
        assert_eq!(
            pc_side.next(),
            (phone::CONFIG, config(1280).encode().to_vec())
        );

        // Nothing before the first key frame.
        client.send_frame(epoch, 1, false, vec![1]);
        client.send_frame(epoch, 2, true, vec![2]);
        let (kind, data) = pc_side.next();
        assert_eq!(
            (kind, data),
            (phone::FRAME, [&[1][..], &2i64.to_be_bytes(), &[2]].concat())
        );

        // A new config drops frames of the old stream, and messages keep their order.
        let next = client.set_config(config(1920));
        client.send_frame(epoch, 3, true, vec![3]);
        client.send_info("battery=1\n".into());
        client.send_orientation(180);
        client.send_frame(next, 4, true, vec![4]);
        assert_eq!(
            pc_side.next(),
            (phone::CONFIG, config(1920).encode().to_vec())
        );
        assert_eq!(pc_side.next().0, phone::INFO);
        assert_eq!(pc_side.next(), (phone::ORIENT, vec![0, 180]));
        assert_eq!(pc_side.next().1.last(), Some(&4));

        pc_side.send(pc::PING, &7i64.to_be_bytes());
        assert_eq!(
            pc_side.next(),
            (
                phone::PONG,
                [7i64.to_be_bytes(), 42i64.to_be_bytes()].concat()
            )
        );
        pc_side.send(pc::SET, b"zoom=2");
        expect(&rx, Event::Settings("zoom=2".into()));
        assert_eq!(client.stats().sent_frames.load(Ordering::Relaxed), 2);

        // The PC goes away and comes back: config first again, with the last rotation.
        drop(pc_side);
        expect(&rx, Event::Lost);
        let mut pc_side = FakePc::accept(&listener);
        let turned = Config {
            rotation: 180,
            ..config(1920)
        };
        assert_eq!(pc_side.next(), (phone::CONFIG, turned.encode().to_vec()));
    }

    #[test]
    fn bad_input_ends_the_connection_without_a_panic() {
        let (listener, client, rx) = start();
        let mut pc_side = FakePc::accept(&listener);
        pc_side
            .stream
            .write_all(&[pc::SET, 0xFF, 0xFF, 0xFF, 0xFF])
            .unwrap();
        expect(&rx, Event::Lost);
        let mut pc_side = FakePc::accept(&listener);
        pc_side.send(pc::PING, &[1, 2]);
        pc_side.send(99, &[0; 3]);
        client.send_info("x".into());
        expect(
            &rx,
            Event::Connected {
                name: "PC".into(),
                usb: true,
                codecs: 3,
            },
        );
        drop(client);
        assert!(
            protocol::read_message(&mut pc_side.stream, &mut pc_side.buf, 1 << 20)
                .map_or(true, |k| k == phone::INFO)
        );
    }

    #[test]
    fn a_slow_network_skips_to_the_next_key_frame() {
        let mut link_frames = VecDeque::new();
        let (listener, client, rx) = start();
        let epoch = client.set_config(config(1280));
        let pc_side = FakePc::accept(&listener);
        expect(&rx, Event::KeyFrameRequested);
        // Big frames the PC never reads: the socket fills up and the queue overflows.
        for i in 0..200 {
            client.send_frame(epoch, i, i == 0, vec![0; 1 << 20]);
            link_frames.push_back(
                lock(&client.0.state)
                    .link
                    .as_ref()
                    .map_or(0, |l| l.frames.len()),
            );
        }
        assert!(link_frames.iter().all(|&n| n <= MAX_QUEUED_FRAMES));
        expect(&rx, Event::KeyFrameRequested);
        assert!(client.stats().dropped_frames.load(Ordering::Relaxed) > 0);
        drop(pc_side);
    }
}
