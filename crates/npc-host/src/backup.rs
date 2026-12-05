//! Backup de um servidor: um arquivo só (`.npcbackup`) com o banco, o certificado e a chave.
//!
//! Com o backup dá para levar o servidor para outro PC (ou recuperar depois de formatar):
//! a chave do certificado vai junto, então os convites e o "cadeado" continuam os mesmos.
//! Por isso o arquivo é **secreto**: quem tiver ele consegue se passar pelo servidor.

use std::path::Path;

use anyhow::{Context, Result, bail};
use npc_common::PublicKey;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

const MAGIC: &str = "npc-backup";
const VERSION: u8 = 1;
const FILES: [&str; 3] = ["host.db", "host.crt", "host.key"];

#[derive(Serialize, Deserialize)]
struct Backup {
    magic: String,
    version: u8,
    server_name: String,
    created_at: i64,
    files: Vec<(String, Vec<u8>)>,
}

/// O que tem num backup (para mostrar antes de restaurar).
#[derive(Debug, Clone)]
pub struct BackupInfo {
    pub server_name: String,
    pub created_at: i64,
    pub owner: PublicKey,
}

/// Gera o backup de um servidor que pode estar rodando (`VACUUM INTO` copia o banco
/// de forma consistente, sem parar o servidor).
pub async fn export(pool: &SqlitePool, dir: &Path) -> Result<Vec<u8>> {
    let tmp = dir.join(format!("backup-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    sqlx::query("VACUUM INTO ?").bind(tmp.to_string_lossy().as_ref()).execute(pool).await?;
    let db = std::fs::read(&tmp);
    let _ = std::fs::remove_file(&tmp);
    let (info, _) = crate::db::server_info(pool).await?;
    let mut files = vec![("host.db".to_string(), db.context("não consegui copiar o banco")?)];
    for name in &FILES[1..] {
        files.push((name.to_string(), std::fs::read(dir.join(name)).with_context(|| format!("faltou {name}"))?));
    }
    let b = Backup {
        magic: MAGIC.into(),
        version: VERSION,
        server_name: info.name,
        created_at: crate::db::now_ms(),
        files,
    };
    Ok(postcard::to_allocvec(&b)?)
}

fn parse(bytes: &[u8]) -> Result<Backup> {
    let b: Backup = postcard::from_bytes(bytes).map_err(|_| anyhow::anyhow!("este arquivo não é um backup do NPC"))?;
    if b.magic != MAGIC {
        bail!("este arquivo não é um backup do NPC");
    }
    if b.version != VERSION {
        bail!("backup de uma versão diferente do NPC ({}); atualize o app", b.version);
    }
    for name in FILES {
        if !b.files.iter().any(|(n, _)| n == name) {
            bail!("backup incompleto (faltou {name})");
        }
    }
    Ok(b)
}

/// Restaura numa pasta nova (que não pode ter um servidor). Devolve o que foi restaurado.
pub async fn restore(bytes: &[u8], dir: &Path) -> Result<BackupInfo> {
    let b = parse(bytes)?;
    if dir.join("host.db").exists() {
        bail!("já existe um servidor nesta pasta");
    }
    std::fs::create_dir_all(dir)?;
    for (name, data) in &b.files {
        // Só os arquivos conhecidos, e só dentro da pasta
        if !FILES.contains(&name.as_str()) {
            continue;
        }
        npc_common::identity::write_private(&dir.join(name), data)?;
    }
    // Abre o banco (aplica migrações novas, se o backup for de uma versão anterior)
    let pool = crate::open_db(dir).await?;
    let (_, owner) = crate::db::server_info(&pool).await?;
    pool.close().await;
    Ok(BackupInfo { server_name: b.server_name, created_at: b.created_at, owner })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exporta_e_restaura() {
        let a = tempfile::tempdir().unwrap();
        let owner = npc_common::Identity::generate().public_key();
        crate::init(a.path(), "Os Brabos", "", &owner).await.unwrap();
        let pool = crate::open_db(a.path()).await.unwrap();
        crate::db::create_invite(&pool, None, None, None).await.unwrap();
        let bytes = export(&pool, a.path()).await.unwrap();
        pool.close().await;

        let b = tempfile::tempdir().unwrap();
        let dest = b.path().join("srv");
        let info = restore(&bytes, &dest).await.unwrap();
        assert_eq!(info.server_name, "Os Brabos");
        assert_eq!(info.owner, owner);
        // Mesmo certificado = mesmo "cadeado" nos convites
        assert_eq!(std::fs::read(dest.join("host.crt")).unwrap(), std::fs::read(a.path().join("host.crt")).unwrap());
        let pool = crate::open_db(&dest).await.unwrap();
        assert_eq!(crate::db::active_invites(&pool).await.unwrap().len(), 1);
        pool.close().await;

        assert!(restore(&bytes, &dest).await.is_err(), "não sobrescreve");
        assert!(restore(b"lixo", &b.path().join("x")).await.is_err());
    }
}
