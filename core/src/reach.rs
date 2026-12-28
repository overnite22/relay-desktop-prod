//! Reachability and Wake-on-LAN of the entries, checked the way their
//! sessions are opened (see `route`): from this computer or from the server.

use crate::model::Entry;
use crate::probe::{self, Probe};
use crate::route::Way;
use crate::source::DataSource;
use crate::wake::{self, Wake};
use std::collections::HashMap;
use std::time::Duration;

/// Ways to try, in order, for the sessions of `entry`, on `host`.
fn ways(src: &dyn DataSource, entry: &Entry, host: &str) -> Vec<Way> {
    match src.router(entry) {
        Some(r) => r.ways(host),
        None => vec![Way::Direct],
    }
}

/// The first way that answers, otherwise the failure of the preferred one.
fn first(ways: &[Way], mut probe: impl FnMut(Way) -> Probe) -> Probe {
    let mut failed = None;
    for way in ways {
        let p = probe(*way);
        if p.ok {
            return p;
        }
        failed.get_or_insert(p);
    }
    failed.unwrap_or_else(|| Probe::failed("aucune adresse"))
}

/// Tests the port of an entry now.
pub fn check(src: &dyn DataSource, entry: &Entry, timeout: Duration) -> Probe {
    first(&ways(src, entry, &entry.host), |way| match way {
        Way::Direct => probe::tcp(&entry.host, entry.port, timeout),
        Way::Relay => src
            .remote_probe(&entry.id)
            .unwrap_or_else(|e| Probe::failed(&format!("test par le serveur : {e}"))),
    })
}

/// Tests many entries in parallel. The server tests its inventory every
/// minute: its last results are used, without asking for each entry.
pub fn check_all(src: &dyn DataSource, entries: &[Entry], timeout: Duration) -> Vec<(String, Probe)> {
    let known: std::sync::OnceLock<HashMap<String, Probe>> = Default::default();
    probe::parallel(entries, |e| {
        let p = first(&ways(src, e, &e.host), |way| match way {
            Way::Direct => probe::tcp(&e.host, e.port, timeout),
            Way::Relay => known
                .get_or_init(|| src.remote_probes().unwrap_or_default())
                .get(&address(e))
                .cloned()
                .unwrap_or_else(|| Probe::failed("pas encore testé par le serveur")),
        });
        (e.id.clone(), p)
    })
}

/// `host:port`, as written by the server.
fn address(e: &Entry) -> String {
    let host = e.host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(&e.host);
    if host.contains(':') {
        format!("[{host}]:{}", e.port)
    } else {
        format!("{host}:{}", e.port)
    }
}

/// Sends the magic packet of an entry: on the local network and, when its
/// sessions go through the server first, on the network of the server.
pub fn wake(src: &dyn DataSource, entry: &Entry, host: &str) -> Result<(), String> {
    let w = Wake::from_settings(&entry.settings);
    let mac = w.mac.ok_or("adresse MAC absente")?;
    let local = wake::wake(mac, w.broadcast, host).map(|_| ());
    if ways(src, entry, host)[0] == Way::Direct {
        return local;
    }
    // The computer may also be on the network of the machine (an office).
    src.remote_wake(&entry.id).map_err(|e| e.to_string()).or(local)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_failure_is_kept() {
        let ok = Probe {
            ok: true,
            relayed: true,
            ..Probe::failed("")
        };
        let p = first(&[Way::Direct, Way::Relay], |w| {
            if w == Way::Relay {
                ok.clone()
            } else {
                Probe::failed("a")
            }
        });
        assert!(p.ok && p.relayed);
        let p = first(&[Way::Relay, Way::Direct], |w| {
            Probe::failed(if w == Way::Relay { "a" } else { "b" })
        });
        assert_eq!(p.error, "a");
    }

    #[test]
    fn addresses_of_the_server() {
        let mut e = Entry::new(crate::Kind::Ssh);
        e.port = 22;
        for (host, want) in [
            ("srv-lab-01", "srv-lab-01:22"),
            ("[2001:db8::1]", "[2001:db8::1]:22"),
            ("2001:db8::1", "[2001:db8::1]:22"),
        ] {
            e.host = host.into();
            assert_eq!(address(&e), want);
        }
    }
}
