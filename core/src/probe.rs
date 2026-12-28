//! TCP reachability checks run from this computer (availability lights).

use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub ok: bool,
    pub millis: u128,
    pub address: String,
    pub error: String,
    /// Answered (or not) to the Relay server, not to this computer.
    pub relayed: bool,
}

impl Probe {
    pub fn failed(error: &str) -> Probe {
        Probe {
            ok: false,
            millis: 0,
            address: String::new(),
            error: error.into(),
            relayed: false,
        }
    }
}

pub fn tcp(host: &str, port: u16, timeout: Duration) -> Probe {
    let start = Instant::now();
    let addrs = match (host, port).to_socket_addrs() {
        Ok(a) => a.collect::<Vec<_>>(),
        Err(e) => {
            return Probe::failed(&format!("nom introuvable : {e}"));
        }
    };
    let mut last = String::from("aucune adresse");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(_) => {
                return Probe {
                    ok: true,
                    millis: start.elapsed().as_millis(),
                    address: addr.ip().to_string(),
                    error: String::new(),
                    relayed: false,
                }
            }
            Err(e) => {
                last = if e.kind() == std::io::ErrorKind::TimedOut {
                    "délai dépassé".into()
                } else {
                    e.to_string()
                }
            }
        }
    }
    Probe {
        ok: false,
        millis: start.elapsed().as_millis(),
        address: String::new(),
        error: last,
        relayed: false,
    }
}

/// Probes many `(id, host, port)` targets in parallel (bounded).
pub fn many(targets: Vec<(String, String, u16)>, timeout: Duration) -> Vec<(String, Probe)> {
    parallel(&targets, |(id, h, p)| (id.clone(), tcp(h, *p, timeout)))
}

/// Runs `f` on every item, on 16 threads at most.
pub(crate) fn parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let f = &f;
    std::thread::scope(|s| {
        let handles: Vec<_> = items
            .chunks(items.len().div_ceil(16).max(1))
            .map(|part| s.spawn(move || part.iter().map(f).collect::<Vec<_>>()))
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn open_and_closed_ports() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let r = super::many(
            vec![("a".into(), "127.0.0.1".into(), port), ("b".into(), "127.0.0.1".into(), 1)],
            std::time::Duration::from_millis(500),
        );
        assert!(r.iter().any(|(id, p)| id == "a" && p.ok));
        assert!(r.iter().any(|(id, p)| id == "b" && !p.ok));
    }
}
