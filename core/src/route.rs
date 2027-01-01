//! How a session of a Relay server source reaches its machine: straight from
//! this computer, or through the server when the machine is on its network
//! only (`GET /api/entries/{id}/relay`, raw TCP bytes in a WebSocket).
//!
//! The connection outlives a cut of the WebSocket (other network, proxy
//! restarted): see `carry`.
//!
//! Nothing is installed and the rest of the computer keeps its network: only
//! the connections opened here go through the server, which accepts the host
//! and port of the entry and nothing else.

use crate::model::{Entry, Kind};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, Message};
use zeroize::Zeroizing;

/// Setting of an entry that overrides the choice made for the source.
pub const SETTING: &str = "relayRoute";
/// Function announced by the server in `/api/me`.
pub const FEATURE: &str = "relay";
/// Same, for an address typed by hand (quick connection).
pub const QUICK: &str = "relay-quick";

const DIRECT_TIME: Duration = Duration::from_secs(4);
const RELAY_TIME: Duration = Duration::from_secs(15);
/// How long the way that worked for an entry is tried first.
const REMEMBER: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Auto,
    Always,
    Never,
}

impl Mode {
    /// `None` for an empty or unknown key (use the value above it).
    pub fn from_key(key: &str) -> Option<Mode> {
        match key {
            "auto" => Some(Mode::Auto),
            "always" => Some(Mode::Always),
            "never" => Some(Mode::Never),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Always => "always",
            Mode::Never => "never",
        }
    }

    pub fn of_entry(e: &Entry) -> Option<Mode> {
        Mode::from_key(e.settings.get(SETTING)?.as_str()?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    Direct,
    Relay,
}

/// A paired server able to carry connections.
#[derive(Clone)]
pub struct Hub {
    base: String,
    token: Zeroizing<String>,
}

impl Hub {
    pub fn new(base: &str, token: &str) -> Hub {
        Hub {
            base: base.trim_end_matches('/').to_owned(),
            token: Zeroizing::new(token.to_owned()),
        }
    }
}

/// Way to the machine of one entry.
#[derive(Clone)]
pub struct Router {
    hub: Arc<Hub>,
    /// Path of its WebSocket on the server, with a query for a quick connection.
    path: String,
    name: String,
    mode: Mode,
}

#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// The server does not reach the machine: it may still be reached directly.
    Unreachable(String),
    /// The server itself was not reached, or not for now.
    Lost(String),
    /// The connection to resume is over.
    Gone,
    Other(String),
}

impl Refusal {
    fn text(self) -> String {
        match self {
            Refusal::Unreachable(s) | Refusal::Lost(s) | Refusal::Other(s) => s,
            Refusal::Gone => "connexion terminée".into(),
        }
    }
}

type Ways = HashMap<String, (Way, Instant)>;

fn last_ways() -> MutexGuard<'static, Ways> {
    static WAYS: OnceLock<Mutex<Ways>> = OnceLock::new();
    WAYS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Address of a private network (or of this computer).
pub fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            a.is_private() || a.is_loopback() || a.is_link_local() || (o[0] == 100 && o[1] & 0xc0 == 64)
        }
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(v4) => is_private(v4.into()),
            None => a.is_loopback() || matches!(a.segments()[0] & 0xffc0, 0xfe80) || a.segments()[0] & 0xfe00 == 0xfc00,
        },
    }
}

fn addresses(host: &str) -> Vec<IpAddr> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    match host.parse() {
        Ok(ip) => vec![ip],
        Err(_) => (host, 0u16)
            .to_socket_addrs()
            .map(|a| a.map(|a| a.ip()).collect())
            .unwrap_or_default(),
    }
}

/// Order of the attempts in automatic mode. On the network of the server the
/// machine is reached directly. Elsewhere a private address belongs to the
/// network of the server: the same address here could be another machine.
fn order(server: &[IpAddr], target: &[IpAddr]) -> [Way; 2] {
    let at_home = !server.is_empty() && server.iter().all(|a| is_private(*a));
    let public = !target.is_empty() && target.iter().all(|a| !is_private(*a));
    if at_home || public {
        [Way::Direct, Way::Relay]
    } else {
        [Way::Relay, Way::Direct]
    }
}

impl Router {
    /// `None` when the entry never goes through the server.
    pub fn new(hub: Arc<Hub>, entry: &Entry, source: Mode, quick: bool) -> Option<Router> {
        let mode = Mode::of_entry(entry).unwrap_or(source);
        let gateway = entry.kind == Kind::Rdp && !entry.settings.get("gatewayUsage").and_then(|v| v.as_str()).unwrap_or("").is_empty();
        if mode == Mode::Never || gateway || entry.kind == Kind::Pve || (entry.id.is_empty() && !quick) {
            return None;
        }
        let path = if entry.id.is_empty() {
            let (host, port) = crate::nettools::entry_target(entry)?;
            let host: String = url::form_urlencoded::byte_serialize(host.as_bytes()).collect();
            format!("/api/relay?kind={}&host={host}&port={port}", entry.kind.as_str())
        } else {
            format!("/api/entries/{}/relay", crate::server::seg(&entry.id))
        };
        Some(Router {
            hub,
            path,
            name: entry.name.clone(),
            mode,
        })
    }

    fn key(&self) -> String {
        format!("{}{}", self.hub.base, self.path)
    }

    /// Ways to try, in order. Resolves names: not for the interface thread.
    pub fn ways(&self, host: &str) -> Vec<Way> {
        if self.mode == Mode::Always {
            return vec![Way::Relay];
        }
        let server = url::Url::parse(&self.hub.base).ok().and_then(|u| u.host_str().map(str::to_owned));
        let mut ways = order(&server.map(|s| addresses(&s)).unwrap_or_default(), &addresses(host));
        let known = last_ways()
            .get(&self.key())
            .filter(|(_, at)| at.elapsed() < REMEMBER)
            .map(|(w, _)| *w);
        if known == Some(ways[1]) {
            ways.reverse();
        }
        ways.to_vec()
    }

    /// Connects to `host:port`, the address of the entry.
    pub async fn connect(&self, host: &str, port: u16) -> Result<(Stream, Way), String> {
        let ways = {
            let (this, host) = (self.clone(), host.to_owned());
            tokio::task::spawn_blocking(move || this.ways(&host))
                .await
                .map_err(|e| e.to_string())?
        };
        let mut why = Vec::new();
        for way in &ways {
            let r = match way {
                Way::Direct => direct(host, port).await.map(Stream::Direct).map_err(Refusal::Unreachable),
                Way::Relay => self.relay(None).await.map(Stream::Relay),
            };
            match r {
                Ok(s) => {
                    last_ways().insert(self.key(), (*way, Instant::now()));
                    return Ok((s, *way));
                }
                Err(e) => why.push(match way {
                    Way::Direct => format!("direct : {}", e.text()),
                    Way::Relay => format!("par Relay : {}", e.text()),
                }),
            }
        }
        last_ways().remove(&self.key());
        Err(format!("{host}:{port} injoignable ({})", why.join(" ; ")))
    }

    /// Connection carried by the server (`port`: another port of a web entry).
    pub async fn open(&self, port: Option<u16>) -> Result<DuplexStream, String> {
        self.relay(port).await.map_err(Refusal::text)
    }

    async fn relay(&self, port: Option<u16>) -> Result<DuplexStream, Refusal> {
        let query = port.map(|p| format!("port={p}")).unwrap_or_default();
        let (ws, hello) = self.dial(&query).await?;
        let (local, far) = tokio::io::duplex(256 * 1024);
        tokio::spawn(carry(self.clone(), ws, hello, far));
        Ok(local)
    }

    /// Opens a WebSocket; without a greeting the server is a 0.4.0, unable to
    /// resume a connection.
    async fn dial(&self, query: &str) -> Result<(Ws, Option<Hello>), Refusal> {
        let other = |s: &str| Refusal::Other(s.to_owned());
        let base = match self.hub.base.split_once("://") {
            Some(("https", rest)) => format!("wss://{rest}"),
            Some(("http", rest)) => format!("ws://{rest}"),
            _ => return Err(other("adresse du serveur invalide")),
        };
        let mut url = format!("{base}{}", self.path);
        if !query.is_empty() {
            // The last `port` would not win on the server: a quick connection
            // keeps only the one asked for.
            if let (Some(i), true) = (url.rfind("&port="), query.starts_with("port=")) {
                url.truncate(i);
            }
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(query);
        }
        let mut req = url.into_client_request().map_err(|_| other("adresse du serveur invalide"))?;
        let headers = req.headers_mut();
        headers.insert(
            "Authorization",
            format!("Bearer {}", self.hub.token.as_str())
                .parse()
                .map_err(|_| other("jeton invalide"))?,
        );
        headers.insert(
            "Sec-WebSocket-Protocol",
            tungstenite::http::HeaderValue::from_static("relay-tcp.2, relay-tcp"),
        );
        let dial = async {
            let (mut ws, resp) = tokio_tungstenite::connect_async(req).await?;
            let v2 = resp.headers().get("sec-websocket-protocol").is_some_and(|p| p == "relay-tcp.2");
            let hello = match v2 {
                true => match ws.next().await {
                    Some(Ok(Message::Text(t))) => serde_json::from_str(t.as_str()).ok(),
                    Some(Err(e)) => return Err(e),
                    _ => return Err(tungstenite::Error::ConnectionClosed),
                },
                false => None,
            };
            Ok((ws, hello))
        };
        let (ws, hello) = match tokio::time::timeout(RELAY_TIME, dial).await {
            Err(_) => return Err(other("le serveur ne répond pas")),
            Ok(Err(tungstenite::Error::Http(r))) => {
                return Err(refusal(
                    r.status().as_u16(),
                    r.headers().get("x-relay-status").and_then(|v| v.to_str().ok()),
                ))
            }
            // The text of other errors may hold the address asked for: not the token.
            Ok(Err(e)) => return Err(Refusal::Lost(format!("tunnel refusé : {e}"))),
            Ok(Ok(x)) => x,
        };
        if let tokio_tungstenite::MaybeTlsStream::Plain(t) = ws.get_ref() {
            let _ = t.set_nodelay(true);
        } else if let tokio_tungstenite::MaybeTlsStream::Rustls(t) = ws.get_ref() {
            let _ = t.get_ref().0.set_nodelay(true);
        }
        Ok((ws, hello))
    }
}

/// Text of the connection statuses of the server.
pub(crate) fn status_text(status: &str) -> &'static str {
    match status {
        "refused" => "port fermé",
        "timeout" => "pas de réponse",
        "dns_error" => "nom introuvable",
        "unreachable" => "réseau injoignable",
        _ => "le serveur ne joint pas cette machine",
    }
}

fn refusal(status: u16, reason: Option<&str>) -> Refusal {
    match status {
        424 => Refusal::Unreachable(status_text(reason.unwrap_or("")).into()),
        401 => Refusal::Other("cet appareil n'est plus autorisé sur le serveur".into()),
        403 => Refusal::Other("adresse ou port non autorisé par le serveur".into()),
        404 => Refusal::Other("entrée inconnue du serveur, ou serveur trop ancien".into()),
        410 => Refusal::Gone,
        // Busy, or answered by a proxy while the server restarts.
        409 | 500..=599 => Refusal::Lost(format!("réponse {status} du serveur")),
        429 => Refusal::Other("trop de connexions par le serveur".into()),
        s => Refusal::Other(format!("réponse {s} du serveur")),
    }
}

async fn direct(host: &str, port: u16) -> Result<TcpStream, String> {
    match tokio::time::timeout(DIRECT_TIME, TcpStream::connect((host.trim(), port))).await {
        Err(_) => Err("pas de réponse".into()),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => Err("connexion refusée".into()),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(s)) => {
            let _ = s.set_nodelay(true);
            Ok(s)
        }
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

/// Time the server keeps a cut connection, in seconds (`Hello::hold` decides).
pub(crate) const HOLD: u64 = 120;

/// First message of the server (protocol `relay-tcp.2`).
#[derive(serde::Deserialize)]
struct Hello {
    id: String,
    /// Bytes of this side already given to the machine.
    received: u64,
    /// Time left to resume a cut connection, and period of the pings (seconds).
    hold: u64,
    ping: u64,
}

/// Cut of a connection carried by the server, for the interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cut {
    /// Cut: resumed as soon as the server answers.
    Lost,
    Resumed,
    /// Not resumed in time.
    Over,
}

type Observer = Box<dyn Fn(&str, Cut) + Send + Sync>;
static OBSERVER: OnceLock<Observer> = OnceLock::new();

/// Called with the name of the entry at each cut; once per program.
pub fn on_cut(f: impl Fn(&str, Cut) + Send + Sync + 'static) {
    let _ = OBSERVER.set(Box::new(f));
}

fn tell(name: &str, cut: Cut) {
    if let Some(f) = OBSERVER.get() {
        f(name, cut);
    }
}

/// Bytes kept until the server confirms them.
const WINDOW: usize = 1 << 20;
const FRAME: usize = 32 * 1024;
const ACK_BYTES: u64 = 64 * 1024;
const ACK_TIME: Duration = Duration::from_millis(300);

/// Both ways of a connection, kept across the WebSockets that carry it.
#[derive(Default)]
struct Flow {
    /// Bytes for the machine from `base`, not confirmed.
    out: std::collections::VecDeque<u8>,
    base: u64,
    sent: u64,
    /// The local side closed.
    fin: bool,
    /// Bytes given to the local side, and those the server knows of.
    received: u64,
    confirmed: u64,
}

impl Flow {
    /// Forgets the bytes received by the server; false: impossible count.
    fn confirm(&mut self, n: u64) -> bool {
        if n < self.base || n > self.sent {
            return false;
        }
        self.out.drain(..(n - self.base) as usize);
        self.base = n;
        true
    }

    fn next(&mut self) -> Option<Vec<u8>> {
        let from = (self.sent - self.base) as usize;
        let n = (self.out.len() - from).min(FRAME);
        if n == 0 {
            return None;
        }
        self.sent += n as u64;
        Some(self.out.range(from..from + n).copied().collect())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// One side ended the connection.
    Over,
    /// The WebSocket broke.
    Broken,
}

/// Carries a connection until one side ends it. When the WebSocket breaks, a
/// new one resumes it: the server keeps the machine connected meanwhile, and
/// each side sends again what the other has not received.
async fn carry(router: Router, ws: Ws, hello: Option<Hello>, far: DuplexStream) {
    let (mut rd, mut wr) = tokio::io::split(far);
    let mut flow = Flow::default();
    let mut ws = ws;
    loop {
        let end = one(ws, hello.as_ref().map(|h| h.ping), &mut flow, &mut rd, &mut wr).await;
        let (End::Broken, Some(h)) = (end, &hello) else { break };
        tell(&router.name, Cut::Lost);
        match resume(&router, h, &mut flow).await {
            Some(w) => ws = w,
            None => {
                tell(&router.name, Cut::Over);
                break;
            }
        }
        tell(&router.name, Cut::Resumed);
    }
    let _ = wr.shutdown().await;
}

async fn resume(router: &Router, h: &Hello, flow: &mut Flow) -> Option<Ws> {
    let limit = Instant::now() + Duration::from_secs(h.hold);
    let mut pause = Duration::from_millis(300);
    while Instant::now() < limit {
        match router.dial(&format!("resume={}&received={}", h.id, flow.received)).await {
            Ok((ws, Some(back))) => {
                if !flow.confirm(back.received) {
                    return None;
                }
                flow.sent = flow.base;
                flow.confirmed = flow.received;
                return Some(ws);
            }
            Err(Refusal::Lost(_)) => {}
            // No answer in time (`Other`) is worth another try too.
            Err(Refusal::Other(s)) if s.contains("ne répond pas") => {}
            _ => return None,
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_secs(3));
    }
    None
}

/// One WebSocket. `ping` is the period of the signals of the server
/// (protocol 2); without it nothing is confirmed.
async fn one(ws: Ws, ping: Option<u64>, flow: &mut Flow, rd: &mut (impl AsyncRead + Unpin), wr: &mut (impl AsyncWrite + Unpin)) -> End {
    use tokio::sync::Notify;
    let v2 = ping.is_some();
    let (mut sink, mut source) = ws.split();
    let flow = Mutex::new(flow);
    let lock = || flow.lock().unwrap_or_else(|e| e.into_inner());
    // Something to send; room for more.
    let (wake, room) = (Notify::new(), Notify::new());
    let seen = Mutex::new(Instant::now());

    let read = async {
        let mut buf = vec![0; FRAME];
        loop {
            while lock().out.len() >= WINDOW {
                room.notified().await;
            }
            if lock().fin {
                return std::future::pending::<End>().await;
            }
            // Nothing is lost when this future is dropped: see `read`.
            let n = rd.read(&mut buf).await.unwrap_or(0);
            {
                let mut f = lock();
                f.out.extend(&buf[..n]);
                f.fin = n == 0;
            }
            wake.notify_one();
        }
    };
    let send = async {
        let mut due = None::<Instant>;
        loop {
            let next = {
                let mut f = lock();
                let late = f.received - f.confirmed;
                if v2 && late > 0 && (late >= ACK_BYTES || due.is_some_and(|d| d <= Instant::now())) {
                    f.confirmed = f.received;
                    due = None;
                    Some(Message::Text(format!("a{}", f.received).into()))
                } else {
                    if v2 && late > 0 && due.is_none() {
                        due = Some(Instant::now() + ACK_TIME);
                    }
                    f.next().map(|b| Message::Binary(b.into()))
                }
            };
            match next {
                Some(m) => {
                    if sink.send(m).await.is_err() {
                        return End::Broken;
                    }
                    if !v2 {
                        let mut f = lock();
                        let sent = f.sent;
                        f.confirm(sent);
                        drop(f);
                        room.notify_one();
                    }
                }
                None if lock().fin => {
                    // Closing with the code 1000 ends the connection for good.
                    let bye = tungstenite::protocol::CloseFrame {
                        code: tungstenite::protocol::frame::coding::CloseCode::Normal,
                        reason: "".into(),
                    };
                    let _ = sink.send(Message::Close(Some(bye))).await;
                    return End::Over;
                }
                None => {
                    let wait = due.map_or(Duration::from_secs(3600), |d| d.saturating_duration_since(Instant::now()));
                    let _ = tokio::time::timeout(wait, wake.notified()).await;
                }
            }
        }
    };
    let receive = async {
        while let Some(Ok(m)) = source.next().await {
            *seen.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            match m {
                Message::Binary(b) => {
                    let mut left = &b[..];
                    while !left.is_empty() {
                        // Counted at once: this future may be dropped at the next wait.
                        match wr.write(left).await {
                            Ok(n) if n > 0 => {
                                left = &left[n..];
                                lock().received += n as u64;
                                wake.notify_one();
                            }
                            _ => {
                                lock().fin = true;
                                wake.notify_one();
                                return std::future::pending::<End>().await;
                            }
                        }
                    }
                }
                Message::Text(t) if v2 => {
                    let n = t.as_str().strip_prefix('a').and_then(|n| n.parse().ok());
                    if !n.is_some_and(|n| lock().confirm(n)) {
                        return End::Over;
                    }
                    room.notify_one();
                }
                Message::Close(c) => {
                    use tungstenite::protocol::frame::coding::CloseCode;
                    return match c.map(|c| c.code) {
                        Some(CloseCode::Normal | CloseCode::Policy) => End::Over,
                        _ => End::Broken,
                    };
                }
                // Pongs are queued by the library and leave with the next read.
                _ => {}
            }
        }
        End::Broken
    };
    // A dead network says nothing: the pings of the server stop coming. The
    // confirmations tell it sooner while the user types.
    let watch = async {
        let Some(ping) = ping.map(Duration::from_secs) else {
            return std::future::pending::<End>().await;
        };
        let mut asked = None::<(u64, Instant)>;
        loop {
            tokio::time::sleep(Duration::from_secs(1).min(ping)).await;
            let quiet = seen.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
            let (base, waiting) = {
                let f = lock();
                (f.base, f.sent > f.base)
            };
            match asked {
                Some((b, at)) if waiting && b == base => {
                    if at.elapsed() > Duration::from_secs(8) && quiet > Duration::from_secs(8) {
                        return End::Broken;
                    }
                }
                _ => asked = waiting.then(|| (base, Instant::now())),
            }
            if quiet > ping * 2 + Duration::from_secs(5) {
                return End::Broken;
            }
        }
    };
    tokio::select! {
        e = read => e,
        e = send => e,
        e = receive => e,
        e = watch => e,
    }
}

/// Connection to a machine, whatever the way.
pub enum Stream {
    Direct(TcpStream),
    Relay(DuplexStream),
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Direct(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Relay(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Stream::Direct(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Relay(s) => Pin::new(s).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Direct(s) => Pin::new(s).poll_flush(cx),
            Stream::Relay(s) => Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Direct(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Relay(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Local door for a component that opens its own socket (the RDP control):
/// closed with the session, and answering to this program only.
pub struct Door {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Door {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Door {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Opens a door to the machine of `router`; `first` is a connection already
    /// made, given to the first caller.
    pub async fn open(router: Router, host: &str, first: Option<DuplexStream>) -> Result<Door, String> {
        let ln = TcpListener::bind((loopback_for(host), 0))
            .await
            .map_err(|e| format!("port local : {e}"))?;
        let addr = ln.local_addr().map_err(|e| e.to_string())?;
        let task = tokio::spawn(async move {
            let mut first = first;
            let mut open = tokio::task::JoinSet::new();
            loop {
                let Ok((socket, peer)) = ln.accept().await else { return };
                while open.try_join_next().is_some() {}
                if !peer::allowed(peer, addr) {
                    continue;
                }
                let (router, ready) = (router.clone(), first.take());
                open.spawn(async move {
                    let far = match ready {
                        Some(s) => Ok(s),
                        None => router.open(None).await,
                    };
                    if let Ok(far) = far {
                        join(socket, far).await;
                    }
                });
            }
        });
        Ok(Door { addr, task })
    }
}

async fn join(mut socket: TcpStream, mut far: impl AsyncRead + AsyncWrite + Unpin) {
    let _ = socket.set_nodelay(true);
    let _ = tokio::io::copy_bidirectional(&mut socket, &mut far).await;
}

/// Loopback address of its own for each machine: Windows remembers the accepted
/// RDP certificates by server name.
fn loopback_for(host: &str) -> Ipv4Addr {
    use sha2::Digest;
    let h = sha2::Sha256::digest(host.trim().to_lowercase().as_bytes());
    Ipv4Addr::new(127, 1 + h[0] % 254, h[1], 1 + h[2] % 254)
}

/// Result of [`Router::door`].
pub enum Reach {
    /// Reached from this computer: the component connects by itself.
    Direct,
    Relay(Door),
}

impl Router {
    /// Chooses the way for a component that opens its own socket.
    pub async fn door(&self, host: &str, port: u16) -> Result<Reach, String> {
        Ok(match self.connect(host, port).await? {
            (Stream::Relay(s), _) => Reach::Relay(Door::open(self.clone(), host, Some(s)).await?),
            (Stream::Direct(_), _) => Reach::Direct,
        })
    }
}

/// SOCKS5 proxy of the web tabs that go through the server: the machine of an
/// entry through Relay, everything else straight from this computer.
pub struct WebProxy {
    addr: SocketAddr,
    hosts: Arc<Mutex<HashMap<String, Router>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for WebProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn host_key(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_lowercase()
}

impl WebProxy {
    pub async fn start() -> Result<WebProxy, String> {
        let ln = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| format!("port local : {e}"))?;
        let addr = ln.local_addr().map_err(|e| e.to_string())?;
        let hosts: Arc<Mutex<HashMap<String, Router>>> = Default::default();
        let known = hosts.clone();
        let task = tokio::spawn(async move {
            let mut open = tokio::task::JoinSet::new();
            loop {
                let Ok((socket, peer)) = ln.accept().await else { return };
                while open.try_join_next().is_some() {}
                if peer::allowed(peer, addr) {
                    open.spawn(serve(socket, known.clone()));
                }
            }
        });
        Ok(WebProxy { addr, hosts, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Sends `host:port`, the address of an entry, through its server. The
    /// other ports of the machine follow the last entry opened.
    pub fn add(&self, host: &str, port: u16, router: Router) {
        let mut hosts = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        hosts.insert(format!("{}|{port}", host_key(host)), router.clone());
        hosts.insert(host_key(host), router);
    }
}

async fn serve(mut socket: TcpStream, hosts: Arc<Mutex<HashMap<String, Router>>>) {
    use crate::tunnel::socks;
    let asked = tokio::time::timeout(Duration::from_secs(20), socks::request(&mut socket)).await;
    let Ok(Ok((host, port))) = asked else { return };
    let router = {
        let (hosts, host) = (hosts.lock().unwrap_or_else(|e| e.into_inner()), host_key(&host));
        hosts.get(&format!("{host}|{port}")).or_else(|| hosts.get(&host)).cloned()
    };
    let far = match router {
        Some(r) => r.open(Some(port)).await.map(Stream::Relay),
        None => direct(&host, port).await.map(Stream::Direct),
    };
    match far {
        Ok(far) => {
            socks::reply(&mut socket, socks::OK).await;
            join(socket, far).await;
        }
        Err(_) => socks::reply(&mut socket, socks::UNREACHABLE).await,
    }
}

/// The local ports only answer to this program and the processes it started
/// (WebView2): another user or program of the computer gets nothing.
mod peer {
    use std::net::SocketAddr;

    #[cfg(not(windows))]
    pub fn allowed(_: SocketAddr, _: SocketAddr) -> bool {
        true
    }

    #[cfg(windows)]
    pub fn allowed(peer: SocketAddr, local: SocketAddr) -> bool {
        // The table is updated just after the connection: a second look is enough.
        let pid = owner(peer, local).or_else(|| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            owner(peer, local)
        });
        pid.is_some_and(family)
    }

    #[cfg(windows)]
    fn owner(peer: SocketAddr, local: SocketAddr) -> Option<u32> {
        use windows::Win32::NetworkManagement::IpHelper::{
            GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
        };
        const AF_INET: u32 = 2;
        let (SocketAddr::V4(peer), SocketAddr::V4(local)) = (peer, local) else {
            return None;
        };
        let mut size = 0u32;
        let mut buf: Vec<u32> = Vec::new();
        for _ in 0..4 {
            let r = unsafe {
                GetExtendedTcpTable(
                    (!buf.is_empty()).then_some(buf.as_mut_ptr().cast()),
                    &mut size,
                    false,
                    AF_INET,
                    TCP_TABLE_OWNER_PID_CONNECTIONS,
                    0,
                )
            };
            if r == 0 && !buf.is_empty() {
                let rows = unsafe {
                    let t = buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
                    let first = std::ptr::addr_of!((*t).table).cast::<MIB_TCPROW_OWNER_PID>();
                    std::slice::from_raw_parts(first, (*t).dwNumEntries as usize)
                };
                let same = |ip: u32, port: u32, a: &std::net::SocketAddrV4| {
                    ip.to_ne_bytes() == a.ip().octets() && u16::from_be(port as u16) == a.port()
                };
                return rows
                    .iter()
                    .find(|r| same(r.dwLocalAddr, r.dwLocalPort, &peer) && same(r.dwRemoteAddr, r.dwRemotePort, &local))
                    .map(|r| r.dwOwningPid);
            }
            // Room for connections opened meanwhile.
            size += 4096;
            buf = vec![0; size as usize / 4 + 1];
            size = (buf.len() * 4) as u32;
        }
        None
    }

    /// This process or one of its descendants.
    #[cfg(windows)]
    fn family(pid: u32) -> bool {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
        };
        let me = std::process::id();
        if pid == me {
            return true;
        }
        let mut parents = std::collections::HashMap::new();
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return false;
            };
            let mut e = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut more = Process32FirstW(snap, &mut e).is_ok();
            while more {
                parents.insert(e.th32ProcessID, e.th32ParentProcessID);
                more = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        let mut cur = pid;
        for _ in 0..8 {
            match parents.get(&cur) {
                Some(p) if *p == me => return true,
                Some(p) => cur = *p,
                None => return false,
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ips(l: &[&str]) -> Vec<IpAddr> {
        l.iter().map(|s| s.parse().unwrap()).collect()
    }

    #[test]
    fn automatic_order() {
        let (home, away) = (ips(&["10.0.0.5"]), ips(&["203.0.113.5", "2001:db8::5"]));
        let private = ips(&["10.0.0.20"]);
        // On the network of the server: directly.
        assert_eq!(order(&home, &private)[0], Way::Direct);
        // Elsewhere, 10.0.0.20 could be someone else's machine.
        assert_eq!(order(&away, &private)[0], Way::Relay);
        assert_eq!(order(&away, &[])[0], Way::Relay, "name only known by the server");
        assert_eq!(order(&away, &ips(&["198.51.100.7"]))[0], Way::Direct);
        assert_eq!(order(&[], &private)[0], Way::Relay);
    }

    #[test]
    fn private_addresses() {
        for a in [
            "10.1.2.3",
            "127.0.0.1",
            "169.254.1.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(is_private(a.parse().unwrap()), "{a}");
        }
        // Shared address space of the operators (RFC 6598), and the address after it.
        assert!(is_private(Ipv4Addr::new(100, 64, 0, 1).into()));
        assert!(!is_private(Ipv4Addr::new(100, 128, 0, 1).into()));
        for a in ["203.0.113.1", "2001:db8::1", "::ffff:203.0.113.1"] {
            assert!(!is_private(a.parse().unwrap()), "{a}");
        }
    }

    #[test]
    fn entry_choice() {
        let hub = Arc::new(Hub::new("https://relay.example.com/", "rlt_x"));
        let mut e = Entry::new(Kind::Rdp);
        assert!(Router::new(hub.clone(), &e, Mode::Auto, false).is_none(), "older server");
        e.id = "e1".into();
        assert_eq!(Router::new(hub.clone(), &e, Mode::Always, false).unwrap().mode, Mode::Always);
        assert!(Router::new(hub.clone(), &e, Mode::Never, false).is_none());
        e.settings.insert(SETTING.into(), "always".into());
        assert_eq!(Router::new(hub.clone(), &e, Mode::Never, false).unwrap().mode, Mode::Always);
        e.settings.insert(SETTING.into(), "never".into());
        assert!(Router::new(hub.clone(), &e, Mode::Always, false).is_none());
        e.settings.insert(SETTING.into(), "?".into());
        e.settings.insert("gatewayUsage".into(), "always".into());
        assert!(Router::new(hub, &e, Mode::Auto, false).is_none(), "RD gateway");
        for m in [Mode::Auto, Mode::Always, Mode::Never] {
            assert_eq!(Mode::from_key(m.key()), Some(m));
        }
    }

    #[test]
    fn quick_connections() {
        let hub = Arc::new(Hub::new("https://relay.example.com", "rlt_x"));
        let mut e = Entry::new(Kind::Ssh);
        (e.host, e.port) = ("srv-lab-01".into(), 2222);
        let r = Router::new(hub.clone(), &e, Mode::Auto, true).unwrap();
        assert_eq!(r.path, "/api/relay?kind=ssh&host=srv-lab-01&port=2222");
        let mut w = Entry::new(Kind::Web);
        w.url = "https://[2001:db8::1]:8443/ui".into();
        let r = Router::new(hub, &w, Mode::Auto, true).unwrap();
        assert_eq!(r.path, "/api/relay?kind=web&host=2001%3Adb8%3A%3A1&port=8443");
    }

    #[test]
    fn unconfirmed_bytes_are_kept() {
        let mut f = Flow::default();
        f.out.extend(0..100u8);
        assert_eq!(f.next().unwrap().len(), 100);
        assert!(f.next().is_none());
        assert!(f.confirm(40) && !f.confirm(39) && !f.confirm(101));
        f.sent = f.base;
        assert_eq!(f.next().unwrap(), (40..100).collect::<Vec<u8>>());
    }

    #[test]
    fn loopback_addresses() {
        let (a, b) = (loopback_for("srv-lab-01"), loopback_for("srv-lab-02"));
        assert!(a.is_loopback() && b.is_loopback() && a != b);
        assert_eq!(a, loopback_for(" SRV-LAB-01 "));
    }

    #[test]
    fn refusals() {
        assert!(matches!(refusal(424, Some("refused")), Refusal::Unreachable(s) if s.contains("fermé")));
        assert!(matches!(refusal(401, None), Refusal::Other(_)));
    }
}
