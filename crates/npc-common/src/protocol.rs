//! Protocolo entre cliente e host.
//!
//! Cada conexão QUIC abre **um stream bidirecional** de controle. Nele trafegam
//! frames `[u32 big-endian: tamanho][postcard: mensagem]`.
//!
//! Handshake:
//! ```text
//! Cliente                                  Host
//!   ── Hello { versão, chave pública, convite } ──►
//!   ◄── Challenge { nonce aleatório } ──────────
//!   ── Auth { assinatura, nome } ──────────────►   assinatura de auth_payload(...)
//!   ◄── Welcome { servidor, canais, membros } ──
//! ```

use serde::{Deserialize, Serialize};

use crate::identity::PublicKey;

pub const PROTOCOL_VERSION: u16 = 6;
pub const ALPN: &[u8] = b"npc/1";

/// Porta padrão do host.
pub const DEFAULT_PORT: u16 = 7777;
/// Tamanho máximo de um frame (protege o host de mensagens gigantes).
pub const MAX_FRAME_BYTES: usize = 256 * 1024;
pub const MAX_MESSAGE_CHARS: usize = 4000;
pub const MAX_NAME_CHARS: usize = 32;
pub const MAX_HISTORY_PAGE: u32 = 100;
/// Ícone do servidor: PNG de até 64 KB (o app reduz para 128×128).
pub const MAX_ICON_BYTES: usize = 64 * 1024;
/// Foto de perfil: PNG de até 48 KB (o app reduz para 96×96).
pub const MAX_AVATAR_BYTES: usize = 48 * 1024;
/// Fotos pedidas de uma vez (`FetchAvatars`).
pub const MAX_AVATAR_FETCH: usize = 100;
/// Imagem no chat: JPEG de até 220 KB, com no máximo 1280 px de lado. Quem envia comprime;
/// o host só confere o tamanho e guarda (não processa imagem nenhuma).
pub const MAX_IMAGE_BYTES: usize = 220 * 1024;
pub const MAX_IMAGE_SIDE: u16 = 1280;
/// Imagens pedidas de uma vez (`FetchImages`).
pub const MAX_IMAGE_FETCH: usize = 20;

/// Identificador de uma imagem do chat (8 primeiros bytes do SHA-256 do JPEG).
pub fn image_id(jpeg: &[u8]) -> [u8; 8] {
    avatar_id(jpeg)
}

/// Imagem anexada a uma mensagem. Os bytes vêm com `FetchImages`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageRef {
    pub id: [u8; 8],
    pub width: u16,
    pub height: u16,
}

/// Identificador de uma foto de perfil: os 8 primeiros bytes do SHA-256 do PNG.
/// Vai junto com cada membro; o app só baixa a foto se ainda não tiver esse identificador.
pub fn avatar_id(png: &[u8]) -> [u8; 8] {
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(png);
    h[..8].try_into().expect("8 bytes")
}
pub const MAX_DESCRIPTION_CHARS: usize = 200;
pub const MAX_CHANNELS: usize = 50;
pub const MAX_ROLES: usize = 20;
/// Telas compartilhadas ao mesmo tempo num canal de voz (o host repassa cada uma
/// para quem assiste: muitas pesariam na internet de quem hospeda).
pub const MAX_SHARES_PER_CHANNEL: usize = 4;

/// Permissões dos cargos (bits). O dono tem todas.
pub mod perm {
    /// Criar convites.
    pub const INVITE: u32 = 1 << 0;
    /// Apagar mensagens de outras pessoas.
    pub const MANAGE_MESSAGES: u32 = 1 << 1;
    /// Silenciar no chat (e ver as mensagens dos silenciados).
    pub const MUTE_MEMBERS: u32 = 1 << 2;
    pub const KICK: u32 = 1 << 3;
    /// Banir, desbanir e ver os banidos.
    pub const BAN: u32 = 1 << 4;
    /// Mutar e desconectar pessoas na call.
    pub const VOICE_MODERATE: u32 = 1 << 5;
    /// Criar, renomear, apagar e reordenar canais.
    pub const MANAGE_CHANNELS: u32 = 1 << 6;
    /// Nome, ícone, trancar, convites ativos e tempo de guardar mensagens.
    pub const MANAGE_SERVER: u32 = 1 << 7;
    pub const ALL: u32 = (1 << 8) - 1;
    /// Permissões que fazem de alguém "da moderação" (só o dono mexe com essas pessoas).
    pub const STAFF: u32 =
        MANAGE_MESSAGES | MUTE_MEMBERS | KICK | BAN | VOICE_MODERATE | MANAGE_CHANNELS | MANAGE_SERVER;
}

/// O que o cliente assina para provar que tem a chave privada.
/// Inclui o fingerprint do certificado do host: uma assinatura feita para um
/// host não serve para entrar em outro (impede repasse/relay da autenticação).
pub fn auth_payload(host_cert_fingerprint: &[u8; 32], nonce: &[u8; 32]) -> Vec<u8> {
    let mut v = Vec::with_capacity(16 + 64);
    v.extend_from_slice(b"npc-auth-v1");
    v.extend_from_slice(host_cert_fingerprint);
    v.extend_from_slice(nonce);
    v
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelKind {
    Text,
    Voice,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct User {
    pub id: i64,
    pub public_key: PublicKey,
    pub display_name: String,
    pub online: bool,
    pub is_owner: bool,
    /// Silenciado até (Unix ms). Só os admins recebem; para os outros é sempre `None`.
    pub muted_until: Option<i64>,
    /// Cargos (ids de `ServerInfo::roles`).
    pub roles: Vec<i64>,
    /// Foto de perfil (identificador; os bytes vêm com `FetchAvatars`). `None` = iniciais.
    pub avatar: Option<[u8; 8]>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct ServerInfo {
    pub name: String,
    pub description: String,
    /// PNG pequeno (até `MAX_ICON_BYTES`).
    pub icon: Option<Vec<u8>>,
    /// Trancado: ninguém novo entra, nem com convite.
    pub locked: bool,
    /// Todo mundo pode convidar (senão, só cargos com `perm::INVITE`).
    pub everyone_can_invite: bool,
    /// Apaga mensagens mais velhas que isso. `None` = guarda para sempre.
    pub retention_days: Option<u32>,
    pub roles: Vec<Role>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Role {
    pub id: i64,
    pub name: String,
    /// 0xRRGGBB
    pub color: u32,
    pub permissions: u32,
}

/// Permissões de alguém: dono = todas; senão a soma dos cargos (+ convidar, se todos podem).
pub fn permissions_of(user: &User, server: &ServerInfo) -> u32 {
    if user.is_owner {
        return perm::ALL;
    }
    let mut p = if server.everyone_can_invite { perm::INVITE } else { 0 };
    for r in &server.roles {
        if user.roles.contains(&r.id) {
            p |= r.permissions;
        }
    }
    p
}

/// `actor` pode moderar `target`? Ninguém modera o dono nem a si mesmo; só o dono
/// modera quem tem cargo de moderação.
pub fn can_moderate(actor: &User, target: &User, server: &ServerInfo) -> bool {
    if target.is_owner || actor.id == target.id {
        return false;
    }
    actor.is_owner || permissions_of(target, server) & perm::STAFF == 0
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct InviteInfo {
    pub code: String,
    pub created_by: Option<String>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub max_uses: Option<i64>,
    pub uses: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Channel {
    pub id: i64,
    pub name: String,
    pub kind: ChannelKind,
    pub position: i64,
    /// Id da mensagem mais nova (0 = sem mensagens). Usado para calcular não lidas.
    pub last_message_id: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Message {
    pub id: i64,
    pub channel_id: i64,
    pub author_id: i64,
    /// `None` quando a mensagem foi apagada.
    pub content: Option<String>,
    /// Unix milissegundos
    pub created_at: i64,
    pub edited_at: Option<i64>,
    /// Escrita enquanto o autor estava silenciado: só ele e os admins recebem.
    pub hidden: bool,
    /// Imagem anexada (o texto pode ser vazio).
    pub image: Option<ImageRef>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ReadState {
    pub channel_id: i64,
    pub last_read_message_id: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Welcome {
    pub me: User,
    pub server: ServerInfo,
    pub channels: Vec<Channel>,
    pub members: Vec<User>,
    pub read_states: Vec<ReadState>,
    /// Quem está em canais de voz agora.
    pub voice: Vec<VoiceMember>,
}

/// Alguém num canal de voz.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceMember {
    pub user_id: i64,
    pub channel_id: i64,
    pub muted: bool,
    pub deafened: bool,
    /// Mutado por um admin: não consegue se desmutar, e o host não repassa o áudio.
    pub forced: bool,
    /// Compartilhando a tela.
    pub sharing: bool,
    /// De quem está assistindo a tela (para mostrar quem assiste cada compartilhamento).
    pub watching: Option<i64>,
}

/// Quadros de vídeo da tela compartilhada: cada quadro H.264 vai numa stream QUIC
/// unidirecional própria (confiável, mas um quadro atrasado não segura os outros).
///
/// - cliente → host: `[VERSÃO][flags][h264...]`
/// - host → cliente: `[VERSÃO][autor i64][flags][h264...]`
///
/// `flags` bit 0 = quadro completo (dá para começar a assistir por ele).
pub mod video_packet {
    pub const VERSION: u8 = 1;
    /// Um quadro completo de 1080p fica em ~100-200 KB; o limite protege o host.
    pub const MAX_FRAME: usize = 1024 * 1024;
    pub const KEY: u8 = 1;

    pub fn client(key: bool, h264: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(2 + h264.len());
        v.push(VERSION);
        v.push(if key { KEY } else { 0 });
        v.extend_from_slice(h264);
        v
    }

    /// `(é quadro completo, h264)`
    pub fn parse_client(d: &[u8]) -> Option<(bool, &[u8])> {
        if d.len() < 3 || d[0] != VERSION || d.len() > MAX_FRAME {
            return None;
        }
        Some((d[1] & KEY != 0, &d[2..]))
    }

    pub fn relayed(author: i64, key: bool, h264: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(10 + h264.len());
        v.push(VERSION);
        v.extend_from_slice(&author.to_be_bytes());
        v.push(if key { KEY } else { 0 });
        v.extend_from_slice(h264);
        v
    }

    pub fn parse_relayed(d: &[u8]) -> Option<(i64, bool, &[u8])> {
        if d.len() < 11 || d[0] != VERSION {
            return None;
        }
        let author = i64::from_be_bytes(d[1..9].try_into().ok()?);
        Some((author, d[9] & KEY != 0, &d[10..]))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn ida_e_volta() {
            let c = client(true, b"abc");
            assert_eq!(parse_client(&c), Some((true, &b"abc"[..])));
            let r = relayed(42, false, b"xyz");
            assert_eq!(parse_relayed(&r), Some((42, false, &b"xyz"[..])));
            assert_eq!(parse_client(&[9, 0, 1]), None);
        }
    }
}

/// Pacotes de voz: datagramas QUIC (não confiáveis, sem fila), um a cada 20 ms com áudio Opus.
///
/// - cliente → host: `[VERSÃO][seq u16][opus...]`
/// - host → cliente: `[VERSÃO][autor i64][seq u16][opus...]`
pub mod voice_packet {
    pub const VERSION: u8 = 1;
    /// Opus de 20 ms a ~32 kbps tem ~80 bytes; o limite folgado protege o host.
    pub const MAX_OPUS: usize = 1000;

    pub fn client(seq: u16, opus: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(3 + opus.len());
        v.push(VERSION);
        v.extend_from_slice(&seq.to_be_bytes());
        v.extend_from_slice(opus);
        v
    }

    pub fn parse_client(d: &[u8]) -> Option<(u16, &[u8])> {
        if d.len() < 4 || d[0] != VERSION || d.len() - 3 > MAX_OPUS {
            return None;
        }
        Some((u16::from_be_bytes([d[1], d[2]]), &d[3..]))
    }

    pub fn relayed(author: i64, seq: u16, opus: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(11 + opus.len());
        v.push(VERSION);
        v.extend_from_slice(&author.to_be_bytes());
        v.extend_from_slice(&seq.to_be_bytes());
        v.extend_from_slice(opus);
        v
    }

    pub fn parse_relayed(d: &[u8]) -> Option<(i64, u16, &[u8])> {
        if d.len() < 12 || d[0] != VERSION {
            return None;
        }
        let author = i64::from_be_bytes(d[1..9].try_into().ok()?);
        Some((author, u16::from_be_bytes([d[9], d[10]]), &d[11..]))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn ida_e_volta() {
            let c = client(7, b"abc");
            assert_eq!(parse_client(&c), Some((7, &b"abc"[..])));
            let r = relayed(42, 7, b"abc");
            assert_eq!(parse_relayed(&r), Some((42, 7, &b"abc"[..])));
            assert_eq!(parse_client(&[9, 0, 0, 1]), None, "versão errada");
            assert_eq!(parse_client(&[VERSION, 0]), None, "curto demais");
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    UnsupportedVersion,
    InvalidInvite,
    Banned,
    AuthFailed,
    NotFound,
    Forbidden,
    InvalidInput,
    RateLimited,
    Internal,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct BanInfo {
    pub public_key: PublicKey,
    /// Nome que a pessoa usava (se chegou a entrar).
    pub display_name: String,
    pub reason: Option<String>,
    pub created_at: i64,
}

/// Cliente → host
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ClientMsg {
    Hello {
        version: u16,
        public_key: PublicKey,
        invite: Option<String>,
    },
    Auth {
        signature: Vec<u8>,
        display_name: String,
    },
    SendMessage {
        channel_id: i64,
        content: String,
    },
    EditMessage {
        message_id: i64,
        content: String,
    },
    DeleteMessage {
        message_id: i64,
    },
    /// Mensagens com id < `before` (ou as mais novas, se `None`), da mais antiga para a mais nova.
    FetchHistory {
        channel_id: i64,
        before: Option<i64>,
        limit: u32,
    },
    MarkRead {
        channel_id: i64,
        message_id: i64,
    },
    /// Sair do servidor (deixa de ser membro; para voltar, precisa de convite).
    Leave,
    /// `perm::MUTE_MEMBERS`: silencia por `minutes` (0 = tira o silêncio).
    Mute {
        user_id: i64,
        minutes: u32,
    },
    /// `perm::KICK`: expulsa (pode voltar com convite novo).
    Kick {
        user_id: i64,
    },
    /// `perm::BAN`: expulsa e impede de voltar.
    Ban {
        user_id: i64,
        reason: Option<String>,
    },
    /// `perm::BAN`: lista os banidos (resposta: `Bans`).
    ListBans,
    /// `perm::BAN`.
    Unban {
        public_key: PublicKey,
    },
    /// Entra num canal de voz (sai do anterior, se estiver em outro).
    JoinVoice {
        channel_id: i64,
    },
    LeaveVoice,
    VoiceFlags {
        muted: bool,
        deafened: bool,
    },
    /// Admin: mutar (ou desmutar) alguém na call.
    VoiceForceMute {
        user_id: i64,
        muted: bool,
    },
    /// Admin: tirar alguém da call.
    VoiceDisconnect {
        user_id: i64,
    },
    /// Gera um convite. `None` = sem limite.
    CreateInvite {
        max_uses: Option<i64>,
        expires_in_hours: Option<i64>,
    },
    /// `perm::MANAGE_SERVER`: nome, descrição, trancar, quem convida, quanto tempo guardar.
    UpdateServer {
        name: String,
        description: String,
        locked: bool,
        everyone_can_invite: bool,
        retention_days: Option<u32>,
    },
    /// `perm::MANAGE_SERVER`: PNG (até `MAX_ICON_BYTES`) ou `None` para tirar.
    SetServerIcon {
        png: Option<Vec<u8>>,
    },
    /// `perm::MANAGE_CHANNELS`
    CreateChannel {
        name: String,
        kind: ChannelKind,
    },
    RenameChannel {
        channel_id: i64,
        name: String,
    },
    DeleteChannel {
        channel_id: i64,
    },
    /// Nova ordem (todos os ids, de cima para baixo).
    ReorderChannels {
        ids: Vec<i64>,
    },
    /// Só o dono: cargos.
    CreateRole {
        name: String,
        color: u32,
        permissions: u32,
    },
    UpdateRole {
        role_id: i64,
        name: String,
        color: u32,
        permissions: u32,
    },
    DeleteRole {
        role_id: i64,
    },
    /// Só o dono: cargos de um membro.
    SetMemberRoles {
        user_id: i64,
        roles: Vec<i64>,
    },
    /// `perm::MANAGE_SERVER`: convites ativos (resposta: `Invites`).
    ListInvites,
    RevokeInvite {
        code: String,
    },
    /// Começar/parar de compartilhar a tela (precisa estar num canal de voz).
    StartShare,
    StopShare,
    /// Assistir a tela de alguém do mesmo canal de voz (`None` = parar de assistir).
    /// Só quem assiste recebe o vídeo.
    WatchShare {
        user_id: Option<i64>,
    },
    Ping,
    /// Minha foto de perfil: PNG (até `MAX_AVATAR_BYTES`) ou `None` para tirar.
    SetAvatar {
        png: Option<Vec<u8>>,
    },
    /// Pede as fotos de vários membros de uma vez (até `MAX_AVATAR_FETCH`). Resposta: um
    /// `Avatar` para cada.
    FetchAvatars {
        user_ids: Vec<i64>,
    },
    /// Mensagem com imagem (JPEG já comprimido por quem envia). `content` pode ser vazio.
    SendImage {
        channel_id: i64,
        content: String,
        jpeg: Vec<u8>,
        width: u16,
        height: u16,
    },
    /// Pede várias imagens do chat (até `MAX_IMAGE_FETCH`). Resposta: um `Image` para cada.
    FetchImages {
        ids: Vec<[u8; 8]>,
    },
}

/// Host → cliente
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ServerMsg {
    Challenge {
        nonce: [u8; 32],
    },
    Welcome(Box<Welcome>),
    Error {
        code: ErrorCode,
        message: String,
    },
    MessageCreated(Message),
    MessageEdited(Message),
    MessageDeleted {
        channel_id: i64,
        message_id: i64,
    },
    History {
        channel_id: i64,
        messages: Vec<Message>,
        has_more: bool,
    },
    MemberJoined(User),
    MemberUpdated(User),
    Presence {
        user_id: i64,
        online: bool,
    },
    /// Resposta a `CreateInvite`: só o código; o cliente monta o `npc://` com o endereço.
    InviteCreated {
        code: String,
    },
    /// Alguém deixou de ser membro (saiu, expulso ou banido).
    MemberRemoved {
        user_id: i64,
    },
    /// Você foi tirado do servidor. A conexão fecha em seguida; não adianta reconectar.
    Removed {
        banned: bool,
        reason: Option<String>,
    },
    Bans(Vec<BanInfo>),
    /// Quem está em canais de voz (lista completa, a cada mudança).
    VoiceStates(Vec<VoiceMember>),
    /// Nome, ícone, cargos ou outra configuração do servidor mudou.
    ServerUpdated(Box<ServerInfo>),
    /// Canais criados, renomeados, apagados ou reordenados (lista completa).
    ChannelsUpdated(Vec<Channel>),
    Invites(Vec<InviteInfo>),
    /// Para quem compartilha: alguém começou a assistir, mande um quadro completo.
    KeyframeNeeded,
    Pong,
    /// Foto de perfil de um membro (resposta a `FetchAvatars`).
    Avatar {
        user_id: i64,
        png: Option<Vec<u8>>,
    },
    /// Imagem do chat (resposta a `FetchImages`). `None` = o host já apagou (limite de espaço).
    Image {
        id: [u8; 8],
        jpeg: Option<Vec<u8>>,
    },
}

/// Erro devolvido pelo host, para o cliente poder reagir pelo código.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct ServerError {
    pub code: ErrorCode,
    pub message: String,
}

#[cfg(test)]
mod perm_tests {
    use super::*;

    fn user(id: i64, owner: bool, roles: Vec<i64>) -> User {
        User {
            id,
            public_key: crate::PublicKey([id as u8; 32]),
            display_name: format!("u{id}"),
            online: true,
            is_owner: owner,
            muted_until: None,
            roles,
            avatar: None,
        }
    }

    #[test]
    fn permissoes_e_hierarquia() {
        let mut s = ServerInfo { everyone_can_invite: true, ..Default::default() };
        s.roles.push(Role { id: 1, name: "Mod".into(), color: 0, permissions: perm::KICK | perm::MUTE_MEMBERS });
        let dono = user(1, true, vec![]);
        let mod_ = user(2, false, vec![1]);
        let mod2 = user(3, false, vec![1]);
        let comum = user(4, false, vec![]);

        assert_eq!(permissions_of(&dono, &s), perm::ALL);
        assert_eq!(permissions_of(&comum, &s), perm::INVITE);
        assert_eq!(permissions_of(&mod_, &s), perm::INVITE | perm::KICK | perm::MUTE_MEMBERS);
        s.everyone_can_invite = false;
        assert_eq!(permissions_of(&comum, &s), 0, "só cargos convidam");

        assert!(can_moderate(&mod_, &comum, &s));
        assert!(!can_moderate(&mod_, &mod2, &s), "moderador não mexe em moderador");
        assert!(!can_moderate(&mod_, &dono, &s));
        assert!(can_moderate(&dono, &mod_, &s));
        assert!(!can_moderate(&dono, &dono, &s));
    }
}
