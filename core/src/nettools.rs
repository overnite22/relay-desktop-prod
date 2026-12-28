//! Outils réseau lancés depuis ce poste, sur un seul hôte à la fois :
//! résolution DNS directe et inverse, ping et traceroute ICMP (API Windows,
//! sans droits administrateur), test d'une liste de ports TCP.
//! Les fonctions bloquent : elles s'exécutent hors du fil de l'interface et
//! s'arrêtent dès que `stop` passe à vrai.

use crate::model::{Entry, Kind};
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const DEFAULT_PORTS: &str = "22, 80, 443, 445, 3389, 5900, 5985, 8006";
pub const MAX_PORTS: usize = 100;
const PORT_WORKERS: usize = 8;
pub const MAX_HOPS: u8 = 30;
pub const PROBES_PER_HOP: usize = 3;
/// Mesures gardées pour le graphe du ping.
pub const HISTORY: usize = 60;

fn stopped(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Relaxed)
}

/// Adresse sans les crochets d'une IPv6 littérale ; refuse le vide, les
/// espaces et une plage (`203.0.113.0/24`) : un hôte à la fois.
pub fn clean_host(s: &str) -> Result<String, String> {
    let s = s.trim();
    let s = s.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(s);
    if s.is_empty() {
        return Err("Indiquez un nom d'hôte ou une adresse IP.".into());
    }
    let valid = s.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '%'));
    if !valid || s.len() > 253 {
        return Err("Un seul nom d'hôte ou une seule adresse IP (sans masque ni URL).".into());
    }
    Ok(s.to_owned())
}

/// Hôte et port d'une entrée (ceux de l'URL pour une entrée web).
pub fn entry_target(e: &Entry) -> Option<(String, u16)> {
    if e.kind == Kind::Web {
        let url = url::Url::parse(e.url.trim()).ok()?;
        return Some((clean_host(url.host_str()?).ok()?, url.port_or_known_default()?));
    }
    Some((clean_host(&e.host).ok()?, e.port))
}

/// Adresses de `host`, sans doublon.
pub fn resolve(host: &str) -> Result<Vec<IpAddr>, String> {
    let mut out = Vec::new();
    for a in (host, 0u16).to_socket_addrs().map_err(|e| format!("nom introuvable : {e}"))? {
        if !out.contains(&a.ip()) {
            out.push(a.ip());
        }
    }
    if out.is_empty() {
        return Err("aucune adresse".into());
    }
    Ok(out)
}

/// Adresse à sonder : la première IPv4, sinon la première IPv6.
pub fn preferred(addrs: &[IpAddr]) -> Option<IpAddr> {
    addrs.iter().find(|a| a.is_ipv4()).or(addrs.first()).copied()
}

/// Nom enregistré dans le DNS (résolution inverse) pour une adresse.
pub fn reverse(ip: IpAddr) -> Option<String> {
    sys::reverse(ip).filter(|n| !n.is_empty() && *n != ip.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Reply,
    /// Réponse d'un routeur du chemin (TTL épuisé).
    Hop,
    Timeout,
    /// Refus ou erreur : texte à afficher.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Echo {
    pub outcome: Outcome,
    pub from: Option<IpAddr>,
    pub millis: u32,
}

/// Envoi d'un écho ICMP (remplacé par un réseau simulé dans les tests).
pub trait Pinger {
    fn echo(&self, dest: IpAddr, ttl: u8, timeout: Duration) -> Echo;
}

/// ICMP du système. À créer dans le fil qui l'utilise.
pub fn system_pinger(dest: IpAddr) -> Result<Box<dyn Pinger>, String> {
    sys::pinger(dest)
}

#[derive(Debug, Clone, Default)]
pub struct PingStats {
    pub sent: u32,
    pub received: u32,
    pub min: u32,
    pub max: u32,
    total: u64,
    /// Dernières mesures (`None` : perdu), la plus récente à la fin.
    pub history: VecDeque<Option<u32>>,
}

impl PingStats {
    pub fn push(&mut self, millis: Option<u32>) {
        self.sent += 1;
        if let Some(ms) = millis {
            self.min = if self.received == 0 { ms } else { self.min.min(ms) };
            self.max = self.max.max(ms);
            self.received += 1;
            self.total += ms as u64;
        }
        self.history.push_back(millis);
        if self.history.len() > HISTORY {
            self.history.pop_front();
        }
    }
    pub fn average(&self) -> f64 {
        self.total as f64 / self.received.max(1) as f64
    }
    pub fn loss(&self) -> f64 {
        (self.sent - self.received) as f64 * 100.0 / self.sent.max(1) as f64
    }
    pub fn summary(&self) -> String {
        let count = format!("{} envoyé(s), {} reçu(s), {:.0} % de perte", self.sent, self.received, self.loss());
        if self.received == 0 {
            return count;
        }
        format!(
            "{count} — min {} ms, moyenne {:.1} ms, max {} ms",
            self.min,
            self.average(),
            self.max
        )
    }
}

/// Ping continu, un écho par `interval`, jusqu'à l'arrêt.
pub fn ping(p: &dyn Pinger, dest: IpAddr, interval: Duration, stop: &AtomicBool, mut on: impl FnMut(Echo)) {
    while !stopped(stop) {
        let start = Instant::now();
        let echo = p.echo(dest, 128, Duration::from_secs(2));
        if stopped(stop) {
            return;
        }
        on(echo);
        while start.elapsed() < interval && !stopped(stop) {
            std::thread::sleep(Duration::from_millis(50).min(interval));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    pub ttl: u8,
    pub address: Option<IpAddr>,
    /// Temps de chaque sonde (`None` : sans réponse).
    pub times: Vec<Option<u32>>,
    pub note: String,
}

/// Chemin jusqu'à `dest` : TTL croissant, 3 sondes par étape. Rend vrai si la
/// destination a répondu.
pub fn trace(p: &dyn Pinger, dest: IpAddr, stop: &AtomicBool, mut on: impl FnMut(Hop)) -> bool {
    for ttl in 1..=MAX_HOPS {
        let mut hop = Hop {
            ttl,
            address: None,
            times: Vec::new(),
            note: String::new(),
        };
        let mut end = None;
        for _ in 0..PROBES_PER_HOP {
            if stopped(stop) {
                return false;
            }
            let e = p.echo(dest, ttl, Duration::from_millis(1500));
            hop.address = hop.address.or(e.from);
            hop.times
                .push(matches!(e.outcome, Outcome::Reply | Outcome::Hop).then_some(e.millis));
            match e.outcome {
                Outcome::Reply => end = Some(true),
                Outcome::Failed(why) => {
                    hop.note = why;
                    end = end.or(Some(false));
                }
                Outcome::Hop | Outcome::Timeout => {}
            }
        }
        on(hop);
        if let Some(reached) = end {
            return reached;
        }
    }
    false
}

/// Liste `22, 80 443; 8000-8010`, sans doublon, dans l'ordre saisi.
pub fn parse_ports(s: &str) -> Result<Vec<u16>, String> {
    let mut out: Vec<u16> = Vec::new();
    let port = |t: &str| {
        t.trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| format!("Port invalide : « {} » (1 à 65535).", t.trim()))
    };
    for item in s.split([',', ';', ' ', '\n', '\t']).filter(|t| !t.is_empty()) {
        let (a, b) = match item.split_once('-') {
            Some((a, b)) => (port(a)?, port(b)?),
            None => (port(item)?, port(item)?),
        };
        if a > b {
            return Err(format!("Plage de ports inversée : « {item} »."));
        }
        for p in a..=b {
            if !out.contains(&p) {
                out.push(p);
            }
            if out.len() > MAX_PORTS {
                return Err(format!("{MAX_PORTS} ports au plus par test."));
            }
        }
    }
    if out.is_empty() {
        return Err("Indiquez au moins un port.".into());
    }
    Ok(out)
}

/// Service habituel d'un port.
pub fn service(port: u16) -> &'static str {
    match port {
        21 => "FTP",
        22 => "SSH",
        23 => "Telnet",
        25 => "SMTP",
        53 => "DNS",
        80 => "HTTP",
        88 => "Kerberos",
        110 => "POP3",
        135 => "RPC Windows",
        139 => "NetBIOS",
        143 => "IMAP",
        389 => "LDAP",
        443 => "HTTPS",
        445 => "SMB",
        465 | 587 => "SMTP (envoi)",
        636 => "LDAPS",
        993 => "IMAPS",
        995 => "POP3S",
        1433 => "SQL Server",
        1521 => "Oracle",
        3306 => "MySQL / MariaDB",
        3389 => "RDP",
        5432 => "PostgreSQL",
        5900 => "VNC",
        5985 => "WinRM (HTTP)",
        5986 => "WinRM (HTTPS)",
        6379 => "Redis",
        8006 => "Proxmox VE",
        8080 => "HTTP (autre)",
        8443 => "HTTPS (autre)",
        _ => "",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortState {
    Open,
    /// L'hôte répond et refuse la connexion.
    Closed,
    /// Aucune réponse : hôte absent ou pare-feu.
    Silent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortResult {
    pub port: u16,
    pub state: PortState,
    pub millis: u32,
}

fn test_port(ip: IpAddr, port: u16, timeout: Duration) -> PortResult {
    let start = Instant::now();
    let state = match TcpStream::connect_timeout(&SocketAddr::new(ip, port), timeout) {
        Ok(_) => PortState::Open,
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => PortState::Closed,
        Err(_) => PortState::Silent,
    };
    PortResult {
        port,
        state,
        millis: start.elapsed().as_millis() as u32,
    }
}

/// Teste les ports d'une adresse, 8 à la fois.
pub fn scan_ports(ip: IpAddr, ports: &[u16], timeout: Duration, stop: &AtomicBool, mut on: impl FnMut(PortResult)) {
    let ports = &ports[..ports.len().min(MAX_PORTS)];
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|s| {
        for _ in 0..PORT_WORKERS.min(ports.len()) {
            let (tx, next) = (tx.clone(), &next);
            s.spawn(move || {
                while let Some(port) = ports.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if stopped(stop) || tx.send(test_port(ip, *port, timeout)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);
        rx.iter().for_each(&mut on);
    });
}

/// Texte d'un code d'état ICMP Windows (IP_STATUS).
#[cfg_attr(not(windows), allow(dead_code))]
fn status_text(code: u32) -> String {
    match code {
        11002 => "réseau de destination injoignable".into(),
        11003 => "hôte de destination injoignable".into(),
        11004 | 11005 => "protocole ou port refusé par la destination".into(),
        11009 => "paquet trop gros".into(),
        11012 => "mauvaise route".into(),
        11014 => "délai de réassemblage dépassé".into(),
        11018 => "mauvaise destination".into(),
        11050 => "échec général (carte réseau déconnectée ?)".into(),
        1231 | 1232 => "réseau ou hôte injoignable depuis ce poste".into(),
        c => format!("erreur ICMP {c}"),
    }
}

/// Résultat ICMP à partir du code d'état et de l'émetteur de la réponse.
#[cfg_attr(not(windows), allow(dead_code))]
fn classify(status: u32, from: IpAddr, millis: u32) -> Echo {
    let from = (!from.is_unspecified()).then_some(from);
    let outcome = match status {
        0 => Outcome::Reply,
        11013 => Outcome::Hop,
        11010 => Outcome::Timeout,
        c => Outcome::Failed(status_text(c)),
    };
    Echo { outcome, from, millis }
}

#[cfg(windows)]
mod sys {
    use super::{classify, status_text, Echo, Outcome, Pinger};
    use std::ffi::c_void;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::time::Duration;
    use windows::Win32::Foundation::{GetLastError, HANDLE};
    use windows::Win32::NetworkManagement::IpHelper::{
        Icmp6CreateFile, Icmp6ParseReplies, Icmp6SendEcho2, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho2, ICMPV6_ECHO_REPLY_LH,
        ICMP_ECHO_REPLY, IP_OPTION_INFORMATION,
    };
    use windows::Win32::Networking::WinSock::{
        GetNameInfoW, ADDRESS_FAMILY, AF_INET, AF_INET6, IN6_ADDR, IN6_ADDR_0, IN_ADDR, IN_ADDR_0, NI_NAMEREQD, SOCKADDR, SOCKADDR_IN,
        SOCKADDR_IN6,
    };

    const DATA: [u8; 32] = *b"Relay Relay Relay Relay Relay 32";
    /// Réponse, données renvoyées, erreur ICMP (8) et IO_STATUS_BLOCK (16),
    /// avec de la marge ; en u64 pour l'alignement des structures lues.
    const REPLY_WORDS: usize = 64;

    fn in4(ip: Ipv4Addr) -> SOCKADDR_IN {
        SOCKADDR_IN {
            sin_family: ADDRESS_FAMILY(AF_INET.0),
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: u32::from_ne_bytes(ip.octets()),
                },
            },
            ..Default::default()
        }
    }

    fn in6(ip: Ipv6Addr) -> SOCKADDR_IN6 {
        SOCKADDR_IN6 {
            sin6_family: ADDRESS_FAMILY(AF_INET6.0),
            sin6_addr: IN6_ADDR {
                u: IN6_ADDR_0 { Byte: ip.octets() },
            },
            ..Default::default()
        }
    }

    pub fn reverse(ip: IpAddr) -> Option<String> {
        // La bibliothèque standard initialise Winsock à la première socket.
        let _winsock = std::net::UdpSocket::bind("127.0.0.1:0");
        let mut name = [0u16; 1025];
        // SAFETY: l'adresse et sa taille correspondent, le tampon vit pendant l'appel.
        let code = unsafe {
            match ip {
                IpAddr::V4(ip) => {
                    let a = in4(ip);
                    let p = (&a as *const SOCKADDR_IN).cast::<SOCKADDR>();
                    GetNameInfoW(
                        p,
                        windows::Win32::Networking::WinSock::socklen_t(size_of::<SOCKADDR_IN>() as i32),
                        Some(&mut name),
                        None,
                        NI_NAMEREQD as i32,
                    )
                }
                IpAddr::V6(ip) => {
                    let a = in6(ip);
                    let p = (&a as *const SOCKADDR_IN6).cast::<SOCKADDR>();
                    GetNameInfoW(
                        p,
                        windows::Win32::Networking::WinSock::socklen_t(size_of::<SOCKADDR_IN6>() as i32),
                        Some(&mut name),
                        None,
                        NI_NAMEREQD as i32,
                    )
                }
            }
        };
        let len = name.iter().position(|c| *c == 0)?;
        (code == 0).then(|| String::from_utf16_lossy(&name[..len]))
    }

    struct Icmp {
        handle: HANDLE,
    }

    pub fn pinger(dest: IpAddr) -> Result<Box<dyn Pinger>, String> {
        // SAFETY: appels sans argument ; le descripteur est fermé par Drop.
        let handle = unsafe {
            match dest {
                IpAddr::V4(_) => IcmpCreateFile(),
                IpAddr::V6(_) => Icmp6CreateFile(),
            }
        };
        handle
            .map(|handle| Box::new(Icmp { handle }) as Box<dyn Pinger>)
            .map_err(|e| format!("ICMP indisponible : {e}"))
    }

    impl Drop for Icmp {
        fn drop(&mut self) {
            // SAFETY: descripteur ouvert par `pinger`, fermé une seule fois.
            let _ = unsafe { IcmpCloseHandle(self.handle) };
        }
    }

    impl Pinger for Icmp {
        fn echo(&self, dest: IpAddr, ttl: u8, timeout: Duration) -> Echo {
            let options = IP_OPTION_INFORMATION {
                Ttl: ttl,
                ..Default::default()
            };
            let mut reply = [0u64; REPLY_WORDS];
            let size = size_of_val(&reply) as u32;
            let buffer = reply.as_mut_ptr().cast::<c_void>();
            let wait = timeout.as_millis() as u32;
            // SAFETY: appels synchrones (ni événement ni APC) ; les tampons vivent
            // jusqu'au retour et `reply` est aligné et assez grand pour la structure
            // lue, seulement si l'API annonce au moins une réponse.
            unsafe {
                match dest {
                    IpAddr::V4(ip) => {
                        let n = IcmpSendEcho2(
                            self.handle,
                            None,
                            None,
                            None,
                            u32::from_ne_bytes(ip.octets()),
                            DATA.as_ptr().cast(),
                            DATA.len() as u16,
                            Some(&options),
                            buffer,
                            size,
                            wait,
                        );
                        if n == 0 {
                            return failed(GetLastError().0);
                        }
                        let r = buffer.cast::<ICMP_ECHO_REPLY>().read();
                        classify(r.Status, IpAddr::V4(Ipv4Addr::from(r.Address.to_ne_bytes())), r.RoundTripTime)
                    }
                    IpAddr::V6(ip) => {
                        let (source, target) = (in6(Ipv6Addr::UNSPECIFIED), in6(ip));
                        let n = Icmp6SendEcho2(
                            self.handle,
                            None,
                            None,
                            None,
                            &source,
                            &target,
                            DATA.as_ptr().cast(),
                            DATA.len() as u16,
                            Some(&options),
                            buffer,
                            size,
                            wait,
                        );
                        if n == 0 || Icmp6ParseReplies(buffer, size) == 0 {
                            return failed(GetLastError().0);
                        }
                        let r = buffer.cast::<ICMPV6_ECHO_REPLY_LH>().read();
                        // Mots en ordre réseau dans une structure non alignée.
                        let words = r.Address.sin6_addr;
                        classify(r.Status, IpAddr::V6(Ipv6Addr::from(words.map(u16::from_be))), r.RoundTripTime)
                    }
                }
            }
        }
    }

    fn failed(code: u32) -> Echo {
        Echo {
            outcome: if code == 11010 {
                Outcome::Timeout
            } else {
                Outcome::Failed(status_text(code))
            },
            from: None,
            millis: 0,
        }
    }
}

#[cfg(not(windows))]
mod sys {
    use super::Pinger;
    use std::net::IpAddr;

    pub fn reverse(ip: IpAddr) -> Option<String> {
        let addr = std::net::SocketAddr::new(ip, 0);
        let mut name = [0 as libc::c_char; 1025];
        // SAFETY: structure et taille correspondent à la famille, tampon local.
        let code = unsafe {
            match addr {
                std::net::SocketAddr::V4(a) => {
                    let mut s: libc::sockaddr_in = std::mem::zeroed();
                    s.sin_family = libc::AF_INET as libc::sa_family_t;
                    s.sin_addr.s_addr = u32::from_ne_bytes(a.ip().octets());
                    libc::getnameinfo(
                        (&s as *const libc::sockaddr_in).cast(),
                        size_of::<libc::sockaddr_in>() as libc::socklen_t,
                        name.as_mut_ptr(),
                        name.len() as _,
                        std::ptr::null_mut(),
                        0,
                        libc::NI_NAMEREQD,
                    )
                }
                std::net::SocketAddr::V6(a) => {
                    let mut s: libc::sockaddr_in6 = std::mem::zeroed();
                    s.sin6_family = libc::AF_INET6 as libc::sa_family_t;
                    s.sin6_addr.s6_addr = a.ip().octets();
                    libc::getnameinfo(
                        (&s as *const libc::sockaddr_in6).cast(),
                        size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                        name.as_mut_ptr(),
                        name.len() as _,
                        std::ptr::null_mut(),
                        0,
                        libc::NI_NAMEREQD,
                    )
                }
            }
        };
        // SAFETY: getnameinfo termine le nom par un zéro en cas de succès.
        (code == 0).then(|| unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_string_lossy().into_owned())
    }

    pub fn pinger(_dest: IpAddr) -> Result<Box<dyn Pinger>, String> {
        Err("Le ping et le traceroute utilisent l'API ICMP de Windows.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn hosts() {
        assert_eq!(clean_host(" srv-lab-01.example.com ").unwrap(), "srv-lab-01.example.com");
        assert_eq!(clean_host("[2001:db8::1]").unwrap(), "2001:db8::1");
        for bad in ["", "203.0.113.0/24", "https://example.com", "a b", "a,b", "203.0.113.*"] {
            assert!(clean_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn targets_of_entries() {
        let mut e = Entry::new(Kind::Ssh);
        e.host = "srv-lab-01".into();
        assert_eq!(entry_target(&e), Some(("srv-lab-01".into(), 22)));
        e.kind = Kind::Web;
        assert_eq!(entry_target(&e), None);
        for (url, host, port) in [
            ("https://srv.example.com/admin", "srv.example.com", 443),
            ("http://[2001:db8::1]:8080", "2001:db8::1", 8080),
        ] {
            e.url = url.into();
            assert_eq!(entry_target(&e), Some((host.into(), port)));
        }
    }

    #[test]
    fn dns() {
        assert!(resolve("localhost").unwrap().iter().all(|a| a.is_loopback()));
        assert_eq!(resolve("203.0.113.7").unwrap(), vec!["203.0.113.7".parse::<IpAddr>().unwrap()]);
        assert!(resolve("introuvable.invalid").is_err());
        let v: Vec<IpAddr> = vec!["2001:db8::1".parse().unwrap(), "203.0.113.7".parse().unwrap()];
        assert_eq!(preferred(&v), Some(v[1]));
        assert_eq!(preferred(&v[..1]), Some(v[0]));
        assert!(reverse("127.0.0.1".parse().unwrap()).is_some_and(|n| n.contains("localhost")));
    }

    #[test]
    fn port_lists() {
        assert_eq!(parse_ports(DEFAULT_PORTS).unwrap().len(), 8);
        assert_eq!(parse_ports("22, 80;443 8000-8002,80").unwrap(), vec![22, 80, 443, 8000, 8001, 8002]);
        assert_eq!(parse_ports("1-100").unwrap().len(), 100);
        for bad in ["", "0", "70000", "http", "90-80", "1-101", "1-65535", "22-", "-5"] {
            assert!(parse_ports(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn open_and_closed_ports() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = l.local_addr().unwrap().port();
        let mut got = Vec::new();
        let stop = AtomicBool::new(false);
        scan_ports("127.0.0.1".parse().unwrap(), &[open, 1], Duration::from_secs(1), &stop, |r| {
            got.push((r.port, r.state))
        });
        assert!(
            got.contains(&(open, PortState::Open)) && got.contains(&(1, PortState::Closed)),
            "{got:?}"
        );
        stop.store(true, Ordering::Relaxed);
        scan_ports("127.0.0.1".parse().unwrap(), &[open], Duration::from_secs(1), &stop, |_| {
            panic!("arrêté")
        });
    }

    /// Chemin simulé : `hops` routeurs (le 2e muet) puis la destination.
    struct Fake {
        hops: u8,
        blocked: bool,
        calls: RefCell<Vec<u8>>,
    }

    impl Pinger for Fake {
        fn echo(&self, dest: IpAddr, ttl: u8, _t: Duration) -> Echo {
            self.calls.borrow_mut().push(ttl);
            if ttl > self.hops {
                return if self.blocked {
                    classify(11003, IpAddr::from([203, 0, 113, 250]), 4)
                } else {
                    classify(0, dest, 12)
                };
            }
            if ttl == 2 {
                return classify(11010, IpAddr::from([0, 0, 0, 0]), 0);
            }
            classify(11013, IpAddr::from([203, 0, 113, ttl]), ttl as u32)
        }
    }

    #[test]
    fn traceroute() {
        let dest: IpAddr = "198.51.100.9".parse().unwrap();
        let stop = AtomicBool::new(false);
        let mut p = Fake {
            hops: 3,
            blocked: false,
            calls: RefCell::default(),
        };
        let mut hops = Vec::new();
        assert!(trace(&p, dest, &stop, |h| hops.push(h)));
        assert_eq!(hops.len(), 4);
        assert_eq!(hops[0].address, Some(IpAddr::from([203, 0, 113, 1])));
        assert_eq!((hops[1].address, hops[1].times.clone()), (None, vec![None; 3]));
        assert_eq!((hops[3].address, hops[3].times[0]), (Some(dest), Some(12)));
        assert_eq!(p.calls.borrow().len(), 12);
        p.blocked = true;
        hops.clear();
        assert!(!trace(&p, dest, &stop, |h| hops.push(h)));
        assert!(hops.last().unwrap().note.contains("injoignable") && hops.len() == 4);
        // Destination muette : arrêt à 30 étapes.
        p.hops = 255;
        assert!(!trace(&p, dest, &stop, |h| hops.push(h)));
        assert_eq!(hops.last().unwrap().ttl, MAX_HOPS);
    }

    #[test]
    fn ping_statistics() {
        let mut s = PingStats::default();
        for v in [Some(10), None, Some(4), Some(10)] {
            s.push(v);
        }
        assert_eq!((s.sent, s.received, s.min, s.max), (4, 3, 4, 10));
        assert!((s.average() - 8.0).abs() < 1e-9 && (s.loss() - 25.0).abs() < 1e-9);
        assert!(s.summary().contains("25 % de perte") && s.summary().contains("moyenne 8.0 ms"));
        for _ in 0..100 {
            s.push(None);
        }
        assert_eq!(s.history.len(), HISTORY);
        assert!(!PingStats::default().summary().contains("NaN"));

        let p = Fake {
            hops: 0,
            blocked: false,
            calls: RefCell::default(),
        };
        let stop = AtomicBool::new(false);
        let mut n = 0;
        ping(&p, IpAddr::from([203, 0, 113, 5]), Duration::from_millis(1), &stop, |e| {
            assert_eq!(e.outcome, Outcome::Reply);
            n += 1;
            if n == 3 {
                stop.store(true, Ordering::Relaxed);
            }
        });
        assert_eq!(n, 3);
    }
}
