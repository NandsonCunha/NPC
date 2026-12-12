//! Acesso ao SQLite do host.

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result};
use npc_common::PublicKey;
use npc_common::protocol::{
    Channel, ChannelKind, ImageRef, InviteInfo, MAX_IMAGE_SIDE, Message, ReadState, Role, ServerInfo,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub async fn open(path: &Path) -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await
        .with_context(|| format!("não consegui abrir o banco {}", path.display()))?;
    let migrator = sqlx::migrate!("./migrations");
    fix_line_ending_checksums(&pool, &migrator).await?;
    migrator.run(&pool).await.context("falha ao atualizar o esquema do banco")?;
    Ok(pool)
}

/// O sqlx confere o SHA-384 do texto de cada migração já aplicada. Se o `.sql` foi
/// compilado com outra quebra de linha (CRLF no checkout do Windows, LF no Linux), o
/// checksum muda e o banco não abre. Aqui, se o checksum salvo bate com a mesma migração
/// em LF ou CRLF, ele é atualizado para o deste executável.
async fn fix_line_ending_checksums(db: &SqlitePool, migrator: &sqlx::migrate::Migrator) -> Result<()> {
    use sha2::{Digest, Sha384};
    let has_table = sqlx::query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'")
        .fetch_optional(db)
        .await?
        .is_some();
    if !has_table {
        return Ok(());
    }
    for m in migrator.iter() {
        let lf = m.sql.replace("\r\n", "\n");
        let crlf = lf.replace('\n', "\r\n");
        for variant in [lf, crlf] {
            let sum = Sha384::digest(variant.as_bytes()).to_vec();
            if sum.as_slice() == &*m.checksum {
                continue;
            }
            sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ? AND checksum = ?")
                .bind(&*m.checksum)
                .bind(m.version)
                .bind(sum)
                .execute(db)
                .await?;
        }
    }
    Ok(())
}

// ---------- Servidor ----------

pub async fn server_initialized(db: &SqlitePool) -> Result<bool> {
    Ok(sqlx::query("SELECT 1 FROM server_info WHERE id = 1").fetch_optional(db).await?.is_some())
}

pub async fn init_server(db: &SqlitePool, name: &str, description: &str, owner: &PublicKey) -> Result<()> {
    let now = now_ms();
    let mut tx = db.begin().await?;
    sqlx::query("INSERT INTO server_info (id, name, description, owner_public_key, created_at) VALUES (1, ?, ?, ?, ?)")
        .bind(name)
        .bind(description)
        .bind(owner.0.as_slice())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    for (pos, (name, kind)) in [("geral", "text"), ("Voz geral", "voice")].into_iter().enumerate() {
        sqlx::query("INSERT INTO channels (name, kind, position, created_at) VALUES (?, ?, ?, ?)")
            .bind(name)
            .bind(kind)
            .bind(pos as i64)
            .bind(now)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn server_info(db: &SqlitePool) -> Result<(ServerInfo, PublicKey)> {
    let row = sqlx::query(
        "SELECT name, description, owner_public_key, icon, locked, everyone_can_invite, retention_days
         FROM server_info WHERE id = 1",
    )
    .fetch_one(db)
    .await
    .context("servidor ainda não foi criado (rode `npc-host init`)")?;
    let owner: Vec<u8> = row.get("owner_public_key");
    let info = ServerInfo {
        name: row.get("name"),
        description: row.get("description"),
        icon: row.get("icon"),
        locked: row.get("locked"),
        everyone_can_invite: row.get("everyone_can_invite"),
        retention_days: row.get::<Option<i64>, _>("retention_days").map(|d| d as u32),
        roles: roles(db).await?,
    };
    Ok((info, PublicKey::from_slice(&owner)?))
}

pub async fn update_server(
    db: &SqlitePool,
    name: &str,
    description: &str,
    locked: bool,
    everyone_can_invite: bool,
    retention_days: Option<u32>,
) -> Result<()> {
    sqlx::query(
        "UPDATE server_info SET name = ?, description = ?, locked = ?, everyone_can_invite = ?, retention_days = ? WHERE id = 1",
    )
    .bind(name)
    .bind(description)
    .bind(locked)
    .bind(everyone_can_invite)
    .bind(retention_days.map(|d| d as i64))
    .execute(db)
    .await?;
    Ok(())
}

pub async fn set_icon(db: &SqlitePool, png: Option<&[u8]>) -> Result<()> {
    sqlx::query("UPDATE server_info SET icon = ? WHERE id = 1").bind(png).execute(db).await?;
    Ok(())
}

/// Apaga as mensagens mais velhas que o tempo configurado. Devolve quantas.
pub async fn apply_retention(db: &SqlitePool) -> Result<u64> {
    let days: Option<i64> =
        sqlx::query("SELECT retention_days FROM server_info WHERE id = 1").fetch_one(db).await?.get("retention_days");
    let Some(days) = days else { return Ok(0) };
    let cutoff = now_ms() - days * 24 * 3_600_000;
    let n = sqlx::query("DELETE FROM messages WHERE created_at < ?").bind(cutoff).execute(db).await?.rows_affected();
    if n > 0 {
        delete_orphan_images(db).await?;
    }
    Ok(n)
}

// ---------- Imagens do chat ----------

/// Espaço máximo das imagens do chat. Passou disso, as mais antigas são apagadas.
pub const MAX_IMAGE_STORE: i64 = 300 * 1024 * 1024;

pub async fn store_image(db: &SqlitePool, id: &[u8; 8], jpeg: &[u8]) -> Result<()> {
    sqlx::query("INSERT OR IGNORE INTO images (id, data, created_at) VALUES (?, ?, ?)")
        .bind(id.as_slice())
        .bind(jpeg)
        .bind(now_ms())
        .execute(db)
        .await?;
    prune_images(db, MAX_IMAGE_STORE).await
}

pub async fn image(db: &SqlitePool, id: &[u8; 8]) -> Result<Option<Vec<u8>>> {
    let row: Option<(Vec<u8>,)> =
        sqlx::query_as("SELECT data FROM images WHERE id = ?").bind(id.as_slice()).fetch_optional(db).await?;
    Ok(row.map(|r| r.0))
}

/// Mantém as imagens dentro de `max` bytes, apagando as mais antigas.
pub async fn prune_images(db: &SqlitePool, max: i64) -> Result<()> {
    let total: i64 =
        sqlx::query("SELECT COALESCE(SUM(length(data)), 0) AS t FROM images").fetch_one(db).await?.get("t");
    if total <= max {
        return Ok(());
    }
    let rows: Vec<(Vec<u8>, i64)> =
        sqlx::query_as("SELECT id, length(data) FROM images ORDER BY created_at, id").fetch_all(db).await?;
    let mut over = total - max;
    for (id, len) in rows {
        if over <= 0 {
            break;
        }
        sqlx::query("DELETE FROM images WHERE id = ?").bind(&id).execute(db).await?;
        over -= len;
    }
    Ok(())
}

/// Apaga as imagens que nenhuma mensagem (não apagada) usa mais.
pub async fn delete_orphan_images(db: &SqlitePool) -> Result<()> {
    sqlx::query(
        "DELETE FROM images WHERE id NOT IN
         (SELECT image_id FROM messages WHERE image_id IS NOT NULL AND deleted_at IS NULL)",
    )
    .execute(db)
    .await?;
    Ok(())
}

// ---------- Cargos ----------

pub async fn roles(db: &SqlitePool) -> Result<Vec<Role>> {
    let rows =
        sqlx::query("SELECT id, name, color, permissions FROM roles ORDER BY position, id").fetch_all(db).await?;
    Ok(rows
        .iter()
        .map(|r| Role {
            id: r.get("id"),
            name: r.get("name"),
            color: r.get::<i64, _>("color") as u32,
            permissions: r.get::<i64, _>("permissions") as u32,
        })
        .collect())
}

pub async fn create_role(db: &SqlitePool, name: &str, color: u32, permissions: u32) -> Result<i64> {
    let row = sqlx::query(
        "INSERT INTO roles (name, color, permissions, position, created_at)
         VALUES (?, ?, ?, (SELECT COALESCE(MAX(position), 0) + 1 FROM roles), ?) RETURNING id",
    )
    .bind(name)
    .bind(color as i64)
    .bind(permissions as i64)
    .bind(now_ms())
    .fetch_one(db)
    .await?;
    Ok(row.get("id"))
}

/// `false` = cargo não existe.
pub async fn update_role(db: &SqlitePool, id: i64, name: &str, color: u32, permissions: u32) -> Result<bool> {
    let r = sqlx::query("UPDATE roles SET name = ?, color = ?, permissions = ? WHERE id = ?")
        .bind(name)
        .bind(color as i64)
        .bind(permissions as i64)
        .bind(id)
        .execute(db)
        .await?;
    Ok(r.rows_affected() > 0)
}

pub async fn delete_role(db: &SqlitePool, id: i64) -> Result<bool> {
    Ok(sqlx::query("DELETE FROM roles WHERE id = ?").bind(id).execute(db).await?.rows_affected() > 0)
}

/// Cargos de cada membro: (usuário, cargo).
pub async fn member_roles(db: &SqlitePool) -> Result<Vec<(i64, i64)>> {
    let rows = sqlx::query("SELECT user_id, role_id FROM member_roles").fetch_all(db).await?;
    Ok(rows.iter().map(|r| (r.get("user_id"), r.get("role_id"))).collect())
}

pub async fn set_member_roles(db: &SqlitePool, user_id: i64, roles: &[i64]) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM member_roles WHERE user_id = ?").bind(user_id).execute(&mut *tx).await?;
    for r in roles {
        // Ignora cargos que não existem
        sqlx::query("INSERT OR IGNORE INTO member_roles (user_id, role_id) SELECT ?, id FROM roles WHERE id = ?")
            .bind(user_id)
            .bind(r)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

// ---------- Usuários ----------

pub struct UserRow {
    pub id: i64,
    pub public_key: PublicKey,
    pub display_name: String,
    /// Ainda é membro (não saiu nem foi expulso).
    pub member: bool,
    pub muted_until: Option<i64>,
    /// Foto de perfil (identificador). `None` = sem foto.
    pub avatar_id: Option<[u8; 8]>,
}

impl UserRow {
    pub fn is_muted(&self) -> bool {
        self.muted_until.is_some_and(|t| t > now_ms())
    }
}

fn user_from_row(r: &SqliteRow) -> Result<UserRow> {
    let pk: Vec<u8> = r.get("public_key");
    let left: Option<i64> = r.get("left_at");
    Ok(UserRow {
        id: r.get("id"),
        public_key: PublicKey::from_slice(&pk)?,
        display_name: r.get("display_name"),
        member: left.is_none(),
        muted_until: r.get("muted_until"),
        avatar_id: r.get::<Option<Vec<u8>>, _>("avatar_id").and_then(|v| v.try_into().ok()),
    })
}

/// Troca (ou tira, com `None`) a foto de perfil.
pub async fn set_avatar(db: &SqlitePool, id: i64, png: Option<&[u8]>) -> Result<()> {
    let avatar_id = png.map(|p| npc_common::protocol::avatar_id(p).to_vec());
    sqlx::query("UPDATE users SET avatar = ?, avatar_id = ? WHERE id = ?")
        .bind(png)
        .bind(avatar_id)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// A foto de perfil de alguém (PNG).
pub async fn avatar(db: &SqlitePool, id: i64) -> Result<Option<Vec<u8>>> {
    let row: Option<(Option<Vec<u8>>,)> =
        sqlx::query_as("SELECT avatar FROM users WHERE id = ?").bind(id).fetch_optional(db).await?;
    Ok(row.and_then(|r| r.0))
}

pub async fn user_by_id(db: &SqlitePool, id: i64) -> Result<Option<UserRow>> {
    let row =
        sqlx::query("SELECT id, public_key, display_name, left_at, muted_until, avatar_id FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await?;
    row.as_ref().map(user_from_row).transpose()
}

pub async fn user_by_key(db: &SqlitePool, pk: &PublicKey) -> Result<Option<UserRow>> {
    let row = sqlx::query(
        "SELECT id, public_key, display_name, left_at, muted_until, avatar_id FROM users WHERE public_key = ?",
    )
    .bind(pk.0.as_slice())
    .fetch_optional(db)
    .await?;
    row.as_ref().map(user_from_row).transpose()
}

/// Só quem ainda é membro.
pub async fn members(db: &SqlitePool) -> Result<Vec<UserRow>> {
    let rows = sqlx::query(
        "SELECT id, public_key, display_name, left_at, muted_until, avatar_id FROM users WHERE left_at IS NULL ORDER BY id",
    )
    .fetch_all(db)
    .await?;
    rows.iter().map(user_from_row).collect()
}

/// Silencia até `until` (Unix ms) ou tira o silêncio (`None`).
pub async fn set_muted(db: &SqlitePool, id: i64, until: Option<i64>) -> Result<()> {
    sqlx::query("UPDATE users SET muted_until = ? WHERE id = ?").bind(until).bind(id).execute(db).await?;
    Ok(())
}

/// Deixa de ser membro (saiu, expulso ou banido). As mensagens continuam.
pub async fn remove_member(db: &SqlitePool, id: i64) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE users SET left_at = ? WHERE id = ?").bind(now_ms()).bind(id).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM read_states WHERE user_id = ?").bind(id).execute(&mut *tx).await?;
    // Quem volta com convite começa sem cargo (senão um moderador expulso voltaria moderador)
    sqlx::query("DELETE FROM member_roles WHERE user_id = ?").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

/// Cria o usuário consumindo um uso do convite, numa transação só.
/// Retorna `None` se o convite não for (mais) válido. `invite = None` só para o dono.
pub async fn create_user(db: &SqlitePool, pk: &PublicKey, name: &str, invite: Option<&str>) -> Result<Option<i64>> {
    let now = now_ms();
    let mut tx = db.begin().await?;
    if let Some(code) = invite {
        let used = sqlx::query(
            "UPDATE invites SET uses = uses + 1
             WHERE code = ? AND (max_uses IS NULL OR uses < max_uses) AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(code)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if used.rows_affected() != 1 {
            return Ok(None);
        }
    }
    // Quem já foi membro e voltou com convite reaproveita o mesmo usuário (e as mensagens antigas).
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO users (public_key, display_name, joined_at, last_seen_at) VALUES (?, ?, ?, ?)
         ON CONFLICT(public_key) DO UPDATE SET left_at = NULL, display_name = excluded.display_name,
             joined_at = excluded.joined_at, last_seen_at = excluded.last_seen_at
         RETURNING id",
    )
    .bind(pk.0.as_slice())
    .bind(name)
    .bind(now)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(id))
}

pub async fn touch_user(db: &SqlitePool, id: i64, name: Option<&str>) -> Result<()> {
    sqlx::query("UPDATE users SET display_name = COALESCE(?, display_name), last_seen_at = ? WHERE id = ?")
        .bind(name)
        .bind(now_ms())
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

// ---------- Convites e bans ----------

pub async fn invite_is_valid(db: &SqlitePool, code: &str) -> Result<bool> {
    let row = sqlx::query(
        "SELECT 1 FROM invites WHERE code = ? AND (max_uses IS NULL OR uses < max_uses) AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(code)
    .bind(now_ms())
    .fetch_optional(db)
    .await?;
    Ok(row.is_some())
}

/// Código de 8 caracteres sem letras ambíguas (sem 0/O, 1/I/L).
pub fn new_invite_code() -> String {
    const ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";
    let mut raw = [0u8; 8];
    getrandom::getrandom(&mut raw).expect("sem números aleatórios");
    raw.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect()
}

pub async fn create_invite(
    db: &SqlitePool,
    created_by: Option<i64>,
    max_uses: Option<i64>,
    expires_at: Option<i64>,
) -> Result<String> {
    let code = new_invite_code();
    sqlx::query("INSERT INTO invites (code, created_by, created_at, expires_at, max_uses) VALUES (?, ?, ?, ?, ?)")
        .bind(&code)
        .bind(created_by)
        .bind(now_ms())
        .bind(expires_at)
        .bind(max_uses)
        .execute(db)
        .await?;
    Ok(code)
}

/// Convites que ainda valem (não expirados nem esgotados), mais novos primeiro.
pub async fn active_invites(db: &SqlitePool) -> Result<Vec<InviteInfo>> {
    let rows = sqlx::query(
        "SELECT i.code, u.display_name, i.created_at, i.expires_at, i.max_uses, i.uses
         FROM invites i LEFT JOIN users u ON u.id = i.created_by
         WHERE (i.max_uses IS NULL OR i.uses < i.max_uses) AND (i.expires_at IS NULL OR i.expires_at > ?)
         ORDER BY i.created_at DESC",
    )
    .bind(now_ms())
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .map(|r| InviteInfo {
            code: r.get("code"),
            created_by: r.get("display_name"),
            created_at: r.get("created_at"),
            expires_at: r.get("expires_at"),
            max_uses: r.get("max_uses"),
            uses: r.get("uses"),
        })
        .collect())
}

pub async fn revoke_invite(db: &SqlitePool, code: &str) -> Result<()> {
    sqlx::query("DELETE FROM invites WHERE code = ?").bind(code).execute(db).await?;
    Ok(())
}

pub async fn is_banned(db: &SqlitePool, pk: &PublicKey) -> Result<bool> {
    Ok(sqlx::query("SELECT 1 FROM bans WHERE public_key = ?").bind(pk.0.as_slice()).fetch_optional(db).await?.is_some())
}

pub async fn unban(db: &SqlitePool, pk: &PublicKey) -> Result<bool> {
    Ok(sqlx::query("DELETE FROM bans WHERE public_key = ?").bind(pk.0.as_slice()).execute(db).await?.rows_affected()
        > 0)
}

pub async fn bans(db: &SqlitePool) -> Result<Vec<npc_common::protocol::BanInfo>> {
    let rows = sqlx::query(
        "SELECT b.public_key, b.reason, b.created_at, u.display_name
         FROM bans b LEFT JOIN users u ON u.public_key = b.public_key
         ORDER BY b.created_at DESC",
    )
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|r| {
            let pk: Vec<u8> = r.get("public_key");
            let name: Option<String> = r.get("display_name");
            Ok(npc_common::protocol::BanInfo {
                public_key: PublicKey::from_slice(&pk)?,
                display_name: name.unwrap_or_else(|| "Desconhecido".into()),
                reason: r.get("reason"),
                created_at: r.get("created_at"),
            })
        })
        .collect()
}

pub async fn ban(db: &SqlitePool, pk: &PublicKey, by: Option<i64>, reason: Option<&str>) -> Result<()> {
    sqlx::query("INSERT OR REPLACE INTO bans (public_key, banned_by, reason, created_at) VALUES (?, ?, ?, ?)")
        .bind(pk.0.as_slice())
        .bind(by)
        .bind(reason)
        .bind(now_ms())
        .execute(db)
        .await?;
    Ok(())
}

// ---------- Canais ----------

/// Canais, com a última mensagem que `viewer` pode ver (`admin` vê as ocultas também).
pub async fn channels(db: &SqlitePool, viewer: i64, admin: bool) -> Result<Vec<Channel>> {
    let rows = sqlx::query(
        "SELECT c.id, c.name, c.kind, c.position, COALESCE(MAX(m.id), 0) AS last_id
         FROM channels c LEFT JOIN messages m
             ON m.channel_id = c.id AND (m.hidden = 0 OR m.author_id = ? OR ?)
         GROUP BY c.id ORDER BY c.position, c.id",
    )
    .bind(viewer)
    .bind(admin)
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .map(|r| Channel {
            id: r.get("id"),
            name: r.get("name"),
            kind: if r.get::<String, _>("kind") == "voice" { ChannelKind::Voice } else { ChannelKind::Text },
            position: r.get("position"),
            last_message_id: r.get("last_id"),
        })
        .collect())
}

pub async fn create_channel(db: &SqlitePool, name: &str, kind: ChannelKind) -> Result<i64> {
    let row = sqlx::query(
        "INSERT INTO channels (name, kind, position, created_at)
         VALUES (?, ?, (SELECT COALESCE(MAX(position), 0) + 1 FROM channels), ?) RETURNING id",
    )
    .bind(name)
    .bind(if kind == ChannelKind::Voice { "voice" } else { "text" })
    .bind(now_ms())
    .fetch_one(db)
    .await?;
    Ok(row.get("id"))
}

pub async fn rename_channel(db: &SqlitePool, id: i64, name: &str) -> Result<bool> {
    let r = sqlx::query("UPDATE channels SET name = ? WHERE id = ?").bind(name).bind(id).execute(db).await?;
    Ok(r.rows_affected() > 0)
}

/// Apaga o canal e as mensagens dele.
pub async fn delete_channel(db: &SqlitePool, id: i64) -> Result<()> {
    sqlx::query("DELETE FROM channels WHERE id = ?").bind(id).execute(db).await?;
    Ok(())
}

pub async fn count_channels(db: &SqlitePool, kind: Option<ChannelKind>) -> Result<i64> {
    let row = match kind {
        None => sqlx::query("SELECT COUNT(*) AS n FROM channels").fetch_one(db).await?,
        Some(k) => {
            sqlx::query("SELECT COUNT(*) AS n FROM channels WHERE kind = ?")
                .bind(if k == ChannelKind::Voice { "voice" } else { "text" })
                .fetch_one(db)
                .await?
        }
    };
    Ok(row.get("n"))
}

/// Nova ordem. Ids que não existem são ignorados; os que faltam vão para o fim.
pub async fn reorder_channels(db: &SqlitePool, ids: &[i64]) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE channels SET position = position + 100000").execute(&mut *tx).await?;
    for (pos, id) in ids.iter().enumerate() {
        sqlx::query("UPDATE channels SET position = ? WHERE id = ?")
            .bind(pos as i64)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn channel_kind(db: &SqlitePool, id: i64) -> Result<Option<ChannelKind>> {
    let row = sqlx::query("SELECT kind FROM channels WHERE id = ?").bind(id).fetch_optional(db).await?;
    Ok(row.map(|r| if r.get::<String, _>("kind") == "voice" { ChannelKind::Voice } else { ChannelKind::Text }))
}

// ---------- Mensagens ----------

const MSG_COLS: &str = "id, channel_id, author_id, content, created_at, edited_at, hidden, image_id, image_w, image_h";

fn msg_from_row(r: &SqliteRow) -> Message {
    Message {
        id: r.get("id"),
        channel_id: r.get("channel_id"),
        author_id: r.get("author_id"),
        content: r.get("content"),
        created_at: r.get("created_at"),
        edited_at: r.get("edited_at"),
        hidden: r.get::<i64, _>("hidden") != 0,
        // Mensagem apagada não leva a imagem
        image: match (r.get::<Option<String>, _>("content"), r.get::<Option<Vec<u8>>, _>("image_id")) {
            (Some(_), Some(id)) => id.try_into().ok().map(|id| ImageRef {
                id,
                width: r.get::<Option<i64>, _>("image_w").unwrap_or(0).clamp(0, MAX_IMAGE_SIDE as i64) as u16,
                height: r.get::<Option<i64>, _>("image_h").unwrap_or(0).clamp(0, MAX_IMAGE_SIDE as i64) as u16,
            }),
            _ => None,
        },
    }
}

pub async fn insert_message(
    db: &SqlitePool,
    channel_id: i64,
    author_id: i64,
    content: &str,
    hidden: bool,
    image: Option<ImageRef>,
) -> Result<Message> {
    let now = now_ms();
    let id = sqlx::query(
        "INSERT INTO messages (channel_id, author_id, content, created_at, hidden, image_id, image_w, image_h)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(channel_id)
    .bind(author_id)
    .bind(content)
    .bind(now)
    .bind(hidden)
    .bind(image.map(|i| i.id.to_vec()))
    .bind(image.map(|i| i.width as i64))
    .bind(image.map(|i| i.height as i64))
    .execute(db)
    .await?
    .last_insert_rowid();
    Ok(Message {
        id,
        channel_id,
        author_id,
        content: Some(content.to_string()),
        created_at: now,
        edited_at: None,
        hidden,
        image,
    })
}

pub async fn message(db: &SqlitePool, id: i64) -> Result<Option<Message>> {
    let row = sqlx::query(&format!("SELECT {MSG_COLS} FROM messages WHERE id = ?")).bind(id).fetch_optional(db).await?;
    Ok(row.as_ref().map(msg_from_row))
}

/// `hide`: o autor está silenciado, então a mensagem passa a ser oculta (só ele e os admins veem).
pub async fn edit_message(db: &SqlitePool, id: i64, content: &str, hide: bool) -> Result<Option<Message>> {
    sqlx::query(
        "UPDATE messages SET content = ?, edited_at = ?, hidden = (hidden OR ?) WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(content)
    .bind(now_ms())
    .bind(hide)
    .bind(id)
    .execute(db)
    .await?;
    message(db, id).await
}

/// Apaga o texto de verdade; a linha fica para os clientes limparem o cache.
pub async fn delete_message(db: &SqlitePool, id: i64) -> Result<()> {
    let had_image = message(db, id).await?.is_some_and(|m| m.image.is_some());
    sqlx::query("UPDATE messages SET content = NULL, deleted_at = ? WHERE id = ? AND deleted_at IS NULL")
        .bind(now_ms())
        .bind(id)
        .execute(db)
        .await?;
    // A imagem some junto (se nenhuma outra mensagem usa a mesma)
    if had_image {
        delete_orphan_images(db).await?;
    }
    Ok(())
}

/// Página de histórico, em ordem cronológica. Retorna `(mensagens, tem_mais_antigas)`.
/// Só as mensagens que `viewer` pode ver: as normais, as dele e, se for admin, as ocultas.
pub async fn history(
    db: &SqlitePool,
    channel_id: i64,
    before: Option<i64>,
    limit: u32,
    viewer: i64,
    admin: bool,
) -> Result<(Vec<Message>, bool)> {
    let rows = sqlx::query(&format!(
        "SELECT {MSG_COLS} FROM messages
         WHERE channel_id = ? AND id < ? AND (hidden = 0 OR author_id = ? OR ?)
         ORDER BY id DESC LIMIT ?"
    ))
    .bind(channel_id)
    .bind(before.unwrap_or(i64::MAX))
    .bind(viewer)
    .bind(admin)
    .bind(limit as i64 + 1)
    .fetch_all(db)
    .await?;
    let has_more = rows.len() > limit as usize;
    let mut msgs: Vec<Message> = rows.iter().take(limit as usize).map(msg_from_row).collect();
    msgs.reverse();
    Ok((msgs, has_more))
}

// ---------- Leitura ----------

pub async fn mark_read(db: &SqlitePool, user_id: i64, channel_id: i64, message_id: i64) -> Result<()> {
    sqlx::query(
        "INSERT INTO read_states (user_id, channel_id, last_read_message_id) VALUES (?, ?, ?)
         ON CONFLICT (user_id, channel_id) DO UPDATE SET last_read_message_id = MAX(last_read_message_id, excluded.last_read_message_id)",
    )
    .bind(user_id)
    .bind(channel_id)
    .bind(message_id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn read_states(db: &SqlitePool, user_id: i64) -> Result<Vec<ReadState>> {
    let rows = sqlx::query("SELECT channel_id, last_read_message_id FROM read_states WHERE user_id = ?")
        .bind(user_id)
        .fetch_all(db)
        .await?;
    Ok(rows
        .iter()
        .map(|r| ReadState { channel_id: r.get("channel_id"), last_read_message_id: r.get("last_read_message_id") })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha384};

    /// Banco criado por um executável com as migrações em CRLF (build do Windows)
    /// precisa abrir num executável com as migrações em LF, e vice-versa.
    #[tokio::test]
    async fn abre_banco_com_migracoes_em_outra_quebra_de_linha() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.db");
        let pool = open(&path).await.unwrap();
        for m in sqlx::migrate!("./migrations").iter() {
            let crlf = m.sql.replace("\r\n", "\n").replace('\n', "\r\n");
            sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
                .bind(Sha384::digest(crlf.as_bytes()).to_vec())
                .bind(m.version)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;
        let pool = open(&path).await.expect("abre mesmo com o checksum da outra quebra de linha");
        pool.close().await;
    }
}
