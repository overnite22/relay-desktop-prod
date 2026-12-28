//! Lecture du certificat TLS présenté par un serveur (émetteur, validité,
//! empreintes). Le certificat est lu, jamais approuvé : la connexion est fermée
//! juste après la négociation, sans envoyer de donnée. Un port RDP est d'abord
//! passé en TLS par la négociation X.224 (MS-RDPBCGR 2.2.1.1).

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use time::OffsetDateTime;
use x509_parser::prelude::{FromDer, GeneralName, X509Certificate};

#[derive(Debug, Clone, PartialEq)]
pub struct Certificate {
    pub subject: String,
    pub issuer: String,
    pub not_before: OffsetDateTime,
    pub not_after: OffsetDateTime,
    /// Noms et adresses couverts (Subject Alternative Name).
    pub names: Vec<String>,
    pub serial: String,
    pub sha256: String,
    pub sha1: String,
    pub self_signed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Presented {
    pub certificate: Certificate,
    pub protocol: String,
    /// Certificats envoyés par le serveur, celui-ci compris.
    pub chain: usize,
}

impl Certificate {
    pub fn parse(der: &[u8]) -> Result<Certificate, String> {
        let (_, c) = X509Certificate::from_der(der).map_err(|e| format!("certificat illisible : {e}"))?;
        let names = match c.subject_alternative_name() {
            Ok(Some(ext)) => ext.value.general_names.iter().filter_map(name).collect(),
            _ => Vec::new(),
        };
        Ok(Certificate {
            subject: c.subject().to_string(),
            issuer: c.issuer().to_string(),
            not_before: c.validity().not_before.to_datetime(),
            not_after: c.validity().not_after.to_datetime(),
            names,
            serial: hex(c.raw_serial()),
            sha256: hex(&<sha2::Sha256 as sha2::Digest>::digest(der)),
            sha1: hex(&<sha1::Sha1 as sha1::Digest>::digest(der)),
            self_signed: c.subject() == c.issuer(),
        })
    }

    /// Texte et niveau (1 : valable, 2 : problème) de la validité à `now`.
    pub fn validity(&self, now: OffsetDateTime) -> (String, i32) {
        let days = (self.not_after - now).whole_days();
        if now < self.not_before {
            ("pas encore valable".into(), 2)
        } else if now > self.not_after {
            (format!("expiré depuis {} jour(s)", -days), 2)
        } else {
            (format!("valable encore {days} jour(s)"), 1)
        }
    }
}

fn name(n: &GeneralName) -> Option<String> {
    match n {
        GeneralName::DNSName(s) | GeneralName::URI(s) | GeneralName::RFC822Name(s) => Some(s.to_string()),
        GeneralName::IPAddress(b) => match b.len() {
            4 => <[u8; 4]>::try_from(*b).ok().map(|b| IpAddr::from(b).to_string()),
            16 => <[u8; 16]>::try_from(*b).ok().map(|b| IpAddr::from(b).to_string()),
            _ => None,
        },
        _ => None,
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// Garde les certificats reçus sans juger de leur confiance.
#[derive(Debug)]
struct Capture {
    chain: Mutex<Vec<Vec<u8>>>,
    schemes: Vec<SignatureScheme>,
}

impl ServerCertVerifier for Capture {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        *self.chain.lock().unwrap() = std::iter::once(end).chain(others).map(|c| c.to_vec()).collect();
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes.clone()
    }
}

/// Demande à un serveur RDP de passer en TLS.
fn rdp_start_tls(tcp: &mut TcpStream) -> Result<(), String> {
    let io = |e: std::io::Error| format!("négociation RDP : {e}");
    // TPKT, X.224 Connection Request, RDP_NEG_REQ (SSL | HYBRID).
    let request = [3, 0, 0, 19, 14, 0xe0, 0, 0, 0, 0, 0, 1, 0, 8, 0, 3, 0, 0, 0];
    tcp.write_all(&request).map_err(io)?;
    let mut head = [0u8; 4];
    tcp.read_exact(&mut head).map_err(io)?;
    let len = u16::from_be_bytes([head[2], head[3]]) as usize;
    if head[0] != 3 || !(11..=512).contains(&len) {
        return Err("ce port ne parle pas RDP".into());
    }
    let mut body = vec![0u8; len - 4];
    tcp.read_exact(&mut body).map_err(io)?;
    // RDP_NEG_RSP : type 2, puis protocole retenu (0 = sécurité RDP, sans TLS).
    match body.get(7..15) {
        Some(r) if r[0] == 2 && r[4] != 0 => Ok(()),
        _ => Err("ce serveur RDP n'accepte pas TLS (sécurité RDP classique, sans certificat)".into()),
    }
}

/// Certificat présenté sur `ip:port` pour le nom `host`. `rdp` : négociation RDP d'abord.
pub fn fetch(host: &str, ip: IpAddr, port: u16, rdp: bool, timeout: Duration) -> Result<Presented, String> {
    let mut tcp = TcpStream::connect_timeout(&SocketAddr::new(ip, port), timeout).map_err(|e| format!("connexion impossible : {e}"))?;
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    if rdp {
        rdp_start_tls(&mut tcp)?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let capture = Arc::new(Capture {
        chain: Mutex::default(),
        schemes: provider.signature_verification_algorithms.supported_schemes(),
    });
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(capture.clone())
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_owned()).unwrap_or(ServerName::IpAddress(ip.into()));
    let mut tls = ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
    let mut failure = String::new();
    while tls.is_handshaking() {
        if let Err(e) = tls.complete_io(&mut tcp) {
            failure = e.to_string();
            break;
        }
    }
    let chain = std::mem::take(&mut *capture.chain.lock().unwrap());
    // Un échec après l'envoi du certificat (certificat client exigé…) n'empêche pas de le lire.
    let der = chain.first().ok_or(format!("pas de réponse TLS : {failure}"))?;
    let protocol = match tls.protocol_version() {
        Some(rustls::ProtocolVersion::TLSv1_3) => "TLS 1.3",
        Some(rustls::ProtocolVersion::TLSv1_2) => "TLS 1.2",
        _ => "TLS",
    };
    tls.send_close_notify();
    let _ = tls.write_tls(&mut tcp);
    Ok(Presented {
        certificate: Certificate::parse(der)?,
        protocol: protocol.into(),
        chain: chain.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn server(rdp: Option<[u8; 8]>) -> u16 {
        let mut p = rcgen::CertificateParams::new(vec!["srv-lab-01.example.com".into(), "203.0.113.10".into()]).unwrap();
        p.distinguished_name = rcgen::DistinguishedName::new();
        p.distinguished_name.push(rcgen::DnType::CommonName, "srv-lab-01");
        p.not_before = time::macros::datetime!(2026-01-01 0:00 UTC);
        p.not_after = time::macros::datetime!(2027-01-01 0:00 UTC);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = p.self_signed(&key).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut tcp, _) = l.accept().unwrap();
            if let Some(neg) = rdp {
                let mut request = [0u8; 19];
                tcp.read_exact(&mut request).unwrap();
                assert_eq!((request[0], request[11], request[15]), (3, 1, 3));
                let mut reply = vec![3, 0, 0, 19, 14, 0xd0, 0, 0, 0x12, 0x34, 0];
                reply.extend(neg);
                tcp.write_all(&reply).unwrap();
            }
            let mut tls = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            while tls.is_handshaking() && tls.complete_io(&mut tcp).is_ok() {}
        });
        port
    }

    const LOCAL: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    #[test]
    fn reads_the_certificate() {
        let p = fetch("srv-lab-01.example.com", LOCAL, server(None), false, Duration::from_secs(5)).unwrap();
        let c = &p.certificate;
        assert_eq!((c.subject.as_str(), c.self_signed, p.chain), ("CN=srv-lab-01", true, 1));
        assert_eq!(p.protocol, "TLS 1.3");
        assert_eq!(c.names, ["srv-lab-01.example.com", "203.0.113.10"]);
        assert_eq!((c.sha256.len(), c.sha1.len()), (95, 59));
        let at = |d| c.validity(d);
        assert_eq!(
            at(time::macros::datetime!(2026-12-02 0:00 UTC)),
            ("valable encore 30 jour(s)".into(), 1)
        );
        assert_eq!(
            at(time::macros::datetime!(2027-01-11 0:00 UTC)),
            ("expiré depuis 10 jour(s)".into(), 2)
        );
        assert_eq!(at(time::macros::datetime!(2025-12-01 0:00 UTC)).1, 2);
    }

    #[test]
    fn rdp_negotiation() {
        let port = server(Some([2, 0, 8, 0, 2, 0, 0, 0]));
        let p = fetch("127.0.0.1", LOCAL, port, true, Duration::from_secs(5)).unwrap();
        assert_eq!(p.certificate.subject, "CN=srv-lab-01");
        // RDP_NEG_FAILURE, puis sécurité RDP classique.
        for neg in [[3, 0, 8, 0, 2, 0, 0, 0], [2, 0, 8, 0, 0, 0, 0, 0]] {
            let e = fetch("127.0.0.1", LOCAL, server(Some(neg)), true, Duration::from_secs(5)).unwrap_err();
            assert!(e.contains("n'accepte pas TLS"), "{e}");
        }
    }

    #[test]
    fn not_a_tls_server() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || l.accept().unwrap().0.write_all(b"SSH-2.0-lab\r\n"));
        assert!(fetch("127.0.0.1", LOCAL, port, false, Duration::from_secs(2))
            .unwrap_err()
            .contains("TLS"));
        assert!(Certificate::parse(b"pas du DER").is_err());
    }
}
