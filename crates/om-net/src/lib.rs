//! QUIC transport.
//!
//! - TLS 1.3 with a self-signed host certificate. The host prints its SHA-256
//!   fingerprint; clients can pin it (`--fingerprint`) so nobody can MITM.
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
use rustls::{DigitallySignedStruct, SignatureScheme};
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

pub struct HostIdentity {
    pub cert: CertificateDer<'static>,
    pub key: PrivateKeyDer<'static>,
}

impl HostIdentity {
    /// Load the identity from `dir`, generating and saving one on first run so
    /// the fingerprint stays stable across restarts.
    pub fn load_or_generate(dir: &Path) -> Result<Self> {
        let cert_path = dir.join("host-cert.der");
        let key_path = dir.join("host-key.der");
        if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            return Ok(Self {
                cert: CertificateDer::from(cert),
                key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
            });
        }
        let ck = rcgen::generate_simple_self_signed(vec!["odins-mirror".into()])?;
        let cert = ck.cert.der().to_vec();
        let key = ck.signing_key.serialize_der();
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        std::fs::write(&cert_path, &cert)?;
        std::fs::write(&key_path, &key)?;
        Ok(Self {
            cert: CertificateDer::from(cert),
            key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
        })
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.cert)
    }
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
    Arc::new(t)
}

pub fn server_endpoint(addr: SocketAddr, id: &HostIdentity) -> Result<(Endpoint, nat::Nat)> {
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![id.cert.clone()], id.key.clone_key())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    cfg.transport_config(transport());
    let socket = std::net::UdpSocket::bind(addr)?;
    endpoint_on(socket, Some(cfg))
}

/// Build an endpoint on `socket` through [`nat::NatSocket`], so the same
/// socket can also do STUN and hole punching. Must run inside a tokio runtime.
fn endpoint_on(socket: std::net::UdpSocket, server: Option<quinn::ServerConfig>) -> Result<(Endpoint, nat::Nat)> {
    let s = nat::NatSocket::wrap(socket)?;
    let mut cfg = quinn::EndpointConfig::default();
    // QUIC may otherwise clear its "fixed bit" on random packets (RFC 9287
    // greasing); STUN and punch packets are told apart from QUIC by that bit.
    cfg.grease_quic_bit(false);
    let ep = Endpoint::new_with_abstract_socket(cfg, server, s.clone(), Arc::new(quinn::TokioRuntime))?;
    Ok((ep, s.handle()))
}

/// Client endpoint. With `pin = None` any host certificate is accepted (trust
/// on first use) and the caller should show the fingerprint to the user.
pub fn client_endpoint(pin: Option<&str>) -> Result<(Endpoint, nat::Nat)> {
    let cfg = client_config(pin)?;
    // Dual-stack where possible, so both IPv4 and IPv6 hosts are reachable.
    let socket = dual_stack_socket().or_else(|_| std::net::UdpSocket::bind("0.0.0.0:0"))?;
    let (mut ep, nat) = endpoint_on(socket, None)?;
    ep.set_default_client_config(cfg);
    Ok((ep, nat))
}

fn dual_stack_socket() -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_only_v6(false)?;
    s.bind(&SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0)).into())?;
    Ok(s.into())
}

/// Config for connecting to a host, pinned to its fingerprint if given.
pub fn client_config(pin: Option<&str>) -> Result<quinn::ClientConfig> {
    let provider = provider();
    let verifier = PinnedVerifier { pin: pin.map(normalise_fp), provider: provider.clone() };
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    cfg.transport_config(transport());
    Ok(cfg)
}

/// Fingerprint of the certificate the peer presented.
pub fn peer_fingerprint(conn: &Connection) -> Option<String> {
    let certs = conn.peer_identity()?.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    certs.first().map(fingerprint)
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
