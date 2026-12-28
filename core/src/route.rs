//! How a session of a Relay server source reaches its machine: straight from
//! this computer, or through the server when the machine is on its network
//! only (`GET /api/entries/{id}/relay`, raw TCP bytes in a WebSocket).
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
    entry: String,
    mode: Mode,
}

#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// The server does not reach the machine: it may still be reached directly.
    Unreachable(String),
    Other(String),
}

impl Refusal {
    fn text(self) -> String {
        match self {
            Refusal::Unreachable(s) | Refusal::Other(s) => s,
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
    pub fn new(hub: Arc<Hub>, entry: &Entry, source: Mode) -> Option<Router> {
        let mode = Mode::of_entry(entry).unwrap_or(source);
        let gateway = entry.kind == Kind::Rdp && !entry.settings.get("gatewayUsage").and_then(|v| v.as_str()).unwrap_or("").is_empty();
        if mode == Mode::Never || gateway || entry.id.is_empty() || entry.kind == Kind::Pve {
            return None;
        }
        Some(Router {
            hub,
            entry: entry.id.clone(),
            mode,
        })
    }

    fn key(&self) -> String {
        format!("{}|{}", self.hub.base, self.entry)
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
        let other = |s: &str| Refusal::Other(s.to_owned());
        let base = match self.hub.base.split_once("://") {
            Some(("https", rest)) => format!("wss://{rest}"),
            Some(("http", rest)) => format!("ws://{rest}"),
            _ => return Err(other("adresse du serveur invalide")),
        };
        let mut url = format!("{base}/api/entries/{}/relay", crate::server::seg(&self.entry));
        if let Some(p) = port {
            url.push_str(&format!("?port={p}"));
        }
        let mut req = url.into_client_request().map_err(|_| other("adresse du serveur invalide"))?;
        let headers = req.headers_mut();
        headers.insert(
            "Authorization",
            format!("Bearer {}", self.hub.token.as_str())
                .parse()
                .map_err(|_| other("jeton invalide"))?,
        );
        headers.insert("Sec-WebSocket-Protocol", tungstenite::http::HeaderValue::from_static("relay-tcp"));
        let ws = match tokio::time::timeout(RELAY_TIME, tokio_tungstenite::connect_async(req)).await {
            Err(_) => return Err(other("le serveur ne répond pas")),
            Ok(Err(tungstenite::Error::Http(r))) => {
                return Err(refusal(
                    r.status().as_u16(),
                    r.headers().get("x-relay-status").and_then(|v| v.to_str().ok()),
                ))
            }
            // The text of other errors may hold the address asked for: not the token.
            Ok(Err(e)) => return Err(Refusal::Other(format!("tunnel refusé : {e}"))),
            Ok(Ok((ws, _))) => ws,
        };
        if let tokio_tungstenite::MaybeTlsStream::Plain(t) = ws.get_ref() {
            let _ = t.set_nodelay(true);
        } else if let tokio_tungstenite::MaybeTlsStream::Rustls(t) = ws.get_ref() {
            let _ = t.get_ref().0.set_nodelay(true);
        }
        let (local, far) = tokio::io::duplex(256 * 1024);
        tokio::spawn(pump(ws, far));
        Ok(local)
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

/// Copies both ways until one side ends; what was received is delivered first.
async fn pump(ws: Ws, far: DuplexStream) {
    let (mut sink, mut source) = ws.split();
    let (mut rd, mut wr) = tokio::io::split(far);
    let up = async {
        let mut buf = vec![0; 32 * 1024];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sink.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                        return;
                    }
                }
            }
        }
        let _ = sink.close().await;
    };
    let down = async {
        while let Some(Ok(m)) = source.next().await {
            match m {
                Message::Binary(b) => {
                    if wr.write_all(&b).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                // Pongs are queued by the library and leave with the next read.
                _ => {}
            }
        }
        let _ = wr.shutdown().await;
    };
    tokio::select! {
        _ = up => {}
        _ = down => {}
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
        assert!(Router::new(hub.clone(), &e, Mode::Auto).is_none(), "quick connection");
        e.id = "e1".into();
        assert_eq!(Router::new(hub.clone(), &e, Mode::Always).unwrap().mode, Mode::Always);
        assert!(Router::new(hub.clone(), &e, Mode::Never).is_none());
        e.settings.insert(SETTING.into(), "always".into());
        assert_eq!(Router::new(hub.clone(), &e, Mode::Never).unwrap().mode, Mode::Always);
        e.settings.insert(SETTING.into(), "never".into());
        assert!(Router::new(hub.clone(), &e, Mode::Always).is_none());
        e.settings.insert(SETTING.into(), "?".into());
        e.settings.insert("gatewayUsage".into(), "always".into());
        assert!(Router::new(hub, &e, Mode::Auto).is_none(), "RD gateway");
        for m in [Mode::Auto, Mode::Always, Mode::Never] {
            assert_eq!(Mode::from_key(m.key()), Some(m));
        }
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
