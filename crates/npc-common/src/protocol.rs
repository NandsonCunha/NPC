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

pub const PROTOCOL_VERSION: u16 = 2;
pub const ALPN: &[u8] = b"npc/1";

/// Porta padrão do host.
pub const DEFAULT_PORT: u16 = 7777;
/// Tamanho máximo de um frame (protege o host de mensagens gigantes).
pub const MAX_FRAME_BYTES: usize = 256 * 1024;
pub const MAX_MESSAGE_CHARS: usize = 4000;
pub const MAX_NAME_CHARS: usize = 32;
pub const MAX_HISTORY_PAGE: u32 = 100;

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
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ServerInfo {
    pub name: String,
    pub description: String,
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
    /// Só o dono: silencia por `minutes` (0 = tira o silêncio).
    Mute {
        user_id: i64,
        minutes: u32,
    },
    /// Só o dono: expulsa (pode voltar com convite novo).
    Kick {
        user_id: i64,
    },
    /// Só o dono: expulsa e impede de voltar.
    Ban {
        user_id: i64,
        reason: Option<String>,
    },
    /// Só o dono: lista os banidos (resposta: `Bans`).
    ListBans,
    /// Só o dono.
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
    Ping,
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
    Pong,
}

/// Erro devolvido pelo host, para o cliente poder reagir pelo código.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct ServerError {
    pub code: ErrorCode,
    pub message: String,
}
