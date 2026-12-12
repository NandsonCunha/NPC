//! Conexões dos clientes: handshake, comandos e distribuição de eventos.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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
    /// Vê mensagens ocultas e quem está silenciado (dono ou cargo com `perm::MUTE_MEMBERS`).
    is_admin: bool,
    tx: mpsc::UnboundedSender<ServerMsg>,
    conn: quinn::Connection,
    /// Tela que esta conexão está assistindo.
    watching: Option<i64>,
    video: Arc<VideoOut>,
}

/// Fila de vídeo de um espectador: se ele estiver lento, o host pula quadros
/// (e espera o próximo quadro completo) em vez de acumular atraso.
#[derive(Default)]
struct VideoOut {
    in_flight: AtomicUsize,
    need_key: AtomicBool,
}

/// Quadros a caminho de um espectador antes de começar a pular.
const MAX_VIDEO_IN_FLIGHT: usize = 4;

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

    /// Repassa um quadro da tela de `author` para quem está assistindo (no mesmo canal de voz).
    /// Como na voz, o host não decodifica nada.
    async fn relay_video(&self, author: i64, key: bool, h264: &[u8]) {
        // Só quem está no mesmo canal de voz
        let listeners: Vec<i64> = {
            let voice = self.voice.lock().await;
            let Some(me) = voice.get(&author).filter(|m| m.sharing) else { return };
            voice.values().filter(|m| m.channel_id == me.channel_id).map(|m| m.user_id).collect()
        };
        let packet = bytes::Bytes::from(video_packet::relayed(author, key, h264));
        for c in self.clients.lock().await.values() {
            if c.watching != Some(author) || !listeners.contains(&c.user_id) || c.user_id == author {
                continue;
            }
            let out = c.video.clone();
            if key {
                out.need_key.store(false, Ordering::Relaxed);
            } else if out.need_key.load(Ordering::Relaxed) {
                continue;
            }
            if out.in_flight.load(Ordering::Relaxed) >= MAX_VIDEO_IN_FLIGHT {
                // Lento: pula este e espera o próximo quadro completo
                out.need_key.store(true, Ordering::Relaxed);
                continue;
            }
            out.in_flight.fetch_add(1, Ordering::Relaxed);
            let (conn, packet) = (c.conn.clone(), packet.clone());
            tokio::spawn(async move {
                let sent = async {
                    let mut s = conn.open_uni().await?;
                    s.write_all(&packet).await?;
                    s.finish()?;
                    anyhow::Ok(())
                }
                .await;
                if sent.is_err() {
                    out.need_key.store(true, Ordering::Relaxed);
                }
                out.in_flight.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }

    /// Esta conexão passa a assistir a tela de `target` (ou para, com `None`).
    async fn watch(&self, conn_id: u64, user_id: i64, target: Option<i64>) -> Option<ServerMsg> {
        if let Some(t) = target {
            let voice = self.voice.lock().await;
            let ok = match (voice.get(&user_id), voice.get(&t)) {
                (Some(me), Some(them)) => me.channel_id == them.channel_id && them.sharing,
                _ => false,
            };
            if !ok {
                return Some(err(ErrorCode::NotFound, "essa pessoa não está compartilhando a tela na sua call"));
            }
        }
        {
            let mut clients = self.clients.lock().await;
            if let Some(c) = clients.get_mut(&conn_id) {
                c.watching = target;
                c.video.need_key.store(true, Ordering::Relaxed);
            }
            // Quem compartilha manda um quadro completo para o novo espectador começar
            if let Some(t) = target {
                for c in clients.values().filter(|c| c.user_id == t) {
                    let _ = c.tx.send(ServerMsg::KeyframeNeeded);
                }
            }
        }
        // Todo mundo da call vê quem está assistindo cada tela
        let changed = match self.voice.lock().await.get_mut(&user_id) {
            Some(m) if m.watching != target => {
                m.watching = target;
                true
            }
            _ => false,
        };
        if changed {
            self.broadcast_voice().await;
        }
        None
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
        let roles = db::member_roles(&self.db).await?;
        Ok(db::members(&self.db)
            .await?
            .into_iter()
            .map(|u| User {
                online: online.contains(&u.id),
                is_owner: u.public_key == self.owner,
                muted_until: if admin { u.muted_until.filter(|_| u.is_muted()) } else { None },
                roles: roles.iter().filter(|(uid, _)| *uid == u.id).map(|(_, r)| *r).collect(),
                id: u.id,
                public_key: u.public_key,
                display_name: u.display_name,
                avatar: u.avatar_id,
            })
            .collect())
    }

    /// Um membro (com o silêncio, visão de admin).
    async fn member(&self, user_id: i64) -> Result<Option<User>> {
        Ok(self.members(true).await?.into_iter().find(|u| u.id == user_id))
    }

    /// Quem está agindo: os dados dele, as permissões e o servidor.
    async fn actor(&self, user_id: i64) -> Result<(User, u32, ServerInfo)> {
        let (info, _) = db::server_info(&self.db).await?;
        let me = self.member(user_id).await?.ok_or_else(|| anyhow::anyhow!("membro sumiu"))?;
        let p = permissions_of(&me, &info);
        Ok((me, p, info))
    }

    /// Cargos mudaram: recalcula quem é "admin" (vê mensagens ocultas e silêncios).
    async fn refresh_admins(&self) -> Result<()> {
        let (info, _) = db::server_info(&self.db).await?;
        let members = self.members(true).await?;
        for c in self.clients.lock().await.values_mut() {
            if let Some(u) = members.iter().find(|u| u.id == c.user_id) {
                c.is_admin = permissions_of(u, &info) & perm::MUTE_MEMBERS != 0;
            }
        }
        Ok(())
    }

    async fn broadcast_server(&self) -> Result<()> {
        let (info, _) = db::server_info(&self.db).await?;
        self.broadcast(ServerMsg::ServerUpdated(Box::new(info))).await;
        Ok(())
    }

    /// Lista de canais para cada um (a última mensagem visível muda conforme a pessoa).
    async fn broadcast_channels(&self) -> Result<()> {
        let targets: Vec<(i64, bool, mpsc::UnboundedSender<ServerMsg>)> =
            self.clients.lock().await.values().map(|c| (c.user_id, c.is_admin, c.tx.clone())).collect();
        for (user, admin, tx) in targets {
            let _ = tx.send(ServerMsg::ChannelsUpdated(db::channels(&self.db, user, admin).await?));
        }
        Ok(())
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
        if db::server_info(&hub.db).await?.0.locked {
            return reject(
                &mut send,
                ErrorCode::InvalidInvite,
                "o servidor está trancado: ninguém novo pode entrar agora",
            )
            .await;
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
    let (server, _) = db::server_info(&hub.db).await?;
    let is_admin = match hub.member(user_id).await? {
        Some(u) => permissions_of(&u, &server) & perm::MUTE_MEMBERS != 0,
        None => is_owner,
    };
    hub.clients.lock().await.insert(
        conn_id,
        Client { user_id, is_admin, tx: tx.clone(), conn: conn.clone(), watching: None, video: Default::default() },
    );

    let members = hub.members(is_admin).await?;
    let me = members.iter().find(|m| m.id == user_id).cloned().expect("acabei de registrar");
    let welcome = Welcome {
        me: me.clone(),
        server,
        channels: db::channels(&hub.db, user_id, is_admin).await?,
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

    // Quadros da tela compartilhada: uma stream por quadro
    let video_task = {
        let (hub, conn) = (hub.clone(), conn.clone());
        tokio::spawn(async move {
            while let Ok(mut s) = conn.accept_uni().await {
                let Ok(d) = s.read_to_end(video_packet::MAX_FRAME).await else { continue };
                if let Some((key, h264)) = video_packet::parse_client(&d) {
                    hub.relay_video(user_id, key, h264).await;
                }
            }
        })
    };

    // Loop de leitura
    let mut limiter = RateLimiter::new(10.0, 5.0);
    // Imagens: 3 de uma vez, depois uma a cada 5 s (protege a internet e o disco do host)
    let mut image_limiter = RateLimiter::new(3.0, 0.2);
    let result = loop {
        let msg = match read_frame::<ClientMsg>(&mut recv).await {
            Ok(Some(m)) => m,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        };
        // Expulso/banido/saiu: a conexão ainda fecha em alguns ms, mas nada mais é aceito dela
        if !hub.clients.lock().await.contains_key(&conn_id) {
            break Ok(());
        }
        if !limiter.allow() {
            let _ = tx.send(err(ErrorCode::RateLimited, "calma! muitas mensagens em pouco tempo"));
            continue;
        }
        if matches!(msg, ClientMsg::SendImage { .. }) && !image_limiter.allow() {
            let _ = tx.send(err(ErrorCode::RateLimited, "calma! espere alguns segundos para mandar outra imagem"));
            continue;
        }
        // Assistir é por conexão (a mesma pessoa pode estar em dois PCs)
        if let ClientMsg::WatchShare { user_id: target } = msg {
            if let Some(e) = hub.watch(conn_id, user_id, target).await {
                let _ = tx.send(e);
            }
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
    video_task.abort();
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

/// Confere se `actor` pode fazer `what` com `target`. `Ok(Err(msg))` = recusado (a mensagem de erro).
async fn check_moderation(
    hub: &Hub,
    actor: i64,
    target: i64,
    need: u32,
    what: &str,
) -> Result<std::result::Result<(), ServerMsg>> {
    let (me, p, info) = hub.actor(actor).await?;
    if p & need == 0 {
        return Ok(Err(err(ErrorCode::Forbidden, format!("você não tem permissão para {what}"))));
    }
    let Some(t) = hub.member(target).await? else {
        return Ok(Err(err(ErrorCode::NotFound, "membro não encontrado")));
    };
    if !can_moderate(&me, &t, &info) {
        let why = if t.is_owner {
            "ninguém pode fazer isso com o dono"
        } else {
            "só o dono pode fazer isso com a moderação"
        };
        return Ok(Err(err(ErrorCode::Forbidden, why)));
    }
    Ok(Ok(()))
}

/// Nome de canal: texto vira minúsculo com hífens ("Jogos Hoje" → "jogos-hoje"); voz fica como escrito.
fn clean_channel_name(name: &str, kind: ChannelKind) -> String {
    let n = clean_name(name);
    if kind == ChannelKind::Voice {
        return n;
    }
    let slug: String = n
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if slug.is_empty() { "canal".into() } else { slug }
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
            let m = db::insert_message(&hub.db, channel_id, user_id, &content, hidden, None).await?;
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
            // Mensagem com imagem pode ficar sem texto
            let content = if old.image.is_some() && content.trim().is_empty() {
                Some(String::new())
            } else {
                clean_content(&content)
            };
            let Some(content) = content else {
                return reply(err(
                    ErrorCode::InvalidInput,
                    format!("a mensagem precisa ter de 1 a {MAX_MESSAGE_CHARS} caracteres"),
                ));
            };
            // Silenciado: a edição também fica oculta. Para quem não vê ocultas, a mensagem
            // some (como se fosse apagada); o autor não é avisado, como no resto do silêncio.
            let muted = db::user_by_id(&hub.db, user_id).await?.is_some_and(|u| u.is_muted());
            if let Some(m) = db::edit_message(&hub.db, message_id, &content, muted).await? {
                let became_hidden = m.hidden && !old.hidden;
                let (channel_id, author) = (m.channel_id, m.author_id);
                for c in hub.clients.lock().await.values() {
                    if !m.hidden || c.is_admin || c.user_id == author {
                        let _ = c.tx.send(ServerMsg::MessageEdited(m.clone()));
                    } else if became_hidden {
                        let _ = c.tx.send(ServerMsg::MessageDeleted { channel_id, message_id });
                    }
                }
            }
        }
        ClientMsg::DeleteMessage { message_id } => {
            let Some(old) = db::message(&hub.db, message_id).await? else {
                return reply(err(ErrorCode::NotFound, "mensagem não encontrada"));
            };
            if old.author_id != user_id && hub.actor(user_id).await?.1 & perm::MANAGE_MESSAGES == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode apagar mensagens de outras pessoas"));
            }
            if old.content.is_some() {
                db::delete_message(&hub.db, message_id).await?;
                // Mensagem oculta: quem nunca a viu também não fica sabendo que foi apagada
                let deleted = ServerMsg::MessageDeleted { channel_id: old.channel_id, message_id };
                hub.broadcast_visible(deleted, old.hidden, old.author_id).await;
            }
        }
        ClientMsg::FetchHistory { channel_id, before, limit } => {
            if db::channel_kind(&hub.db, channel_id).await?.is_none() {
                return reply(err(ErrorCode::NotFound, "canal não encontrado"));
            }
            let limit = limit.clamp(1, MAX_HISTORY_PAGE);
            let admin = hub.actor(user_id).await?.1 & perm::MUTE_MEMBERS != 0;
            let (messages, has_more) = db::history(&hub.db, channel_id, before, limit, user_id, admin).await?;
            reply(ServerMsg::History { channel_id, messages, has_more })?;
        }
        ClientMsg::MarkRead { channel_id, message_id } => {
            if db::channel_kind(&hub.db, channel_id).await?.is_some() {
                db::mark_read(&hub.db, user_id, channel_id, message_id).await?;
            }
        }
        ClientMsg::CreateInvite { max_uses, expires_in_hours } => {
            let (_, p, info) = hub.actor(user_id).await?;
            if p & perm::INVITE == 0 {
                return reply(err(ErrorCode::Forbidden, "você não tem permissão para convidar"));
            }
            if info.locked {
                return reply(err(ErrorCode::Forbidden, "o servidor está trancado: destranque para convidar"));
            }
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
            if minutes > 7 * 24 * 60 {
                return reply(err(ErrorCode::InvalidInput, "silêncio de no máximo 7 dias"));
            }
            if let Err(e) = check_moderation(hub, user_id, target, perm::MUTE_MEMBERS, "silenciar").await? {
                return reply(e);
            }
            let until = (minutes > 0).then(|| db::now_ms() + minutes as i64 * 60_000);
            db::set_muted(&hub.db, target, until).await?;
            // Silêncio "invisível": só os admins ficam sabendo (a pessoa não é avisada)
            if let Some(mut user) = hub.member(target).await? {
                user.muted_until = until;
                hub.broadcast_member(None, user, false).await;
            }
        }
        ClientMsg::Kick { user_id: target } | ClientMsg::Ban { user_id: target, .. } => {
            let banning = matches!(msg, ClientMsg::Ban { .. });
            let (need, what) = if banning { (perm::BAN, "banir") } else { (perm::KICK, "expulsar") };
            if let Err(e) = check_moderation(hub, user_id, target, need, what).await? {
                return reply(e);
            }
            let Some(u) = db::user_by_id(&hub.db, target).await? else {
                return reply(err(ErrorCode::NotFound, "membro não encontrado"));
            };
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
            if hub.actor(user_id).await?.1 & perm::BAN == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode ver os banidos"));
            }
            reply(ServerMsg::Bans(db::bans(&hub.db).await?))?;
        }
        ClientMsg::Unban { public_key } => {
            if hub.actor(user_id).await?.1 & perm::BAN == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode desbanir"));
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
            // Trocar de canal para o compartilhamento de tela
            voice.insert(
                user_id,
                VoiceMember { user_id, channel_id, muted, deafened, forced, sharing: false, watching: None },
            );
            drop(voice);
            hub.broadcast_voice().await;
        }
        ClientMsg::LeaveVoice => hub.leave_voice(user_id).await,
        ClientMsg::StartShare | ClientMsg::StopShare => {
            let start = matches!(msg, ClientMsg::StartShare);
            let mut voice = hub.voice.lock().await;
            let Some(ch) = voice.get(&user_id).map(|m| m.channel_id) else {
                return reply(err(ErrorCode::InvalidInput, "entre numa call para compartilhar a tela"));
            };
            let others = voice.values().filter(|m| m.channel_id == ch && m.sharing && m.user_id != user_id).count();
            if start && others >= MAX_SHARES_PER_CHANNEL {
                return reply(err(
                    ErrorCode::InvalidInput,
                    format!("já tem {MAX_SHARES_PER_CHANNEL} telas compartilhadas nesta call"),
                ));
            }
            let m = voice.get_mut(&user_id).expect("acabei de ver");
            if m.sharing == start {
                return Ok(());
            }
            m.sharing = start;
            drop(voice);
            hub.broadcast_voice().await;
        }
        ClientMsg::WatchShare { .. } => {} // tratado no loop da conexão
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
            if target == user_id {
                return reply(err(ErrorCode::InvalidInput, "use o seu botão de microfone"));
            }
            if let Err(e) = check_moderation(hub, user_id, target, perm::VOICE_MODERATE, "mutar na call").await? {
                return reply(e);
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
            if let Err(e) = check_moderation(hub, user_id, target, perm::VOICE_MODERATE, "tirar da call").await? {
                return reply(e);
            }
            hub.leave_voice(target).await;
        }
        ClientMsg::UpdateServer { name, description, locked, everyone_can_invite, retention_days } => {
            if hub.actor(user_id).await?.1 & perm::MANAGE_SERVER == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode mudar as configurações do servidor"));
            }
            let name = clean_name(&name);
            let description: String =
                description.trim().chars().filter(|c| !c.is_control()).take(MAX_DESCRIPTION_CHARS).collect();
            if retention_days.is_some_and(|d| !(1..=3650).contains(&d)) {
                return reply(err(ErrorCode::InvalidInput, "tempo de guardar mensagens inválido"));
            }
            db::update_server(&hub.db, &name, &description, locked, everyone_can_invite, retention_days).await?;
            let removed = db::apply_retention(&hub.db).await?;
            hub.broadcast_server().await?;
            if removed > 0 {
                info!("{removed} mensagens antigas apagadas (tempo de guardar mudou)");
                hub.broadcast_channels().await?;
            }
        }
        ClientMsg::SetServerIcon { png } => {
            if hub.actor(user_id).await?.1 & perm::MANAGE_SERVER == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode mudar o ícone"));
            }
            if let Some(p) = &png
                && (p.len() > MAX_ICON_BYTES || !p.starts_with(b"\x89PNG\r\n\x1a\n"))
            {
                return reply(err(ErrorCode::InvalidInput, "o ícone precisa ser um PNG de até 64 KB"));
            }
            db::set_icon(&hub.db, png.as_deref()).await?;
            hub.broadcast_server().await?;
        }
        ClientMsg::CreateChannel { name, kind } => {
            if hub.actor(user_id).await?.1 & perm::MANAGE_CHANNELS == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode mexer nos canais"));
            }
            if db::count_channels(&hub.db, None).await? >= MAX_CHANNELS as i64 {
                return reply(err(ErrorCode::InvalidInput, format!("no máximo {MAX_CHANNELS} canais")));
            }
            db::create_channel(&hub.db, &clean_channel_name(&name, kind), kind).await?;
            hub.broadcast_channels().await?;
        }
        ClientMsg::RenameChannel { channel_id, name } => {
            if hub.actor(user_id).await?.1 & perm::MANAGE_CHANNELS == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode mexer nos canais"));
            }
            let Some(kind) = db::channel_kind(&hub.db, channel_id).await? else {
                return reply(err(ErrorCode::NotFound, "canal não encontrado"));
            };
            db::rename_channel(&hub.db, channel_id, &clean_channel_name(&name, kind)).await?;
            hub.broadcast_channels().await?;
        }
        ClientMsg::DeleteChannel { channel_id } => {
            if hub.actor(user_id).await?.1 & perm::MANAGE_CHANNELS == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode mexer nos canais"));
            }
            let Some(kind) = db::channel_kind(&hub.db, channel_id).await? else {
                return reply(err(ErrorCode::NotFound, "canal não encontrado"));
            };
            if kind == ChannelKind::Text && db::count_channels(&hub.db, Some(ChannelKind::Text)).await? <= 1 {
                return reply(err(ErrorCode::InvalidInput, "o servidor precisa de pelo menos um canal de texto"));
            }
            db::delete_channel(&hub.db, channel_id).await?;
            // Quem estava na call desse canal sai dela
            let before = hub.voice.lock().await.len();
            hub.voice.lock().await.retain(|_, m| m.channel_id != channel_id);
            if hub.voice.lock().await.len() != before {
                hub.broadcast_voice().await;
            }
            hub.broadcast_channels().await?;
        }
        ClientMsg::ReorderChannels { ids } => {
            if hub.actor(user_id).await?.1 & perm::MANAGE_CHANNELS == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode mexer nos canais"));
            }
            if ids.len() > MAX_CHANNELS * 2 {
                return reply(err(ErrorCode::InvalidInput, "lista grande demais"));
            }
            db::reorder_channels(&hub.db, &ids).await?;
            hub.broadcast_channels().await?;
        }
        ClientMsg::CreateRole { name, color, permissions } => {
            if !is_owner {
                return reply(err(ErrorCode::Forbidden, "só o dono mexe nos cargos"));
            }
            if db::roles(&hub.db).await?.len() >= MAX_ROLES {
                return reply(err(ErrorCode::InvalidInput, format!("no máximo {MAX_ROLES} cargos")));
            }
            db::create_role(&hub.db, &clean_name(&name), color & 0xFF_FFFF, permissions & perm::ALL).await?;
            hub.broadcast_server().await?;
        }
        ClientMsg::UpdateRole { role_id, name, color, permissions } => {
            if !is_owner {
                return reply(err(ErrorCode::Forbidden, "só o dono mexe nos cargos"));
            }
            if !db::update_role(&hub.db, role_id, &clean_name(&name), color & 0xFF_FFFF, permissions & perm::ALL)
                .await?
            {
                return reply(err(ErrorCode::NotFound, "cargo não encontrado"));
            }
            hub.refresh_admins().await?;
            hub.broadcast_server().await?;
        }
        ClientMsg::DeleteRole { role_id } => {
            if !is_owner {
                return reply(err(ErrorCode::Forbidden, "só o dono mexe nos cargos"));
            }
            db::delete_role(&hub.db, role_id).await?;
            hub.refresh_admins().await?;
            hub.broadcast_server().await?;
            // Os membros perderam o cargo: manda todo mundo de novo
            for u in hub.members(true).await? {
                hub.broadcast_member(None, u, false).await;
            }
        }
        ClientMsg::SetMemberRoles { user_id: target, roles } => {
            if !is_owner {
                return reply(err(ErrorCode::Forbidden, "só o dono dá cargos"));
            }
            if hub.member(target).await?.is_none() {
                return reply(err(ErrorCode::NotFound, "membro não encontrado"));
            }
            db::set_member_roles(&hub.db, target, &roles).await?;
            hub.refresh_admins().await?;
            if let Some(u) = hub.member(target).await? {
                hub.broadcast_member(None, u, false).await;
            }
        }
        ClientMsg::ListInvites => {
            if hub.actor(user_id).await?.1 & perm::MANAGE_SERVER == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode ver os convites"));
            }
            reply(ServerMsg::Invites(db::active_invites(&hub.db).await?))?;
        }
        ClientMsg::RevokeInvite { code } => {
            if hub.actor(user_id).await?.1 & perm::MANAGE_SERVER == 0 {
                return reply(err(ErrorCode::Forbidden, "você não pode cancelar convites"));
            }
            db::revoke_invite(&hub.db, &code).await?;
            reply(ServerMsg::Invites(db::active_invites(&hub.db).await?))?;
        }
        ClientMsg::Ping => reply(ServerMsg::Pong)?,
        ClientMsg::SetAvatar { png } => {
            if let Some(p) = &png
                && (p.len() > MAX_AVATAR_BYTES || !p.starts_with(b"\x89PNG\r\n\x1a\n"))
            {
                return reply(err(ErrorCode::InvalidInput, "a foto precisa ser um PNG de até 48 KB"));
            }
            db::set_avatar(&hub.db, user_id, png.as_deref()).await?;
            if let Some(u) = hub.member(user_id).await? {
                hub.broadcast_member(None, u, false).await;
            }
        }
        ClientMsg::SendImage { channel_id, content, jpeg, width, height } => {
            if db::channel_kind(&hub.db, channel_id).await? != Some(ChannelKind::Text) {
                return reply(err(ErrorCode::NotFound, "canal de texto não encontrado"));
            }
            // Só confere o básico: o app de quem envia já comprimiu (o host não abre a imagem)
            if jpeg.len() > MAX_IMAGE_BYTES
                || !jpeg.starts_with(&[0xFF, 0xD8, 0xFF])
                || width == 0
                || height == 0
                || width > MAX_IMAGE_SIDE
                || height > MAX_IMAGE_SIDE
            {
                return reply(err(ErrorCode::InvalidInput, "imagem inválida ou grande demais"));
            }
            let content = if content.trim().is_empty() { Some(String::new()) } else { clean_content(&content) };
            let Some(content) = content else {
                return reply(err(
                    ErrorCode::InvalidInput,
                    format!("o texto pode ter até {MAX_MESSAGE_CHARS} caracteres"),
                ));
            };
            let id = image_id(&jpeg);
            db::store_image(&hub.db, &id, &jpeg).await?;
            let hidden = db::user_by_id(&hub.db, user_id).await?.is_some_and(|u| u.is_muted());
            let image = Some(ImageRef { id, width, height });
            let m = db::insert_message(&hub.db, channel_id, user_id, &content, hidden, image).await?;
            db::mark_read(&hub.db, user_id, channel_id, m.id).await?;
            hub.broadcast_visible(ServerMsg::MessageCreated(m), hidden, user_id).await;
        }
        ClientMsg::FetchImages { mut ids } => {
            ids.sort_unstable();
            ids.dedup();
            ids.truncate(MAX_IMAGE_FETCH);
            for id in ids {
                reply(ServerMsg::Image { id, jpeg: db::image(&hub.db, &id).await? })?;
            }
        }
        ClientMsg::FetchAvatars { mut user_ids } => {
            user_ids.sort_unstable();
            user_ids.dedup();
            user_ids.truncate(MAX_AVATAR_FETCH);
            for id in user_ids {
                // Só de quem é membro (não serve para baixar dados de quem saiu)
                if hub.member(id).await?.is_some() {
                    reply(ServerMsg::Avatar { user_id: id, png: db::avatar(&hub.db, id).await? })?;
                }
            }
        }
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
