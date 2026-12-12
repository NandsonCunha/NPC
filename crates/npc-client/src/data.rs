//! O que o app sabe sobre cada servidor (sem nada de interface).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use npc_common::Invite;
use npc_common::identity::{data_dir, write_private};
use npc_common::protocol::{
    Channel, ChannelKind, ClientMsg, Message, ServerInfo, ServerMsg, User, VoiceMember, Welcome,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

use crate::net::NetEvent;

#[derive(Debug, Clone, PartialEq)]
pub enum ConnStatus {
    Connecting,
    Online,
    Offline(String),
    /// Erro permanente: não tenta mais (banido, convite inválido...).
    Failed(String),
}

impl ConnStatus {
    pub fn key(&self) -> &'static str {
        match self {
            ConnStatus::Connecting => "connecting",
            ConnStatus::Online => "online",
            ConnStatus::Offline(_) => "offline",
            ConnStatus::Failed(_) => "failed",
        }
    }
    pub fn detail(&self) -> &str {
        match self {
            ConnStatus::Offline(s) | ConnStatus::Failed(s) => s,
            _ => "",
        }
    }
}

/// O que a interface precisa redesenhar depois de um evento.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Changed {
    pub server: bool,
    pub channels: bool,
    pub members: bool,
    /// Mensagens deste canal mudaram.
    pub messages: Option<i64>,
}

impl Changed {
    fn all() -> Self {
        Self { server: true, channels: true, members: true, messages: None }
    }
}

pub struct ServerConn {
    /// Id local (só existe neste app).
    pub id: u64,
    pub invite: Invite,
    pub name: String,
    pub description: String,
    /// Configurações (ícone, cargos, trancado...). `name`/`description` acompanham.
    pub info: ServerInfo,
    pub status: ConnStatus,
    pub me: Option<User>,
    pub channels: Vec<Channel>,
    pub members: Vec<User>,
    /// Mensagens por canal, em ordem de id (sem as apagadas).
    pub messages: HashMap<i64, Vec<Message>>,
    pub has_more: HashMap<i64, bool>,
    /// Última mensagem lida por canal.
    pub read: HashMap<i64, i64>,
    pub current_channel: Option<i64>,
    /// Canal para a tarefa de rede. `None` = modo demonstração ou desconectado.
    pub tx: Option<UnboundedSender<ClientMsg>>,
    /// Ainda entrando pela primeira vez (convite), não está salvo na lista.
    pub joining: bool,
    /// Pasta do host, se este servidor roda dentro deste app ("Criar servidor").
    pub hosted: Option<PathBuf>,
    /// Quem está em canais de voz agora.
    pub voice: Vec<VoiceMember>,
    /// Silenciado por mim (só neste app).
    pub muted: bool,
    /// Canal de voz da conexão (pacotes de áudio).
    pub voice_link: Option<crate::net::VoiceLink>,
    /// Mudou desde o último salvamento do cache.
    pub dirty: bool,
    /// Canais cujo histórico ainda é do cache: o primeiro `History` depois de conectar substitui.
    stale: HashSet<i64>,
    /// Fotos de perfil já pedidas nesta conexão (para não pedir de novo).
    avatars_requested: HashSet<[u8; 8]>,
    /// Imagens do chat já pedidas nesta conexão. Mutex porque é pedido ao desenhar (`&self`).
    images_requested: std::sync::Mutex<HashSet<[u8; 8]>>,
    /// Imagens que o host já apagou (limite de espaço).
    pub images_gone: HashSet<[u8; 8]>,
}

impl ServerConn {
    pub fn new(id: u64, invite: Invite, name: String) -> Self {
        Self {
            id,
            invite,
            name,
            description: String::new(),
            info: ServerInfo::default(),
            muted: false,
            status: ConnStatus::Connecting,
            me: None,
            channels: vec![],
            members: vec![],
            messages: HashMap::new(),
            has_more: HashMap::new(),
            read: HashMap::new(),
            current_channel: None,
            tx: None,
            joining: false,
            hosted: None,
            voice: vec![],
            voice_link: None,
            dirty: false,
            stale: HashSet::new(),
            avatars_requested: HashSet::new(),
            images_requested: Default::default(),
            images_gone: HashSet::new(),
        }
    }

    /// Pede ao host as imagens que ainda não estão neste PC (uma vez por conexão).
    pub fn request_images(&self, ids: &[[u8; 8]]) {
        let mut asked = self.images_requested.lock().unwrap();
        let ids: Vec<[u8; 8]> = ids
            .iter()
            .filter(|id| !self.images_gone.contains(*id) && !crate::images::has(id) && asked.insert(**id))
            .copied()
            .collect();
        for chunk in ids.chunks(npc_common::protocol::MAX_IMAGE_FETCH) {
            if !self.send(ClientMsg::FetchImages { ids: chunk.to_vec() }) {
                // Offline: pede de novo depois
                for id in chunk {
                    asked.remove(id);
                }
            }
        }
    }

    /// A mensagem me menciona?
    pub fn mentions_me(&self, m: &Message) -> bool {
        self.me.as_ref().is_some_and(|me| {
            m.author_id != me.id && m.content.as_deref().is_some_and(|c| crate::mentions::mentions(c, me.id))
        })
    }

    /// Tem menção a mim ainda não lida neste canal?
    pub fn mentioned(&self, channel: i64) -> bool {
        let read = self.read.get(&channel).copied().unwrap_or(0);
        self.messages.get(&channel).is_some_and(|v| v.iter().any(|m| m.id > read && self.mentions_me(m)))
    }

    pub fn any_mentioned(&self) -> bool {
        self.channels.iter().filter(|c| c.kind == ChannelKind::Text).any(|c| self.mentioned(c.id))
    }

    /// Pede ao host as fotos de perfil que ainda não estão neste PC.
    fn fetch_missing_avatars(&mut self) {
        let mut ids = vec![];
        for m in &self.members {
            if let Some(a) = m.avatar
                && !crate::avatars::has(&a)
                && self.avatars_requested.insert(a)
            {
                ids.push(m.id);
            }
        }
        for chunk in ids.chunks(npc_common::protocol::MAX_AVATAR_FETCH) {
            self.send(ClientMsg::FetchAvatars { user_ids: chunk.to_vec() });
        }
    }

    /// O host tem uma foto minha diferente da deste PC: manda a daqui (este PC manda).
    fn sync_my_avatar(&self) {
        let Some(me) = &self.me else { return };
        let mine = crate::avatars::mine();
        if me.avatar != mine.as_deref().map(npc_common::protocol::avatar_id) {
            self.send(ClientMsg::SetAvatar { png: mine });
        }
    }

    /// Sou o dono deste servidor?
    pub fn i_am_owner(&self) -> bool {
        self.me.as_ref().is_some_and(|u| u.is_owner)
    }

    /// Minhas permissões neste servidor (`perm::*`).
    pub fn my_perms(&self) -> u32 {
        let Some(me) = &self.me else { return 0 };
        // Os meus cargos podem ter mudado: a lista de membros tem a versão mais nova
        let me = self.members.iter().find(|m| m.id == me.id).unwrap_or(me);
        npc_common::protocol::permissions_of(me, &self.info)
    }

    pub fn can(&self, p: u32) -> bool {
        self.my_perms() & p != 0
    }

    /// Posso moderar esta pessoa (silenciar, expulsar, banir, mutar na call), com `need`?
    pub fn can_moderate(&self, target: i64, need: u32) -> bool {
        let (Some(me), Some(t)) = (self.me.as_ref(), self.member(target)) else { return false };
        let me = self.members.iter().find(|m| m.id == me.id).unwrap_or(me);
        self.can(need) && npc_common::protocol::can_moderate(me, t, &self.info)
    }

    pub fn online(&self) -> bool {
        self.status == ConnStatus::Online
    }

    /// Envia um comando ao host. `false` se estiver offline.
    pub fn send(&self, msg: ClientMsg) -> bool {
        self.online() && self.tx.as_ref().is_some_and(|tx| tx.send(msg).is_ok())
    }

    pub fn member(&self, id: i64) -> Option<&User> {
        self.members.iter().find(|m| m.id == id)
    }

    pub fn first_text_channel(&self) -> Option<i64> {
        self.channels.iter().find(|c| c.kind == ChannelKind::Text).map(|c| c.id)
    }

    /// Mensagens de outras pessoas, ainda não lidas, num canal.
    pub fn unread(&self, channel: i64) -> i32 {
        let read = self.read.get(&channel).copied().unwrap_or(0);
        let me = self.me.as_ref().map(|u| u.id);
        let loaded = self
            .messages
            .get(&channel)
            .map(|v| v.iter().filter(|m| m.id > read && Some(m.author_id) != me).count())
            .unwrap_or(0) as i32;
        // Tem mensagem nova que ainda não carregou? Mostra pelo menos 1.
        let last = self.channels.iter().find(|c| c.id == channel).map(|c| c.last_message_id).unwrap_or(0);
        if loaded == 0
            && last > read
            && self.messages.get(&channel).is_none_or(|v| v.last().is_none_or(|m| m.id < last))
        {
            return 1;
        }
        loaded
    }

    pub fn any_unread(&self) -> bool {
        self.channels.iter().filter(|c| c.kind == ChannelKind::Text).any(|c| self.unread(c.id) > 0)
    }

    /// Marca o canal como lido até a última mensagem e avisa o host.
    pub fn mark_read(&mut self, channel: i64) -> bool {
        let Some(last) = self.messages.get(&channel).and_then(|v| v.last()).map(|m| m.id) else { return false };
        if self.read.get(&channel).copied().unwrap_or(0) >= last {
            return false;
        }
        self.read.insert(channel, last);
        self.send(ClientMsg::MarkRead { channel_id: channel, message_id: last });
        true
    }

    fn apply_welcome(&mut self, w: Welcome) {
        self.name = w.server.name.clone();
        self.description = w.server.description.clone();
        self.info = w.server;
        self.me = Some(w.me);
        self.channels = w.channels;
        self.members = w.members;
        self.read = w.read_states.into_iter().map(|r| (r.channel_id, r.last_read_message_id)).collect();
        self.voice = w.voice;
        self.status = ConnStatus::Online;
        if self.current_channel.is_none_or(|c| !self.channels.iter().any(|x| x.id == c)) {
            self.current_channel = self.first_text_channel();
        }
    }

    fn insert_message(&mut self, m: Message) {
        if let Some(c) = self.channels.iter_mut().find(|c| c.id == m.channel_id) {
            c.last_message_id = c.last_message_id.max(m.id);
        }
        let list = self.messages.entry(m.channel_id).or_default();
        if m.content.is_none() {
            list.retain(|x| x.id != m.id);
            return;
        }
        match list.binary_search_by_key(&m.id, |x| x.id) {
            Ok(i) => list[i] = m,
            Err(i) => list.insert(i, m),
        }
    }

    /// Aplica um evento da rede. Devolve o que mudou.
    pub fn apply(&mut self, ev: NetEvent) -> Changed {
        match ev {
            NetEvent::Connecting => {
                // Tentando de novo depois de cair: continua mostrando "sem conexão" (com o motivo)
                // em vez de piscar "conectando" a cada tentativa.
                if !matches!(self.status, ConnStatus::Offline(_)) {
                    self.status = ConnStatus::Connecting;
                }
                Changed { server: true, ..Default::default() }
            }
            NetEvent::Welcome(w) => {
                self.joining = false;
                // O histórico vem de novo logo depois. Até lá, mostra o que já tinha (cache);
                // cada canal é substituído quando o histórico dele chegar, para não ficar buraco.
                self.apply_welcome(*w);
                self.messages.retain(|ch, _| self.channels.iter().any(|c| c.id == *ch));
                self.stale = self.channels.iter().filter(|c| c.kind == ChannelKind::Text).map(|c| c.id).collect();
                self.dirty = true;
                self.avatars_requested.clear();
                self.images_requested.lock().unwrap().clear();
                self.fetch_missing_avatars();
                self.sync_my_avatar();
                Changed::all()
            }
            NetEvent::Disconnected(reason) => {
                self.status = ConnStatus::Offline(reason);
                for m in &mut self.members {
                    m.online = false;
                }
                self.voice.clear();
                Changed { server: true, members: true, ..Default::default() }
            }
            NetEvent::JoinFailed(reason) | NetEvent::Fatal(reason) => {
                self.status = ConnStatus::Failed(reason);
                self.tx = None;
                Changed { server: true, ..Default::default() }
            }
            NetEvent::Msg(msg) => self.apply_msg(msg),
            NetEvent::ImageReady(_) => Changed { messages: self.current_channel, ..Default::default() },
        }
    }

    fn apply_msg(&mut self, msg: ServerMsg) -> Changed {
        if matches!(
            msg,
            ServerMsg::MessageCreated(_)
                | ServerMsg::MessageEdited(_)
                | ServerMsg::MessageDeleted { .. }
                | ServerMsg::History { .. }
                | ServerMsg::MemberJoined(_)
                | ServerMsg::MemberUpdated(_)
        ) {
            self.dirty = true;
        }
        match msg {
            ServerMsg::MessageCreated(m) | ServerMsg::MessageEdited(m) => {
                let ch = m.channel_id;
                // Mensagem minha conta como lida
                if self.me.as_ref().is_some_and(|me| me.id == m.author_id) {
                    let r = self.read.entry(ch).or_insert(0);
                    *r = (*r).max(m.id);
                }
                self.insert_message(m);
                Changed { server: true, channels: true, messages: Some(ch), ..Default::default() }
            }
            ServerMsg::MessageDeleted { channel_id, message_id } => {
                if let Some(v) = self.messages.get_mut(&channel_id) {
                    // A imagem da mensagem apagada sai deste PC também
                    if let Some(img) = v.iter().find(|m| m.id == message_id).and_then(|m| m.image) {
                        crate::images::forget(&img.id);
                    }
                    v.retain(|m| m.id != message_id);
                }
                Changed { server: true, channels: true, messages: Some(channel_id), ..Default::default() }
            }
            ServerMsg::History { channel_id, messages, has_more } => {
                if self.stale.remove(&channel_id) {
                    self.messages.remove(&channel_id);
                }
                for m in messages {
                    self.insert_message(m);
                }
                self.has_more.insert(channel_id, has_more);
                Changed { server: true, channels: true, messages: Some(channel_id), ..Default::default() }
            }
            ServerMsg::MemberJoined(u) | ServerMsg::MemberUpdated(u) => {
                match self.members.iter_mut().find(|m| m.id == u.id) {
                    Some(m) => *m = u,
                    None => self.members.push(u),
                }
                self.fetch_missing_avatars();
                // Nome ou foto mudou: as mensagens mostram o novo
                Changed { members: true, messages: self.current_channel, ..Default::default() }
            }
            ServerMsg::Avatar { png: Some(png), .. } => {
                if let Err(e) = crate::avatars::store(&png) {
                    crate::errlog::note(format!("Foto de perfil recebida inválida: {e:#}"));
                }
                Changed { members: true, messages: self.current_channel, ..Default::default() }
            }
            ServerMsg::Avatar { png: None, .. } => Changed::default(),
            ServerMsg::Image { id, jpeg: None } => {
                self.images_gone.insert(id);
                Changed { messages: self.current_channel, ..Default::default() }
            }
            // Com os bytes, a tarefa de rede guarda e avisa com `NetEvent::ImageReady`
            ServerMsg::Image { jpeg: Some(_), .. } => Changed::default(),
            ServerMsg::VoiceStates(list) => {
                self.voice = list;
                Changed { channels: true, members: true, ..Default::default() }
            }
            ServerMsg::ServerUpdated(info) => {
                self.name = info.name.clone();
                self.description = info.description.clone();
                self.info = *info;
                self.dirty = true;
                Changed::all()
            }
            ServerMsg::ChannelsUpdated(list) => {
                // Mensagens já carregadas continuam; as de canais apagados somem
                for c in &list {
                    if let Some(old) = self.channels.iter().find(|o| o.id == c.id)
                        && c.last_message_id < old.last_message_id
                    {
                        // Mensagens antigas apagadas pelo tempo de guardar: recarrega
                        self.messages.remove(&c.id);
                    }
                }
                self.channels = list;
                self.messages.retain(|ch, _| self.channels.iter().any(|c| c.id == *ch));
                if self.current_channel.is_none_or(|c| !self.channels.iter().any(|x| x.id == c)) {
                    self.current_channel = self.first_text_channel();
                }
                self.dirty = true;
                Changed::all()
            }
            ServerMsg::MemberRemoved { user_id } => {
                self.members.retain(|m| m.id != user_id);
                Changed { server: true, members: true, messages: self.current_channel, ..Default::default() }
            }
            ServerMsg::Removed { .. } => {
                if let Some(why) = crate::net::removed_reason(&msg) {
                    self.status = ConnStatus::Failed(why);
                }
                self.tx = None;
                Changed { server: true, ..Default::default() }
            }
            ServerMsg::Presence { user_id, online } => {
                if let Some(m) = self.members.iter_mut().find(|m| m.id == user_id) {
                    m.online = online;
                }
                Changed { server: true, members: true, ..Default::default() }
            }
            // Erros de comando (ex.: mensagem longa demais) são mostrados pela interface
            ServerMsg::Error { .. }
            | ServerMsg::InviteCreated { .. }
            | ServerMsg::Bans(_)
            | ServerMsg::Invites(_)
            | ServerMsg::KeyframeNeeded
            | ServerMsg::Pong
            | ServerMsg::Challenge { .. }
            | ServerMsg::Welcome(_) => Changed::default(),
        }
    }
}

/// Todos os servidores do app.
#[derive(Default)]
pub struct AppData {
    pub servers: Vec<ServerConn>,
    next_id: u64,
}

impl AppData {
    pub fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
    pub fn index_of(&self, id: u64) -> Option<usize> {
        self.servers.iter().position(|s| s.id == id)
    }
    pub fn get_mut(&mut self, id: u64) -> Option<&mut ServerConn> {
        self.servers.iter_mut().find(|s| s.id == id)
    }
    /// Já existe um servidor com o mesmo host (mesmo fingerprint)?
    pub fn find_by_fingerprint(&self, fp: &[u8; 32]) -> Option<usize> {
        self.servers.iter().position(|s| &s.invite.fingerprint == fp)
    }
}

// ---------- Lista de servidores salva em disco ----------

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SavedServer {
    pub invite: String,
    pub name: String,
    /// Pasta do host, se o servidor roda neste app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_dir: Option<PathBuf>,
    /// Silenciado: sem bolinha de "não lido" (e, quando existirem, sem notificações).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
}

/// Um arquivo por conta: `servers-<usuário>.json`.
pub fn servers_path(username: &str) -> PathBuf {
    data_dir().join(format!("servers-{username}.json"))
}

/// Volume de cada pessoa na call, só para mim (por chave pública, vale em todo servidor).
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
pub struct VoicePrefs {
    /// 1.0 = normal; ausente = 1.0.
    pub volumes: HashMap<String, f32>,
    /// Silenciadas só para mim.
    pub muted: HashSet<String>,
    /// Eu mesmo: mutado / ensurdecido (vale para a próxima call também).
    #[serde(default)]
    pub self_muted: bool,
    #[serde(default)]
    pub self_deafened: bool,
    /// Filtro de ruído desligado (o padrão é ligado).
    #[serde(default)]
    pub noise_filter_off: bool,
    /// Aperte para falar ligado.
    #[serde(default)]
    pub push_to_talk: bool,
    /// Atalho do aperte para falar (ex.: "Shift+V"); vazio = padrão.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ptt_key: String,
}

impl VoicePrefs {
    /// O atalho escolhido (ou o padrão, se nunca escolheu ou se o salvo for inválido).
    pub fn ptt_hotkey(&self) -> crate::hotkey::Hotkey {
        crate::hotkey::Hotkey::parse(&self.ptt_key)
            .unwrap_or_else(|| crate::hotkey::Hotkey::parse(crate::hotkey::DEFAULT).expect("atalho padrão válido"))
    }
}

impl VoicePrefs {
    fn path(username: &str) -> PathBuf {
        data_dir().join(format!("voz-{username}.json"))
    }

    pub fn load(username: &str) -> Self {
        Self::load_from(&Self::path(username))
    }

    pub fn load_from(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, username: &str) -> anyhow::Result<()> {
        self.save_to(&Self::path(username))
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        write_private(path, serde_json::to_string_pretty(self)?.as_bytes())
    }

    /// (volume, silenciada) de uma pessoa.
    pub fn get(&self, key: &str) -> (f32, bool) {
        (self.volumes.get(key).copied().unwrap_or(1.0), self.muted.contains(key))
    }

    /// O volume que o motor de áudio deve usar.
    pub fn effective(&self, key: &str) -> f32 {
        let (v, m) = self.get(key);
        if m { 0.0 } else { v }
    }

    pub fn set_volume(&mut self, key: &str, volume: f32) {
        let v = volume.clamp(0.0, 2.0);
        if (v - 1.0).abs() < 0.005 {
            self.volumes.remove(key);
        } else {
            self.volumes.insert(key.to_string(), v);
        }
    }

    pub fn toggle_muted(&mut self, key: &str) {
        if !self.muted.remove(key) {
            self.muted.insert(key.to_string());
        }
    }
}

pub fn load_servers(username: &str) -> Vec<SavedServer> {
    std::fs::read_to_string(servers_path(username)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn save_servers(username: &str, data: &AppData) -> anyhow::Result<()> {
    let list: Vec<SavedServer> = data
        .servers
        .iter()
        .filter(|s| !s.joining && !matches!(s.status, ConnStatus::Failed(_)))
        .map(|s| SavedServer {
            invite: s.invite.to_string(),
            name: s.name.clone(),
            host_dir: s.hosted.clone(),
            muted: s.muted,
        })
        .collect();
    write_private(&servers_path(username), serde_json::to_string_pretty(&list)?.as_bytes())
}

// ---------- Servidores hospedados neste app ----------

/// Servidores que um PC hospeda ao mesmo tempo. Parado, cada um custa pouco (~0,5 MB),
/// mas cada call e tela compartilhada passa pela internet de quem hospeda, e cada servidor
/// ocupa uma porta (7777, 7778, ...) que o roteador precisa abrir. Entrar em servidores de
/// outras pessoas não tem limite.
pub const MAX_HOSTED: usize = 10;

impl AppData {
    /// Quantos servidores deste PC (ligados ou pausados).
    pub fn hosted_count(&self) -> usize {
        self.servers.iter().filter(|s| s.hosted.is_some()).count()
    }

    /// `Err(mensagem)` se já chegou no limite de servidores hospedados.
    pub fn can_host_another(&self) -> Result<(), String> {
        if self.hosted_count() >= MAX_HOSTED {
            Err(format!(
                "Você já hospeda {MAX_HOSTED} servidores neste PC, o máximo. Apague um que não usa mais \
                 (Configurações do servidor → Hospedagem) para criar outro."
            ))
        } else {
            Ok(())
        }
    }
}

/// Onde ficam os servidores criados pelo app: `<dados>/hosts/<id>/`.
pub fn hosts_root() -> PathBuf {
    data_dir().join("hosts")
}

/// Pasta nova (nome aleatório) para um servidor criado agora.
pub fn new_host_dir() -> PathBuf {
    let mut raw = [0u8; 6];
    getrandom::getrandom(&mut raw).expect("sem números aleatórios");
    hosts_root().join(hex::encode(raw))
}

/// Apaga a pasta de um servidor hospedado. Só aceita pastas dentro de `hosts_root()`.
pub fn delete_host_dir(dir: &Path) -> anyhow::Result<()> {
    let root = hosts_root().canonicalize()?;
    let dir = dir.canonicalize()?;
    anyhow::ensure!(dir.starts_with(&root) && dir != root, "pasta fora de {}", root.display());
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

// ---------- Cache local (ver o servidor mesmo com o host desligado) ----------

/// Quantas mensagens por canal ficam no cache.
const CACHE_MESSAGES: usize = 100;

#[derive(Serialize, Deserialize)]
struct Cache {
    name: String,
    description: String,
    info: ServerInfo,
    me: Option<User>,
    channels: Vec<Channel>,
    members: Vec<User>,
    messages: Vec<(i64, Vec<Message>)>,
    read: Vec<(i64, i64)>,
}

/// `<dados>/cache/<usuário>/<fingerprint>.bin` (postcard, permissão 600).
pub fn cache_path(username: &str, fingerprint: &[u8; 32]) -> PathBuf {
    data_dir().join("cache").join(username).join(format!("{}.bin", hex::encode(&fingerprint[..12])))
}

impl ServerConn {
    pub fn save_cache(&mut self, username: &str) -> anyhow::Result<()> {
        let path = cache_path(username, &self.invite.fingerprint);
        self.save_cache_to(&path)
    }

    pub fn save_cache_to(&mut self, path: &Path) -> anyhow::Result<()> {
        if self.me.is_none() {
            return Ok(());
        }
        let cache = Cache {
            name: self.name.clone(),
            description: self.description.clone(),
            info: self.info.clone(),
            me: self.me.clone(),
            channels: self.channels.clone(),
            members: self.members.clone(),
            messages: self
                .messages
                .iter()
                .map(|(ch, v)| (*ch, v[v.len().saturating_sub(CACHE_MESSAGES)..].to_vec()))
                .collect(),
            read: self.read.iter().map(|(a, b)| (*a, *b)).collect(),
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_private(path, &postcard::to_stdvec(&cache)?)?;
        self.dirty = false;
        Ok(())
    }

    /// Mostra o último estado conhecido enquanto conecta. Cache ruim é ignorado.
    pub fn load_cache(&mut self, username: &str) {
        let path = cache_path(username, &self.invite.fingerprint);
        self.load_cache_from(&path);
    }

    pub fn load_cache_from(&mut self, path: &Path) {
        let Ok(bytes) = std::fs::read(path) else { return };
        let Ok(c) = postcard::from_bytes::<Cache>(&bytes) else { return };
        self.name = c.name;
        self.description = c.description;
        self.info = c.info;
        self.me = c.me;
        self.channels = c.channels;
        self.members = c.members;
        for m in &mut self.members {
            m.online = false;
        }
        self.messages = c.messages.into_iter().collect();
        self.read = c.read.into_iter().collect();
        self.current_channel = self.first_text_channel();
    }
}

pub fn delete_cache(username: &str, fingerprint: &[u8; 32]) {
    let _ = std::fs::remove_file(cache_path(username, fingerprint));
}

#[cfg(test)]
mod tests {
    use super::*;
    use npc_common::Identity;

    fn msg(id: i64, ch: i64, author: i64, text: &str) -> Message {
        Message {
            id,
            channel_id: ch,
            author_id: author,
            content: Some(text.into()),
            created_at: 0,
            edited_at: None,
            hidden: false,
            image: None,
        }
    }

    fn server() -> ServerConn {
        let inv = Invite { host: "127.0.0.1".into(), port: 7777, code: String::new(), fingerprint: [1; 32] };
        let mut s = ServerConn::new(1, inv, "x".into());
        let user = |id, name: &str| User {
            id,
            public_key: Identity::generate().public_key(),
            display_name: name.into(),
            online: true,
            is_owner: id == 1,
            muted_until: None,
            roles: vec![],
            avatar: None,
        };
        s.apply(NetEvent::Welcome(Box::new(Welcome {
            me: user(1, "Marina"),
            server: npc_common::protocol::ServerInfo { name: "Os Brabos".into(), ..Default::default() },
            channels: vec![Channel {
                id: 10,
                name: "geral".into(),
                kind: ChannelKind::Text,
                position: 0,
                last_message_id: 0,
            }],
            members: vec![user(1, "Marina"), user(2, "Lucas")],
            read_states: vec![],
            voice: vec![],
        })));
        s
    }

    #[test]
    fn mensagens_ficam_em_ordem_e_sem_duplicar() {
        let mut s = server();
        s.apply(NetEvent::Msg(ServerMsg::MessageCreated(msg(5, 10, 2, "c"))));
        s.apply(NetEvent::Msg(ServerMsg::History {
            channel_id: 10,
            messages: vec![msg(3, 10, 2, "a"), msg(4, 10, 2, "b"), msg(5, 10, 2, "c")],
            has_more: false,
        }));
        let ids: Vec<i64> = s.messages[&10].iter().map(|m| m.id).collect();
        assert_eq!(ids, [3, 4, 5]);
    }

    #[test]
    fn nao_lidas_ignoram_as_minhas() {
        let mut s = server();
        s.apply(NetEvent::Msg(ServerMsg::MessageCreated(msg(1, 10, 2, "oi"))));
        s.apply(NetEvent::Msg(ServerMsg::MessageCreated(msg(2, 10, 2, "tudo bem?"))));
        assert_eq!(s.unread(10), 2);
        s.apply(NetEvent::Msg(ServerMsg::MessageCreated(msg(3, 10, 1, "tudo"))));
        assert_eq!(s.unread(10), 0, "responder marca como lido");
        s.apply(NetEvent::Msg(ServerMsg::MessageCreated(msg(4, 10, 2, "boa"))));
        assert_eq!(s.unread(10), 1);
        s.mark_read(10);
        assert_eq!(s.unread(10), 0);
    }

    #[test]
    fn editar_e_apagar() {
        let mut s = server();
        s.apply(NetEvent::Msg(ServerMsg::MessageCreated(msg(1, 10, 2, "oi"))));
        let mut e = msg(1, 10, 2, "olá");
        e.edited_at = Some(1);
        s.apply(NetEvent::Msg(ServerMsg::MessageEdited(e)));
        assert_eq!(s.messages[&10][0].content.as_deref(), Some("olá"));
        s.apply(NetEvent::Msg(ServerMsg::MessageDeleted { channel_id: 10, message_id: 1 }));
        assert!(s.messages[&10].is_empty());
    }

    #[test]
    fn cache_mostra_o_ultimo_estado_e_e_substituido_ao_conectar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.bin");
        let mut s = server();
        s.apply(NetEvent::Msg(ServerMsg::History {
            channel_id: 10,
            messages: vec![msg(1, 10, 2, "a"), msg(2, 10, 2, "b")],
            has_more: false,
        }));
        assert!(s.dirty);
        s.save_cache_to(&path).unwrap();
        assert!(!s.dirty);

        // App reaberto: antes de conectar já mostra o cache, com todos offline
        let mut t = ServerConn::new(1, s.invite.clone(), "?".into());
        t.load_cache_from(&path);
        assert_eq!(t.name, "Os Brabos");
        assert_eq!(t.messages[&10].len(), 2);
        assert_eq!(t.current_channel, Some(10));
        assert!(t.members.iter().all(|m| !m.online));

        // Conectou: o Welcome mantém o cache até o histórico novo chegar...
        let w = Welcome {
            me: s.me.clone().unwrap(),
            server: npc_common::protocol::ServerInfo { name: "Os Brabos".into(), ..Default::default() },
            channels: s.channels.clone(),
            members: s.members.clone(),
            read_states: vec![],
            voice: vec![],
        };
        t.apply(NetEvent::Welcome(Box::new(w)));
        assert_eq!(t.messages[&10].len(), 2);
        // ...e o histórico substitui (a mensagem 1 foi apagada enquanto estava offline)
        t.apply(NetEvent::Msg(ServerMsg::History {
            channel_id: 10,
            messages: vec![msg(2, 10, 2, "b"), msg(3, 10, 2, "c")],
            has_more: false,
        }));
        let ids: Vec<i64> = t.messages[&10].iter().map(|m| m.id).collect();
        assert_eq!(ids, [2, 3]);
        // "Carregar anteriores" depois disso só acrescenta
        t.apply(NetEvent::Msg(ServerMsg::History {
            channel_id: 10,
            messages: vec![msg(1, 10, 2, "a")],
            has_more: false,
        }));
        assert_eq!(t.messages[&10].len(), 3);
    }

    #[test]
    fn cache_corrompido_e_ignorado() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.bin");
        std::fs::write(&path, b"lixo").unwrap();
        let mut t = server();
        t.load_cache_from(&path);
        assert_eq!(t.name, "Os Brabos");
    }

    #[test]
    fn limite_de_servidores_hospedados() {
        let mut data = AppData::default();
        let new = |hosted: bool| {
            let inv = Invite { host: "127.0.0.1".into(), port: 7777, code: String::new(), fingerprint: [1; 32] };
            let mut s = ServerConn::new(1, inv, "x".into());
            s.hosted = hosted.then(|| PathBuf::from("h"));
            s
        };
        // Servidores dos outros não contam
        for _ in 0..30 {
            data.servers.push(new(false));
        }
        for _ in 0..MAX_HOSTED - 1 {
            data.servers.push(new(true));
        }
        assert!(data.can_host_another().is_ok());
        data.servers.push(new(true));
        assert_eq!(data.hosted_count(), MAX_HOSTED);
        assert!(data.can_host_another().is_err());
    }

    #[test]
    fn presenca_e_queda() {
        let mut s = server();
        s.apply(NetEvent::Msg(ServerMsg::Presence { user_id: 2, online: false }));
        assert!(!s.member(2).unwrap().online);
        s.apply(NetEvent::Disconnected("caiu".into()));
        assert_eq!(s.status, ConnStatus::Offline("caiu".into()));
        assert!(!s.send(ClientMsg::Ping), "offline não envia");
        s.apply(NetEvent::Connecting);
        assert_eq!(s.status, ConnStatus::Offline("caiu".into()), "nova tentativa não pisca \"conectando\"");
    }

    #[test]
    fn preferencias_de_volume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voz.json");
        let mut p = VoicePrefs::default();
        assert_eq!(p.get("abc"), (1.0, false));
        p.set_volume("abc", 1.5);
        p.toggle_muted("abc");
        assert_eq!(p.effective("abc"), 0.0, "silenciada vence o volume");
        p.save_to(&path).unwrap();
        let mut q = VoicePrefs::load_from(&path);
        assert_eq!(q, p);
        q.toggle_muted("abc");
        assert_eq!(q.effective("abc"), 1.5);
        q.set_volume("abc", 1.0);
        assert!(q.volumes.is_empty(), "100% não precisa ser guardado");
        assert_eq!(VoicePrefs::load_from(&dir.path().join("nada.json")), VoicePrefs::default());
    }
}
