//! Libera a porta do servidor no firewall do próprio PC (Linux).
//!
//! O UPnP abre a porta no **roteador**; mas muitas distribuições (Manjaro, Fedora...) também
//! têm um firewall no PC que bloqueia conexões de entrada. Aqui o app libera a porta sozinho:
//! - **firewalld**: `firewall-cmd`, que pede a senha pela janela do sistema (polkit) uma vez;
//! - **ufw**: `pkexec ufw allow`, também pela janela de senha.
//!
//! No Windows não precisa: o próprio Windows pergunta na primeira vez que o app abre a porta.
//! Tudo roda numa thread separada, porque a janela de senha espera a pessoa.

#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirewallStatus {
    /// Ainda verificando (ou esperando a senha).
    Checking,
    /// Sem firewall ativo, ou a porta já estava liberada.
    Ok,
    /// Liberada agora (e fica salva para as próximas vezes).
    Opened,
    /// A pessoa cancelou a janela de senha, ou deu erro.
    Blocked(String),
}

impl FirewallStatus {
    /// Texto para o diálogo de convite (vazio = nada a dizer).
    pub fn text(&self) -> String {
        match self {
            FirewallStatus::Checking => "Firewall do PC: verificando...".into(),
            FirewallStatus::Ok => String::new(),
            FirewallStatus::Opened => "✓ Porta liberada no firewall do PC".into(),
            FirewallStatus::Blocked(why) => format!(
                "⚠ O firewall do PC está bloqueando quem vem pela rede local/internet ({why}). Reabra o NPC para tentar de novo."
            ),
        }
    }
}

/// Começa a liberar a porta UDP em segundo plano.
pub fn open_in_background(port: u16) -> Arc<Mutex<FirewallStatus>> {
    let status = Arc::new(Mutex::new(FirewallStatus::Checking));
    let s = status.clone();
    std::thread::Builder::new()
        .name("npc-firewall".into())
        .spawn(move || {
            let result = open(port);
            if let FirewallStatus::Blocked(why) = &result {
                eprintln!("Firewall: não consegui liberar a porta {port}: {why}");
            }
            *s.lock().unwrap() = result;
        })
        .ok();
    status
}

#[cfg(not(target_os = "linux"))]
fn open(_port: u16) -> FirewallStatus {
    FirewallStatus::Ok
}

#[cfg(target_os = "linux")]
fn open(port: u16) -> FirewallStatus {
    if service_active("firewalld") && has("firewall-cmd") {
        return firewalld(port);
    }
    if service_active("ufw") && has("ufw") {
        return ufw(port);
    }
    FirewallStatus::Ok
}

#[cfg(target_os = "linux")]
fn service_active(name: &str) -> bool {
    Command::new("systemctl").args(["is-active", "--quiet", name]).status().is_ok_and(|s| s.success())
}

#[cfg(target_os = "linux")]
fn has(cmd: &str) -> bool {
    Command::new("sh").args(["-c", &format!("command -v {cmd}")]).output().is_ok_and(|o| o.status.success())
}

#[cfg(target_os = "linux")]
fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    match Command::new(cmd).args(args).output() {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).trim().to_string()),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
            Err(if err.is_empty() { out } else { err })
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Interfaces que não são a rede de verdade (VPN, containers, máquinas virtuais).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // usada no Linux e nos testes
fn is_virtual(iface: &str) -> bool {
    ["lo", "docker", "br-", "virbr", "veth", "tailscale", "wg", "tun", "zt"].iter().any(|p| iface.starts_with(p))
}

/// Zonas do firewalld que cobrem as placas de rede de verdade (Wi-Fi, cabo).
/// `trusted` já deixa tudo passar.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // usada no Linux e nos testes
fn zones_to_open(active_zones: &str) -> Vec<String> {
    let mut zones = vec![];
    let mut current: Option<&str> = None;
    for line in active_zones.lines() {
        if !line.starts_with(char::is_whitespace) {
            // "public (default)" → "public"
            current = line.split_whitespace().next();
        } else if let (Some(zone), Some(ifaces)) = (current, line.trim().strip_prefix("interfaces:"))
            && zone != "trusted"
            && ifaces.split_whitespace().any(|i| !is_virtual(i))
            && !zones.iter().any(|z| z == zone)
        {
            zones.push(zone.to_string());
        }
    }
    zones
}

#[cfg(target_os = "linux")]
fn firewalld(port: u16) -> FirewallStatus {
    let rule = format!("{port}/udp");
    let active = run("firewall-cmd", &["--get-active-zones"]).unwrap_or_default();
    let mut zones = zones_to_open(&active);
    if zones.is_empty() {
        // Nenhuma interface listada: vale a zona padrão
        match run("firewall-cmd", &["--get-default-zone"]) {
            Ok(z) if z != "trusted" && !z.is_empty() => zones.push(z),
            _ => return FirewallStatus::Ok,
        }
    }
    let mut opened = false;
    for zone in zones {
        let z = format!("--zone={zone}");
        // Consultar não pede senha
        let open_now = run("firewall-cmd", &[&z, &format!("--query-port={rule}")]).is_ok();
        let open_saved = run("firewall-cmd", &["--permanent", &z, &format!("--query-port={rule}")]).is_ok();
        // Alterar pede a senha (uma vez; o sistema lembra por alguns minutos)
        if !open_saved {
            if let Err(e) = run("firewall-cmd", &["--permanent", &z, &format!("--add-port={rule}")]) {
                return FirewallStatus::Blocked(short(&e));
            }
            opened = true;
        }
        if !open_now {
            if let Err(e) = run("firewall-cmd", &[&z, &format!("--add-port={rule}")]) {
                return FirewallStatus::Blocked(short(&e));
            }
            opened = true;
        }
    }
    if opened { FirewallStatus::Opened } else { FirewallStatus::Ok }
}

#[cfg(target_os = "linux")]
fn ufw(port: u16) -> FirewallStatus {
    // Ver as regras do ufw exige root; para não pedir senha toda vez, lembra que já liberou
    let marker = npc_common::identity::data_dir().join(format!("ufw-liberada-{port}"));
    if marker.exists() {
        return FirewallStatus::Ok;
    }
    if !has("pkexec") {
        return FirewallStatus::Blocked("ufw ativo e sem pkexec".into());
    }
    match run("pkexec", &["ufw", "allow", &format!("{port}/udp")]) {
        Ok(_) => {
            let _ = std::fs::create_dir_all(npc_common::identity::data_dir());
            let _ = std::fs::write(&marker, b"");
            FirewallStatus::Opened
        }
        Err(e) => FirewallStatus::Blocked(short(&e)),
    }
}

/// Mensagem de erro curta e em português para os casos comuns.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // usada no Linux e nos testes
fn short(e: &str) -> String {
    let l = e.to_lowercase();
    if l.contains("not authorized") || l.contains("authorization") || l.contains("dismissed") || l.contains("126") {
        "senha cancelada".into()
    } else {
        e.lines().next().unwrap_or("erro").chars().take(80).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escolhe_so_as_zonas_da_rede_de_verdade() {
        let out = "docker\n  interfaces: br-88a7 docker0\nlibvirt\n  interfaces: virbr0\npublic (default)\n  interfaces: wlp4s0\ntrusted\n  interfaces: tailscale0\n";
        assert_eq!(zones_to_open(out), ["public"]);
    }

    #[test]
    fn senha_cancelada() {
        assert_eq!(short("Authorization failed.\nMake sure polkit agent is running"), "senha cancelada");
    }
}
