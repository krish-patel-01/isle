// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

//! The link with the paired phone, off the island's thread (crate::link has its protocol): one thread finds the
//! phone and keeps the connection, sealing and sending what the island gives it; another reads what the phone says
//! and opens it. The island hears of it all through `Shared` and its window's message.

pub mod crypto;

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows::Networking::Connectivity::{NetworkInformation, NetworkStatusChangedEventHandler};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::link::{
    Answer, CHUNK, Found, Frame, Hello, MAGIC, MAX_FILE, MAX_GREETING, MAX_TEXT, Message, PAIR,
    PORT, Probe, TO_LAPTOP, TO_PHONE, VERSION, base64url, from_base64url, key_input, piece,
    read_frame, read_frame_up_to, write_frame,
};
use crypto::{Way, hmac};

/// How long a connection to one address may take, an answer to the hello, and a probe's answers.
const CONNECT: Duration = Duration::from_millis(900);
const HANDSHAKE: Duration = Duration::from_secs(4);
const PROBE: Duration = Duration::from_millis(1200);
/// Said this often while nothing else is (each wakes the phone's Wi-Fi: no oftener than needed); the phone gone
/// after this long unheard, two pings missed.
const PING: Duration = Duration::from_secs(30);
const SILENT: Duration = Duration::from_secs(65);
/// Looked for again this often while pairing, and while paired but not found (growing to the last).
const PAIRING_RETRY: Duration = Duration::from_secs(2);
const RETRY: [u64; 5] = [3, 5, 10, 20, 30];

/// The phone the laptop knows: its id, its secret, where it was last.
#[derive(Clone)]
pub struct Phone {
    pub id: String,
    pub secret: [u8; 32],
    pub address: Option<IpAddr>,
}

/// What the island asks of the link.
pub enum Out {
    /// The phone to look for (none: forget it), and the secret of the code on show (pairing).
    Want(Option<Phone>, Option<[u8; 32]>),
    Send(Message),
    File(PathBuf),
    /// Look now (the network changed).
    Look,
    /// From the reader: the connection ended.
    Closed,
}

/// What the link tells the island.
#[derive(Debug)]
pub enum Event {
    Connected {
        name: String,
        address: IpAddr,
    },
    Disconnected,
    Paired {
        id: String,
        secret: [u8; 32],
        name: String,
        address: IpAddr,
    },
    Said(Message),
    /// A file came, whole, at `path` (in the incoming folder), named `name`.
    Received {
        path: PathBuf,
        name: String,
    },
    /// A file went (the phone has it all), or didn't.
    Sent {
        name: String,
    },
    Failed {
        name: String,
    },
}

pub struct Link {
    out: Sender<Out>,
    events: Arc<Mutex<Vec<Event>>>,
    /// Windows' event for another network (kept for as long as Isle runs).
    _network: Option<i64>,
}

impl Link {
    /// Starts the link's thread for the island's window: `kind` its message's wParam; files that come are written
    /// into `incoming`.
    pub fn start(hwnd: HWND, message: u32, kind: usize, incoming: PathBuf) -> Self {
        let (out, from_island) = channel();
        let events: Arc<Mutex<Vec<Event>>> = Arc::default();
        let tell = Tell {
            events: events.clone(),
            window: hwnd.0 as usize,
            message,
            kind,
        };
        let back = out.clone();
        let _ = std::thread::Builder::new()
            .name("isle-link".into())
            .spawn(move || {
                efficient();
                run(&from_island, &back, &tell, &incoming);
            });
        // Another network (the phone's hotspot joined): looked for at once, not at the next try.
        let looking = Mutex::new(out.clone());
        let network = NetworkInformation::NetworkStatusChanged(
            &NetworkStatusChangedEventHandler::new(move |_| {
                if let Ok(out) = looking.lock() {
                    let _ = out.send(Out::Look);
                }
                Ok(())
            }),
        )
        .ok();
        Self {
            out,
            events,
            _network: network,
        }
    }

    pub fn ask(&self, out: Out) {
        let _ = self.out.send(out);
    }

    pub fn take(&self) -> Vec<Event> {
        std::mem::take(&mut *self.events.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// This thread run as Windows' efficiency mode (EcoQoS) has it: the link mostly waits, and the network, not the
/// processor, sets how fast a file goes, so an efficient core at a low clock serves it and the fast ones stay asleep.
fn efficient() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadInformation, THREAD_POWER_THROTTLING_CURRENT_VERSION,
        THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
        ThreadPowerThrottling,
    };
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    };
    unsafe {
        let _ = SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            (&raw const state).cast(),
            size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

#[derive(Clone)]
struct Tell {
    events: Arc<Mutex<Vec<Event>>>,
    window: usize,
    message: u32,
    kind: usize,
}

impl Tell {
    fn tell(&self, event: Event) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.window as *mut _)),
                self.message,
                WPARAM(self.kind),
                LPARAM(0),
            );
        }
    }
}

/// The link's thread: looks for the phone while it is wanted, and keeps the connection once found.
fn run(from_island: &Receiver<Out>, back: &Sender<Out>, tell: &Tell, incoming: &Path) {
    let mut phone: Option<Phone> = None;
    let mut pairing: Option<[u8; 32]> = None;
    let mut misses = 0usize;
    loop {
        let wanted = phone.is_some() || pairing.is_some();
        // Nothing wanted: wait for the island.
        let wait = if !wanted {
            None
        } else if pairing.is_some() {
            Some(PAIRING_RETRY)
        } else {
            Some(Duration::from_secs(RETRY[misses.min(RETRY.len() - 1)]))
        };
        let mut look = false;
        if wanted && misses == 0 {
            look = true;
        } else {
            let got = match wait {
                None => from_island
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected),
                Some(wait) => from_island.recv_timeout(wait),
            };
            match got {
                Ok(Out::Want(new_phone, new_pairing)) => {
                    phone = new_phone;
                    pairing = new_pairing;
                    misses = 0;
                    continue;
                }
                Ok(Out::Look) => look = true,
                // Nothing to send to: what was asked is lost; a file says so.
                Ok(Out::File(path)) => tell.tell(Event::Failed {
                    name: file_name(&path),
                }),
                Ok(Out::Send(_) | Out::Closed) => {}
                Err(RecvTimeoutError::Timeout) => look = true,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        if !look || !(phone.is_some() || pairing.is_some()) {
            continue;
        }
        match find(phone.as_ref(), pairing.as_ref()) {
            Some(connection) => {
                misses = 0;
                if let Some(paired) = connection.paired.clone() {
                    phone = Some(paired.clone());
                    pairing = None;
                }
                if let Some(found) = phone.as_mut() {
                    found.address = Some(connection.address);
                }
                let id = phone.as_ref().map(|phone| phone.id.clone());
                let gone = keep(
                    connection,
                    id.as_deref(),
                    &mut pairing,
                    from_island,
                    back,
                    tell,
                    incoming,
                );
                tell.tell(Event::Disconnected);
                match gone {
                    Gone::Closed => {}
                    Gone::Island => return,
                    Gone::Want(new_phone, new_pairing) => {
                        phone = new_phone;
                        pairing = new_pairing;
                    }
                }
            }
            None => misses += 1,
        }
    }
}

/// A connection made and greeted.
struct Connection {
    stream: TcpStream,
    send: Way,
    receive: Way,
    address: IpAddr,
    /// Made by pairing: the phone as now paired.
    paired: Option<Phone>,
}

/// Where the phone may be, best first: where it was, the gateways (its own hotspot), then whoever answers a probe.
fn find(phone: Option<&Phone>, pairing: Option<&[u8; 32]>) -> Option<Connection> {
    let mut tried: Vec<IpAddr> = Vec::new();
    let mut candidates: Vec<IpAddr> = Vec::new();
    if let Some(address) = phone.and_then(|phone| phone.address) {
        candidates.push(address);
    }
    let lans = networks();
    candidates.extend(lans.iter().filter_map(|lan| lan.gateway).map(IpAddr::V4));
    let attempt = |address: IpAddr, tried: &mut Vec<IpAddr>| -> Option<Connection> {
        if tried.contains(&address) {
            return None;
        }
        tried.push(address);
        if let Some(phone) = phone
            && let Some(connection) = connect(address, &phone.id, &phone.secret, None)
        {
            return Some(connection);
        }
        if let Some(secret) = pairing {
            return connect(address, PAIR, secret, Some(()));
        }
        None
    };
    for address in candidates {
        if let Some(connection) = attempt(address, &mut tried) {
            return Some(connection);
        }
    }
    let ids: Vec<&str> = phone
        .map(|phone| phone.id.as_str())
        .into_iter()
        .chain(pairing.map(|_| PAIR))
        .collect();
    for address in probe(&lans, &ids) {
        if let Some(connection) = attempt(address, &mut tried) {
            return Some(connection);
        }
    }
    None
}

/// One of this computer's IPv4 networks that is up: its address, its broadcast, and its gateway.
struct Lan {
    broadcast: Ipv4Addr,
    gateway: Option<Ipv4Addr>,
}

fn networks() -> Vec<Lan> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    let flags = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_INCLUDE_GATEWAYS;
    let mut size = 16 * 1024u32;
    let mut buffer: Vec<u64> = Vec::new();
    let mut ok = false;
    for _ in 0..3 {
        buffer = vec![0u64; (size as usize).div_ceil(8)];
        let result = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_INET.0),
                flags,
                None,
                Some(buffer.as_mut_ptr().cast()),
                &mut size,
            )
        };
        match result {
            0 => {
                ok = true;
                break;
            }
            111 => continue,
            _ => break,
        }
    }
    let mut lans = Vec::new();
    if !ok {
        return lans;
    }
    let v4 = |socket: *const windows::Win32::Networking::WinSock::SOCKADDR| unsafe {
        let socket = socket.as_ref()?;
        (socket.sa_family == AF_INET).then(|| {
            let address = &*(std::ptr::from_ref(socket).cast::<SOCKADDR_IN>());
            Ipv4Addr::from(u32::from_be(address.sin_addr.S_un.S_addr))
        })
    };
    let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    unsafe {
        while let Some(this) = adapter.as_ref() {
            // Up, and not the loopback (IF_TYPE_SOFTWARE_LOOPBACK).
            if this.OperStatus == IfOperStatusUp && this.IfType != 24 {
                let gateway = this
                    .FirstGatewayAddress
                    .as_ref()
                    .and_then(|gateway| v4(gateway.Address.lpSockaddr))
                    .filter(|ip| !ip.is_unspecified());
                let mut unicast = this.FirstUnicastAddress;
                while let Some(address) = unicast.as_ref() {
                    if let Some(ip) = v4(address.Address.lpSockaddr)
                        && crate::share::is_private(ip)
                    {
                        let prefix = u32::from(address.OnLinkPrefixLength.min(32));
                        let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
                        lans.push(Lan {
                            broadcast: Ipv4Addr::from(u32::from(ip) | !mask),
                            gateway,
                        });
                    }
                    unicast = address.Next;
                }
            }
            adapter = this.Next;
        }
    }
    lans
}

/// Asks each network aloud for the phone with one of `ids`: the addresses that answered.
fn probe(lans: &[Lan], ids: &[&str]) -> Vec<IpAddr> {
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return Vec::new();
    };
    let _ = socket.set_broadcast(true);
    let mut targets: Vec<Ipv4Addr> = lans.iter().map(|lan| lan.broadcast).collect();
    targets.push(Ipv4Addr::BROADCAST);
    targets.dedup();
    for id in ids {
        let probe = serde_json::to_vec(&Probe {
            k: MAGIC.into(),
            id: (*id).to_owned(),
        })
        .unwrap_or_default();
        for target in &targets {
            let _ = socket.send_to(&probe, (*target, PORT));
        }
    }
    let mut found = Vec::new();
    let until = Instant::now() + PROBE;
    let mut buffer = [0u8; 512];
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        if left.is_zero() || socket.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match socket.recv_from(&mut buffer) {
            Ok((length, from)) => {
                let answer: Option<Found> = serde_json::from_slice(&buffer[..length]).ok();
                if answer.is_some_and(|answer| answer.k == MAGIC && answer.port == PORT)
                    && !found.contains(&from.ip())
                {
                    found.push(from.ip());
                }
            }
            Err(_) => break,
        }
    }
    found
}

fn computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Laptop".into())
}

/// Connects to `address` and greets the phone as `id`, by `secret`; `pairing` gives it its lasting id and secret.
fn connect(
    address: IpAddr,
    id: &str,
    secret: &[u8; 32],
    pairing: Option<()>,
) -> Option<Connection> {
    let mut stream = TcpStream::connect_timeout(&SocketAddr::new(address, PORT), CONNECT).ok()?;
    stream.set_read_timeout(Some(HANDSHAKE)).ok()?;
    stream.set_nodelay(true).ok()?;
    let ours = crate::share::session::random::<16>();
    let hello = Hello {
        k: MAGIC.into(),
        v: VERSION,
        id: id.to_owned(),
        n: base64url(&ours),
    };
    write_frame(&mut stream, &serde_json::to_vec(&hello).ok()?).ok()?;
    let answer: Answer =
        serde_json::from_slice(&read_frame_up_to(&mut stream, MAX_GREETING).ok()?).ok()?;
    let theirs = from_base64url(&answer.n).filter(|bytes| bytes.len() == 16)?;
    let base = hmac(secret, &key_input(&ours, &theirs));
    let mut send = Way::new(&hmac(&base, TO_PHONE))?;
    let mut receive = Way::new(&hmac(&base, TO_LAPTOP))?;
    let hi = Message::Hi {
        name: computer_name(),
    };
    write_frame(&mut stream, &send.seal(&hi.to_bytes())?).ok()?;
    let sealed = read_frame_up_to(&mut stream, MAX_GREETING).ok()?;
    let Some(Frame::Message(Message::Hi { name })) = Frame::parse(&receive.open(&sealed)?) else {
        return None;
    };
    // A name to show, not a page of text.
    let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    let paired = match pairing {
        Some(()) => {
            let id = base64url(&crate::share::session::random::<16>());
            let secret = crate::share::session::random::<32>();
            let paired = Message::Paired {
                id: id.clone(),
                secret: base64url(&secret),
            };
            write_frame(&mut stream, &send.seal(&paired.to_bytes())?).ok()?;
            Some((
                Phone {
                    id,
                    secret,
                    address: Some(address),
                },
                name.clone(),
            ))
        }
        None => None,
    };
    stream.set_read_timeout(Some(SILENT)).ok()?;
    let mut connection = Connection {
        stream,
        send,
        receive,
        address,
        paired: None,
    };
    // The name rides with the first event.
    PENDING_NAME.with(|pending| *pending.borrow_mut() = Some(name));
    if let Some((phone, _)) = paired {
        connection.paired = Some(phone);
    }
    Some(connection)
}

std::thread_local! {
    /// The phone's name from the greeting just made, for `keep` to tell.
    static PENDING_NAME: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

enum Gone {
    Closed,
    Island,
    Want(Option<Phone>, Option<[u8; 32]>),
}

/// Keeps the connection: sends what the island asks and pings, while a reader thread takes what comes.
fn keep(
    connection: Connection,
    id: Option<&str>,
    pairing: &mut Option<[u8; 32]>,
    from_island: &Receiver<Out>,
    back: &Sender<Out>,
    tell: &Tell,
    incoming: &Path,
) -> Gone {
    let Connection {
        stream,
        mut send,
        receive,
        address,
        paired,
    } = connection;
    let name = PENDING_NAME
        .with(|pending| pending.borrow_mut().take())
        .unwrap_or_else(|| "Phone".into());
    if let Some(phone) = &paired {
        tell.tell(Event::Paired {
            id: phone.id.clone(),
            secret: phone.secret,
            name: name.clone(),
            address,
        });
    }
    tell.tell(Event::Connected { name, address });
    let heard = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let Ok(reading) = stream.try_clone() else {
        return Gone::Closed;
    };
    {
        let (back, tell, heard, incoming) = (
            back.clone(),
            tell.clone(),
            heard.clone(),
            incoming.to_path_buf(),
        );
        let spawned = std::thread::Builder::new()
            .name("isle-link-read".into())
            .spawn(move || {
                efficient();
                read(reading, receive, &back, &tell, &heard, started, &incoming);
                let _ = back.send(Out::Closed);
            });
        if spawned.is_err() {
            return Gone::Closed;
        }
    }
    let mut writing = stream;
    let mut last_sent = Instant::now();
    let gone = loop {
        let since_heard = started.elapsed() - Duration::from_millis(heard.load(Ordering::Relaxed));
        if since_heard > SILENT {
            break Gone::Closed;
        }
        let wait = PING
            .saturating_sub(last_sent.elapsed())
            .max(Duration::from_millis(50));
        let sent = match from_island.recv_timeout(wait) {
            Ok(Out::Send(message)) => send_message(&mut writing, &mut send, &message),
            Ok(Out::File(path)) => send_file(&mut writing, &mut send, &path, tell),
            Ok(Out::Closed) => break Gone::Closed,
            Ok(Out::Look) => Ok(()),
            Ok(Out::Want(phone, new_pairing)) => {
                // The same phone: only the code on show changed; the connection stays.
                if phone.as_ref().map(|phone| phone.id.as_str()) == id && id.is_some() {
                    *pairing = new_pairing;
                    continue;
                }
                // Forgotten, or another phone: this connection ends (the phone told first).
                if phone.is_none() {
                    let _ = send_message(&mut writing, &mut send, &Message::Unpair);
                }
                break Gone::Want(phone, new_pairing);
            }
            Err(RecvTimeoutError::Timeout) => {
                if last_sent.elapsed() >= PING {
                    send_message(&mut writing, &mut send, &Message::Ping)
                } else {
                    Ok(())
                }
            }
            Err(RecvTimeoutError::Disconnected) => break Gone::Island,
        };
        if sent.is_err() {
            break Gone::Closed;
        }
        last_sent = Instant::now();
    };
    let _ = writing.shutdown(Shutdown::Both);
    // Files still waiting for the phone's word won't hear it on this connection.
    PENDING_SENDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    // The reader's Closed may still come: it is let be by the next wait.
    gone
}

fn send_message(stream: &mut TcpStream, way: &mut Way, message: &Message) -> io::Result<()> {
    let sealed = way
        .seal(&message.to_bytes())
        .ok_or(io::ErrorKind::InvalidData)?;
    write_frame(stream, &sealed)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Sends the file at `path`, in pieces; a file that can't be read is said to have failed, the link kept.
fn send_file(stream: &mut TcpStream, way: &mut Way, path: &Path, tell: &Tell) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let name = file_name(path);
    let opened = File::open(path).and_then(|file| Ok((file.metadata()?.len(), file)));
    let Ok((size, mut file)) = opened.and_then(|(size, file)| {
        if size > MAX_FILE {
            Err(io::ErrorKind::FileTooLarge.into())
        } else {
            Ok((size, file))
        }
    }) else {
        tell.tell(Event::Failed { name });
        return Ok(());
    };
    let id = (NEXT.fetch_add(1, Ordering::Relaxed) & 0xffff_ffff) as u32;
    send_message(
        stream,
        way,
        &Message::File {
            id,
            name: name.clone(),
            size,
        },
    )?;
    let mut buffer = vec![0u8; CHUNK];
    let mut sent = 0u64;
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                send_message(stream, way, &Message::Cancel { id })?;
                tell.tell(Event::Failed { name });
                return Ok(());
            }
        };
        sent += read as u64;
        let sealed = way
            .seal(&piece(id, &buffer[..read]))
            .ok_or(io::ErrorKind::InvalidData)?;
        write_frame(stream, &sealed)?;
    }
    if sent != size {
        send_message(stream, way, &Message::Cancel { id })?;
        tell.tell(Event::Failed { name });
        return Ok(());
    }
    send_message(stream, way, &Message::End { id })?;
    PENDING_SENDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((id, name));
    Ok(())
}

/// Files sent, waiting for the phone's Got.
static PENDING_SENDS: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());

/// A file coming in: where it is written, its name, its size, how much came.
struct Incoming {
    id: u32,
    temp: PathBuf,
    file: File,
    name: String,
    size: u64,
    came: u64,
}

/// Reads what the phone sends until the connection ends.
fn read(
    mut stream: TcpStream,
    mut way: Way,
    back: &Sender<Out>,
    tell: &Tell,
    heard: &AtomicU64,
    started: Instant,
    incoming: &Path,
) {
    let mut coming: Option<Incoming> = None;
    let drop_coming = |coming: &mut Option<Incoming>| {
        if let Some(gone) = coming.take() {
            drop(gone.file);
            let _ = std::fs::remove_file(&gone.temp);
        }
    };
    loop {
        let Ok(sealed) = read_frame(&mut stream) else {
            break;
        };
        let Some(plain) = way.open(&sealed) else {
            break;
        };
        heard.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
        match Frame::parse(&plain) {
            Some(Frame::Piece { id, bytes }) => {
                let Some(file) = coming.as_mut().filter(|file| file.id == id) else {
                    continue;
                };
                file.came += bytes.len() as u64;
                if file.came > file.size || file.file.write_all(&bytes).is_err() {
                    let name = file.name.clone();
                    drop_coming(&mut coming);
                    let _ = back.send(Out::Send(Message::Cancel { id }));
                    tell.tell(Event::Failed { name });
                }
            }
            Some(Frame::Message(Message::File { id, name, size })) => {
                drop_coming(&mut coming);
                let name = crate::share::files::sanitize(&name);
                let name = if name.is_empty() {
                    "file".to_owned()
                } else {
                    name
                };
                let _ = std::fs::create_dir_all(incoming);
                let temp = incoming.join(format!(
                    ".coming-{}",
                    base64url(&crate::share::session::random::<6>())
                ));
                let free = crate::share::free_space(incoming).unwrap_or(u64::MAX);
                match File::create(&temp) {
                    Ok(file) if size <= MAX_FILE && size < free.saturating_sub(512 << 20) => {
                        coming = Some(Incoming {
                            id,
                            temp,
                            file,
                            name,
                            size,
                            came: 0,
                        });
                    }
                    _ => {
                        let _ = std::fs::remove_file(&temp);
                        let _ = back.send(Out::Send(Message::Cancel { id }));
                        tell.tell(Event::Failed { name });
                    }
                }
            }
            Some(Frame::Message(Message::End { id })) => {
                let Some(file) = coming.take_if(|file| file.id == id) else {
                    continue;
                };
                let Incoming {
                    temp,
                    file,
                    name,
                    size,
                    came,
                    ..
                } = file;
                let flushed = file.sync_all().is_ok();
                drop(file);
                if !flushed || came != size {
                    let _ = std::fs::remove_file(&temp);
                    tell.tell(Event::Failed { name });
                    continue;
                }
                match crate::share::files::publish(&temp, incoming, &name) {
                    Ok(path) => {
                        let _ = back.send(Out::Send(Message::Got { id }));
                        tell.tell(Event::Received { path, name });
                    }
                    Err(_) => {
                        let _ = std::fs::remove_file(&temp);
                        tell.tell(Event::Failed { name });
                    }
                }
            }
            Some(Frame::Message(Message::Cancel { id })) => {
                if coming.as_ref().is_some_and(|file| file.id == id) {
                    let name = coming
                        .as_ref()
                        .map(|file| file.name.clone())
                        .unwrap_or_default();
                    drop_coming(&mut coming);
                    tell.tell(Event::Failed { name });
                } else if let Some(name) = take_pending(id) {
                    tell.tell(Event::Failed { name });
                }
            }
            Some(Frame::Message(Message::Got { id })) => {
                if let Some(name) = take_pending(id) {
                    tell.tell(Event::Sent { name });
                }
            }
            Some(Frame::Message(Message::Ping | Message::Hi { .. } | Message::Paired { .. })) => {}
            Some(Frame::Message(
                message @ (Message::Clip { .. } | Message::Text { .. } | Message::Link { .. }),
            )) => {
                let fits = match &message {
                    Message::Clip { text } | Message::Text { text } => text.len() <= MAX_TEXT,
                    Message::Link { url } => crate::link::is_link(url),
                    _ => false,
                };
                if fits {
                    tell.tell(Event::Said(message));
                }
            }
            Some(Frame::Message(message @ (Message::Battery { .. } | Message::Unpair))) => {
                tell.tell(Event::Said(message));
            }
            None => {}
        }
    }
    drop_coming(&mut coming);
}

fn take_pending(id: u32) -> Option<String> {
    let mut pending = PENDING_SENDS.lock().unwrap_or_else(PoisonError::into_inner);
    let at = pending.iter().position(|(sent, _)| *sent == id)?;
    Some(pending.remove(at).1)
}
