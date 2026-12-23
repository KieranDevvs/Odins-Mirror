//! QUIC transport.
//!
//! - TLS 1.3 with a self-signed host certificate. The host prints its SHA-256
//!   fingerprint; clients can pin it (`--fingerprint`) so nobody can MITM.
//! - Viewers present a self-signed certificate of their own. TLS makes them
//!   sign the handshake with its private key, so [`peer_fingerprint`] on the
//!   host is an identity nobody else can claim, however public it is. It's
//!   never taken from a message.
//! - Control: one bidirectional stream, length-prefixed postcard messages.
//! - Video: one unidirectional stream per frame, so a slow frame never delays
//!   the next (no head-of-line blocking).
//! - Cubic congestion control that ignores random loss (see [`cc`]) and large
//!   flow-control windows for high bitrates;
//!   the host adapts the video bitrate to the connection on top of that.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use om_proto::{FrameHeader, ALPN, MAX_CONTROL_MSG};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Connection, Endpoint, RecvStream, SendStream, TransportConfig, VarInt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use serde::{de::DeserializeOwned, Serialize};
use sha2::{Digest, Sha256};

pub use bytes::Bytes;
pub use nat::Nat;

pub mod cc;
pub mod fec;
pub mod nat;
pub use quinn;

/// Datagrams waiting to be sent, at most: room for the audio, video repair
/// data and mouse updates of a busy moment. When the path is congested the
/// oldest are dropped (Opus conceals lost audio) rather than queued up as delay.
pub const DATAGRAM_BUFFER: usize = 512 * 1024;

/// Largest single encoded video frame we accept (a 4K intra frame at very high
/// bitrate can be several MB).
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// A device's own key and self-signed certificate. The key never leaves the
/// device; the certificate's fingerprint names it.
pub struct Identity {
    pub cert: CertificateDer<'static>,
    pub key: PrivateKeyDer<'static>,
}

impl Identity {
    /// This computer as a host.
    pub const HOST: &'static str = "host";
    /// This device as a viewer or remote control.
    pub const CLIENT: &'static str = "client";

    /// Load the identity called `role` from `dir`, generating and saving one
    /// on first run so the fingerprint stays stable across restarts.
    pub fn load_or_generate(dir: &Path, role: &str) -> Result<Self> {
        let cert_path = dir.join(format!("{role}-cert.der"));
        let key_path = dir.join(format!("{role}-key.der"));
        if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            return Ok(Self {
                cert: CertificateDer::from(cert),
                key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
            });
        }
        let id = Self::generate()?;
        let (cert, key) = (id.cert.as_ref(), id.key.secret_der());
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        std::fs::write(&cert_path, cert)?;
        write_private(&key_path, key)?;
        Ok(id)
    }

    /// A new identity, not saved anywhere.
    pub fn generate() -> Result<Self> {
        let ck = rcgen::generate_simple_self_signed(vec!["odins-mirror".into()])?;
        Ok(Self {
            cert: CertificateDer::from(ck.cert.der().to_vec()),
            key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der())),
        })
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.cert)
    }
}

/// Write a file only this user can read (on Windows the config folder's own
/// permissions already see to that).
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)?.write_all(data)
}

pub fn fingerprint(cert: &CertificateDer<'_>) -> String {
    Sha256::digest(cert.as_ref()).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

fn normalise_fp(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_hexdigit()).collect::<String>().to_ascii_uppercase()
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn transport() -> Arc<TransportConfig> {
    Arc::new(transport_config())
}

fn transport_config() -> TransportConfig {
    let mut t = TransportConfig::default();
    t.max_concurrent_uni_streams(VarInt::from_u32(1024))
        .stream_receive_window(VarInt::from_u32(MAX_FRAME_BYTES as u32))
        .receive_window(VarInt::from_u32(128 * 1024 * 1024))
        .send_window(128 * 1024 * 1024)
        .datagram_send_buffer_size(DATAGRAM_BUFFER)
        .keep_alive_interval(Some(Duration::from_secs(2)))
        .max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()))
        // Cubic, not BBR: video is bursty and the host skips frames when behind,
        // so most of BBR's bandwidth samples look like a slow link; its pacing
        // then spirals down to a fraction of what the link carries. Cubic grows
        // until real loss, and the host's own rate control keeps the queue short.
        // Losses without a rising round trip (random loss) don't count (see `cc`).
        .congestion_controller_factory(Arc::new(cc::LossTolerantConfig::default()));
    t
}

pub fn server_endpoint(addr: SocketAddr, id: &Identity) -> Result<(Endpoint, nat::Nat)> {
    let provider = provider();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(ProvenClient { provider }))
        .with_single_cert(vec![id.cert.clone()], id.key.clone_key())?;
    // No session resumption (nor 0-RTT, which could be replayed): every
    // connection proves its key afresh.
    tls.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    tls.send_tls13_tickets = 0;
    tls.max_early_data_size = 0;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    cfg.transport_config(transport());
    // "Any address" means IPv6 too, where there is such a thing: often the one way
    // in that no router translates.
    let socket = match addr.ip().is_unspecified().then(|| dual_stack_socket(addr.port())) {
        Some(Ok(s)) => s,
        Some(Err(e)) if e.kind() == std::io::ErrorKind::AddrInUse => return Err(e.into()),
        _ => std::net::UdpSocket::bind(addr)?,
    };
    endpoint_on(socket, Some(cfg))
}

/// Build an endpoint on `socket` through [`nat::NatSocket`], so the same
/// socket can also do STUN and hole punching. Must run inside a tokio runtime.
fn endpoint_on(socket: std::net::UdpSocket, server: Option<quinn::ServerConfig>) -> Result<(Endpoint, nat::Nat)> {
    let s = nat::NatSocket::wrap(socket, server.is_some())?;
    let mut cfg = quinn::EndpointConfig::default();
    // QUIC may otherwise clear its "fixed bit" on random packets (RFC 9287
    // greasing); STUN and punch packets are told apart from QUIC by that bit.
    cfg.grease_quic_bit(false);
    let ep = Endpoint::new_with_abstract_socket(cfg, server, s.clone(), Arc::new(quinn::TokioRuntime))?;
    Ok((ep, s.handle()))
}

/// Client endpoint. With `pin = None` any host certificate is accepted (trust
/// on first use) and the caller should show the fingerprint to the user.
pub fn client_endpoint(pin: Option<&str>, id: &Identity) -> Result<(Endpoint, nat::Nat)> {
    let cfg = client_config(pin, id)?;
    // Dual-stack where possible, so both IPv4 and IPv6 hosts are reachable.
    let socket = dual_stack_socket(0).or_else(|_| std::net::UdpSocket::bind("0.0.0.0:0"))?;
    let (mut ep, nat) = endpoint_on(socket, None)?;
    ep.set_default_client_config(cfg);
    Ok((ep, nat))
}

fn dual_stack_socket(port: u16) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_only_v6(false)?;
    s.bind(&SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port)).into())?;
    Ok(s.into())
}

/// Config for connecting to a host as `id`, pinned to the host's fingerprint if given.
pub fn client_config(pin: Option<&str>, id: &Identity) -> Result<quinn::ClientConfig> {
    let provider = provider();
    let verifier = PinnedVerifier { pin: pin.map(normalise_fp), provider: provider.clone() };
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(vec![id.cert.clone()], id.key.clone_key())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    cfg.transport_config(transport());
    Ok(cfg)
}

/// [`client_config`] for a host whose router only opens once it has sent
/// something to us, a moment from now. The first packets are lost then, so don't
/// wait a whole second before the next.
pub fn punching_config(pin: &str, id: &Identity) -> Result<quinn::ClientConfig> {
    let mut cfg = client_config(Some(pin), id)?;
    let mut t = transport_config();
    t.initial_rtt(Duration::from_millis(100));
    cfg.transport_config(Arc::new(t));
    Ok(cfg)
}

/// This device's address on its own network (the one used for outbound
/// traffic). No packets are sent: connecting a UDP socket only picks a route.
pub fn local_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

/// Whether there's any network to send things on. (Not whether it leads anywhere.)
pub fn connected() -> bool {
    let v6 = || std::net::UdpSocket::bind("[::]:0")?.connect("[2001:db8::1]:9");
    local_ip().is_some() || v6().is_ok()
}

/// Fingerprint of the certificate the peer presented, and proved it has the
/// key to in this connection's handshake. `None` from a viewer without one.
pub fn peer_fingerprint(conn: &Connection) -> Option<String> {
    let certs = conn.peer_identity()?.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    certs.first().map(fingerprint)
}

/// A short code both ends show while pairing, for people to compare: it comes
/// from this connection's own secrets, so someone relaying between two
/// connections ends up with a different code on each side. 40 bits, because
/// they could otherwise retry the handshake until two short codes agree.
pub fn pairing_code(conn: &Connection) -> Result<String> {
    // No 0/O or 1/I, which are easily misread.
    const LETTERS: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut b = [0u8; 8];
    conn.export_keying_material(&mut b[3..], b"odins-mirror pairing code", b"")
        .map_err(|_| anyhow::anyhow!("no pairing code for this connection"))?;
    let bits = u64::from_be_bytes(b);
    let mut code: String = (0..8).rev().map(|i| LETTERS[(bits >> (i * 5)) as usize & 31] as char).collect();
    code.insert(4, '-');
    Ok(code)
}

/// Host side: any viewer certificate will do, since it's the viewer's own, but
/// they must sign the handshake with its key. Who is *trusted* is decided
/// later, by fingerprint. Optional, so that older apps get as far as being
/// told to update.
#[derive(Debug)]
struct ProvenClient {
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for ProvenClient {
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Debug)]
struct PinnedVerifier {
    pin: Option<String>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match &self.pin {
            Some(pin) if normalise_fp(&fingerprint(end_entity)) != *pin => {
                Err(rustls::Error::General("host certificate does not match pinned fingerprint".into()))
            }
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

// ---------------------------------------------------------------- version handshake

/// Longest version/reason string we accept in a handshake frame.
const MAX_HANDSHAKE_STR: usize = 1024;

async fn read_str(recv: &mut RecvStream) -> Result<String> {
    let mut len = [0u8; 2];
    recv.read_exact(&mut len).await?;
    let len = u16::from_le_bytes(len) as usize;
    if len > MAX_HANDSHAKE_STR {
        bail!("handshake string too long ({len} bytes)");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Read the peer's version frame. `Ok(None)`: the peer doesn't speak the
/// handshake at all (a build from before it existed).
pub async fn read_peer_version(recv: &mut RecvStream) -> Result<Option<om_proto::PeerVersion>> {
    let mut magic = [0u8; 4];
    recv.read_exact(&mut magic).await?;
    if magic != om_proto::HANDSHAKE_MAGIC {
        return Ok(None);
    }
    let mut proto = [0u8; 4];
    recv.read_exact(&mut proto).await?;
    Ok(Some(om_proto::PeerVersion { protocol: u32::from_le_bytes(proto), app_version: read_str(recv).await? }))
}

/// Client: send our version first thing on the control stream.
pub async fn send_version(send: &mut SendStream) -> Result<()> {
    send.write_all(&om_proto::encode_hello_version(&om_proto::PeerVersion::ours())).await?;
    Ok(())
}

pub async fn send_handshake_reply(send: &mut SendStream, reply: &om_proto::HandshakeReply) -> Result<()> {
    send.write_all(&om_proto::encode_handshake_reply(reply)).await?;
    Ok(())
}

pub async fn read_handshake_reply(recv: &mut RecvStream) -> Result<om_proto::HandshakeReply> {
    let host = read_peer_version(recv).await?.context("the host isn't an Odin's Mirror host, or is an incompatible version")?;
    let mut accepted = [0u8; 1];
    recv.read_exact(&mut accepted).await?;
    Ok(om_proto::HandshakeReply { host, accepted: accepted[0] == 1, reason: read_str(recv).await? })
}

/// QUIC close code used when a peer can't even speak the version handshake.
pub const CLOSE_INCOMPATIBLE: u32 = 2;

// ---------------------------------------------------------------- framing

pub async fn write_msg<T: Serialize>(send: &mut SendStream, msg: &T) -> Result<()> {
    let body = om_proto::encode(msg)?;
    // One write, so the length and the message go out in the same packet.
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    send.write_all(&buf).await?;
    Ok(())
}

/// Read one control message; `Ok(None)` on clean end of stream.
pub async fn read_msg<T: DeserializeOwned>(recv: &mut RecvStream) -> Result<Option<T>> {
    let mut len = [0u8; 4];
    match recv.read_exact(&mut len).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_CONTROL_MSG {
        bail!("control message too large ({len} bytes)");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    Ok(Some(om_proto::decode(&buf)?))
}

/// Send one encoded video frame on its own unidirectional stream. The stream
/// is returned (finished) so the caller can tell when the viewer has it all:
/// `stopped()` completes once every byte is acknowledged.
///
/// Then, if `repair` and the connection has room, the frame's recovery
/// shards go as datagrams (see [`fec`]).
pub async fn send_frame(conn: &Connection, header: &FrameHeader, data: &[u8], repair: bool) -> Result<SendStream> {
    let mut s = conn.open_uni().await?;
    // Newer frames matter more than older ones when bandwidth is tight.
    s.set_priority(header.seq.min(i32::MAX as u64) as i32).ok();
    let h = om_proto::encode(header)?;
    let mut bytes = Vec::with_capacity(2 + h.len() + data.len());
    bytes.extend_from_slice(&(h.len() as u16).to_le_bytes());
    bytes.extend_from_slice(&h);
    bytes.extend_from_slice(data);
    s.write_all(&bytes).await?;
    s.finish()?;
    if let (true, Some(max)) = (repair, conn.max_datagram_size()) {
        let dgrams = fec::recovery_datagrams(s.id().index(), &bytes, fec::shard_size(max));
        let size: usize = dgrams.iter().map(|d| d.len()).sum();
        // Only while datagrams aren't piling up: repair data that waits
        // behind a queue is no use, and audio shares the queue.
        let queued = DATAGRAM_BUFFER.saturating_sub(conn.datagram_send_buffer_space());
        if queued + size <= DATAGRAM_BUFFER / 4 {
            for d in dgrams {
                let _ = conn.send_datagram(bytes::Bytes::from(d));
            }
        }
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::ResolvesClientCert;
    use rustls::sign::CertifiedKey;

    fn host() -> (Endpoint, SocketAddr) {
        let (ep, _) = server_endpoint("127.0.0.1:0".parse().unwrap(), &Identity::generate().unwrap()).unwrap();
        let addr = ep.local_addr().unwrap();
        (ep, addr)
    }

    /// Connect with `cfg`; both ends of the connection (the host's end may fail).
    async fn meet(host: &Endpoint, addr: SocketAddr, cfg: quinn::ClientConfig) -> (Endpoint, Connection, Result<Connection>) {
        let ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let accept = async { Ok(host.accept().await.context("closed")?.await?) };
        let connect = async { ep.connect_with(cfg, addr, "odins-mirror").unwrap().await.unwrap() };
        let (theirs, ours) = tokio::join!(accept, connect);
        (ep, ours, theirs)
    }

    #[tokio::test]
    async fn a_viewers_fingerprint_is_proven() {
        let (h, addr) = host();
        let id = Identity::generate().unwrap();
        let (_ep, _c, theirs) = meet(&h, addr, client_config(None, &id).unwrap()).await;
        assert_eq!(peer_fingerprint(&theirs.unwrap()).unwrap(), id.fingerprint());
    }

    /// One port for both, and IPv4 viewers look like that to the host.
    #[tokio::test]
    #[cfg_attr(windows, ignore = "Windows would ask to let it through the firewall")]
    async fn a_host_is_reached_over_ipv4_and_ipv6() {
        let (h, _nat) = server_endpoint("0.0.0.0:0".parse().unwrap(), &Identity::generate().unwrap()).unwrap();
        let port = h.local_addr().unwrap().port();
        let id = Identity::generate().unwrap();
        for ip in ["127.0.0.1", "::1"].map(|a| a.parse::<std::net::IpAddr>().unwrap()) {
            if ip.is_ipv6() && h.local_addr().unwrap().is_ipv4() {
                continue; // no IPv6 here
            }
            let (viewer, _) = client_endpoint(None, &id).unwrap();
            let connect = async { viewer.connect(SocketAddr::new(ip, port), "odins-mirror").unwrap().await.unwrap() };
            let (ours, theirs) = tokio::join!(connect, async { h.accept().await.unwrap().await.unwrap() });
            assert_eq!(theirs.remote_address().ip(), ip);
            theirs.send_datagram(bytes::Bytes::from_static(b"hello")).unwrap();
            assert_eq!(&ours.read_datagram().await.unwrap()[..], b"hello");
        }
        // Taken is taken, also for whoever wants just one of the two.
        assert!(server_endpoint(SocketAddr::from(([0, 0, 0, 0], port)), &id).is_err());
    }

    #[derive(Debug)]
    struct Impostor(Arc<CertifiedKey>);
    impl ResolvesClientCert for Impostor {
        fn resolve(&self, _: &[&[u8]], _: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
            Some(self.0.clone())
        }
        fn has_certs(&self) -> bool {
            true
        }
    }

    /// Someone who copied a trusted device's certificate (it's public) but
    /// doesn't have its private key.
    #[tokio::test]
    async fn a_copied_certificate_is_refused() {
        let (h, addr) = host();
        let (victim, attacker) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let key = rustls::crypto::ring::sign::any_supported_type(&attacker.key).unwrap();
        let ck = Arc::new(CertifiedKey::new(vec![victim.cert.clone()], key));
        let p = provider();
        let mut tls = rustls::ClientConfig::builder_with_provider(p.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedVerifier { pin: None, provider: p }))
            .with_client_cert_resolver(Arc::new(Impostor(ck)));
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
        let (_ep, _c, theirs) = meet(&h, addr, cfg).await;
        let e = theirs.expect_err("the host must refuse the handshake");
        assert!(format!("{e:#}").to_lowercase().contains("signature"), "{e:#}");
    }

    #[tokio::test]
    async fn pairing_codes_match_only_on_the_same_connection() {
        let (h, addr) = host();
        let id = Identity::generate().unwrap();
        let (_e1, a, b) = meet(&h, addr, client_config(None, &id).unwrap()).await;
        let code = pairing_code(&a).unwrap();
        assert_eq!(code, pairing_code(&b.unwrap()).unwrap());
        assert_eq!(code.len(), 9);
        // The same two devices again, as a relay in the middle would see it.
        let (_e2, c, _d) = meet(&h, addr, client_config(None, &id).unwrap()).await;
        assert_ne!(code, pairing_code(&c).unwrap());
    }

    #[tokio::test]
    async fn a_wrong_host_is_refused() {
        let (h, addr) = host();
        let id = Identity::generate().unwrap();
        let other = Identity::generate().unwrap().fingerprint();
        let ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let accept = tokio::spawn(async move { h.accept().await.unwrap().await.is_ok() });
        let r = ep.connect_with(client_config(Some(&other), &id).unwrap(), addr, "odins-mirror").unwrap().await;
        assert!(r.is_err());
        assert!(!accept.await.unwrap());
    }

    #[test]
    fn identities_are_kept() {
        let dir = std::env::temp_dir().join(format!("om-net-id-{}", std::process::id()));
        let a = Identity::load_or_generate(&dir, Identity::CLIENT).unwrap().fingerprint();
        let b = Identity::load_or_generate(&dir, Identity::CLIENT).unwrap().fingerprint();
        let host = Identity::load_or_generate(&dir, Identity::HOST).unwrap().fingerprint();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(a, b);
        assert_ne!(a, host, "viewing and hosting use separate keys");
    }
}
