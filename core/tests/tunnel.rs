//! Port forwarding (-L, -R, -D) against the in-process SSH test server, with
//! an echo service as destination.
#[path = "support/sftp_server.rs"]
mod sftp_server;

use relay_desktop_core::ssh::{spawn, Event, Input, Params};
use relay_desktop_core::tunnel::{Board, Direction, State, Status, Tunnel};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

const HOST: &str = "127.0.0.1";

struct Link {
    board: Board,
    input: mpsc::UnboundedSender<Input>,
    events: mpsc::UnboundedReceiver<Event>,
    _dir: tempfile::TempDir,
}

impl Link {
    /// SSH session with its tunnels, once authenticated.
    async fn open(tunnels: Vec<Tunnel>, only: bool) -> Link {
        let dir = tempfile::tempdir().unwrap();
        let port = sftp_server::serve(dir.path().to_path_buf(), "127.0.0.1:0").await;
        let board = Board::new(tunnels, only);
        let (tx, mut events) = mpsc::unbounded_channel();
        let p = Params {
            host: HOST.into(),
            port,
            username: "test".into(),
            password: Some(Zeroizing::new("secret".into())),
            cols: 80,
            rows: 24,
            known_hosts: dir.path().join("known_hosts.json"),
            tunnels: board.clone(),
            tunnels_only: only,
            ..Default::default()
        };
        let input = spawn(&tokio::runtime::Handle::current(), p, move |e| {
            let _ = tx.send(e);
        });
        let first = tokio::time::timeout(Duration::from_secs(20), events.recv()).await.unwrap();
        assert!(matches!(first, Some(Event::Connected { .. })), "{first:?}");
        Link {
            board,
            input,
            events,
            _dir: dir,
        }
    }

    async fn until(&self, i: usize, what: &str, ok: impl Fn(&Status) -> bool) -> Status {
        for _ in 0..250 {
            if let Some(s) = self.board.status().into_iter().nth(i).filter(&ok) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{what} : {:?}", self.board.status());
    }

    async fn active(&self, i: usize) -> u16 {
        self.until(i, "actif", |s| s.state == State::Active && s.port > 0).await.port
    }

    async fn closed(&mut self) -> Option<String> {
        loop {
            match tokio::time::timeout(Duration::from_secs(10), self.events.recv()).await.unwrap() {
                Some(Event::Closed(e)) => return e,
                Some(_) => {}
                None => panic!("fin sans événement"),
            }
        }
    }
}

/// Echo service; it answers "fin" once the client has finished sending.
async fn echo() -> u16 {
    let listener = TcpListener::bind((HOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
                let _ = w.write_all(b"fin").await;
            });
        }
    });
    port
}

/// Port that nobody listens on.
async fn free_port() -> u16 {
    TcpListener::bind((HOST, 0)).await.unwrap().local_addr().unwrap().port()
}

async fn talk(mut s: TcpStream, data: &[u8]) -> Vec<u8> {
    let (mut r, mut w) = s.split();
    let mut back = Vec::new();
    let send = async {
        w.write_all(data).await.unwrap();
        w.shutdown().await.unwrap();
    };
    let (_, n) = tokio::join!(send, r.read_to_end(&mut back));
    n.unwrap();
    back
}

fn tunnel(direction: Direction, listen: u16, dest: u16) -> Tunnel {
    Tunnel {
        direction,
        listen_port: listen,
        dest_host: HOST.into(),
        dest_port: dest,
        auto: true,
        ..Default::default()
    }
}

async fn refused(port: u16) -> bool {
    for _ in 0..100 {
        if TcpStream::connect((HOST, port)).await.is_err() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn local_forward() {
    let dest = echo().await;
    let mut manual = tunnel(Direction::Local, 0, dest);
    manual.auto = false;
    let mut l = Link::open(vec![tunnel(Direction::Local, 0, dest), manual], false).await;
    let port = l.active(0).await;
    assert_eq!(l.board.status()[1].state, State::Stopped);

    // 3 Mio, larger than the SSH window, both ways, then the half-close.
    let data: Vec<u8> = (0..3u32 << 20).map(|i| (i % 251) as u8).collect();
    let back = talk(TcpStream::connect((HOST, port)).await.unwrap(), &data).await;
    assert!(back[..data.len()] == data[..] && &back[data.len()..] == b"fin");
    let s = l.until(0, "compteurs", |s| s.connections == 0).await;
    assert_eq!((s.total, s.sent, s.received), (1, data.len() as u64, data.len() as u64 + 3));

    // Several connections at once, while the terminal still works.
    let mut open = Vec::new();
    for _ in 0..5 {
        let mut s = TcpStream::connect((HOST, port)).await.unwrap();
        s.write_all(b"x").await.unwrap();
        s.read_u8().await.unwrap();
        open.push(s);
    }
    assert_eq!(l.board.status()[0].connections, 5);
    l.input.send(Input::Data(b"bonjour".to_vec())).unwrap();
    let mut seen = String::new();
    while !seen.contains("bonjour") {
        match tokio::time::timeout(Duration::from_secs(5), l.events.recv()).await.unwrap() {
            Some(Event::Data(d)) => seen.push_str(&String::from_utf8_lossy(&d)),
            other => panic!("{other:?}"),
        }
    }

    // Started by hand, then stopped: port closed, connections cut.
    assert!(l.board.start(1));
    let second = l.active(1).await;
    assert!(l.board.stop(0));
    l.until(0, "arrêté", |s| s.state == State::Stopped && s.port == 0 && s.connections == 0)
        .await;
    assert!(refused(port).await);
    assert_eq!(open[0].read(&mut [0; 8]).await.unwrap_or(0), 0);

    // The session ends: the port is free as soon as it says so.
    l.input.send(Input::Close).unwrap();
    assert_eq!(l.closed().await, None);
    assert!(TcpListener::bind((HOST, second)).await.is_ok());
    assert!(!l.board.connected() && !l.board.start(0));
    assert!(l.board.status().iter().all(|s| s.state == State::Stopped));
}

#[tokio::test(flavor = "multi_thread")]
async fn local_errors() {
    let busy = TcpListener::bind((HOST, 0)).await.unwrap();
    let port = busy.local_addr().unwrap().port();
    let nowhere = free_port().await;
    let mut forbidden = tunnel(Direction::Local, 0, 80);
    forbidden.dest_host = "interdit.example.com".into();
    let l = Link::open(
        vec![
            tunnel(Direction::Local, port, echo().await),
            tunnel(Direction::Local, 0, nowhere),
            forbidden,
        ],
        false,
    )
    .await;
    let s = l.until(0, "port occupé", |s| s.state == State::Failed).await;
    assert!(
        s.error.contains(&format!("port {port}")) && s.error.contains("déjà utilisé"),
        "{}",
        s.error
    );
    // Port freed: the tunnel can be started again.
    drop(busy);
    assert!(l.board.start(0));
    assert_eq!(l.active(0).await, port);
    assert_eq!(l.board.status()[0].error, "");

    // The tunnel stays open, the refusal is explained.
    for (i, why) in [(1, "injoignable"), (2, "interdit cette redirection")] {
        let p = l.active(i).await;
        let mut c = TcpStream::connect((HOST, p)).await.unwrap();
        assert_eq!(c.read(&mut [0; 8]).await.unwrap_or(0), 0);
        let s = l.until(i, why, |s| s.error.contains(why)).await;
        assert_eq!((s.state, s.connections), (State::Active, 0));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_forward() {
    let dest = echo().await;
    let fixed = free_port().await;
    let taken = TcpListener::bind((HOST, 0)).await.unwrap();
    let busy = taken.local_addr().unwrap().port();
    let mut l = Link::open(
        vec![
            tunnel(Direction::Remote, 0, dest),
            tunnel(Direction::Remote, fixed, dest),
            tunnel(Direction::Remote, busy, dest),
            tunnel(Direction::Remote, 0, free_port().await),
        ],
        true,
    )
    .await;
    assert_eq!(l.active(1).await, fixed);
    for (i, port) in [(0, l.active(0).await), (1, fixed)] {
        let data = vec![7u8; 200_000];
        let back = talk(TcpStream::connect((HOST, port)).await.unwrap(), &data).await;
        assert_eq!(back.len(), data.len() + 3, "tunnel {i}");
        let s = l.until(i, "compteurs", |s| s.connections == 0 && s.total == 1).await;
        assert_eq!((s.received, s.sent), (200_000, 200_003));
    }
    let s = l.until(2, "refus", |s| s.state == State::Failed).await;
    assert!(s.error.contains("refuse d'écouter"), "{}", s.error);
    let mut c = TcpStream::connect((HOST, l.active(3).await)).await.unwrap();
    assert_eq!(c.read(&mut [0; 8]).await.unwrap_or(0), 0);
    l.until(3, "destination", |s| s.error.contains("depuis ce poste")).await;

    assert!(l.board.stop(1));
    l.until(1, "arrêté", |s| s.state == State::Stopped).await;
    assert!(refused(fixed).await);
    assert!(l.board.start(1));
    assert_eq!(l.active(1).await, fixed);

    // Tunnels only: no terminal output, clean end.
    assert!(l.events.try_recv().is_err());
    l.input.send(Input::Close).unwrap();
    assert_eq!(l.closed().await, None);
    assert!(refused(fixed).await);
}

async fn socks(port: u16, greeting: &[u8], request: &[u8]) -> (TcpStream, u8) {
    let mut s = TcpStream::connect((HOST, port)).await.unwrap();
    s.write_all(greeting).await.unwrap();
    let mut two = [0; 2];
    s.read_exact(&mut two).await.unwrap();
    if two[1] != 0 {
        return (s, two[1]);
    }
    s.write_all(request).await.unwrap();
    let mut r = [0; 10];
    s.read_exact(&mut r).await.unwrap();
    assert_eq!(r[0], 5);
    (s, r[1])
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_forward() {
    let dest = echo().await;
    let l = Link::open(vec![tunnel(Direction::Dynamic, 0, 0)], true).await;
    let port = l.active(0).await;
    let request = |cmd: u8, kind: u8, addr: &[u8], port: u16| [&[5, cmd, 0, kind], addr, &port.to_be_bytes()].concat();
    let name = |n: &str| [&[n.len() as u8], n.as_bytes()].concat();

    for r in [request(1, 1, &[127, 0, 0, 1], dest), request(1, 3, &name("127.0.0.1"), dest)] {
        let (s, code) = socks(port, &[5, 2, 2, 0], &r).await;
        assert_eq!(code, 0);
        assert_eq!(talk(s, b"par le proxy").await, b"par le proxyfin");
    }
    let nowhere = free_port().await;
    for (greeting, r, code, why) in [
        (&[5, 1, 0][..], request(1, 1, &[127, 0, 0, 1], nowhere), 5, "injoignable"),
        (&[5, 1, 0], request(1, 3, &name("interdit.example.com"), 80), 2, "interdit"),
        (&[5, 1, 0], request(2, 1, &[127, 0, 0, 1], dest), 7, "TCP"),
        (&[5, 1, 2], vec![], 0xff, "mot de passe SOCKS5"),
    ] {
        assert_eq!(socks(port, greeting, &r).await.1, code, "{why}");
        l.until(0, why, |s| s.error.contains(why) && s.state == State::Active).await;
    }
    // Not a SOCKS client at all.
    let mut c = TcpStream::connect((HOST, port)).await.unwrap();
    c.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    l.until(0, "autre protocole", |s| s.error.contains("ne parle pas SOCKS5")).await;
}
