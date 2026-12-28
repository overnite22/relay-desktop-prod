//! SSH tunnels (port forwarding) on an authenticated connection: local (-L),
//! remote (-R) and dynamic SOCKS5 (-D), defined per entry in
//! `settings.tunnels`. A [`Board`] holds the tunnels of one connection: the UI
//! reads their state and starts or stops them, the connection runs them and
//! closes everything when it ends.

use russh::client::{self, ChannelOpenHandle, Handle, Msg};
use russh::{Channel, ChannelOpenFailure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{ready, Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

const LOOPBACK: &str = "127.0.0.1";
const MAX_TUNNELS: usize = 50;
/// Time left to the server to open a channel or a port.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    /// Port of this PC, destination reached from the server (-L).
    #[default]
    Local,
    /// Port of the server, destination reached from this PC (-R).
    Remote,
    /// SOCKS5 proxy on this PC (-D).
    Dynamic,
}

impl Direction {
    pub const ALL: [Direction; 3] = [Direction::Local, Direction::Remote, Direction::Dynamic];

    pub fn label(self) -> &'static str {
        match self {
            Direction::Local => "Local (-L)",
            Direction::Remote => "Distant (-R)",
            Direction::Dynamic => "Dynamique SOCKS5 (-D)",
        }
    }
}

/// One item of `settings.tunnels`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Tunnel {
    #[serde(rename = "type")]
    pub direction: Direction,
    pub name: String,
    /// Empty: 127.0.0.1.
    pub listen_host: String,
    /// 0: chosen by the system (or by the server for -R).
    pub listen_port: u16,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub dest_host: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub dest_port: u16,
    /// Opened with the session.
    pub auto: bool,
}

fn is_zero(v: &u16) -> bool {
    *v == 0
}

/// `host:port`, with brackets around an IPv6 address.
fn join(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn bare(host: &str) -> &str {
    let h = host.trim();
    h.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(h)
}

impl Tunnel {
    /// Listening address: 127.0.0.1 unless the user chose another one.
    pub fn listen_addr(&self) -> &str {
        match bare(&self.listen_host) {
            "" | "localhost" => LOOPBACK,
            "*" => "0.0.0.0",
            h => h,
        }
    }

    fn loopback(&self) -> bool {
        self.listen_addr().parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// Warning about a tunnel reachable by other machines.
    pub fn exposure(&self) -> Option<String> {
        if self.loopback() {
            return None;
        }
        let a = self.listen_addr();
        Some(match self.direction {
            Direction::Remote => format!(
                "Attention : {a} rend ce port accessible depuis le réseau du serveur (si GatewayPorts l'autorise). 127.0.0.1 le réserve au serveur."
            ),
            Direction::Dynamic => format!(
                "Attention : {a} ouvre ce proxy, sans mot de passe, à toutes les machines du réseau de ce poste. 127.0.0.1 le réserve à ce poste."
            ),
            Direction::Local => format!(
                "Attention : {a} ouvre ce tunnel à toutes les machines du réseau de ce poste. 127.0.0.1 le réserve à ce poste."
            ),
        })
    }

    pub fn label(&self) -> String {
        if self.name.is_empty() {
            self.route(self.listen_port)
        } else {
            self.name.clone()
        }
    }

    /// `127.0.0.1:8080 → db:5432`; `port`: the port really opened.
    pub fn route(&self, port: u16) -> String {
        let port = if port == 0 { self.listen_port } else { port };
        let listen = if port == 0 {
            format!("{} (port automatique)", self.listen_addr())
        } else {
            join(self.listen_addr(), port)
        };
        match self.direction {
            Direction::Local => format!("{listen} → {}", join(bare(&self.dest_host), self.dest_port)),
            Direction::Remote => format!("serveur {listen} → {}", join(bare(&self.dest_host), self.dest_port)),
            Direction::Dynamic => format!("SOCKS5 {listen}"),
        }
    }

    /// Address to open in a browser when the destination is a usual web port.
    pub fn web_url(&self, port: u16) -> Option<String> {
        let scheme = match (self.direction, self.dest_port) {
            (Direction::Local, 443 | 4443 | 8006 | 8443 | 9443 | 10443) => "https",
            (
                Direction::Local,
                80 | 81 | 3000 | 5000 | 5601 | 8000 | 8008 | 8080 | 8081 | 8088 | 8096 | 8123 | 8888 | 9000 | 9090 | 9200 | 15672,
            ) => "http",
            _ => return None,
        };
        let host = match self.listen_addr() {
            "0.0.0.0" => LOOPBACK,
            "::" => "::1",
            h => h,
        };
        (port > 0).then(|| format!("{scheme}://{}", join(host, port)))
    }

    /// Checks and tidies a tunnel typed by the user.
    pub fn checked(&self) -> Result<Tunnel, String> {
        let what = if self.name.trim().is_empty() {
            "Tunnel".to_owned()
        } else {
            format!("Tunnel « {} »", self.name.trim())
        };
        let valid = |h: &str| !h.is_empty() && h.len() <= 255 && !h.chars().any(|c| c.is_whitespace() || c.is_control() || c == '/');
        let mut t = Tunnel {
            direction: self.direction,
            name: self.name.trim().to_owned(),
            listen_host: self.listen_addr().to_owned(),
            listen_port: self.listen_port,
            dest_host: bare(&self.dest_host).to_owned(),
            dest_port: self.dest_port,
            auto: self.auto,
        };
        if t.direction == Direction::Remote {
            if !valid(&t.listen_host) {
                return Err(format!("{what} : adresse d'écoute invalide."));
            }
        } else if t.listen_host.parse::<IpAddr>().is_err() {
            return Err(format!(
                "{what} : l'adresse d'écoute est une adresse IP de ce poste (127.0.0.1 conseillé)."
            ));
        }
        if t.direction == Direction::Dynamic {
            t.dest_host.clear();
            t.dest_port = 0;
        } else if !valid(&t.dest_host) || t.dest_port == 0 {
            return Err(format!("{what} : indiquez l'hôte et le port de destination (1 à 65535)."));
        }
        Ok(t)
    }
}

/// Tunnels of an entry; unreadable items are ignored.
pub fn from_settings(s: &Map<String, Value>) -> Vec<Tunnel> {
    match s.get("tunnels") {
        Some(Value::Array(a)) => a.iter().filter_map(|v| serde_json::from_value(v.clone()).ok()).collect(),
        _ => Vec::new(),
    }
}

/// Checks the list and writes it (the key is removed when empty).
pub fn apply(s: &mut Map<String, Value>, list: &[Tunnel]) -> Result<(), String> {
    if list.len() > MAX_TUNNELS {
        return Err(format!("{MAX_TUNNELS} tunnels au plus par entrée."));
    }
    let list = list.iter().map(Tunnel::checked).collect::<Result<Vec<_>, _>>()?;
    for (i, t) in list.iter().enumerate() {
        let side = t.direction == Direction::Remote;
        let same = |o: &&Tunnel| {
            t.listen_port != 0
                && o.listen_port == t.listen_port
                && (o.direction == Direction::Remote) == side
                && o.listen_addr() == t.listen_addr()
        };
        if list[..i].iter().any(|o| same(&o)) {
            return Err(format!("Deux tunnels écoutent sur {}.", join(t.listen_addr(), t.listen_port)));
        }
    }
    if list.is_empty() {
        s.remove("tunnels");
    } else {
        s.insert("tunnels".into(), serde_json::to_value(list).unwrap_or_default());
    }
    Ok(())
}

/// `1,5 Mio`.
pub fn size_text(n: u64) -> String {
    let units = ["Kio", "Mio", "Gio", "Tio"];
    if n < 1024 {
        return format!("{n} o");
    }
    let (mut v, mut u) = (n as f64 / 1024.0, 0);
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", units[u]).replace('.', ",")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Stopped,
    Starting,
    Active,
    Failed,
}

#[derive(Debug, Default)]
struct Counters {
    open: AtomicUsize,
    total: AtomicU64,
    sent: AtomicU64,
    received: AtomicU64,
}

#[derive(Debug, Default)]
struct Item {
    tunnel: Tunnel,
    start: bool,
    state: State,
    error: String,
    port: u16,
    counters: Arc<Counters>,
}

/// State of a tunnel, as shown in the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub tunnel: Tunnel,
    pub state: State,
    /// Why it failed, or why the last connection through it failed.
    pub error: String,
    /// Port really opened, 0 when stopped.
    pub port: u16,
    pub connections: usize,
    pub total: u64,
    /// Bytes to and from the SSH server.
    pub sent: u64,
    pub received: u64,
}

enum Command {
    Start(usize),
    Stop(usize),
    Quit,
}

#[derive(Debug, Default)]
struct Inner {
    items: Mutex<Vec<Item>>,
    commands: Mutex<Option<mpsc::UnboundedSender<Command>>>,
}

/// Tunnels of one SSH connection.
#[derive(Debug, Clone, Default)]
pub struct Board(Arc<Inner>);

impl Board {
    /// `all`: every tunnel opens with the connection, not only the `auto` ones.
    pub fn new(tunnels: Vec<Tunnel>, all: bool) -> Self {
        let items = tunnels
            .into_iter()
            .map(|tunnel| Item {
                start: all || tunnel.auto,
                tunnel,
                ..Default::default()
            })
            .collect();
        Board(Arc::new(Inner {
            items: Mutex::new(items),
            commands: Mutex::default(),
        }))
    }

    fn items(&self) -> MutexGuard<'_, Vec<Item>> {
        self.0.items.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn commands(&self) -> MutexGuard<'_, Option<mpsc::UnboundedSender<Command>>> {
        self.0.commands.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_empty(&self) -> bool {
        self.items().is_empty()
    }

    /// The SSH connection is up: tunnels can be started and stopped.
    pub fn connected(&self) -> bool {
        self.commands().is_some()
    }

    pub fn status(&self) -> Vec<Status> {
        self.items()
            .iter()
            .map(|i| Status {
                tunnel: i.tunnel.clone(),
                state: i.state,
                error: i.error.clone(),
                port: i.port,
                connections: i.counters.open.load(Ordering::Relaxed),
                total: i.counters.total.load(Ordering::Relaxed),
                sent: i.counters.sent.load(Ordering::Relaxed),
                received: i.counters.received.load(Ordering::Relaxed),
            })
            .collect()
    }

    /// False when the connection is closed.
    fn command(&self, c: Command) -> bool {
        self.commands().as_ref().is_some_and(|tx| tx.send(c).is_ok())
    }

    pub fn start(&self, index: usize) -> bool {
        self.command(Command::Start(index))
    }

    pub fn stop(&self, index: usize) -> bool {
        self.command(Command::Stop(index))
    }

    fn set(&self, index: usize, state: State, port: u16, error: String) {
        if let Some(i) = self.items().get_mut(index) {
            (i.state, i.port, i.error) = (state, port, error);
        }
    }

    /// Outcome of the last connection ("" = fine); the tunnel stays open.
    fn note(&self, index: usize, error: String) {
        if let Some(i) = self.items().get_mut(index) {
            i.error = error;
        }
    }
}

/// Counts a connection while it is open.
struct Open(Arc<Counters>);

impl Open {
    fn new(c: &Arc<Counters>) -> Self {
        c.open.fetch_add(1, Ordering::Relaxed);
        c.total.fetch_add(1, Ordering::Relaxed);
        Open(c.clone())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::Relaxed);
    }
}

/// SSH side of a connection, counting its bytes.
struct Counted<S>(S, Arc<Counters>);

impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.0).poll_read(cx, buf))?;
        self.1.received.fetch_add((buf.filled().len() - before) as u64, Ordering::Relaxed);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let n = ready!(Pin::new(&mut self.0).poll_write(cx, buf))?;
        self.1.sent.fetch_add(n as u64, Ordering::Relaxed);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

async fn pump(mut socket: TcpStream, channel: Channel<Msg>, counters: &Arc<Counters>) {
    let _ = socket.set_nodelay(true);
    let mut ssh = Counted(channel.into_stream(), counters.clone());
    // A reset on either side simply ends the connection.
    let _ = tokio::io::copy_bidirectional(&mut socket, &mut ssh).await;
}

/// Connection made by the server to a remote (-R) port.
struct Incoming {
    channel: Channel<Msg>,
    reply: ChannelOpenHandle,
}

struct Route {
    address: String,
    /// 0 until the server has chosen it.
    port: u32,
    tx: mpsc::UnboundedSender<Incoming>,
}

/// Remote ports asked of the server, looked up by the SSH client handler.
#[derive(Clone, Default)]
pub(crate) struct Forwards(Arc<Mutex<Vec<Route>>>);

impl Forwards {
    fn routes(&self) -> MutexGuard<'_, Vec<Route>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hands the channel to its tunnel; one that nobody asked for is refused.
    pub(crate) async fn incoming(&self, channel: Channel<Msg>, address: &str, port: u32, reply: ChannelOpenHandle) {
        let tx = {
            let routes = self.routes();
            // Servers may rewrite the address, and answer before the port they chose is known.
            routes
                .iter()
                .find(|r| r.port == port && r.address == address)
                .or_else(|| routes.iter().find(|r| r.port == port))
                .or_else(|| routes.iter().find(|r| r.port == 0))
                .map(|r| r.tx.clone())
        };
        match tx {
            Some(tx) => {
                if let Err(e) = tx.send(Incoming { channel, reply }) {
                    e.0.reply.reject(ChannelOpenFailure::ConnectFailed).await;
                }
            }
            None => reply.reject(ChannelOpenFailure::AdministrativelyProhibited).await,
        }
    }
}

/// Task stopped with its owner.
struct Task(JoinHandle<()>);

impl Task {
    /// Waits until the task is really gone (its port is free again).
    async fn stop(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Running tunnels of a connection; dropping it stops them.
pub(crate) struct Running {
    board: Board,
    task: Option<Task>,
}

impl Running {
    /// Closes the ports, then returns.
    pub(crate) async fn close(mut self) {
        self.board.command(Command::Quit);
        if let Some(mut task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), &mut task.0).await;
        }
    }
}

/// Runs the tunnels of `board` on an authenticated connection.
pub(crate) fn run<H: client::Handler + Send + 'static>(session: Arc<Handle<H>>, forwards: Forwards, board: Board) -> Running {
    let task = (!board.is_empty()).then(|| Task(tokio::spawn(serve(session, forwards, board.clone()))));
    Running { board, task }
}

/// Marks everything stopped when the connection ends, however it ends.
struct Closing(Board);

impl Drop for Closing {
    fn drop(&mut self) {
        *self.0.commands() = None;
        for i in self.0.items().iter_mut() {
            if i.state != State::Failed {
                i.state = State::Stopped;
            }
            i.port = 0;
        }
    }
}

async fn serve<H: client::Handler + Send + 'static>(session: Arc<Handle<H>>, forwards: Forwards, board: Board) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    for (i, item) in board.items().iter().enumerate() {
        if item.start {
            let _ = tx.send(Command::Start(i));
        }
    }
    *board.commands() = Some(tx);
    // Declared before the tasks: dropped after them.
    let _closing = Closing(board.clone());
    let mut tasks: HashMap<usize, Task> = HashMap::new();
    while let Some(c) = rx.recv().await {
        match c {
            Command::Start(i) => {
                let Some((tunnel, state, counters)) = board.items().get(i).map(|x| (x.tunnel.clone(), x.state, x.counters.clone())) else {
                    continue;
                };
                if matches!(state, State::Starting | State::Active) {
                    continue;
                }
                board.set(i, State::Starting, 0, String::new());
                let one = One {
                    session: session.clone(),
                    board: board.clone(),
                    index: i,
                    tunnel,
                    counters,
                };
                let forwards = forwards.clone();
                let task = tokio::spawn(async move {
                    let failed = match one.tunnel.direction {
                        Direction::Remote => one.remote(forwards).await,
                        _ => one.listen().await,
                    };
                    if let Err(e) = failed {
                        one.board.set(one.index, State::Failed, 0, e);
                    }
                });
                if let Some(old) = tasks.insert(i, Task(task)) {
                    old.stop().await;
                }
            }
            Command::Stop(i) => {
                let Some(task) = tasks.remove(&i) else { continue };
                task.stop().await;
                let remote = board
                    .items()
                    .get(i)
                    .filter(|x| x.tunnel.direction == Direction::Remote && x.state == State::Active)
                    .map(|x| (x.tunnel.listen_addr().to_owned(), x.port));
                if let Some((address, port)) = remote {
                    let cancel = session.cancel_tcpip_forward(address, port.into());
                    let _ = tokio::time::timeout(Duration::from_secs(5), cancel).await;
                }
                board.set(i, State::Stopped, 0, String::new());
            }
            Command::Quit => break,
        }
    }
    for (_, task) in tasks.drain() {
        task.stop().await;
    }
}

/// One tunnel being run.
struct One<H: client::Handler> {
    session: Arc<Handle<H>>,
    board: Board,
    index: usize,
    tunnel: Tunnel,
    counters: Arc<Counters>,
}

fn bind_error(e: &io::Error, host: &str, port: u16) -> String {
    match e.kind() {
        io::ErrorKind::AddrInUse => format!("le port {port} est déjà utilisé sur ce poste (autre programme ou autre tunnel)"),
        io::ErrorKind::PermissionDenied => {
            format!("le système refuse le port {port} (port réservé ou droits insuffisants) : choisissez-en un autre")
        }
        io::ErrorKind::AddrNotAvailable => format!("l'adresse {host} n'existe pas sur ce poste"),
        _ => format!("écoute impossible sur {} : {e}", join(host, port)),
    }
}

impl<H: client::Handler + Send + 'static> One<H> {
    /// -L and -D: port of this PC.
    async fn listen(&self) -> Result<(), String> {
        let (host, port) = (self.tunnel.listen_addr(), self.tunnel.listen_port);
        let listener = TcpListener::bind((host, port)).await.map_err(|e| bind_error(&e, host, port))?;
        let port = listener.local_addr().map_or(port, |a| a.port());
        self.board.set(self.index, State::Active, port, String::new());
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                r = listener.accept() => match r {
                    Ok((socket, peer)) => {
                        let one = One {
                            session: self.session.clone(),
                            board: self.board.clone(),
                            index: self.index,
                            tunnel: self.tunnel.clone(),
                            counters: self.counters.clone(),
                        };
                        connections.spawn(async move {
                            let _open = Open::new(&one.counters);
                            if let Err(e) = one.forward(socket, peer).await {
                                one.board.note(one.index, e);
                            }
                        });
                    }
                    // Out of sockets, connection already gone: try again.
                    Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                },
                Some(_) = connections.join_next() => {}
            }
        }
    }

    /// Connection accepted on this PC, continued from the server.
    async fn forward(&self, mut socket: TcpStream, peer: std::net::SocketAddr) -> Result<(), String> {
        let dynamic = self.tunnel.direction == Direction::Dynamic;
        let (host, port) = if dynamic {
            match tokio::time::timeout(Duration::from_secs(10), socks::request(&mut socket)).await {
                Err(_) => return Err("demande SOCKS5 incomplète".into()),
                Ok(r) => r?,
            }
        } else {
            (self.tunnel.dest_host.clone(), self.tunnel.dest_port)
        };
        let open = self
            .session
            .channel_open_direct_tcpip(host.as_str(), port.into(), peer.ip().to_string(), peer.port().into());
        let target = join(&host, port);
        let (code, error) = match tokio::time::timeout(OPEN_TIMEOUT, open).await {
            Ok(Ok(channel)) => {
                if dynamic {
                    socks::reply(&mut socket, socks::OK).await;
                }
                self.board.note(self.index, String::new());
                pump(socket, channel, &self.counters).await;
                return Ok(());
            }
            Err(_) => (socks::UNREACHABLE, format!("{target} : pas de réponse du serveur SSH")),
            Ok(Err(russh::Error::ChannelOpenFailure(why))) => match why {
                ChannelOpenFailure::AdministrativelyProhibited => (
                    socks::FORBIDDEN,
                    format!("{target} : le serveur SSH interdit cette redirection (AllowTcpForwarding, PermitOpen)"),
                ),
                ChannelOpenFailure::ConnectFailed => (socks::REFUSED, format!("{target} : destination injoignable depuis le serveur SSH")),
                other => (
                    socks::UNREACHABLE,
                    format!("{target} : connexion refusée par le serveur SSH ({other:?})"),
                ),
            },
            Ok(Err(e)) => (socks::UNREACHABLE, format!("{target} : {e}")),
        };
        if dynamic {
            socks::reply(&mut socket, code).await;
        }
        Err(error)
    }

    /// -R: port of the server, destination reached from this PC.
    async fn remote(&self, forwards: Forwards) -> Result<(), String> {
        let (address, asked) = (self.tunnel.listen_addr().to_owned(), self.tunnel.listen_port);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let route = Registered::new(&forwards, &address, asked.into(), tx);
        let ask = self.session.tcpip_forward(address.as_str(), asked.into());
        let port = match tokio::time::timeout(OPEN_TIMEOUT, ask).await {
            // The port is only returned when the server chose it.
            Ok(Ok(chosen)) if asked == 0 => u16::try_from(chosen).unwrap_or(0),
            Ok(Ok(_)) => asked,
            Err(_) => return Err("pas de réponse du serveur SSH".into()),
            Ok(Err(russh::Error::RequestDenied)) => {
                return Err(format!(
                    "le serveur refuse d'écouter sur {} : port déjà utilisé, ou redirection interdite (AllowTcpForwarding, PermitListen)",
                    join(&address, asked)
                ))
            }
            Ok(Err(e)) => return Err(e.to_string()),
        };
        route.chosen(port.into());
        self.board.set(self.index, State::Active, port, String::new());
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                r = rx.recv() => {
                    let Some(incoming) = r else { return Ok(()) };
                    let (board, index, counters) = (self.board.clone(), self.index, self.counters.clone());
                    let (host, port) = (self.tunnel.dest_host.clone(), self.tunnel.dest_port);
                    connections.spawn(async move {
                        let _open = Open::new(&counters);
                        let connect = TcpStream::connect((host.as_str(), port));
                        match tokio::time::timeout(Duration::from_secs(15), connect).await {
                            Ok(Ok(socket)) => {
                                incoming.reply.accept().await;
                                board.note(index, String::new());
                                pump(socket, incoming.channel, &counters).await;
                            }
                            _ => {
                                incoming.reply.reject(ChannelOpenFailure::ConnectFailed).await;
                                board.note(index, format!("{} : destination injoignable depuis ce poste", join(&host, port)));
                            }
                        }
                    });
                }
                Some(_) = connections.join_next() => {}
            }
        }
    }
}

/// Route of a remote port, removed with its tunnel.
struct Registered {
    forwards: Forwards,
    tx: mpsc::UnboundedSender<Incoming>,
}

impl Registered {
    fn new(forwards: &Forwards, address: &str, port: u32, tx: mpsc::UnboundedSender<Incoming>) -> Self {
        forwards.routes().push(Route {
            address: address.to_owned(),
            port,
            tx: tx.clone(),
        });
        Registered {
            forwards: forwards.clone(),
            tx,
        }
    }

    fn chosen(&self, port: u32) {
        if let Some(r) = self.forwards.routes().iter_mut().find(|r| r.tx.same_channel(&self.tx)) {
            r.port = port;
        }
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.forwards.routes().retain(|r| !r.tx.same_channel(&self.tx));
    }
}

/// SOCKS5 server side (RFC 1928): no authentication, CONNECT only. Names are
/// resolved by the SSH server.
pub(crate) mod socks {
    use super::*;

    pub const OK: u8 = 0;
    pub const FORBIDDEN: u8 = 2;
    pub const UNREACHABLE: u8 = 4;
    pub const REFUSED: u8 = 5;
    const BAD_COMMAND: u8 = 7;
    const BAD_ADDRESS: u8 = 8;

    pub async fn reply(socket: &mut TcpStream, code: u8) {
        let _ = socket.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        if code != OK {
            let _ = socket.shutdown().await;
        }
    }

    pub async fn request(socket: &mut TcpStream) -> Result<(String, u16), String> {
        let cut = |_: io::Error| "demande SOCKS5 incomplète".to_owned();
        if socket.read_u8().await.map_err(cut)? != 5 {
            return Err("le programme connecté ne parle pas SOCKS5 : choisissez « proxy SOCKS5 » dans ses réglages".into());
        }
        let mut methods = vec![0; socket.read_u8().await.map_err(cut)?.into()];
        socket.read_exact(&mut methods).await.map_err(cut)?;
        if !methods.contains(&0) {
            let _ = socket.write_all(&[5, 0xff]).await;
            return Err("le programme connecté exige un mot de passe SOCKS5 : désactivez-le dans ses réglages".into());
        }
        socket.write_all(&[5, 0]).await.map_err(cut)?;
        let mut head = [0; 4];
        socket.read_exact(&mut head).await.map_err(cut)?;
        let host = match head[3] {
            1 => {
                let mut a = [0; 4];
                socket.read_exact(&mut a).await.map_err(cut)?;
                IpAddr::from(a).to_string()
            }
            4 => {
                let mut a = [0; 16];
                socket.read_exact(&mut a).await.map_err(cut)?;
                IpAddr::from(a).to_string()
            }
            3 => {
                let mut name = vec![0; socket.read_u8().await.map_err(cut)?.into()];
                socket.read_exact(&mut name).await.map_err(cut)?;
                String::from_utf8(name).unwrap_or_default()
            }
            _ => String::new(),
        };
        if host.is_empty() {
            reply(socket, BAD_ADDRESS).await;
            return Err("adresse SOCKS5 non prise en charge".into());
        }
        let port = socket.read_u16().await.map_err(cut)?;
        if head[1] != 1 {
            reply(socket, BAD_COMMAND).await;
            return Err("seules les connexions TCP passent par le proxy SOCKS5".into());
        }
        Ok((host, port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn local(port: u16, dest: u16) -> Tunnel {
        Tunnel {
            listen_port: port,
            dest_host: "srv-lab-db".into(),
            dest_port: dest,
            ..Default::default()
        }
    }

    #[test]
    fn settings_round_trip() {
        let mut s = json!({"tunnels": [
            {"type": "local", "listenPort": 8080, "destHost": "srv-lab-web", "destPort": 80, "auto": true, "name": "Web"},
            {"type": "inconnu"}, 3,
            {"type": "dynamic", "listenHost": "0.0.0.0", "listenPort": 1080, "destHost": "x", "destPort": 1}
        ], "sshAgent": true})
        .as_object()
        .cloned()
        .unwrap();
        let list = from_settings(&s);
        assert_eq!(list.len(), 2);
        assert!(list[0].auto && list[0].listen_addr() == "127.0.0.1");
        apply(&mut s, &list).unwrap();
        assert_eq!(
            s["tunnels"],
            json!([
                {"type": "local", "name": "Web", "listenHost": "127.0.0.1", "listenPort": 8080, "destHost": "srv-lab-web", "destPort": 80, "auto": true},
                {"type": "dynamic", "name": "", "listenHost": "0.0.0.0", "listenPort": 1080, "auto": false}
            ])
        );
        apply(&mut s, &[]).unwrap();
        assert!(!s.contains_key("tunnels") && s.contains_key("sshAgent"));
    }

    #[test]
    fn rules() {
        let mut s = Map::new();
        for bad in [
            local(8080, 0),
            Tunnel {
                dest_host: "a b".into(),
                ..local(8080, 80)
            },
            Tunnel {
                listen_host: "srv-lab-web".into(),
                ..local(8080, 80)
            },
            Tunnel {
                direction: Direction::Remote,
                listen_host: "a b".into(),
                ..local(8080, 80)
            },
        ] {
            assert!(apply(&mut s, &[bad]).is_err());
        }
        let e = apply(&mut s, &[local(8080, 80), local(8080, 81)]).unwrap_err();
        assert!(e.contains("127.0.0.1:8080"), "{e}");
        // Same port on the server side, or left to the system: no conflict.
        let remote = Tunnel {
            direction: Direction::Remote,
            ..local(8080, 80)
        };
        apply(&mut s, &[local(8080, 80), remote, local(0, 80), local(0, 80)]).unwrap();
    }

    #[test]
    fn exposure_and_texts() {
        for host in ["", "localhost", "127.0.0.1", "127.0.0.2", "::1", "[::1]"] {
            let t = Tunnel {
                listen_host: host.into(),
                ..local(1, 1)
            };
            assert_eq!(t.exposure(), None, "{host}");
        }
        let t = Tunnel {
            listen_host: "*".into(),
            ..local(8080, 443)
        };
        assert!(t.exposure().unwrap().contains("0.0.0.0"));
        assert_eq!(t.route(0), "0.0.0.0:8080 → srv-lab-db:443");
        assert_eq!(t.web_url(8080).as_deref(), Some("https://127.0.0.1:8080"));
        assert_eq!(t.web_url(0), None);
        let v6 = Tunnel {
            listen_host: "[::1]".into(),
            dest_host: "[2001:db8::1]".into(),
            ..local(0, 80)
        };
        assert_eq!(v6.route(4000), "[::1]:4000 → [2001:db8::1]:80");
        assert_eq!(v6.web_url(4000).as_deref(), Some("http://[::1]:4000"));
        assert_eq!(local(1, 5432).web_url(1), None);
        let d = Tunnel {
            direction: Direction::Dynamic,
            ..Default::default()
        };
        assert_eq!(d.label(), "SOCKS5 127.0.0.1 (port automatique)");
        assert_eq!([0, 1023, 1536, 5 << 20].map(size_text), ["0 o", "1023 o", "1,5 Kio", "5,0 Mio"]);
    }
}
