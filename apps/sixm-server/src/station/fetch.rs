//! Fetching a station's stream: the address checks and a small HTTP/1.0
//! client of our own.
//!
//! The server may run on a home network, so a station's address must not
//! reach into it: every host is resolved here, and refused unless every
//! address it has is public (no loopback, private, link-local, shared
//! (carrier NAT), multicast, documentation or reserved ranges, IPv4 inside IPv6
//! included). The connection then goes to those checked addresses, never to a
//! name looked up again, so a name that answers differently a moment later
//! changes nothing. Redirects are followed by hand, at most [`MAX_REDIRECTS`],
//! each checked the same way. Numeric host forms other than `a.b.c.d`
//! (`2130706433`, `0x7f.1`) are refused outright.
//!
//! The request is HTTP/1.0 (so the reply has no chunked encoding), without the
//! `Icy-MetaData` header (so the stream carries no song titles in between).
//! A reply is read at most [`MAX_BYTES_PER_SECOND`] after a short burst.
//!
//! Setting a fetch up (finding the host, connecting, TLS, the reply's head and
//! every redirect) has one deadline in all, [`SETUP`], and every wait on the
//! socket is cut into [`SLICE`]s, between which a fetch called off ends. Nobody
//! ever waits for a fetch's thread to end.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Redirects followed before giving up.
pub const MAX_REDIRECTS: usize = 5;
/// The longest station address taken.
pub const MAX_URL: usize = 1024;
/// The most of a stream read a second, once the first [`BURST`] is in: a
/// 320 kbit/s stream is 40 KiB a second.
pub const MAX_BYTES_PER_SECOND: u64 = 64 * 1024;
/// What may come at once at the start: stations send some seconds ahead.
const BURST: u64 = 256 * 1024;
/// The longest reply head (status line and headers).
const MAX_HEAD: usize = 16 * 1024;
const CONNECT: Duration = Duration::from_secs(8);
/// A stream silent this long is given up.
const READ: Duration = Duration::from_secs(15);
/// The longest one fetch's setup may take, all of it: finding the host,
/// connecting, TLS, the reply's head and every redirect.
pub const SETUP: Duration = Duration::from_secs(20);
/// The longest single wait on the socket: a fetch called off ends within it.
const SLICE: Duration = Duration::from_millis(100);

/// A station address, checked for its form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub https: bool,
    pub host: Host,
    pub port: u16,
    /// From the first `/`, the query included, the fragment left out.
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Host {
    Name(String),
    Ip(IpAddr),
}

impl Url {
    fn host_header(&self) -> String {
        let host = match &self.host {
            Host::Name(n) => n.clone(),
            Host::Ip(IpAddr::V4(a)) => a.to_string(),
            Host::Ip(IpAddr::V6(a)) => format!("[{a}]"),
        };
        let default = if self.https { 443 } else { 80 };
        if self.port == default { host } else { format!("{host}:{}", self.port) }
    }
}

impl std::fmt::Display for Url {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}://{}{}", if self.https { "https" } else { "http" }, self.host_header(), self.path)
    }
}

/// Reads a station address: `http://` or `https://`, a host, an optional
/// port and path. No user name or password, no spaces or control characters.
pub fn parse(text: &str) -> Result<Url, String> {
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_URL {
        return Err(format!("give an address of 1 to {MAX_URL} characters"));
    }
    if text.chars().any(|c| c.is_control() || c.is_whitespace() || !c.is_ascii()) {
        return Err("the address has spaces, control or non-ASCII characters".into());
    }
    let lower = text.to_ascii_lowercase();
    let (https, rest) = if lower.starts_with("https://") {
        (true, &text[8..])
    } else if lower.starts_with("http://") {
        (false, &text[7..])
    } else {
        return Err("the address must start with http:// or https://".into());
    };
    let rest = rest.split('#').next().unwrap_or_default();
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    if authority.contains('@') {
        return Err("no user name or password in the address".into());
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (inside, after) = v6.split_once(']').ok_or("an IPv6 address needs its closing ]")?;
        let ip: Ipv6Addr = inside.parse().map_err(|_| "not an IPv6 address")?;
        (Host::Ip(IpAddr::V6(ip)), after)
    } else {
        let (name, after) = match authority.find(':') {
            Some(i) => authority.split_at(i),
            None => (authority, ""),
        };
        (host_of(name)?, after)
    };
    let port = match port {
        "" => if https { 443 } else { 80 },
        p => p.strip_prefix(':').and_then(|n| n.parse::<u16>().ok()).filter(|n| *n != 0).ok_or("not a port")?,
    };
    let path = if path.is_empty() {
        "/".to_owned()
    } else if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_owned()
    };
    Ok(Url { https, host, port, path })
}

fn host_of(name: &str) -> Result<Host, String> {
    if name.is_empty() || name.len() > 253 {
        return Err("the address has no host".into());
    }
    if let Ok(ip) = name.parse::<Ipv4Addr>() {
        return Ok(Host::Ip(IpAddr::V4(ip)));
    }
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = name.split('.').collect();
    let ok = labels.iter().all(|l| {
        !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    if !ok {
        return Err("not a host name".into());
    }
    // A name whose last part is a number (`2130706433`, `127.1`, `0x7f.1`) is
    // an address in another form, which name lookups take: refused. No real
    // top-level domain is numeric.
    let last = labels.last().copied().unwrap_or_default();
    if last.bytes().all(|b| b.is_ascii_digit()) || (last.starts_with("0x") && last[2..].bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err("write an IPv4 address as four numbers a.b.c.d".into());
    }
    if name == "localhost" || name.ends_with(".localhost") {
        return Err("not a public address".into());
    }
    Ok(Host::Name(name))
}

/// Whether `ip` is a public internet address: nothing on this machine or a
/// local network, and nothing set aside.
pub fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => public_v4(a),
        IpAddr::V6(a) => public_v6(a),
    }
}

fn public_v4(a: Ipv4Addr) -> bool {
    let [b0, b1, b2, _] = a.octets();
    !(b0 == 0                                   // this network
        || b0 == 10                             // private
        || (b0 == 100 && (64..128).contains(&b1)) // shared, carrier NAT
        || b0 == 127                            // loopback
        || (b0 == 169 && b1 == 254)             // link-local
        || (b0 == 172 && (16..32).contains(&b1)) // private
        || (b0 == 192 && b1 == 0 && b2 == 0)    // protocol assignments
        || (b0 == 192 && b1 == 0 && b2 == 2)    // documentation
        || (b0 == 192 && b1 == 88 && b2 == 99)  // 6to4 relay
        || (b0 == 192 && b1 == 168)             // private
        || (b0 == 198 && (18..20).contains(&b1)) // benchmarking
        || (b0 == 198 && b1 == 51 && b2 == 100) // documentation
        || (b0 == 203 && b1 == 0 && b2 == 113)  // documentation
        || b0 >= 224) // multicast, reserved, broadcast
}

fn public_v6(a: Ipv6Addr) -> bool {
    let s = a.segments();
    // IPv4 inside IPv6: mapped (::ffff:a.b.c.d), the old compatible form
    // (::a.b.c.d), and the NAT64 prefixes. The IPv4 address decides.
    let embedded = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
    if s[..5] == [0; 5] && (s[5] == 0xffff || s[5] == 0) {
        return s[5] == 0xffff && public_v4(embedded(s[6], s[7]));
    }
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] || (s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1) {
        return public_v4(embedded(s[6], s[7]));
    }
    // 6to4 carries an IPv4 address too.
    if s[0] == 0x2002 {
        return public_v4(embedded(s[1], s[2]));
    }
    !(a.is_unspecified()
        || a.is_loopback()
        || (s[0] & 0xfe00) == 0xfc00   // unique local
        || (s[0] & 0xffc0) == 0xfe80   // link-local
        || (s[0] & 0xffc0) == 0xfec0   // old site-local
        || (s[0] & 0xff00) == 0xff00   // multicast
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        || (s[0] == 0x3fff && s[1] < 0x1000)  // documentation
        || (s[0] == 0x2001 && s[1] < 0x0200)  // protocol assignments, Teredo
        || (s[0] == 0x0100 && s[1..4] == [0, 0, 0])) // discard
}

/// The addresses to connect to for `url`: all of them public, or an error.
pub fn addresses(url: &Url) -> Result<Vec<SocketAddr>, String> {
    let found: Vec<SocketAddr> = match &url.host {
        Host::Ip(ip) => vec![SocketAddr::new(*ip, url.port)],
        Host::Name(n) => (n.as_str(), url.port).to_socket_addrs().map_err(|_| format!("{n} was not found"))?.collect(),
    };
    checked(found)
}

/// `found` if it is not empty and every address in it is public.
fn checked(found: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, String> {
    if found.is_empty() {
        return Err("the host has no address".into());
    }
    if found.iter().any(|a| !public(a.ip())) {
        return Err("the host is not on the public internet (a local or reserved address)".into());
    }
    Ok(found)
}

/// Where a redirect from `base` to `location` goes.
pub fn redirect(base: &Url, location: &str) -> Result<Url, String> {
    let location = location.trim();
    let lower = location.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return parse(location);
    }
    if lower.contains("://") {
        return Err("a redirect to something that is not http or https".into());
    }
    let scheme = if base.https { "https" } else { "http" };
    if let Some(rest) = location.strip_prefix("//") {
        return parse(&format!("{scheme}://{rest}"));
    }
    let path = if location.starts_with('/') {
        location.to_owned()
    } else {
        let dir = base.path.split('?').next().unwrap_or("/");
        let dir = &dir[..dir.rfind('/').map_or(0, |i| i + 1)];
        format!("{dir}{location}")
    };
    parse(&format!("{scheme}://{}{path}", base.host_header()))
}

/// The kinds of stream we play.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Mp3,
}

/// What a reply's `Content-Type` says we can play, or why not. No type at
/// all is tried as MP3.
pub fn kind_of(content_type: Option<&str>) -> Result<Kind, String> {
    let Some(t) = content_type else { return Ok(Kind::Mp3) };
    let t = t.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    match t.as_str() {
        "audio/mpeg" | "audio/mp3" | "audio/mpeg3" | "audio/x-mpeg" | "audio/x-mp3" | "audio/mpg"
        | "application/octet-stream" | "" => Ok(Kind::Mp3),
        "audio/aac" | "audio/aacp" | "audio/x-aac" | "audio/mp4" => {
            Err("the station sends AAC; only MP3 streams play for now (most stations offer one)".into())
        }
        "audio/x-mpegurl" | "application/x-mpegurl" | "application/vnd.apple.mpegurl" | "audio/x-scpls" | "audio/mpegurl" => {
            Err("that is a playlist: give the stream's own address, which the playlist lists".into())
        }
        other => Err(format!("the address sends {other}, not an MP3 stream")),
    }
}

/// A reply's head: status code and headers (names in lower case).
#[derive(Debug, PartialEq, Eq)]
pub struct Head {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// Reads a reply head (`HTTP/1.x NNN ...` or a station's `ICY NNN ...`).
pub fn parse_head(head: &[u8]) -> Result<Head, String> {
    let text = std::str::from_utf8(head).map_err(|_| "a reply head that is not text")?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut words = status_line.split(' ');
    let proto = words.next().unwrap_or_default();
    if !(proto.starts_with("HTTP/1.") || proto == "ICY") {
        return Err("not an HTTP reply".into());
    }
    let status = words.next().and_then(|c| c.parse::<u16>().ok()).ok_or("an HTTP reply without a status")?;
    let mut headers = Vec::new();
    for line in lines.filter(|l| !l.is_empty()) {
        let (name, value) = line.split_once(':').ok_or("a broken header line")?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    Ok(Head { status, headers })
}

/// A stream's body as it comes, at most [`MAX_BYTES_PER_SECOND`].
pub struct Body {
    /// What it plays (only MP3 for now).
    pub kind: Kind,
    reader: Capped<Box<dyn Read + Send>>,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

/// A reader that gives at most `rate` bytes a second after a `burst`, and
/// stops once `stop` is set.
pub struct Capped<R> {
    inner: R,
    rate: u64,
    burst: u64,
    started: Instant,
    taken: u64,
    stop: Arc<AtomicBool>,
}

impl<R: Read> Capped<R> {
    pub fn new(inner: R, rate: u64, burst: u64, stop: Arc<AtomicBool>) -> Self {
        Self { inner, rate, burst, started: Instant::now(), taken: 0, stop }
    }

    /// How many bytes may be read now, `elapsed` after the start.
    fn allowance(&self, elapsed: Duration) -> u64 {
        (self.burst + (elapsed.as_secs_f64() * self.rate as f64) as u64).saturating_sub(self.taken)
    }
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
            }
            let room = self.allowance(self.started.elapsed());
            if room > 0 {
                let n = buf.len().min(room as usize);
                let got = self.inner.read(&mut buf[..n])?;
                self.taken += got as u64;
                return Ok(got);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

trait Conn: Read + Write + Send {}
impl<T: Read + Write + Send> Conn for T {}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    Ok(Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| "TLS unavailable")?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

/// One fetch's setup: its deadline, and whether it was called off.
pub struct Setup {
    deadline: Instant,
    stop: Arc<AtomicBool>,
    /// Set up: from then on only `stop` and [`READ`] count.
    done: AtomicBool,
}

impl Setup {
    pub fn new(deadline: Instant, stop: Arc<AtomicBool>) -> Self {
        Self { deadline, stop, done: AtomicBool::new(false) }
    }

    /// The time the next step may take, at most `step`; an error once the
    /// setup was called off or its time is up.
    pub fn left(&self, now: Instant, step: Duration) -> Result<Duration, String> {
        if self.stop.load(Ordering::Acquire) {
            return Err("stopped".into());
        }
        if self.done.load(Ordering::Acquire) {
            return Ok(step);
        }
        let left = self.deadline.saturating_duration_since(now);
        if left < Duration::from_millis(1) {
            return Err(format!("the station took longer than {} s to answer", SETUP.as_secs()));
        }
        Ok(left.min(step))
    }

    fn finish(&self) {
        self.done.store(true, Ordering::Release);
    }
}

/// The socket, waited on a [`SLICE`] at a time: between slices a fetch that
/// was called off, ran out of setup time, or heard nothing for [`READ`] ends.
/// TLS runs on top of it, so it never sees the slices.
struct Sliced {
    tcp: TcpStream,
    setup: Arc<Setup>,
}

impl Sliced {
    fn wait<T>(&mut self, mut op: impl FnMut(&mut TcpStream) -> io::Result<T>) -> io::Result<T> {
        let began = Instant::now();
        loop {
            match op(&mut self.tcp) {
                Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
                    if let Err(why) = self.setup.left(Instant::now(), READ) {
                        let kind = if why == "stopped" { io::ErrorKind::Interrupted } else { io::ErrorKind::TimedOut };
                        return Err(io::Error::new(kind, why));
                    }
                    if began.elapsed() >= READ {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "the station went silent"));
                    }
                }
                r => return r,
            }
        }
    }
}

impl Read for Sliced {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.wait(|t| t.read(buf))
    }
}

impl Write for Sliced {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.wait(|t| t.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

/// Lookups and connects that can't be called off run on helper threads the
/// fetch stops waiting for; at most this many are alive at once, so a station
/// that keeps being set again can't pile them up.
pub const MOST_HELPERS: usize = 8;
static HELPERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many helper threads are alive.
pub fn helpers() -> usize {
    HELPERS.load(Ordering::Acquire)
}

/// Counts a helper thread while it lives.
struct Helper;

impl Helper {
    fn take() -> Result<Self, String> {
        HELPERS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < MOST_HELPERS).then_some(n + 1))
            .map(|_| Helper)
            .map_err(|_| "too many lookups and connects still ending; trying again later".into())
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        HELPERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Runs `work` on a counted helper thread and waits for it in slices, so a
/// stop or the setup's deadline ends the wait within [`SLICE`]; the thread
/// then ends by itself (its own step has a time limit).
fn on_helper<T: Send + 'static>(name: &str, setup: &Setup, work: impl FnOnce() -> T + Send + 'static) -> Result<Option<T>, String> {
    let helper = Helper::take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _helper = helper;
            let _ = tx.send(work());
        })
        .map_err(|e| e.to_string())?;
    loop {
        match rx.recv_timeout(setup.left(Instant::now(), SLICE)?) {
            Ok(done) => return Ok(Some(done)),
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// [`addresses`], with the lookup on a helper thread: it can't be called
/// off, so it is left to end by itself when the setup is.
fn resolve(url: &Url, setup: &Setup) -> Result<Vec<SocketAddr>, String> {
    let Host::Name(name) = &url.host else { return addresses(url) };
    let (n, port) = (name.clone(), url.port);
    match on_helper("sixm-station-dns", setup, move || (n.as_str(), port).to_socket_addrs().map(|a| a.collect::<Vec<_>>()))? {
        Some(Ok(found)) => checked(found),
        _ => Err(format!("{name} was not found")),
    }
}

/// Connects to the first of `at` that answers.
fn connect(url: &Url, at: &[SocketAddr], setup: &Arc<Setup>) -> Result<Box<dyn Conn>, String> {
    let mut last = String::from("no address");
    let mut tcp = None;
    for a in at {
        // On a helper: a stop ends the wait within a slice, and the connect
        // itself gives up after its own time.
        let (a, step) = (*a, setup.left(Instant::now(), CONNECT)?);
        match on_helper("sixm-station-connect", setup, move || TcpStream::connect_timeout(&a, step))? {
            Some(Ok(s)) => {
                tcp = Some(s);
                break;
            }
            Some(Err(e)) => last = e.to_string(),
            None => last = "the connect ended without an answer".into(),
        }
    }
    let tcp = tcp.ok_or_else(|| format!("could not connect: {last}"))?;
    tcp.set_read_timeout(Some(SLICE)).map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(SLICE)).map_err(|e| e.to_string())?;
    tcp.set_nodelay(true).ok();
    let sliced = Sliced { tcp, setup: setup.clone() };
    if !url.https {
        return Ok(Box::new(sliced));
    }
    let name = match &url.host {
        Host::Name(n) => rustls::pki_types::ServerName::try_from(n.clone()).map_err(|_| "not a host name for TLS")?,
        Host::Ip(ip) => rustls::pki_types::ServerName::IpAddress((*ip).into()),
    };
    let tls = rustls::ClientConnection::new(tls_config()?, name).map_err(|e| format!("TLS: {e}"))?;
    Ok(Box::new(rustls::StreamOwned::new(tls, sliced)))
}

/// Reads up to the end of the head; the head, and what came after it.
fn read_head(conn: &mut dyn Conn, setup: &Setup) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut got = Vec::with_capacity(4096);
    let mut buf = [0u8; 4096];
    loop {
        if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = got.split_off(i + 4);
            got.truncate(i);
            return Ok((got, rest));
        }
        if got.len() > MAX_HEAD {
            return Err("the reply's head is too long".into());
        }
        setup.left(Instant::now(), READ)?;
        let n = conn.read(&mut buf).map_err(|e| setup.left(Instant::now(), READ).err().unwrap_or_else(|| format!("no reply: {e}")))?;
        if n == 0 {
            // Closed by the host (or the setup ended meanwhile).
            return Err(setup.left(Instant::now(), READ).err().unwrap_or_else(|| "the connection closed before a reply".into()));
        }
        got.extend_from_slice(&buf[..n]);
    }
}

/// Opens a station's stream at `address`, following redirects; its body.
/// Its setup ends within [`SETUP`], and soon after `stop` is set.
pub fn open(address: &str, stop: Arc<AtomicBool>) -> Result<Body, String> {
    let url = parse(address)?;
    let setup = Arc::new(Setup::new(Instant::now() + SETUP, stop.clone()));
    open_from(url, &setup, &resolve, stop)
}

/// [`open`] from `url`, finding addresses with `find`.
fn open_from(mut url: Url, setup: &Arc<Setup>, find: &dyn Fn(&Url, &Setup) -> Result<Vec<SocketAddr>, String>, stop: Arc<AtomicBool>) -> Result<Body, String> {
    for _ in 0..=MAX_REDIRECTS {
        setup.left(Instant::now(), SETUP)?;
        let at = find(&url, setup)?;
        let mut conn = connect(&url, &at, setup)?;
        let request = format!(
            "GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: FasterMP-server-radio\r\nAccept: audio/mpeg, audio/*;q=0.5\r\nConnection: close\r\n\r\n",
            url.path, url.host_header()
        );
        conn.write_all(request.as_bytes())
            .and_then(|()| conn.flush())
            .map_err(|e| setup.left(Instant::now(), READ).err().unwrap_or_else(|| format!("could not ask: {e}")))?;
        let (head, rest) = read_head(conn.as_mut(), setup)?;
        let head = parse_head(&head)?;
        match head.status {
            200 => {
                if head.header("transfer-encoding").is_some_and(|t| !t.eq_ignore_ascii_case("identity")) {
                    return Err("the station answered in pieces (chunked), which is not supported".into());
                }
                let kind = kind_of(head.header("content-type"))?;
                // Set up: from now on a stream silent for READ is given up.
                setup.left(Instant::now(), READ)?;
                setup.finish();
                let reader: Box<dyn Read + Send> = Box::new(io::Cursor::new(rest).chain(conn));
                return Ok(Body { kind, reader: Capped::new(reader, MAX_BYTES_PER_SECOND, BURST, stop) });
            }
            301 | 302 | 303 | 307 | 308 => {
                let to = head.header("location").ok_or("a redirect without a Location")?;
                url = redirect(&url, to)?;
            }
            code => return Err(format!("the station answered {code}")),
        }
    }
    Err(format!("more than {MAX_REDIRECTS} redirects"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_ends_the_wait_on_a_helper_and_the_helper_ends_by_itself() {
        let stop = Arc::new(AtomicBool::new(false));
        let setup = Setup::new(Instant::now() + SETUP, stop.clone());
        let (started, stopper) = (Instant::now(), stop.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            stopper.store(true, Ordering::Release);
        });
        // A step that can't be called off: it takes 1.5 s whatever happens.
        let got = on_helper("test-helper", &setup, || std::thread::sleep(Duration::from_millis(1500)));
        assert!(got.is_err(), "a stop is an error, not an answer");
        assert!(started.elapsed() < Duration::from_millis(600), "ended {:?} in", started.elapsed());
        // The helper still counts while its step runs, and not after.
        assert!(helpers() >= 1);
        let until = Instant::now() + Duration::from_secs(5);
        while helpers() > 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(helpers() < MOST_HELPERS);
    }

    #[test]
    fn addresses_are_read_and_odd_ones_refused() {
        let u = parse("https://Radio.Example.com/live.mp3?x=1#t").unwrap();
        assert_eq!(u, Url { https: true, host: Host::Name("radio.example.com".into()), port: 443, path: "/live.mp3?x=1".into() });
        assert_eq!(u.to_string(), "https://radio.example.com/live.mp3?x=1");
        let u = parse("http://stream.example.org:8000").unwrap();
        assert_eq!((u.port, u.path.as_str(), u.https), (8000, "/", false));
        assert_eq!(u.to_string(), "http://stream.example.org:8000/");
        assert_eq!(parse("http://example.org?q").unwrap().path, "/?q");
        assert_eq!(parse("http://[2606:4700::1]:81/a").unwrap().host, Host::Ip("2606:4700::1".parse().unwrap()));
        assert_eq!(parse("http://93.184.216.34/a").unwrap().host, Host::Ip("93.184.216.34".parse().unwrap()));
        for bad in [
            "", "ftp://example.org/", "example.org/stream", "file:///etc/passwd", "http://",
            "http://user:pass@example.org/", "http://example.org@10.0.0.1/", "http://exa mple.org/",
            "http://example.org/a b", "http://example.org:0/", "http://example.org:99999/", "http://example.org:x/",
            "http://-bad.org/", "http://bad_name.org/", "http://[::1/", "http://[nope]/",
            // Numeric forms a name lookup would take as an address.
            "http://2130706433/", "http://127.1/", "http://0x7f.0.0.1/", "http://0x7f000001/", "http://10.0.1/",
            "http://localhost/", "http://radio.localhost:8000/", "http://ex\u{e4}mple.org/",
        ] {
            assert!(parse(bad).is_err(), "{bad:?} should be refused");
        }
        assert!(parse(&format!("http://example.org/{}", "a".repeat(MAX_URL))).is_err());
    }

    #[test]
    fn only_public_addresses_pass() {
        for ok in ["93.184.216.34", "1.1.1.1", "8.8.8.8", "100.63.255.255", "100.128.0.1", "172.32.0.1", "2606:4700:4700::1111", "2a00:1450:4001::1", "::ffff:8.8.8.8", "64:ff9b::808:808"] {
            assert!(public(ok.parse().unwrap()), "{ok} is public");
        }
        for no in [
            "0.0.0.0", "10.1.2.3", "100.64.0.1", "100.127.255.254", "127.0.0.1", "127.255.255.254", "169.254.169.254",
            "172.16.0.1", "172.31.255.255", "192.0.0.8", "192.0.2.1", "192.168.1.1", "198.18.0.1", "198.51.100.7",
            "203.0.113.9", "224.0.0.1", "239.255.255.250", "240.0.0.1", "255.255.255.255",
            "::", "::1", "fc00::1", "fd12:3456::1", "fe80::1", "fec0::1", "ff02::1", "2001:db8::1", "100::1",
            // IPv4 inside IPv6 is the IPv4 address it carries.
            "::ffff:127.0.0.1", "::ffff:192.168.0.1", "::127.0.0.1", "::10.0.0.1", "64:ff9b::7f00:1", "64:ff9b:1::a00:1",
            "2002:7f00:1::1", "2002:c0a8:101::1", "2001::1",
        ] {
            assert!(!public(no.parse().unwrap()), "{no} is not public");
        }
        // A host refused if any of its addresses is not public.
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert!(checked(vec![at("8.8.8.8:80")]).is_ok());
        assert!(checked(vec![at("8.8.8.8:80"), at("10.0.0.1:80")]).is_err());
        assert!(checked(vec![]).is_err());
        // An address given as a number is checked without a lookup.
        assert!(addresses(&parse("http://127.0.0.1:8000/").unwrap()).is_err());
        assert!(addresses(&parse("http://[::1]/").unwrap()).is_err());
        assert!(addresses(&parse("http://192.168.0.10/").unwrap()).is_err());
        assert_eq!(addresses(&parse("http://8.8.8.8:8000/").unwrap()).unwrap(), vec![at("8.8.8.8:8000")]);
    }

    #[test]
    fn redirects_resolve_against_where_they_came_from_and_are_checked() {
        let base = parse("https://radio.example.com:8443/live/stream.mp3?a=1").unwrap();
        let go = |to: &str| redirect(&base, to).map(|u| u.to_string());
        assert_eq!(go("http://cdn.example.net/s.mp3"), Ok("http://cdn.example.net/s.mp3".into()));
        assert_eq!(go("//cdn.example.net/s"), Ok("https://cdn.example.net/s".into()));
        assert_eq!(go("/other"), Ok("https://radio.example.com:8443/other".into()));
        assert_eq!(go("hi.mp3"), Ok("https://radio.example.com:8443/live/hi.mp3".into()));
        assert!(go("ftp://example.org/x").is_err());
        assert!(go("javascript://x").is_err());
        assert!(go("http://user@example.org/").is_err());
        // A redirect's address is checked as the first one was: into the
        // local network is refused before any connection.
        let into_home = redirect(&base, "http://192.168.1.1/admin").unwrap();
        assert!(addresses(&into_home).is_err());
        let into_loopback = redirect(&base, "http://[::ffff:127.0.0.1]:8080/").unwrap();
        assert!(addresses(&into_loopback).is_err());
        assert!(redirect(&base, "http://2130706433/").is_err());
    }

    #[test]
    fn reply_heads_and_kinds() {
        let h = parse_head(b"HTTP/1.0 302 Found\r\nLocation: /next\r\nContent-Type: text/html").unwrap();
        assert_eq!(h.status, 302);
        assert_eq!(h.header("location"), Some("/next"));
        let h = parse_head(b"ICY 200 OK\r\ncontent-type: audio/mpeg\r\nicy-br: 128").unwrap();
        assert_eq!((h.status, h.header("content-type")), (200, Some("audio/mpeg")));
        assert!(parse_head(b"SSH-2.0-OpenSSH").is_err());
        assert!(parse_head(b"HTTP/1.1 abc").is_err());
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nbroken").is_err());
        assert_eq!(kind_of(Some("audio/mpeg")), Ok(Kind::Mp3));
        assert_eq!(kind_of(Some("Audio/MPEG; charset=x")), Ok(Kind::Mp3));
        assert_eq!(kind_of(None), Ok(Kind::Mp3));
        assert!(kind_of(Some("audio/aacp")).unwrap_err().contains("AAC"));
        assert!(kind_of(Some("audio/x-mpegurl")).unwrap_err().contains("playlist"));
        assert!(kind_of(Some("text/html")).is_err());
        assert!(kind_of(Some("audio/ogg")).is_err());
    }

    #[test]
    fn a_reply_is_read_no_faster_than_the_cap_and_stops_when_told() {
        let stop = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let mut r = Capped::new(io::repeat(1), 1000, 500, stop.clone());
        assert_eq!(r.allowance(Duration::ZERO), 500);
        assert_eq!(r.allowance(Duration::from_secs(2)), 2500);
        let mut buf = [0u8; 4096];
        assert_eq!(r.read(&mut buf).unwrap(), 500, "the burst at once");
        assert_eq!(r.allowance(Duration::ZERO), 0);
        assert_eq!(r.allowance(Duration::from_millis(100)), 100);
        // Then no more than the rate allows: it waits rather than go over.
        let mut total = 500;
        for _ in 0..3 {
            total += r.read(&mut buf).unwrap() as u64;
            assert!(total <= 500 + started.elapsed().as_millis() as u64 + 1);
        }
        stop.store(true, Ordering::Release);
        assert!(r.read(&mut buf).is_err());
    }

    #[test]
    fn a_setup_has_one_deadline_and_stops_when_told() {
        let t = Instant::now();
        let stop = Arc::new(AtomicBool::new(false));
        let setup = Setup::new(t + Duration::from_secs(10), stop.clone());
        assert_eq!(setup.left(t, CONNECT), Ok(CONNECT), "a step gets its own limit while there is time");
        assert_eq!(setup.left(t + Duration::from_secs(7), CONNECT), Ok(Duration::from_secs(3)), "and never past the deadline");
        assert!(setup.left(t + Duration::from_secs(10), CONNECT).is_err());
        assert!(setup.left(t + Duration::from_secs(60), CONNECT).is_err());
        setup.finish();
        assert_eq!(setup.left(t + Duration::from_secs(60), READ), Ok(READ), "set up: the deadline is behind it");
        stop.store(true, Ordering::Release);
        assert_eq!(setup.left(t, CONNECT), Err("stopped".into()));
    }

    /// A host that takes the connection and never answers.
    fn silent_host() -> (std::net::TcpListener, SocketAddr) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        (l, a)
    }

    fn try_open(at: SocketAddr, deadline: Duration, stop: Arc<AtomicBool>) -> (Result<Body, String>, Duration) {
        let started = Instant::now();
        let setup = Arc::new(Setup::new(started + deadline, stop.clone()));
        let url = parse(&format!("http://radio.example.com:{}/live.mp3", at.port())).unwrap();
        let r = open_from(url, &setup, &|_, _| Ok(vec![at]), stop);
        (r, started.elapsed())
    }

    #[test]
    fn a_silent_host_is_given_up_at_the_deadline_not_after_each_step() {
        let (_l, at) = silent_host();
        let (r, took) = try_open(at, Duration::from_millis(400), Arc::new(AtomicBool::new(false)));
        assert!(r.err().is_some_and(|e| e.contains("took longer")), "gave up for the deadline");
        assert!(took < Duration::from_secs(3), "not READ ({READ:?}) per step: {took:?}");
    }

    #[test]
    fn a_setup_called_off_ends_at_once() {
        let (_l, at) = silent_host();
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            s.store(true, Ordering::Release);
        });
        let (r, took) = try_open(at, SETUP, stop);
        assert_eq!(r.err(), Some("stopped".into()));
        assert!(took < Duration::from_secs(3), "{took:?}");
    }

    #[test]
    fn a_host_that_answers_is_read_after_setup() {
        let (l, at) = silent_host();
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = c.read(&mut buf);
            let _ = c.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\n\r\nID3abc");
        });
        let (r, _) = try_open(at, Duration::from_secs(5), Arc::new(AtomicBool::new(false)));
        let mut body = r.unwrap();
        let mut got = Vec::new();
        body.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"ID3abc");
    }

    #[test]
    fn a_stream_called_off_while_silent_ends_within_a_slice() {
        let (l, at) = silent_host();
        let stop = Arc::new(AtomicBool::new(false));
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = c.read(&mut buf);
            let _ = c.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
            std::thread::sleep(Duration::from_secs(10));
        });
        let (r, _) = try_open(at, Duration::from_secs(5), stop.clone());
        let mut body = r.unwrap();
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            s.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let mut buf = [0u8; 64];
        assert_eq!(body.read(&mut buf).map_err(|e| e.kind()), Err(io::ErrorKind::Interrupted));
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    }
}
