//! Transporte: QUIC (quinn) + TLS 1.3 (rustls) com certificado autoassinado do host,
//! "fixado" pelo fingerprint que vem no convite (sem precisar de domínio nem CA).

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use crate::protocol::{ALPN, DEFAULT_PORT, MAX_FRAME_BYTES};

/// Nome usado no TLS. Não importa de verdade: quem valida é o fingerprint.
pub const SERVER_NAME: &str = "npc-host";

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

// ---------- Certificado do host ----------

/// Gera um certificado autoassinado novo. Retorna `(cert_der, chave_pkcs8_der)`.
pub fn generate_host_cert() -> Result<(Vec<u8>, Vec<u8>)> {
    let ck = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])?;
    Ok((ck.cert.der().to_vec(), ck.key_pair.serialize_der()))
}

/// SHA-256 do certificado. É isso que vai no `#...` do convite.
pub fn cert_fingerprint(cert_der: &[u8]) -> [u8; 32] {
    Sha256::digest(cert_der).into()
}

// ---------- Convite ----------

/// `npc://100.94.226.114:7777/K7M2QX9A#<64 hex do fingerprint do host>`
#[derive(Clone, PartialEq, Eq)]
pub struct Invite {
    pub host: String,
    pub port: u16,
    pub code: String,
    pub fingerprint: [u8; 32],
}

impl Invite {
    pub fn parse(s: &str) -> Result<Self> {
        let rest = s.trim().strip_prefix("npc://").context("o convite precisa começar com npc://")?;
        let (left, fp_hex) = rest.split_once('#').context("convite sem o fingerprint do host (#...)")?;
        let fp: [u8; 32] = hex::decode(fp_hex.trim())
            .ok()
            .and_then(|v| v.try_into().ok())
            .context("fingerprint do convite inválido")?;
        let (authority, code) = left.split_once('/').unwrap_or((left, ""));
        let (host, port) = if let Some(after) = authority.strip_prefix('[') {
            let (h, p) = after.split_once(']').context("endereço IPv6 sem ']'")?;
            (h.to_string(), p.strip_prefix(':'))
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), Some(p)),
                None => (authority.to_string(), None),
            }
        };
        if host.is_empty() {
            bail!("convite sem endereço");
        }
        let port = match port {
            Some(p) => p.parse().context("porta inválida no convite")?,
            None => DEFAULT_PORT,
        };
        let code = code.trim_end_matches('/').to_string();
        if !code.chars().all(|c| c.is_ascii_alphanumeric()) || code.len() > 32 {
            bail!("código do convite inválido");
        }
        Ok(Self { host, port, code, fingerprint: fp })
    }

    pub async fn resolve(&self) -> Result<SocketAddr> {
        tokio::net::lookup_host((self.host.as_str(), self.port))
            .await
            .with_context(|| format!("não consegui resolver o endereço {}", self.host))?
            .next()
            .ok_or_else(|| anyhow!("endereço {} não encontrado", self.host))
    }
}

impl fmt::Display for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        write!(f, "npc://{host}:{}/{}#{}", self.port, self.code, hex::encode(self.fingerprint))
    }
}

impl fmt::Debug for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Invite({self})")
    }
}

// ---------- Configuração QUIC ----------

fn transport(keep_alive: bool) -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    if keep_alive {
        t.keep_alive_interval(Some(Duration::from_secs(10)));
    }
    // Voz: datagramas (sem retransmissão; pacote atrasado não serve para nada)
    t.datagram_receive_buffer_size(Some(256 * 1024));
    t.datagram_send_buffer_size(256 * 1024);
    Arc::new(t)
}

/// Abre a porta UDP. Em `[::]`, aceita IPv4 **e** IPv6: no Linux isso já é o padrão, mas no
/// Windows `[::]` sozinho só fala IPv6 (e aí Tailscale e rede local não funcionariam).
fn bind_udp(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(false)?;
    }
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

fn endpoint(bind: SocketAddr, server: Option<quinn::ServerConfig>) -> Result<quinn::Endpoint> {
    let socket = bind_udp(bind).with_context(|| format!("não consegui abrir a porta {bind}"))?;
    let runtime = quinn::default_runtime().ok_or_else(|| anyhow!("sem runtime Tokio"))?;
    Ok(quinn::Endpoint::new(quinn::EndpointConfig::default(), server, socket, runtime)?)
}

pub fn server_endpoint(bind: SocketAddr, cert_der: &[u8], key_der: &[u8]) -> Result<quinn::Endpoint> {
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert_der.to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der.to_vec())),
        )?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    cfg.transport_config(transport(false));
    endpoint(bind, Some(cfg))
}

pub fn client_endpoint(host_fingerprint: [u8; 32]) -> Result<quinn::Endpoint> {
    let provider = provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCert { fingerprint: host_fingerprint, provider }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    cfg.transport_config(transport(true));

    let mut ep = endpoint("[::]:0".parse()?, None).or_else(|_| endpoint("0.0.0.0:0".parse().unwrap(), None))?;
    ep.set_default_client_config(cfg);
    Ok(ep)
}

/// Aceita só o certificado cujo SHA-256 bate com o do convite.
#[derive(Debug)]
struct PinnedCert {
    fingerprint: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if cert_fingerprint(end_entity) == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("o fingerprint do host não confere com o convite".into()))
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

// ---------- Frames ----------

pub async fn write_frame<T: Serialize>(send: &mut quinn::SendStream, msg: &T) -> Result<()> {
    let bytes = postcard::to_stdvec(msg)?;
    if bytes.len() > MAX_FRAME_BYTES {
        bail!("mensagem grande demais ({} bytes)", bytes.len());
    }
    send.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    send.write_all(&bytes).await?;
    Ok(())
}

/// `Ok(None)` quando o outro lado fechou o stream normalmente.
pub async fn read_frame<T: DeserializeOwned>(recv: &mut quinn::RecvStream) -> Result<Option<T>> {
    let mut len = [0u8; 4];
    match recv.read_exact(&mut len).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME_BYTES {
        bail!("frame grande demais ({len} bytes)");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    Ok(Some(postcard::from_bytes(&buf).context("frame inválido")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convite_ida_e_volta() {
        let fp = [7u8; 32];
        for (host, port) in [("100.94.226.114", 7777), ("2804:14c::1", 9000), ("meu-pc.local", 1)] {
            let inv = Invite { host: host.into(), port, code: "K7M2QX9A".into(), fingerprint: fp };
            let parsed = Invite::parse(&inv.to_string()).unwrap();
            assert_eq!(parsed, inv);
        }
    }

    #[test]
    fn convite_invalido() {
        assert!(Invite::parse("http://1.2.3.4:7777/abc#00").is_err());
        assert!(Invite::parse("npc://1.2.3.4:7777/abc").is_err());
        assert!(Invite::parse("npc://1.2.3.4:7777/abc#zz").is_err());
        assert!(Invite::parse(&format!("npc://1.2.3.4:99999/abc#{}", "00".repeat(32))).is_err());
        assert!(Invite::parse(&format!("npc://1.2.3.4:7777/a%20b#{}", "00".repeat(32))).is_err());
    }

    #[test]
    fn porta_padrao() {
        let inv = Invite::parse(&format!("npc://1.2.3.4/abc#{}", "11".repeat(32))).unwrap();
        assert_eq!(inv.port, DEFAULT_PORT);
    }
}

#[cfg(test)]
mod dual_stack_tests {
    use super::*;

    /// `[::]` precisa aceitar IPv4 também (no Windows não é o padrão).
    #[tokio::test]
    async fn porta_em_ipv6_aceita_ipv4() {
        let socket = bind_udp("[::]:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(b"oi", ("127.0.0.1", port)).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 8];
        let (n, _) = socket.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"oi");
    }
}
