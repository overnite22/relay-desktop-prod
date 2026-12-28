//! Connections carried by a real Relay server (`RELAY_AUTH_MODE=dev`, which
//! lets it reach the loopback address): RELAY_TEST_URL and RELAY_TEST_TOKEN.

use relay_desktop_core::route::{Mode, Reach, Way, WebProxy};
use relay_desktop_core::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Echo server on this computer; returns its port.
fn echo() -> u16 {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = ln.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in ln.incoming().flatten() {
            std::thread::spawn(move || std::io::copy(&mut s.try_clone().unwrap(), &mut &s));
        }
    });
    port
}

fn entry(src: &dyn DataSource, kind: Kind, port: u16) -> Entry {
    let mut e = Entry::new(kind);
    e.name = format!("route-{port}-{}", kind.as_str());
    e.host = "127.0.0.1".into();
    e.port = port;
    if kind == Kind::Web {
        e.url = format!("http://127.0.0.1:{port}/");
    }
    src.save_entry(&e).unwrap()
}

fn round_trip(s: &mut (impl Read + Write)) {
    s.write_all(b"relay-door").unwrap();
    let mut back = [0; 10];
    s.read_exact(&mut back).unwrap();
    assert_eq!(&back, b"relay-door");
}

#[test]
#[ignore]
fn live_relay() {
    let url = std::env::var("RELAY_TEST_URL").unwrap();
    let token = std::env::var("RELAY_TEST_TOKEN").unwrap();
    let src = ServerSource::connect(&url, &token, "relay-test").unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let port = echo();
    let e = entry(&src, Kind::Ssh, port);
    let router = src.router(&e).expect("function announced by the server");

    // Automatic, on the network of the server: directly.
    assert_eq!(rt.block_on(router.connect(&e.host, port)).unwrap().1, Way::Direct);
    src.set_route(Mode::Never);
    assert!(src.router(&e).is_none());
    src.set_route(Mode::Always);
    let router = src.router(&e).unwrap();

    // 8 MB each way at the same time, then a clean end.
    let sent: Vec<u8> = (0..8 << 20).map(|i: u32| (i.wrapping_mul(31) >> 3) as u8).collect();
    let start = Instant::now();
    rt.block_on(async {
        let (stream, way) = router.connect(&e.host, port).await.unwrap();
        assert_eq!(way, Way::Relay);
        let (mut rd, mut wr) = tokio::io::split(stream);
        let data = sent.clone();
        let up = tokio::spawn(async move {
            wr.write_all(&data).await.unwrap();
            wr
        });
        let mut back = vec![0; sent.len()];
        rd.read_exact(&mut back).await.unwrap();
        assert!(back == sent);
        drop(up.await.unwrap());
    });
    println!("8 Mo aller-retour en {:?}", start.elapsed());

    // Local door, several connections, closed with the session.
    let Reach::Relay(door) = rt.block_on(router.door(&e.host, port)).unwrap() else {
        panic!("door expected");
    };
    let addr = door.addr();
    assert!(addr.ip().is_loopback() && addr.port() != port);
    for _ in 0..3 {
        round_trip(&mut TcpStream::connect(addr).unwrap());
    }
    drop(door);
    std::thread::sleep(Duration::from_millis(100));
    assert!(TcpStream::connect(addr).is_err(), "door closed with the session");

    // Port tests made by the server.
    let p = reach::check(&src, &e, Duration::from_secs(2));
    assert!(p.ok && p.relayed, "{p:?}");
    let closed = entry(&src, Kind::Rdp, 1);
    let p = reach::check(&src, &closed, Duration::from_secs(2));
    assert!(!p.ok && p.relayed && p.error.contains("fermé"), "{p:?}");
    let Err(why) = rt.block_on(src.router(&closed).unwrap().connect("127.0.0.1", 1)) else {
        panic!("closed port");
    };
    assert!(why.contains("port fermé") && !why.contains(&token), "{why}");
    assert_eq!(
        reach::check_all(&src, &[e.clone(), closed.clone()], Duration::from_secs(1)).len(),
        2
    );

    // Web pages: SOCKS5, by name; the port of another entry stays its own.
    let web = entry(&src, Kind::Web, port);
    let proxy = rt.block_on(WebProxy::start()).unwrap();
    proxy.add("127.0.0.1", port, src.router(&web).unwrap());
    let mut s = TcpStream::connect(proxy.addr()).unwrap();
    s.write_all(&[5, 1, 0]).unwrap();
    let mut hello = [0; 2];
    s.read_exact(&mut hello).unwrap();
    assert_eq!(hello, [5, 0]);
    let mut ask = vec![5, 1, 0, 3, 9];
    ask.extend(b"127.0.0.1");
    ask.extend(port.to_be_bytes());
    s.write_all(&ask).unwrap();
    let mut reply = [0; 10];
    s.read_exact(&mut reply).unwrap();
    assert_eq!(reply[1], 0);
    round_trip(&mut s);

    for id in [&e.id, &closed.id, &web.id] {
        src.delete_entry(id).unwrap();
    }
}
