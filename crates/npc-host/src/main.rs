//! `npc-host`: roda um servidor do NPC no terminal.
//!
//! ```text
//! npc-host init --name "Os Brabos"      cria o servidor (você vira o dono)
//! npc-host run                          liga o servidor
//! npc-host invite --uses 5 --hours 24   gera um convite npc://
//! npc-host info                         mostra os dados do servidor
//! ```

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use npc_common::protocol::DEFAULT_PORT;
use npc_common::{Identity, PublicKey};
use npc_host::db;

#[derive(Parser)]
#[command(name = "npc-host", version, about = "Servidor do NPC (Node Private Chat)")]
struct Cli {
    /// Pasta dos dados do servidor
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Cria um servidor novo. O dono é a identidade deste computador.
    Init {
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        /// Chave pública (hex) do dono, se não for a identidade deste computador
        #[arg(long)]
        owner_key: Option<String>,
    },
    /// Liga o servidor
    Run {
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// Endereço de escuta ("::" aceita IPv4 e IPv6)
        #[arg(long, default_value = "::")]
        bind: String,
        /// Não pedir ao roteador para abrir a porta (UPnP)
        #[arg(long)]
        no_upnp: bool,
    },
    /// Gera um convite
    Invite {
        /// Quantas pessoas podem usar (padrão: ilimitado)
        #[arg(long)]
        uses: Option<i64>,
        /// Expira em N horas (padrão: nunca)
        #[arg(long)]
        hours: Option<i64>,
        /// Endereço que vai no convite (padrão: detecta Tailscale/IPv6/rede local)
        #[arg(long)]
        address: Option<String>,
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
    },
    /// Mostra informações do servidor
    Info,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "npc_host=info,warn".into()),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let dir = cli.data_dir.unwrap_or_else(npc_host::default_dir);

    match cli.cmd {
        Cmd::Init { name, description, owner_key } => {
            let owner = match owner_key {
                Some(hex) => PublicKey::from_hex(&hex)?,
                None => match Identity::load(&Identity::default_path())? {
                    Some(id) => {
                        println!("👤 Dono: @{}", id.username());
                        id.public_key()
                    }
                    None => anyhow::bail!(
                        "nenhuma conta neste computador. Abra o NPC e crie uma conta (ou abra o seu perfil) primeiro \
                         (ou passe --owner-key <chave pública em hex>)."
                    ),
                },
            };
            let fp = npc_host::init(&dir, &name, &description, &owner).await?;
            println!("✅ Servidor \"{name}\" criado em {}", dir.display());
            println!("   Dono: {}", owner.fingerprint());
            println!("   Fingerprint do host: {}", hex::encode(fp));
            println!("\nPróximo passo: npc-host run");
        }
        Cmd::Run { port, bind, no_upnp } => {
            let ip: std::net::IpAddr = bind.parse().context("endereço de escuta inválido")?;
            let mut running = match npc_host::start(&dir, SocketAddr::new(ip, port)).await {
                Ok(r) => r,
                Err(e) if bind == "::" => {
                    tracing::warn!("IPv6 indisponível ({e:#}), usando só IPv4");
                    npc_host::start(&dir, SocketAddr::from(([0, 0, 0, 0], port))).await?
                }
                Err(e) => return Err(e),
            };
            let (info, owner) = db::server_info(&running.hub.db).await?;
            println!("🟢 \"{}\" online em {}", info.name, running.local_addr);
            println!("   Dono: {}", owner.fingerprint());
            println!("   Gere convites com: npc-host invite");
            println!("   Ctrl+C para desligar.");
            if !no_upnp {
                // Firewall do PC (pode pedir a senha) e roteador
                running.enable_firewall();
                running.enable_upnp();
                // Mostra o resultado do UPnP quando sair (sem atrasar o host)
                let status = running.upnp_handle();
                tokio::spawn(async move {
                    use npc_host::upnp::UpnpStatus;
                    for _ in 0..40 {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        let s = status.lock().unwrap().clone();
                        match s {
                            UpnpStatus::Trying => continue,
                            UpnpStatus::Open { external_ip } => println!(
                                "   🌐 Porta {port}/UDP aberta no roteador. Convite para a internet:\n      npc-host invite --address {external_ip}"
                            ),
                            UpnpStatus::BehindCgnat { router_ip } => println!(
                                "   ⚠️  Porta aberta no roteador, mas a operadora usa CGNAT (IP do roteador: {router_ip}).\n      Amigos de fora não alcançam este PC: use o Tailscale."
                            ),
                            UpnpStatus::Failed(e) => println!(
                                "   ℹ️  UPnP indisponível ({e}). Use o Tailscale ou abra a porta {port}/UDP no roteador."
                            ),
                            UpnpStatus::Off => {}
                        }
                        break;
                    }
                });
            }
            tokio::signal::ctrl_c().await?;
            println!("\n🔴 Desligando...");
            running.shutdown().await;
        }
        Cmd::Invite { uses, hours, address, port } => {
            let pool = npc_host::open_db(&dir).await?;
            let expires = hours.map(|h| db::now_ms() + h * 3_600_000);
            let code = db::create_invite(&pool, None, uses, expires).await?;
            let address = address.unwrap_or_else(npc_host::best_address);
            let invite = npc_host::invite(&address, port, &code, npc_host::fingerprint(&dir)?);
            println!("{invite}");
            let uses = uses.map(|u| format!("{u} uso(s)")).unwrap_or_else(|| "usos ilimitados".into());
            let exp = hours.map(|h| format!("expira em {h}h")).unwrap_or_else(|| "não expira".into());
            eprintln!("({uses}, {exp})");
        }
        Cmd::Info => {
            let pool = npc_host::open_db(&dir).await?;
            let (info, owner) = db::server_info(&pool).await?;
            let users = db::members(&pool).await?;
            let channels = db::channels(&pool, 0, true).await?;
            println!("Servidor:    {}", info.name);
            if !info.description.is_empty() {
                println!("Descrição:   {}", info.description);
            }
            println!("Pasta:       {}", dir.display());
            println!("Dono:        {}", owner.fingerprint());
            println!("Fingerprint: {}", hex::encode(npc_host::fingerprint(&dir)?));
            println!("Canais:      {}", channels.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", "));
            println!("Membros:     {}", users.len());
            for u in users {
                println!("  - {} ({})", u.display_name, u.public_key.fingerprint());
            }
        }
    }
    Ok(())
}
