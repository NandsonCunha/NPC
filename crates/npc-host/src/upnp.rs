//! Abre a porta do host no roteador (UPnP IGD), para amigos de fora alcançarem o servidor.
//!
//! - Pede ao roteador para encaminhar `porta/UDP` para este PC, por 1 hora, e renova a cada 20 min.
//! - Descobre o IP público. Se o "IP público" for privado ou CGNAT (100.64.0.0/10), a operadora
//!   está na frente do roteador e a porta aberta não adianta: avisamos isso.
//! - Ao desligar, remove o encaminhamento.
//!
//! As chamadas do `igd-next` são síncronas (HTTP simples); rodam em `spawn_blocking`.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use igd_next::{Gateway, PortMappingProtocol, SearchOptions};
use tokio::sync::oneshot;
use tracing::{info, warn};

const LEASE_SECS: u32 = 3600;
const RENEW_EVERY: Duration = Duration::from_secs(20 * 60);
const RETRY_EVERY: Duration = Duration::from_secs(10 * 60);
const DESCRIPTION: &str = "NPC (Node Private Chat)";

#[derive(Debug, Clone, PartialEq)]
pub enum UpnpStatus {
    Off,
    Trying,
    /// Porta aberta e o IP é público: qualquer pessoa alcança `ip:porta`.
    Open {
        external_ip: IpAddr,
    },
    /// Porta aberta, mas a operadora usa CGNAT (o IP "público" do roteador não é público).
    BehindCgnat {
        router_ip: IpAddr,
    },
    Failed(String),
}

/// IP alcançável pela internet? (não privado, CGNAT, loopback, link-local...)
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || (o[0] == 100 && (o[1] & 0xC0) == 64))
        }
        IpAddr::V6(v6) => (v6.segments()[0] & 0xE000) == 0x2000,
    }
}

/// IP deste PC na rede do roteador (o que o roteador deve usar como destino).
fn local_ip_towards(gateway: SocketAddr) -> Result<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0")?;
    s.connect(gateway)?; // UDP: não envia nada, só escolhe a rota
    Ok(s.local_addr()?.ip())
}

fn map(gw: &Gateway, port: u16) -> Result<()> {
    let local = SocketAddr::new(local_ip_towards(gw.addr)?, port);
    match gw.add_port(PortMappingProtocol::UDP, port, local, LEASE_SECS, DESCRIPTION) {
        Ok(()) => Ok(()),
        // Alguns roteadores só aceitam encaminhamento sem prazo
        Err(igd_next::AddPortError::OnlyPermanentLeasesSupported) => {
            gw.add_port(PortMappingProtocol::UDP, port, local, 0, DESCRIPTION).context("roteador recusou")
        }
        Err(e) => Err(anyhow::anyhow!("roteador recusou abrir a porta: {e}")),
    }
}

fn open_blocking(port: u16) -> Result<(Gateway, IpAddr)> {
    let mut opts = SearchOptions::default();
    opts.timeout = Some(Duration::from_secs(3));
    let gw = igd_next::search_gateway(opts).context("nenhum roteador com UPnP respondeu")?;
    map(&gw, port)?;
    let ip = gw.get_external_ip().context("o roteador não informou o IP público")?;
    Ok((gw, ip))
}

/// Mantém a porta aberta enquanto o host estiver ligado.
pub struct Upnp {
    pub status: Arc<Mutex<UpnpStatus>>,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Upnp {
    /// Começa a tentar abrir a porta (não espera). Precisa estar dentro do Tokio.
    pub fn start(port: u16) -> Self {
        let status = Arc::new(Mutex::new(UpnpStatus::Trying));
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let st = status.clone();
        let task = tokio::spawn(async move {
            let mut gateway: Option<Gateway> = None;
            loop {
                let wait = match &gateway {
                    // Renova o encaminhamento
                    Some(gw) => {
                        let gw = gw.clone();
                        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || map(&gw, port)).await {
                            warn!("UPnP: não consegui renovar: {e:#}");
                        }
                        RENEW_EVERY
                    }
                    None => match tokio::task::spawn_blocking(move || open_blocking(port)).await {
                        Ok(Ok((gw, ip))) => {
                            let s = if is_public(ip) {
                                info!("UPnP: porta {port}/UDP aberta no roteador, IP público {ip}");
                                UpnpStatus::Open { external_ip: ip }
                            } else {
                                warn!("UPnP: porta aberta, mas o roteador tem IP {ip} (CGNAT da operadora)");
                                UpnpStatus::BehindCgnat { router_ip: ip }
                            };
                            *st.lock().unwrap() = s;
                            gateway = Some(gw);
                            RENEW_EVERY
                        }
                        Ok(Err(e)) => {
                            info!("UPnP indisponível: {e:#}");
                            *st.lock().unwrap() = UpnpStatus::Failed(format!("{e:#}"));
                            RETRY_EVERY
                        }
                        Err(_) => RETRY_EVERY,
                    },
                };
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = &mut stop_rx => break,
                }
            }
            if let Some(gw) = gateway {
                let _ = tokio::task::spawn_blocking(move || gw.remove_port(PortMappingProtocol::UDP, port)).await;
            }
            *st.lock().unwrap() = UpnpStatus::Off;
        });
        Self { status, stop: Some(stop_tx), task }
    }

    pub fn status(&self) -> UpnpStatus {
        self.status.lock().unwrap().clone()
    }

    /// Fecha a porta no roteador e espera terminar.
    pub async fn close(mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut self.task).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_publico() {
        assert!(is_public("8.8.8.8".parse().unwrap()));
        assert!(!is_public("192.168.0.10".parse().unwrap()));
        assert!(!is_public("100.94.226.114".parse().unwrap()), "CGNAT / Tailscale");
        assert!(!is_public("10.1.2.3".parse().unwrap()));
        assert!(is_public("2804:14c::1".parse().unwrap()));
        assert!(!is_public("fe80::1".parse().unwrap()));
    }
}
