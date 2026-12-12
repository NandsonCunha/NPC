//! Perfil local (nome, bio, status, cor), salvo em `~/.local/share/npc/profile.conf`.

use npc_client::data::{SavedServer, load_servers, servers_path};
use npc_common::Invite;
use npc_common::identity::{data_dir, write_private};
use serde::{Deserialize, Serialize};
use slint::Color;

use crate::util::ME_COLOR;

pub struct Profile {
    pub name: String,
    pub bio: String,
    pub status: String,
    pub color: u32,
}

pub fn profile_path() -> std::path::PathBuf {
    data_dir().join("profile.conf")
}

pub fn default_name() -> String {
    let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default();
    let mut c = user.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => "Eu".into(),
    }
}

pub fn load_profile() -> Profile {
    let mut p = Profile { name: default_name(), bio: String::new(), status: "online".into(), color: ME_COLOR };
    if let Ok(text) = std::fs::read_to_string(profile_path()) {
        for line in text.lines() {
            match line.split_once('=') {
                Some(("name", v)) if !v.trim().is_empty() => p.name = v.trim().into(),
                Some(("bio", v)) => p.bio = v.trim().into(),
                Some(("status", v)) => p.status = v.trim().into(),
                Some(("color", v)) => {
                    p.color = u32::from_str_radix(v.trim().trim_start_matches('#'), 16).unwrap_or(ME_COLOR)
                }
                _ => {}
            }
        }
    }
    p
}

pub fn save_profile(p: &Profile) -> anyhow::Result<()> {
    let clean = |s: &str| s.replace(['\n', '\r'], " ");
    let text = format!("name={}\nbio={}\nstatus={}\ncolor={:06x}\n", clean(&p.name), clean(&p.bio), p.status, p.color);
    write_private(&profile_path(), text.as_bytes())
}

/// O que vai junto com a chave no arquivo de perfil (`.npc`), para o PC novo ficar igual.
#[derive(Serialize, Deserialize, Default)]
pub struct ProfileBundle {
    pub name: String,
    pub bio: String,
    pub status: String,
    pub color: u32,
    /// Servidores dos outros em que entrei. Os hospedados ficam de fora: eles moram neste PC
    /// (para levar um servidor, use o backup do servidor).
    pub servers: Vec<SavedServer>,
    /// Foto de perfil (PNG).
    #[serde(default)]
    pub avatar: Option<Vec<u8>>,
}

impl ProfileBundle {
    pub fn collect(p: &Profile, username: &str) -> Self {
        let servers = load_servers(username).into_iter().filter(|s| s.host_dir.is_none()).collect();
        Self {
            name: p.name.clone(),
            bio: p.bio.clone(),
            status: p.status.clone(),
            color: p.color,
            servers,
            avatar: npc_client::avatars::mine(),
        }
    }

    /// Grava o perfil e junta os servidores com os que já estão neste PC (sem repetir).
    pub fn apply(self, username: &str) -> anyhow::Result<Profile> {
        let p = Profile { name: self.name, bio: self.bio, status: self.status, color: self.color };
        save_profile(&p)?;
        npc_client::avatars::set_mine(self.avatar.as_deref().filter(|a| npc_client::avatars::valid(a)))?;
        let mut list = load_servers(username);
        for s in self.servers {
            let fp = Invite::parse(&s.invite).ok().map(|i| i.fingerprint);
            let known = list.iter().any(|o| Invite::parse(&o.invite).ok().map(|i| i.fingerprint) == fp);
            if fp.is_some() && !known {
                list.push(s);
            }
        }
        write_private(&servers_path(username), serde_json::to_string_pretty(&list)?.as_bytes())?;
        Ok(p)
    }
}

/// Cópia do arquivo de perfil na pasta do app, criada junto com a conta e atualizada sempre
/// que o arquivo é gerado. O usuário não precisa mexer aqui: o botão "Exportar" leva para Downloads.
pub fn local_profile_file(username: &str) -> std::path::PathBuf {
    data_dir().join(format!("perfil-{username}.{}", npc_common::identity::PROFILE_EXT))
}

/// Gera o arquivo de perfil atualizado (nome, cor, servidores...) e atualiza a cópia local.
pub fn profile_file_bytes(id: &npc_common::Identity) -> anyhow::Result<Vec<u8>> {
    let bundle = ProfileBundle::collect(&load_profile(), id.username());
    let bytes = id.export_profile(&serde_json::to_vec(&bundle)?)?;
    write_private(&local_profile_file(id.username()), &bytes)?;
    Ok(bytes)
}

pub fn color_hex(c: Color) -> u32 {
    ((c.red() as u32) << 16) | ((c.green() as u32) << 8) | c.blue() as u32
}
