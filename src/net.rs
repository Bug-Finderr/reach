//! Connections between machines: one TCP connection with TLS 1.3 per request. There are no certificates: each machine
//! proves that it holds the key the other one saved when they were paired.

use std::{
    collections::BTreeSet,
    fmt,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use data_encoding::HEXLOWER;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error, ServerConfig, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{aws_lc_rs, verify_tls13_signature_with_raw_key},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime, alg_id::ED25519},
    server::danger::{ClientCertVerified, ClientCertVerifier},
    sign::{CertifiedKey, public_key_to_spki},
    version::TLS13,
};
use serde::{Deserialize, Serialize};
use tokio::{
    net::{TcpListener, TcpStream, lookup_host},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::{config::hostname, wire::Stream};

/// What a connection is for. The number changes when two versions could not understand each other.
pub const REQUEST: &[u8] = b"reach/3";
pub const PAIR: &[u8] = b"reach-pair/2";
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(6);
/// The two ends of a cable (see `cable`).
const PC: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 1);
const MAC: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 2);
/// This end, and the other one.
const CABLE: (Ipv4Addr, Ipv4Addr) = if cfg!(windows) { (PC, MAC) } else { (MAC, PC) };
const MAX_SILENCE: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Id(pub [u8; 32]);

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&HEXLOWER.encode(&self.0))
    }
}

impl From<Id> for String {
    fn from(id: Id) -> String {
        id.to_string()
    }
}

impl TryFrom<String> for Id {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Id> {
        let key = HEXLOWER.decode(text.as_bytes())?;
        Ok(Id(key.try_into().ok().context("an ID has 64 characters")?))
    }
}

impl Id {
    fn unwrap(wrapped: &[u8]) -> Result<Id, Error> {
        let id = wrapped.last_chunk().map(|key| Id(*key));
        id.filter(|id| *public_key_to_spki(&ED25519, id.0) == *wrapped)
            .ok_or(Error::InvalidCertificate(CertificateError::BadEncoding))
    }
}

/// For a program to repeat, so without odd characters.
#[cfg(any(windows, target_os = "macos"))]
pub fn secret() -> Result<String> {
    Ok(data_encoding::BASE32_NOPAD.encode(&random::<16>()?))
}

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    aws_lc_rs::default_provider().secure_random.fill(&mut bytes).ok().context("no random numbers")?;
    Ok(bytes)
}

/// Where others may find this machine: its addresses, and the name it answers to on its own network.
pub fn own_hosts(listen: Ipv4Addr) -> Result<Vec<String>> {
    if !listen.is_unspecified() {
        return Ok(vec![listen.to_string()]);
    }
    static NAME: LazyLock<String> = LazyLock::new(|| format!("{}.local", hostname()));
    let all = if_addrs::get_if_addrs()?.into_iter().map(|i| i.ip()).filter(|ip| ip.is_ipv4() && !ip.is_loopback());
    Ok(all.map(|ip| ip.to_string()).chain([NAME.clone()]).collect())
}

/// Listens for programs on this machine only. Without `exact`, a free port will do if this one is taken.
pub async fn listen_here(port: u16, exact: bool) -> Result<TcpListener> {
    // The system may let this take 127.0.0.1 away from a server that listens on every address.
    let taken = timeout(Duration::from_millis(200), TcpStream::connect(("127.0.0.1", port))).await;
    Ok(match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(listener) if !matches!(taken, Ok(Ok(_))) => listener,
        _ if exact => bail!("port {port} is taken"),
        _ => TcpListener::bind(("127.0.0.1", 0)).await?,
    })
}

/// The other end of a cable.
pub fn cable() -> String {
    CABLE.1.to_string()
}

/// Whether a new connection uses the cable. Other networks can have these addresses too.
pub fn is_cable(at: SocketAddr) -> bool {
    at.ip() == CABLE.1 && has_cable()
}

/// Whether a cable is plugged in, though the other end may not answer.
pub fn has_cable() -> bool {
    if_addrs::get_if_addrs().is_ok_and(|all| all.iter().any(|i| i.is_oper_up() && i.ip() == CABLE.0))
}

pub struct Me {
    pub id: Id,
    key: Arc<CertifiedKey>,
    acceptor: TlsAcceptor,
}

impl Me {
    pub fn new(secret: &[u8; 32]) -> Result<Me> {
        // The fixed start that PKCS #8 puts before an Ed25519 key.
        let mut der = HEXLOWER.decode(b"302e020100300506032b657004220420")?;
        der.extend(secret);
        let signer = aws_lc_rs::sign::any_eddsa_type(&PrivatePkcs8KeyDer::from(der))?;
        let public = signer.public_key().context("no public key")?.to_vec();
        let id = Id::unwrap(&public)?;
        let key = Arc::new(CertifiedKey::new(vec![public.into()], signer));
        let mut config = ServerConfig::builder_with_provider(aws_lc_rs::default_provider().into())
            .with_protocol_versions(&[&TLS13])?
            .with_client_cert_verifier(Arc::new(Check(None)))
            .with_cert_resolver(Arc::new(rustls::server::AlwaysResolvesServerRawPublicKeys::new(key.clone())));
        config.alpn_protocols = vec![REQUEST.into(), PAIR.into()];
        config.send_tls13_tickets = 0;
        Ok(Me { id, key, acceptor: Arc::new(config).into() })
    }

    /// Answers a connection. Returns who calls, and whether it is to pair.
    pub async fn accept(&self, tcp: TcpStream) -> Result<(Id, bool, Stream)> {
        tune(&tcp)?;
        let tls = timeout(ANSWER_TIMEOUT, self.acceptor.accept(tcp)).await??;
        let session = tls.get_ref().1;
        let id = Id::unwrap(session.peer_certificates().and_then(|c| c.first()).context("no key")?)?;
        let pairing = session.alpn_protocol() == Some(PAIR);
        Ok((id, pairing, Stream::new(tls)))
    }

    pub async fn dial(&self, id: Id, hosts: &[String], port: u16, purpose: &[u8]) -> Result<(Stream, SocketAddr)> {
        let resolver = rustls::client::AlwaysResolvesClientRawPublicKeys::new(self.key.clone());
        let mut config = ClientConfig::builder_with_provider(aws_lc_rs::default_provider().into())
            .with_protocol_versions(&[&TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Check(Some(id))))
            .with_client_cert_resolver(Arc::new(resolver));
        config.alpn_protocols = vec![purpose.into()];
        config.enable_sni = false;
        let connector = TlsConnector::from(Arc::new(config));

        let mut tries = JoinSet::new();
        for host in hosts.iter().cloned().collect::<BTreeSet<_>>() {
            let connector = connector.clone();
            tries.spawn(async move {
                let at = lookup_host((host, port)).await?.find(SocketAddr::is_ipv4).context("it has no address")?;
                let tcp = TcpStream::connect(at).await?;
                tune(&tcp)?;
                let tls = connector.connect(ServerName::try_from("reach")?, tcp).await;
                anyhow::Ok(tls.map(|tls| (Stream::new(tls), at)))
            });
        }
        let mut wrong = None;
        let first = async {
            while let Some(tried) = tries.join_next().await {
                match tried? {
                    Ok(Ok(connected)) => return Ok(connected),
                    Ok(Err(e)) => wrong = Some(e),
                    Err(_) => {}
                }
            }
            bail!("no answer")
        };
        match (timeout(ANSWER_TIMEOUT, first).await, wrong) {
            (Ok(Ok(connected)), _) => Ok(connected),
            (_, Some(e)) => bail!("another machine answered, or another version of reach ({e})"),
            _ => bail!("no answer: is it on, and running reach?"),
        }
    }
}

fn tune(tcp: &TcpStream) -> Result<()> {
    tcp.set_nodelay(true)?;
    let socket = socket2::SockRef::from(tcp);
    let idle = socket2::TcpKeepalive::new().with_time(MAX_SILENCE / 3).with_interval(MAX_SILENCE / 3).with_retries(2);
    socket.set_tcp_keepalive(&idle)?;
    // Data that is never confirmed has a limit of its own, which is far longer.
    #[cfg(windows)]
    let failed = unsafe {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{IPPROTO_TCP, TCP_MAXRT, setsockopt};
        let seconds = MAX_SILENCE.as_secs() as u32;
        setsockopt(tcp.as_raw_socket() as _, IPPROTO_TCP, TCP_MAXRT as _, (&raw const seconds).cast(), 4) != 0
    };
    #[cfg(target_os = "macos")]
    let failed = unsafe {
        use std::os::fd::AsRawFd;
        const TCP_RXT_CONNDROPTIME: i32 = 0x80;
        let seconds = MAX_SILENCE.as_secs() as i32;
        libc::setsockopt(tcp.as_raw_fd(), libc::IPPROTO_TCP, TCP_RXT_CONNDROPTIME, (&raw const seconds).cast(), 4) != 0
    };
    #[cfg(any(windows, target_os = "macos"))]
    if failed {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// Accepts one machine's key, or any key: callers are looked up once they are connected.
#[derive(Debug)]
struct Check(Option<Id>);

impl Check {
    fn key(&self, key: &CertificateDer) -> Result<(), Error> {
        let id = Id::unwrap(key)?;
        if self.0.is_some_and(|expected| expected != id) {
            return Err(Error::InvalidCertificate(CertificateError::UnknownIssuer));
        }
        Ok(())
    }
}

fn signature(
    message: &[u8],
    key: &CertificateDer,
    signed: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, Error> {
    let algorithms = aws_lc_rs::default_provider().signature_verification_algorithms;
    verify_tls13_signature_with_raw_key(message, &SubjectPublicKeyInfoDer::from(key.as_ref()), signed, &algorithms)
}

impl ServerCertVerifier for Check {
    fn verify_server_cert(
        &self,
        key: &CertificateDer,
        _: &[CertificateDer],
        _: &ServerName,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.key(key).map(|()| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        unreachable!("only TLS 1.3 is turned on")
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        key: &CertificateDer,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        signature(message, key, signed)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

impl ClientCertVerifier for Check {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        key: &CertificateDer,
        _: &[CertificateDer],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.key(key).map(|()| ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        unreachable!("only TLS 1.3 is turned on")
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        key: &CertificateDer,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        signature(message, key, signed)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn only_the_right_key_is_trusted() {
        let [here, there, other] = [1, 2, 3].map(|n| Me::new(&[n; 32]).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hosts = ["127.0.0.1".to_owned()];
        let answer = async || there.accept(listener.accept().await.unwrap().0).await;

        let (called, answered) = tokio::join!(here.dial(there.id, &hosts, port, PAIR), answer());
        let (caller, pairing, _stream) = answered.unwrap();
        assert!(called.is_ok() && caller == here.id && pairing);

        let (called, answered) = tokio::join!(here.dial(other.id, &hosts, port, REQUEST), answer());
        assert!(called.err().unwrap().to_string().contains("another machine answered") && answered.is_err());
    }
}
