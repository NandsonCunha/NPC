//! Perfil local (nome, bio, status, cor), salvo em `~/.local/share/npc/profile.conf`.

use npc_common::identity::{data_dir, write_private};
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

pub fn color_hex(c: Color) -> u32 {
    ((c.red() as u32) << 16) | ((c.green() as u32) << 8) | c.blue() as u32
}
