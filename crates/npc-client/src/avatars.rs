//! Fotos de perfil guardadas neste PC.
//!
//! - As dos outros ficam em `<dados>/avatars/<identificador>.png` (o identificador é o
//!   começo do SHA-256 do PNG): cada foto é baixada uma vez só, de qualquer servidor.
//! - A minha fica em `<dados>/avatar.png` e é mandada para cada servidor em que eu entro.

use std::path::PathBuf;

use npc_common::identity::{data_dir, write_private};
use npc_common::protocol::{MAX_AVATAR_BYTES, avatar_id};

fn dir() -> PathBuf {
    data_dir().join("avatars")
}

fn path(id: &[u8; 8]) -> PathBuf {
    dir().join(format!("{}.png", hex::encode(id)))
}

/// É um PNG de tamanho aceitável?
pub fn valid(png: &[u8]) -> bool {
    png.len() <= MAX_AVATAR_BYTES && png.starts_with(b"\x89PNG\r\n\x1a\n")
}

/// Já tenho essa foto?
pub fn has(id: &[u8; 8]) -> bool {
    path(id).exists()
}

/// Os bytes de uma foto já baixada.
pub fn load(id: &[u8; 8]) -> Option<Vec<u8>> {
    std::fs::read(path(id)).ok()
}

/// Guarda uma foto recebida. Confere se o conteúdo bate com o identificador.
pub fn store(png: &[u8]) -> anyhow::Result<[u8; 8]> {
    anyhow::ensure!(valid(png), "foto inválida");
    let id = avatar_id(png);
    if !has(&id) {
        std::fs::create_dir_all(dir())?;
        std::fs::write(path(&id), png)?;
    }
    Ok(id)
}

fn my_path() -> PathBuf {
    data_dir().join("avatar.png")
}

/// A minha foto (PNG), se eu tiver escolhido uma.
pub fn mine() -> Option<Vec<u8>> {
    std::fs::read(my_path()).ok().filter(|p| valid(p))
}

/// Identificador da minha foto.
pub fn my_id() -> Option<[u8; 8]> {
    mine().map(|p| avatar_id(&p))
}

/// Troca (ou tira, com `None`) a minha foto. Também guarda no cache, para eu me ver.
pub fn set_mine(png: Option<&[u8]>) -> anyhow::Result<()> {
    match png {
        Some(p) => {
            store(p)?;
            write_private(&my_path(), p)
        }
        None => {
            if my_path().exists() {
                std::fs::remove_file(my_path())?;
            }
            Ok(())
        }
    }
}
