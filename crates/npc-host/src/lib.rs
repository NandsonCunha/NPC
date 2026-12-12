//! NPC host: o servidor que roda na máquina do dono.
//!
//! Arquivos na pasta do host (padrão `~/.local/share/npc/host/`):
//! - `host.db`   → SQLite com servidor, membros, canais, mensagens, convites e bans
//! - `host.crt`  → certificado TLS autoassinado (o fingerprint dele vai nos convites)
//! - `host.key`  → chave privada do certificado (permissão 600)

pub mod backup;
pub mod db;
pub mod firewall;
pub mod server;
pub mod upnp;

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use npc_common::PublicKey;
use npc_common::identity::{data_dir, write_private};
use npc_common::net::{self, Invite, cert_fingerprint};

pub use server::Hub;

pub fn default_dir() -> PathBuf {
    data_dir().join("host")
}

fn db_path(dir: &Path) -> PathBuf {
    dir.join("host.db")
}
fn cert_path(dir: &Path) -> PathBuf {
    dir.join("host.crt")
}
fn key_path(dir: &Path) -> PathBuf {
    dir.join("host.key")
}

/// Cria um servidor novo na pasta. Retorna o fingerprint do certificado.
pub async fn init(dir: &Path, name: &str, description: &str, owner: &PublicKey) -> Result<[u8; 32]> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        bail!("o nome do servidor precisa ter de 1 a 64 caracteres");
    }
    std::fs::create_dir_all(dir).with_context(|| format!("não consegui criar {}", dir.display()))?;
    // A pasta guarda as mensagens: só o dono do computador pode ler.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let pool = db::open(&db_path(dir)).await?;
    if db::server_initialized(&pool).await? {
        bail!("já existe um servidor em {}", dir.display());
    }
    if !cert_path(dir).exists() || !key_path(dir).exists() {
        let (cert, key) = net::generate_host_cert()?;
        write_private(&key_path(dir), &key)?;
        std::fs::write(cert_path(dir), &cert)?;
    }
    db::init_server(&pool, name, description.trim(), owner).await?;
    pool.close().await;
    Ok(cert_fingerprint(&std::fs::read(cert_path(dir))?))
}

/// Abre o banco de um servidor já criado.
pub async fn open_db(dir: &Path) -> Result<sqlx::SqlitePool> {
    if !db_path(dir).exists() {
        bail!("nenhum servidor em {} (rode `npc-host init` primeiro)", dir.display());
    }
    db::open(&db_path(dir)).await
}

pub fn fingerprint(dir: &Path) -> Result<[u8; 32]> {
    Ok(cert_fingerprint(&std::fs::read(cert_path(dir)).context("certificado do host não encontrado")?))
}

/// Um host rodando.
pub struct Running {
    pub hub: Arc<Hub>,
    pub endpoint: quinn::Endpoint,
    pub local_addr: SocketAddr,
    pub fingerprint: [u8; 32],
    task: tokio::task::JoinHandle<()>,
    upnp: Option<upnp::Upnp>,
    firewall: Option<Arc<std::sync::Mutex<firewall::FirewallStatus>>>,
}

impl Running {
    /// Tenta abrir a porta no roteador (em segundo plano). Precisa estar dentro do Tokio.
    pub fn enable_upnp(&mut self) {
        if self.upnp.is_none() {
            self.upnp = Some(upnp::Upnp::start(self.local_addr.port()));
        }
    }

    /// Estado do UPnP para acompanhar de outra tarefa.
    pub fn upnp_handle(&self) -> Arc<std::sync::Mutex<upnp::UpnpStatus>> {
        self.upnp
            .as_ref()
            .map(|u| u.status.clone())
            .unwrap_or_else(|| Arc::new(std::sync::Mutex::new(upnp::UpnpStatus::Off)))
    }

    /// Libera a porta no firewall do próprio PC (Linux; pode abrir a janela de senha).
    pub fn enable_firewall(&mut self) {
        if self.firewall.is_none() {
            self.firewall = Some(firewall::open_in_background(self.local_addr.port()));
        }
    }

    pub fn firewall_status(&self) -> firewall::FirewallStatus {
        self.firewall.as_ref().map(|f| f.lock().unwrap().clone()).unwrap_or(firewall::FirewallStatus::Ok)
    }

    pub fn upnp_status(&self) -> upnp::UpnpStatus {
        self.upnp.as_ref().map(|u| u.status()).unwrap_or(upnp::UpnpStatus::Off)
    }

    pub async fn shutdown(mut self) {
        if let Some(u) = self.upnp.take() {
            u.close().await;
        }
        self.endpoint.close(0u32.into(), b"host desligando");
        self.task.abort();
        self.endpoint.wait_idle().await;
        self.hub.db.close().await;
    }
}

pub async fn start(dir: &Path, bind: SocketAddr) -> Result<Running> {
    let pool = open_db(dir).await?;
    let (_, owner) = db::server_info(&pool).await?;
    let cert = std::fs::read(cert_path(dir)).context("certificado do host não encontrado")?;
    let key = std::fs::read(key_path(dir)).context("chave do host não encontrada")?;
    let fingerprint = cert_fingerprint(&cert);
    let endpoint = net::server_endpoint(bind, &cert, &key)?;
    let local_addr = endpoint.local_addr()?;
    let hub = Hub::new(pool.clone(), fingerprint, owner);
    let serve = server::serve(endpoint.clone(), hub.clone());
    // Apaga mensagens mais velhas que o tempo configurado: ao ligar e depois a cada hora
    let task = tokio::spawn(async move {
        let retention = async move {
            loop {
                match db::apply_retention(&pool).await {
                    Ok(n) if n > 0 => tracing::info!("{n} mensagens antigas apagadas"),
                    Err(e) => tracing::warn!("limpeza de mensagens antigas falhou: {e:#}"),
                    _ => {}
                }
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        };
        tokio::select! {
            _ = serve => {}
            _ = retention => {}
        }
    });
    Ok(Running { hub, endpoint, local_addr, fingerprint, task, upnp: None, firewall: None })
}

/// Endereços deste PC que podem ir num convite, do mais útil para o menos:
/// `("Internet", ip)` (só com UPnP aberto), `("Tailscale", ...)`, `("Internet (IPv6)", ...)`, `("Rede local", ...)`.
pub fn address_choices(upnp: &upnp::UpnpStatus) -> Vec<(&'static str, String)> {
    let addrs: Vec<IpAddr> =
        if_addrs::get_if_addrs().unwrap_or_default().into_iter().filter(|i| !i.is_loopback()).map(|i| i.ip()).collect();
    let mut out = vec![];
    if let upnp::UpnpStatus::Open { external_ip } = upnp {
        out.push(("Internet", external_ip.to_string()));
    }
    if let Some(ip) =
        addrs.iter().find(|ip| matches!(ip, IpAddr::V4(v4) if v4.octets()[0] == 100 && (v4.octets()[1] & 0xC0) == 64))
    {
        out.push(("Tailscale", ip.to_string()));
    }
    if let Some(ip) = addrs.iter().find(|ip| matches!(ip, IpAddr::V6(v6) if (v6.segments()[0] & 0xE000) == 0x2000)) {
        out.push(("Internet (IPv6)", ip.to_string()));
    }
    if let Some(ip) = addrs.iter().find(|ip| matches!(ip, IpAddr::V4(v4) if v4.is_private())) {
        out.push(("Rede local", ip.to_string()));
    }
    if out.is_empty() {
        out.push(("Este PC", "127.0.0.1".into()));
    }
    out
}

/// Escolhe o endereço mais provável de funcionar para os amigos:
/// Tailscale (100.64.0.0/10) → IPv6 global → IPv4 da rede local → 127.0.0.1
pub fn best_address() -> String {
    let addrs: Vec<IpAddr> =
        if_addrs::get_if_addrs().unwrap_or_default().into_iter().filter(|i| !i.is_loopback()).map(|i| i.ip()).collect();
    let tailscale =
        addrs.iter().find(|ip| matches!(ip, IpAddr::V4(v4) if v4.octets()[0] == 100 && (v4.octets()[1] & 0xC0) == 64));
    let global_v6 = addrs.iter().find(|ip| matches!(ip, IpAddr::V6(v6) if (v6.segments()[0] & 0xE000) == 0x2000));
    let lan_v4 = addrs.iter().find(|ip| matches!(ip, IpAddr::V4(v4) if v4.is_private()));
    tailscale.or(global_v6).or(lan_v4).map(|ip| ip.to_string()).unwrap_or_else(|| "127.0.0.1".into())
}

pub fn invite(address: &str, port: u16, code: &str, fingerprint: [u8; 32]) -> Invite {
    Invite { host: address.to_string(), port, code: code.to_string(), fingerprint }
}

/// Portas tentadas a partir da padrão (7777..7796). Folga em relação ao limite de servidores
/// hospedados do app (10), para outros programas ou um segundo NPC no mesmo PC.
pub const PORT_RANGE: u16 = 20;

/// Liga o host tentando a porta preferida e, se estiver ocupada, as próximas.
/// Escuta em IPv6+IPv4 (`::`); se o PC não tiver IPv6, só IPv4.
///
/// Importante: nunca cai para `0.0.0.0` só porque a porta em `::` está ocupada. No Windows
/// isso pode dar certo mesmo com outro servidor do NPC na mesma porta, e aí os dois ficam
/// "na mesma porta": quem conecta por 127.0.0.1 cai no servidor errado.
pub async fn start_on_free_port(dir: &Path, preferred: u16) -> Result<Running> {
    let ip = if std::net::UdpSocket::bind("[::]:0").is_ok() { IpAddr::from([0u16; 8]) } else { IpAddr::from([0u8; 4]) };
    let base = if preferred == 0 { npc_common::protocol::DEFAULT_PORT } else { preferred };
    let mut last_err = None;
    // Servidor que já existia: a porta está nos convites dos amigos, então insiste nela
    // por alguns segundos (ex.: o NPC anterior ainda está fechando) antes de trocar.
    if preferred != 0 {
        for _ in 0..8 {
            match start(dir, SocketAddr::new(ip, preferred)).await {
                Ok(r) => return Ok(r),
                Err(e) => last_err = Some(e),
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }
    let range = npc_common::protocol::DEFAULT_PORT..npc_common::protocol::DEFAULT_PORT + PORT_RANGE;
    for port in std::iter::once(base).chain(range.clone()) {
        match start(dir, SocketAddr::new(ip, port)).await {
            Ok(r) => return Ok(r),
            Err(e) => last_err = Some(e),
        }
    }
    let why = last_err.map(|e| format!("{e:#}")).unwrap_or_default();
    Err(anyhow::anyhow!(
        "todas as portas do NPC ({} a {}) estão ocupadas (outros servidores ou outro programa). Último erro: {why}",
        range.start,
        range.end - 1
    ))
}

/// Explica para quem o endereço funciona.
pub fn address_hint(address: &str) -> &'static str {
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) if v4.octets()[0] == 100 && (v4.octets()[1] & 0xC0) == 64 => {
            "Endereço do Tailscale: seu amigo precisa estar na mesma rede Tailscale."
        }
        Ok(IpAddr::V4(v4)) if v4.is_private() => "Endereço da rede local: só funciona para quem está no mesmo Wi-Fi.",
        Ok(IpAddr::V4(v4)) if v4.is_loopback() => "Endereço local: só funciona neste computador.",
        Ok(IpAddr::V6(_)) => "Endereço IPv6 público: funciona se a internet do seu amigo tiver IPv6.",
        Ok(ip) if upnp::is_public(ip) => {
            "Porta aberta no roteador: funciona para qualquer pessoa com o convite, em qualquer lugar."
        }
        _ => "Seu amigo precisa conseguir alcançar este endereço.",
    }
}
