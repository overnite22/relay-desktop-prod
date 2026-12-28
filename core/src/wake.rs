//! Wake-on-LAN : adresse MAC d'une entrée (`settings.mac`), adresse de
//! diffusion facultative (`wolBroadcast`) et réveil avant l'ouverture
//! (`wakeBeforeOpen`). Mêmes clés et mêmes règles que le serveur
//! (`internal/store/wake.go`).

use crate::organize::{set, text};
use crate::source::{Error, Result};
use serde_json::{Map, Value};
use std::net::{Ipv4Addr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const PORT: u16 = 9;
/// Temps laissé à une machine pour démarrer jusqu'à son service.
pub const BOOT_LIMIT: Duration = Duration::from_secs(300);
const RESEND: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mac(pub [u8; 6]);

impl std::fmt::Display for Mac {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02X}:{b:02X}:{c:02X}:{d:02X}:{e:02X}:{g:02X}")
    }
}

/// Accepte `AA:BB:CC:DD:EE:FF`, `AA-BB-…`, `AABB.CCDD.EEFF` et `AABBCCDDEEFF` ;
/// refuse les adresses nulles et de groupe (jamais celles d'une carte réseau).
pub fn parse_mac(s: &str) -> Option<Mac> {
    let s = s.trim();
    let groups: Vec<&str> = s.split([':', '-', '.']).collect();
    let size = match groups.len() {
        6 => 2,
        3 => 4,
        1 => 12,
        _ => return None,
    };
    let separators: std::collections::HashSet<char> = s.chars().filter(|c| !c.is_ascii_alphanumeric()).collect();
    if separators.len() > 1 || groups.iter().any(|g| g.len() != size || !g.chars().all(|c| c.is_ascii_hexdigit())) {
        return None;
    }
    let hex = groups.concat();
    let mut mac = [0u8; 6];
    for (i, b) in mac.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    (mac != [0; 6] && mac[0] & 1 == 0).then_some(Mac(mac))
}

pub fn parse_broadcast(s: &str) -> Option<Ipv4Addr> {
    let ip: Ipv4Addr = s.trim().parse().ok()?;
    (!ip.is_unspecified() && !ip.is_loopback() && !ip.is_multicast()).then_some(ip)
}

/// Réglages Wake-on-LAN d'une entrée.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Wake {
    pub mac: Option<Mac>,
    pub broadcast: Option<Ipv4Addr>,
    pub before_open: bool,
}

impl Wake {
    pub fn from_settings(s: &Map<String, Value>) -> Wake {
        Wake {
            mac: parse_mac(text(s, "mac")),
            broadcast: parse_broadcast(text(s, "wolBroadcast")),
            before_open: s.get("wakeBeforeOpen").and_then(Value::as_bool).unwrap_or(false),
        }
    }
}

/// Vérifie et normalise les clés (vides : retirées).
pub fn normalize(settings: &mut Map<String, Value>) -> Result<()> {
    let bad_mac = || Error::Invalid("adresse MAC invalide (AA:BB:CC:DD:EE:FF attendu)".into());
    let bad_ip = || Error::Invalid("adresse de diffusion invalide (IPv4 attendue, par ex. 203.0.113.255)".into());
    if let Some(v) = settings.get("mac").cloned() {
        let raw = v.as_str().ok_or_else(bad_mac)?.trim();
        let mac = if raw.is_empty() {
            String::new()
        } else {
            parse_mac(raw).ok_or_else(bad_mac)?.to_string()
        };
        set(settings, "mac", mac.into());
    }
    if let Some(v) = settings.get("wolBroadcast").cloned() {
        let raw = v.as_str().ok_or_else(bad_ip)?.trim();
        let ip = if raw.is_empty() {
            String::new()
        } else {
            parse_broadcast(raw).ok_or_else(bad_ip)?.to_string()
        };
        set(settings, "wolBroadcast", ip.into());
    }
    if let Some(v) = settings.get("wakeBeforeOpen").cloned() {
        let on = v
            .as_bool()
            .ok_or_else(|| Error::Invalid("wakeBeforeOpen doit être un booléen".into()))?;
        if on && text(settings, "mac").is_empty() {
            return Err(Error::Invalid("réveil avant l'ouverture : indiquez l'adresse MAC".into()));
        }
        set(settings, "wakeBeforeOpen", Value::Bool(on));
    }
    Ok(())
}

/// « Paquet magique » : 6 octets FF puis 16 fois l'adresse MAC.
pub fn magic_packet(mac: Mac) -> [u8; 102] {
    let mut p = [0xffu8; 102];
    for chunk in p[6..].chunks_mut(6) {
        chunk.copy_from_slice(&mac.0);
    }
    p
}

fn send(packet: &[u8], source: Ipv4Addr, target: SocketAddrV4) -> std::io::Result<()> {
    let s = UdpSocket::bind((source, 0))?;
    s.set_broadcast(true)?;
    s.send_to(packet, target).map(|_| ())
}

/// Adresses IPv4 des cartes de ce poste : Windows n'émet la diffusion limitée
/// (255.255.255.255) que sur une seule carte si la source n'est pas choisie.
fn local_sources() -> Vec<Ipv4Addr> {
    let mut v = vec![Ipv4Addr::UNSPECIFIED];
    if let Ok(name) = std::env::var("COMPUTERNAME") {
        for a in (name.as_str(), 0).to_socket_addrs().into_iter().flatten() {
            if let std::net::IpAddr::V4(ip) = a.ip() {
                if !ip.is_loopback() && !v.contains(&ip) {
                    v.push(ip);
                }
            }
        }
    }
    v
}

/// Envoie le paquet à l'adresse de diffusion (ou en diffusion limitée depuis
/// chaque carte), et à l'hôte lui-même. Rend le nombre d'envois réussis.
pub fn wake(mac: Mac, broadcast: Option<Ipv4Addr>, host: &str) -> std::result::Result<usize, String> {
    let packet = magic_packet(mac);
    let mut last = String::from("aucune carte réseau");
    let mut sent = 0;
    let mut emit = |source, ip| match send(&packet, source, SocketAddrV4::new(ip, PORT)) {
        Ok(()) => sent += 1,
        Err(e) => last = e.to_string(),
    };
    match broadcast {
        Some(ip) => emit(Ipv4Addr::UNSPECIFIED, ip),
        None => local_sources().into_iter().for_each(|s| emit(s, Ipv4Addr::BROADCAST)),
    }
    if sent == 0 {
        return Err(format!("envoi du paquet de réveil impossible : {last}"));
    }
    // En complément : traverse un routeur qui garde l'adresse de l'hôte en cache.
    if let Some(std::net::IpAddr::V4(ip)) = (host, PORT)
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.find(|a| a.is_ipv4()))
        .map(|a| a.ip())
    {
        let _ = send(&packet, Ipv4Addr::UNSPECIFIED, SocketAddrV4::new(ip, PORT));
    }
    Ok(sent)
}

/// Appelle `wake` tout de suite puis toutes les 15 s, jusqu'à ce que le port
/// réponde. `progress` reçoit le temps écoulé.
pub fn wait_port(
    host: &str,
    port: u16,
    limit: Duration,
    stop: &AtomicBool,
    mut ready: impl FnMut() -> bool,
    mut wake: impl FnMut() -> std::result::Result<(), String>,
    mut progress: impl FnMut(Duration),
) -> std::result::Result<Duration, String> {
    let start = Instant::now();
    let mut sent: Option<Instant> = None;
    while start.elapsed() < limit {
        if stop.load(Ordering::Relaxed) {
            return Err("attente annulée".into());
        }
        if sent.is_none_or(|t| t.elapsed() >= RESEND) {
            wake()?;
            sent = Some(Instant::now());
        }
        progress(start.elapsed());
        let round = Instant::now();
        if ready() {
            return Ok(start.elapsed());
        }
        while round.elapsed() < Duration::from_secs(1) && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Err(format!("le port {port} de {host} ne répond pas après {} s", limit.as_secs()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe;
    use serde_json::json;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn mac_formats() {
        for s in ["02:00:5e:10:20:ab", "02-00-5E-10-20-AB", "0200.5e10.20ab", " 02005E1020AB "] {
            assert_eq!(parse_mac(s).unwrap().to_string(), "02:00:5E:10:20:AB", "{s}");
        }
        for s in [
            "",
            "02:00:5e:10:20",
            "02:00:5e:10:20:zz",
            "02:00-5e:10:20:ab",
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "01:00:5e:00:00:01",
            "0200:5e10:20ab:ffff",
            "+2:00:5e:10:20:ab",
        ] {
            assert!(parse_mac(s).is_none(), "{s}");
        }
    }

    #[test]
    fn settings_rules() {
        let mut s = map(json!({"mac":" 02-00-5e-10-20-ab ","wolBroadcast":"203.0.113.255","wakeBeforeOpen":true,"other":1}));
        normalize(&mut s).unwrap();
        assert_eq!((text(&s, "mac"), text(&s, "wolBroadcast")), ("02:00:5E:10:20:AB", "203.0.113.255"));
        let w = Wake::from_settings(&s);
        assert!(w.before_open && w.mac.is_some() && w.broadcast.is_some() && s["other"] == json!(1));
        let mut empty = map(json!({"mac":"","wolBroadcast":" ","wakeBeforeOpen":false}));
        normalize(&mut empty).unwrap();
        assert!(empty.is_empty());
        for bad in [
            json!({"mac":"x"}),
            json!({"mac":7}),
            json!({"wolBroadcast":"127.0.0.1"}),
            json!({"wolBroadcast":"srv-lab-01"}),
            json!({"wakeBeforeOpen":"oui"}),
            json!({"wakeBeforeOpen":true}),
        ] {
            assert!(normalize(&mut map(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn packet_is_received() {
        let mac = parse_mac("02:00:5e:10:20:ab").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let port = rx.local_addr().unwrap().port();
        send(
            &magic_packet(mac),
            Ipv4Addr::LOCALHOST,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        )
        .unwrap();
        let mut buf = [0u8; 200];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(n, 102);
        assert!(buf[..6].iter().all(|b| *b == 0xff) && buf[6..n].chunks(6).all(|c| c == mac.0));
    }

    #[test]
    fn waits_for_the_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        let boot = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            let l = std::net::TcpListener::bind(addr).unwrap();
            let _ = l.accept();
        });
        let stop = AtomicBool::new(false);
        let (mut sent, mut ticks) = (0, 0);
        let r = wait_port(
            "127.0.0.1",
            addr.port(),
            Duration::from_secs(10),
            &stop,
            || probe::tcp("127.0.0.1", addr.port(), Duration::from_secs(2)).ok,
            || {
                sent += 1;
                Ok(())
            },
            |_| ticks += 1,
        );
        assert!(r.is_ok() && ticks >= 2, "{r:?}");
        assert_eq!(sent, 1, "un seul envoi en moins de 15 s");
        boot.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        assert!(wait_port("127.0.0.1", 1, Duration::from_secs(10), &stop, || false, || Ok(()), |_| ()).is_err());
    }
}
