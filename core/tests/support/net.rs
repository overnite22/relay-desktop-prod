#![allow(dead_code)]
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Link = (TcpStream, TcpStream, Arc<AtomicBool>);

/// Network between Relay Desktop and its server: `delay` each way, cut or
/// frozen (nothing passes, nothing is said) on demand.
pub struct Net {
    pub port: u16,
    links: Arc<Mutex<Vec<Link>>>,
    /// Refuses new connections.
    pub down: Arc<AtomicBool>,
}

impl Net {
    pub fn new(server: &str, delay: Duration) -> Net {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let net = Net {
            port: ln.local_addr().unwrap().port(),
            links: Default::default(),
            down: Default::default(),
        };
        let (server, links, down) = (server.to_owned(), net.links.clone(), net.down.clone());
        std::thread::spawn(move || {
            for a in ln.incoming().flatten() {
                if down.load(Relaxed) {
                    continue;
                }
                let b = TcpStream::connect(&server).unwrap();
                a.set_nodelay(true).unwrap();
                b.set_nodelay(true).unwrap();
                let frozen = Arc::new(AtomicBool::new(false));
                for (from, to) in [(&a, &b), (&b, &a)] {
                    let (mut from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    let (tx, rx) = std::sync::mpsc::channel::<(Instant, Vec<u8>)>();
                    let frozen = frozen.clone();
                    std::thread::spawn(move || {
                        let mut buf = vec![0; 64 << 10];
                        while let Ok(n) = from.read(&mut buf) {
                            if n == 0 || tx.send((Instant::now() + delay, buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                    });
                    std::thread::spawn(move || {
                        for (due, data) in rx {
                            std::thread::sleep(due.saturating_duration_since(Instant::now()));
                            if !frozen.load(Relaxed) && to.write_all(&data).is_err() {
                                break;
                            }
                        }
                        let _ = to.shutdown(std::net::Shutdown::Both);
                    });
                }
                links.lock().unwrap().push((a, b, frozen));
            }
        });
        net
    }

    pub fn cut(&self) {
        for (a, b, _) in self.links.lock().unwrap().drain(..) {
            let _ = (a.shutdown(std::net::Shutdown::Both), b.shutdown(std::net::Shutdown::Both));
        }
    }

    pub fn freeze(&self) {
        for (.., f) in self.links.lock().unwrap().iter() {
            f.store(true, Relaxed);
        }
    }
}
