//! Conexões dos clientes: handshake, comandos e distribuição de eventos.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use npc_common::PublicKey;
use npc_common::net::{read_frame, write_frame};
use npc_common::protocol::*;
use sqlx::SqlitePool;
use tokio::sync::{Mutex, mpsc};
use tracing::{debug, info, warn};

use crate::db;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

struct Client {
    user_id: i64,
    /// Vê mensagens ocultas e quem está silenciado (por enquanto, só o dono).
    is_admin: bool,
    tx: mpsc::UnboundedSender<ServerMsg>,
    conn: quinn::Connection,
}

/// Estado compartilhado do host.
pub struct Hub {
    pub db: SqlitePool,
    pub cert_fingerprint: [u8; 32],
    pub owner: PublicKey,
    clients: Mutex<HashMap<u64, Client>>,
    /// Quem está em canal de voz, por usuário.
    voice: Mutex<HashMap<i64, VoiceMember>>,
    /// Mutados na call por um admin (vale até o host reiniciar, mesmo saindo e voltando).
    voice_forced: Mutex<std::collections::HashSet<i64>>,
    next_conn: AtomicU64,
}

impl Hub {
    pub fn new(db: SqlitePool, cert_fingerprint: [u8; 32], owner: PublicKey) -> Arc<Self> {
        Arc::new(Self {
            db,
            cert_fingerprint,
            owner,
            clients: Mutex::default(),
            voice: Mutex::default(),
            voice_forced: Mutex::default(),
            next_conn: AtomicU64::new(1),
        })
    }

    async fn broadcast(&self, msg: ServerMsg) {
        for c in self.clients.lock().await.values() {
            let _ = c.tx.send(msg.clone());
        }
    }

    /// Mensagem oculta (autor silenciado) só vai para o autor e os admins.
    async fn broadcast_visible(&self, msg: ServerMsg, hidden: bool, author: i64) {
        for c in self.clients.lock().await.values() {
            if !hidden || c.is_admin || c.user_id == author {
                let _ = c.tx.send(msg.clone());
            }
        }
    }

    /// Dados de um membro: os admins recebem o silêncio, os outros não.
    async fn broadcast_member(&self, except: Option<u64>, user: User, joined: bool) {
        let mut plain = user.clone();
        plain.muted_until = None;
        for (id, c) in self.clients.lock().await.iter() {
            if Some(*id) == except {
                continue;
            }
            let u = if c.is_admin { user.clone() } else { plain.clone() };
            let _ = c.tx.send(if joined { ServerMsg::MemberJoined(u) } else { ServerMsg::MemberUpdated(u) });
        }
    }

    async fn broadcast_except(&self, conn: u64, msg: ServerMsg) {
        for (id, c) in self.clients.lock().await.iter() {
            if *id != conn {
                let _ = c.tx.send(msg.clone());
            }
        }
    }

    async fn voice_list(&self) -> Vec<VoiceMember> {
        let mut v: Vec<VoiceMember> = self.voice.lock().await.values().copied().collect();
        v.sort_by_key(|m| (m.channel_id, m.user_id));
        v
    }

    async fn broadcast_voice(&self) {
        let list = self.voice_list().await;
        self.broadcast(ServerMsg::VoiceStates(list)).await;
    }

    /// Sai do canal de voz (se estava em algum) e avisa todo mundo.
    async fn leave_voice(&self, user_id: i64) {
        if self.voice.lock().await.remove(&user_id).is_some() {
            self.broadcast_voice().await;
        }
    }

    /// Repassa um pacote de voz para quem está no mesmo canal (menos o autor e quem ensurdeceu).
    /// O host não decodifica nada: só copia bytes.
    async fn relay_voice(&self, author: i64, seq: u16, opus: &[u8]) {
        let targets: Vec<i64> = {
            let voice = self.voice.lock().await;
            let Some(me) = voice.get(&author) else { return };
            if me.muted || me.forced {
                return;
            }
            voice
                .values()
                .filter(|m| m.channel_id == me.channel_id && m.user_id != author && !m.deafened)
                .map(|m| m.user_id)
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        let packet = bytes::Bytes::from(voice_packet::relayed(author, seq, opus));
        for c in self.clients.lock().await.values() {
            if targets.contains(&c.user_id) {
                let _ = c.conn.send_datagram(packet.clone());
            }
        }
    }

    /// Tira alguém do servidor: avisa a pessoa, fecha as conexões dela e avisa os outros.
    async fn remove_member(&self, user_id: i64, notice: Option<ServerMsg>) -> Result<()> {
        db::remove_member(&self.db, user_id).await?;
        self.leave_voice(user_id).await;
        let mut clients = self.clients.lock().await;
        let theirs: Vec<u64> = clients.iter().filter(|(_, c)| c.user_id == user_id).map(|(id, _)| *id).collect();
        for id in theirs {
            if let Some(c) = clients.remove(&id) {
                if let Some(n) = &notice {
                    let _ = c.tx.send(n.clone());
                }
                // Dá tempo do aviso chegar antes de fechar
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    c.conn.close(0u32.into(), b"removido");
                });
            }
        }
        for c in clients.values() {
            let _ = c.tx.send(ServerMsg::MemberRemoved { user_id });
        }
        Ok(())
    }

    async fn is_online(&self, user_id: i64) -> bool {
        self.clients.lock().await.values().any(|c| c.user_id == user_id)
    }

    /// `admin`: inclui quem está silenciado.
    async fn members(&self, admin: bool) -> Result<Vec<User>> {
        let online: Vec<i64> = self.clients.lock().await.values().map(|c| c.user_id).collect();
        Ok(db::members(&self.db)
            .await?
            .into_iter()
            .map(|u| User {
                online: online.contains(&u.id),
                is_owner: u.public_key == self.owner,
                muted_until: if admin { u.muted_until.filter(|_| u.is_muted()) } else { None },
                id: u.id,
                public_key: u.public_key,
                display_name: u.display_name,
            })
            .collect())
    }

    pub async fn online_count(&self) -> usize {
        self.clients.lock().await.len()
    }
}

/// Aceita conexões até o endpoint ser fechado.
pub async fn serve(endpoint: quinn::Endpoint, hub: Arc<Hub>) {
    while let Some(incoming) = endpoint.accept().await {
        let hub = hub.clone();
        tokio::spawn(async move {
            let remote = incoming.remote_address();
            match handle_connection(incoming, hub).await {
                Ok(()) => debug!(%remote, "conexão encerrada"),
                Err(e) => debug!(%remote, "conexão encerrada com erro: {e:#}"),
            }
        });
    }
}

fn err(code: ErrorCode, message: impl Into<String>) -> ServerMsg {
    ServerMsg::Error { code, message: message.into() }
}

fn clean_name(name: &str) -> String {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect();
    if name.is_empty() { "Sem nome".into() } else { name }
}

async fn reject(send: &mut quinn::SendStream, code: ErrorCode, message: &str) -> Result<()> {
    write_frame(send, &err(code, message)).await?;
    let _ = send.finish();
    // Dá tempo para o erro chegar antes de fechar
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

async fn handle_connection(incoming: quinn::Incoming, hub: Arc<Hub>) -> Result<()> {
    let conn = incoming.await?;
    let remote = conn.remote_address();
    let (mut send, mut recv) = tokio::time::timeout(HANDSHAKE_TIMEOUT, conn.accept_bi()).await??;

    // 1. Hello
    let Some(ClientMsg::Hello { version, public_key, invite }) =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, read_frame::<ClientMsg>(&mut recv)).await??
    else {
        return reject(&mut send, ErrorCode::InvalidInput, "esperava Hello").await;
    };
    if version != PROTOCOL_VERSION {
        return reject(
            &mut send,
            ErrorCode::UnsupportedVersion,
            &format!("versão do protocolo incompatível (host: {PROTOCOL_VERSION}, você: {version}). Atualize o NPC."),
        )
        .await;
    }
    if db::is_banned(&hub.db, &public_key).await? {
        return reject(&mut send, ErrorCode::Banned, "você foi banido deste servidor").await;
    }
    // Quem saiu ou foi expulso precisa de convite de novo (o dono nunca precisa).
    let existing = db::user_by_key(&hub.db, &public_key).await?.filter(|u| u.member);
    let is_owner = public_key == hub.owner;
    if existing.is_none() && !is_owner {
        let valid = match &invite {
            Some(code) => db::invite_is_valid(&hub.db, code).await?,
            None => false,
        };
        if !valid {
            return reject(&mut send, ErrorCode::InvalidInvite, "convite inválido, expirado ou esgotado").await;
        }
    }

    // 2. Desafio
    let mut nonce = [0u8; 32];
    getrandom::getrandom(&mut nonce)?;
    write_frame(&mut send, &ServerMsg::Challenge { nonce }).await?;

    // 3. Assinatura
    let Some(ClientMsg::Auth { signature, display_name }) =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, read_frame::<ClientMsg>(&mut recv)).await??
    else {
        return reject(&mut send, ErrorCode::InvalidInput, "esperava Auth").await;
    };
    if !public_key.verify(&auth_payload(&hub.cert_fingerprint, &nonce), &signature) {
        warn!(%remote, "assinatura inválida");
        return reject(&mut send, ErrorCode::AuthFailed, "assinatura inválida").await;
    }
    let name = clean_name(&display_name);

    // 4. Cria ou atualiza o usuário
    let (user_id, is_new, renamed) = match existing {
        Some(u) => {
            db::touch_user(&hub.db, u.id, Some(&name)).await?;
            (u.id, false, u.display_name != name)
        }
        None => {
            let code = if is_owner { None } else { invite.as_deref() };
            match db::create_user(&hub.db, &public_key, &name, code).await? {
                Some(id) => (id, true, false),
                None => {
                    return reject(&mut send, ErrorCode::InvalidInvite, "convite inválido, expirado ou esgotado").await;
                }
            }
        }
    };

    // 5. Registra e manda o Welcome
    let conn_id = hub.next_conn.fetch_add(1, Ordering::Relaxed);
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMsg>();
    let was_online = hub.is_online(user_id).await;
    hub.clients
        .lock()
        .await
        .insert(conn_id, Client { user_id, is_admin: is_owner, tx: tx.clone(), conn: conn.clone() });

    let (server, _) = db::server_info(&hub.db).await?;
    let members = hub.members(is_owner).await?;
    let me = members.iter().find(|m| m.id == user_id).cloned().expect("acabei de registrar");
    let welcome = Welcome {
        me: me.clone(),
        server,
        channels: db::channels(&hub.db, user_id, is_owner).await?,
        members,
        read_states: db::read_states(&hub.db, user_id).await?,
        voice: hub.voice_list().await,
    };
    write_frame(&mut send, &ServerMsg::Welcome(Box::new(welcome))).await?;
    info!(%remote, user = %me.display_name, fingerprint = %public_key.fingerprint(), "entrou");

    if is_new || renamed {
        hub.broadcast_member(Some(conn_id), me.clone(), is_new).await;
    }
    if !was_online {
        hub.broadcast_except(conn_id, ServerMsg::Presence { user_id, online: true }).await;
    }

    // Tarefa de escrita: tudo que vai para este cliente passa pelo canal `tx`
    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if write_frame(&mut send, &msg).await.is_err() {
                break;
            }
        }
        let _ = send.finish();
    });

    // Pacotes de voz (datagramas): repassa para quem está no mesmo canal
    let voice_task = {
        let (hub, conn) = (hub.clone(), conn.clone());
        tokio::spawn(async move {
            while let Ok(d) = conn.read_datagram().await {
                if let Some((seq, opus)) = voice_packet::parse_client(&d) {
                    hub.relay_voice(user_id, seq, opus).await;
                }
            }
        })
    };

    // Loop de leitura
    let mut limiter = RateLimiter::new(10.0, 5.0);
    let result = loop {
        let msg = match read_frame::<ClientMsg>(&mut recv).await {
            Ok(Some(m)) => m,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        };
        if !limiter.allow() {
            let _ = tx.send(err(ErrorCode::RateLimited, "calma! muitas mensagens em pouco tempo"));
            continue;
        }
        if let Err(e) = handle_command(&hub, user_id, is_owner, msg, &tx).await {
            warn!("erro ao processar comando: {e:#}");
            let _ = tx.send(err(ErrorCode::Internal, "erro interno no host"));
        }
    };

    // Saída (se foi removido, `remove_member` já tirou da lista e avisou todo mundo)
    let still_member = hub.clients.lock().await.remove(&conn_id).is_some();
    voice_task.abort();
    drop(tx);
    let _ = writer.await;
    db::touch_user(&hub.db, user_id, None).await?;
    if still_member && !hub.is_online(user_id).await {
        hub.leave_voice(user_id).await;
        hub.broadcast(ServerMsg::Presence { user_id, online: false }).await;
    }
    info!(%remote, user = %me.display_name, "saiu");
    result
}

fn clean_content(content: &str) -> Option<String> {
    let c = content.trim();
    (!c.is_empty() && c.chars().count() <= MAX_MESSAGE_CHARS).then(|| c.to_string())
}

async fn handle_command(
    hub: &Hub,
    user_id: i64,
    is_owner: bool,
    msg: ClientMsg,
    tx: &mpsc::UnboundedSender<ServerMsg>,
) -> Result<()> {
    // Envia para este cliente. Se ele já desconectou, não tem problema.
    let reply = |m: ServerMsg| -> Result<()> {
        let _ = tx.send(m);
        Ok(())
    };
    match msg {
        ClientMsg::SendMessage { channel_id, content } => {
            if db::channel_kind(&hub.db, channel_id).await? != Some(ChannelKind::Text) {
                return reply(err(ErrorCode::NotFound, "canal de texto não encontrado"));
            }
            let Some(content) = clean_content(&content) else {
                return reply(err(
                    ErrorCode::InvalidInput,
                    format!("a mensagem precisa ter de 1 a {MAX_MESSAGE_CHARS} caracteres"),
                ));
            };
            // Silenciado: a mensagem sai oculta (só o autor e os admins veem)
            let hidden = db::user_by_id(&hub.db, user_id).await?.is_some_and(|u| u.is_muted());
            let m = db::insert_message(&hub.db, channel_id, user_id, &content, hidden).await?;
            db::mark_read(&hub.db, user_id, channel_id, m.id).await?;
            hub.broadcast_visible(ServerMsg::MessageCreated(m), hidden, user_id).await;
        }
        ClientMsg::EditMessage { message_id, content } => {
            let Some(old) = db::message(&hub.db, message_id).await? else {
                return reply(err(ErrorCode::NotFound, "mensagem não encontrada"));
            };
            if old.author_id != user_id {
                return reply(err(ErrorCode::Forbidden, "você só pode editar as suas mensagens"));
            }
            if old.content.is_none() {
                return reply(err(ErrorCode::NotFound, "mensagem apagada"));
            }
            let Some(content) = clean_content(&content) else {
                return reply(err(
                    ErrorCode::InvalidInput,
                    format!("a mensagem precisa ter de 1 a {MAX_MESSAGE_CHARS} caracteres"),
                ));
            };
            if let Some(m) = db::edit_message(&hub.db, message_id, &content).await? {
                let (hidden, author) = (m.hidden, m.author_id);
                hub.broadcast_visible(ServerMsg::MessageEdited(m), hidden, author).await;
            }
        }
        ClientMsg::DeleteMessage { message_id } => {
            let Some(old) = db::message(&hub.db, message_id).await? else {
                return reply(err(ErrorCode::NotFound, "mensagem não encontrada"));
            };
            if old.author_id != user_id && !is_owner {
                return reply(err(ErrorCode::Forbidden, "você não pode apagar mensagens de outras pessoas"));
            }
            if old.content.is_some() {
                db::delete_message(&hub.db, message_id).await?;
                hub.broadcast(ServerMsg::MessageDeleted { channel_id: old.channel_id, message_id }).await;
            }
        }
        ClientMsg::FetchHistory { channel_id, before, limit } => {
            if db::channel_kind(&hub.db, channel_id).await?.is_none() {
                return reply(err(ErrorCode::NotFound, "canal não encontrado"));
            }
            let limit = limit.clamp(1, MAX_HISTORY_PAGE);
            let (messages, has_more) = db::history(&hub.db, channel_id, before, limit, user_id, is_owner).await?;
            reply(ServerMsg::History { channel_id, messages, has_more })?;
        }
        ClientMsg::MarkRead { channel_id, message_id } => {
            if db::channel_kind(&hub.db, channel_id).await?.is_some() {
                db::mark_read(&hub.db, user_id, channel_id, message_id).await?;
            }
        }
        ClientMsg::CreateInvite { max_uses, expires_in_hours } => {
            // Qualquer membro pode convidar (como o padrão do Discord).
            if max_uses.is_some_and(|n| !(1..=1000).contains(&n))
                || expires_in_hours.is_some_and(|h| !(1..=24 * 365).contains(&h))
            {
                return reply(err(ErrorCode::InvalidInput, "limite do convite inválido"));
            }
            let expires_at = expires_in_hours.map(|h| db::now_ms() + h * 3_600_000);
            let code = db::create_invite(&hub.db, Some(user_id), max_uses, expires_at).await?;
            reply(ServerMsg::InviteCreated { code })?;
        }
        ClientMsg::Leave => {
            if is_owner {
                return reply(err(
                    ErrorCode::Forbidden,
                    "o dono não pode sair do próprio servidor (apague o servidor)",
                ));
            }
            hub.remove_member(user_id, None).await?;
        }
        ClientMsg::Mute { user_id: target, minutes } => {
            if !is_owner {
                return reply(err(ErrorCode::Forbidden, "só o dono pode silenciar"));
            }
            if minutes > 7 * 24 * 60 {
                return reply(err(ErrorCode::InvalidInput, "silêncio de no máximo 7 dias"));
            }
            let Some(u) = db::user_by_id(&hub.db, target).await?.filter(|u| u.member) else {
                return reply(err(ErrorCode::NotFound, "membro não encontrado"));
            };
            if u.public_key == hub.owner {
                return reply(err(ErrorCode::Forbidden, "o dono não pode ser silenciado"));
            }
            let until = (minutes > 0).then(|| db::now_ms() + minutes as i64 * 60_000);
            db::set_muted(&hub.db, target, until).await?;
            // Silêncio "invisível": só os admins ficam sabendo (a pessoa não é avisada)
            let user = User {
                id: u.id,
                public_key: u.public_key,
                display_name: u.display_name,
                online: hub.is_online(target).await,
                is_owner: false,
                muted_until: until,
            };
            hub.broadcast_member(None, user, false).await;
        }
        ClientMsg::Kick { user_id: target } | ClientMsg::Ban { user_id: target, .. } => {
            let banning = matches!(msg, ClientMsg::Ban { .. });
            if !is_owner {
                return reply(err(ErrorCode::Forbidden, "só o dono pode expulsar ou banir"));
            }
            let Some(u) = db::user_by_id(&hub.db, target).await? else {
                return reply(err(ErrorCode::NotFound, "membro não encontrado"));
            };
            if u.public_key == hub.owner {
                return reply(err(ErrorCode::Forbidden, "o dono não pode ser expulso"));
            }
            let reason = match &msg {
                ClientMsg::Ban { reason: Some(r), .. } => {
                    let r: String = r.trim().chars().filter(|c| !c.is_control()).take(200).collect();
                    (!r.is_empty()).then_some(r)
                }
                _ => None,
            };
            if banning {
                db::ban(&hub.db, &u.public_key, Some(user_id), reason.as_deref()).await?;
            }
            if u.member || banning {
                hub.remove_member(target, Some(ServerMsg::Removed { banned: banning, reason })).await?;
            }
            info!(user = %u.display_name, "{}", if banning { "banido" } else { "expulso" });
        }
        ClientMsg::ListBans => {
            if !is_owner {
                return reply(err(ErrorCode::Forbidden, "só o dono vê os banidos"));
            }
            reply(ServerMsg::Bans(db::bans(&hub.db).await?))?;
        }
        ClientMsg::Unban { public_key } => {
            if !is_owner {
                return reply(err(ErrorCode::Forbidden, "só o dono pode desbanir"));
            }
            db::unban(&hub.db, &public_key).await?;
            reply(ServerMsg::Bans(db::bans(&hub.db).await?))?;
        }
        ClientMsg::JoinVoice { channel_id } => {
            if db::channel_kind(&hub.db, channel_id).await? != Some(ChannelKind::Voice) {
                return reply(err(ErrorCode::NotFound, "canal de voz não encontrado"));
            }
            let forced = hub.voice_forced.lock().await.contains(&user_id);
            let mut voice = hub.voice.lock().await;
            let (muted, deafened) = voice.get(&user_id).map(|m| (m.muted, m.deafened)).unwrap_or((false, false));
            voice.insert(user_id, VoiceMember { user_id, channel_id, muted, deafened, forced });
            drop(voice);
            hub.broadcast_voice().await;
        }
        ClientMsg::LeaveVoice => hub.leave_voice(user_id).await,
        ClientMsg::VoiceFlags { muted, deafened } => {
            let changed = match hub.voice.lock().await.get_mut(&user_id) {
                Some(m) if (m.muted, m.deafened) != (muted, deafened) => {
                    m.muted = muted;
                    m.deafened = deafened;
                    true
                }
                _ => false,
            };
            if changed {
                hub.broadcast_voice().await;
            }
        }
        ClientMsg::VoiceForceMute { user_id: target, muted } => {
            if !is_owner {
                return reply(err(ErrorCode::Forbidden, "só o dono pode mutar alguém na call"));
            }
            if target == user_id {
                return reply(err(ErrorCode::InvalidInput, "use o seu botão de microfone"));
            }
            if muted {
                hub.voice_forced.lock().await.insert(target);
            } else {
                hub.voice_forced.lock().await.remove(&target);
            }
            if let Some(m) = hub.voice.lock().await.get_mut(&target) {
                m.forced = muted;
            }
            hub.broadcast_voice().await;
        }
        ClientMsg::VoiceDisconnect { user_id: target } => {
            if !is_owner {
                return reply(err(ErrorCode::Forbidden, "só o dono pode tirar alguém da call"));
            }
            hub.leave_voice(target).await;
        }
        ClientMsg::Ping => reply(ServerMsg::Pong)?,
        ClientMsg::Hello { .. } | ClientMsg::Auth { .. } => {
            reply(err(ErrorCode::InvalidInput, "já autenticado"))?;
        }
    }
    Ok(())
}

/// Balde de fichas: `burst` comandos de uma vez, recarregando `per_sec` por segundo.
struct RateLimiter {
    tokens: f64,
    burst: f64,
    per_sec: f64,
    last: Instant,
}

impl RateLimiter {
    fn new(burst: f64, per_sec: f64) -> Self {
        Self { tokens: burst, burst, per_sec, last: Instant::now() }
    }
    fn allow(&mut self) -> bool {
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64() * self.per_sec).min(self.burst);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}
