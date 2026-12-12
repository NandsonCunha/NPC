//! Conexões com os hosts, rodando no Tokio (fora da thread da interface).
//!
//! Cada servidor tem uma tarefa própria que:
//! 1. conecta e faz login (`Session::connect`);
//! 2. pede o histórico dos canais de texto;
//! 3. repassa tudo o que chega do host como [`NetEvent`];
//! 4. envia os comandos da interface (`ClientMsg`);
//! 5. se a conexão cair, tenta de novo (1 s, 2 s, 5 s, 10 s, 30 s...).
//!
//! Para desconectar, basta largar (drop) o `UnboundedSender` devolvido por [`Net::connect`].

use std::sync::Arc;
use std::time::Duration;

use npc_common::client::Session;
use npc_common::net::{read_frame, write_frame};
use npc_common::protocol::{
    ChannelKind, ClientMsg, ErrorCode, ServerError, ServerMsg, Welcome, video_packet, voice_packet,
};
use npc_common::{Identity, Invite};
use tokio::sync::mpsc;

/// Quantas mensagens de cada canal pedir ao conectar.
pub const HISTORY_ON_CONNECT: u32 = 50;
const BACKOFF_SECS: [u64; 5] = [1, 2, 5, 10, 30];

#[derive(Debug, Clone)]
pub enum NetEvent {
    Connecting,
    Welcome(Box<Welcome>),
    Msg(ServerMsg),
    /// Uma imagem do chat chegou e já está guardada neste PC.
    ImageReady([u8; 8]),
    /// A conexão caiu; vai tentar de novo sozinho.
    Disconnected(String),
    /// Primeira entrada (convite) falhou; não tenta de novo.
    JoinFailed(String),
    /// Erro permanente (banido, versão incompatível...); não tenta de novo.
    Fatal(String),
}

/// Para onde os eventos vão. `u64` = id local do servidor.
pub type Emit = Arc<dyn Fn(u64, NetEvent) + Send + Sync>;

/// Os pacotes de voz de uma conexão: `out` envia (o motor de áudio escreve aqui) e
/// `sink` recebe (a rede chama com o autor, a sequência e o Opus de cada pacote).
#[derive(Clone)]
pub struct VoiceLink {
    pub out: mpsc::UnboundedSender<Vec<u8>>,
    pub sink: Arc<std::sync::Mutex<Option<crate::voice::Incoming>>>,
    /// Tela compartilhada: quadros para enviar (fila curta: se encher, o quadro se perde)...
    pub video_out: mpsc::Sender<Vec<u8>>,
    /// ... quem recebe os quadros que chegam ...
    pub video_sink: Arc<std::sync::Mutex<Option<crate::screen::VideoIncoming>>>,
    /// ... e o aviso de "perdi um quadro, mande um completo".
    pub need_key: Arc<std::sync::atomic::AtomicBool>,
}

/// Quadros enviados ainda a caminho antes de começar a pular.
const VIDEO_IN_FLIGHT: usize = 3;

pub struct Net {
    rt: tokio::runtime::Runtime,
}

impl Net {
    pub fn new() -> std::io::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("npc-net")
            .enable_all()
            .build()?;
        Ok(Self { rt })
    }

    /// Roda uma tarefa assíncrona até o fim (ex.: ligar o host embutido). Não chamar de dentro do Tokio.
    pub fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        self.rt.block_on(f)
    }

    /// Começa a conexão com um servidor. Devolve o canal para enviar comandos.
    pub fn connect(
        &self,
        id: u64,
        invite: Invite,
        identity: Identity,
        display_name: String,
        first_join: bool,
        emit: Emit,
    ) -> mpsc::UnboundedSender<ClientMsg> {
        self.connect_with_voice(id, invite, identity, display_name, first_join, emit).0
    }

    /// Como `connect`, mas devolve também o canal de voz.
    pub fn connect_with_voice(
        &self,
        id: u64,
        invite: Invite,
        identity: Identity,
        display_name: String,
        first_join: bool,
        emit: Emit,
    ) -> (mpsc::UnboundedSender<ClientMsg>, VoiceLink) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (vtx, vrx) = mpsc::unbounded_channel();
        let (video_tx, video_rx) = mpsc::channel(4);
        let link = VoiceLink {
            out: vtx,
            sink: Arc::new(std::sync::Mutex::new(None)),
            video_out: video_tx,
            video_sink: Arc::new(std::sync::Mutex::new(None)),
            need_key: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let voice = VoiceIo {
            rx: vrx,
            sink: link.sink.clone(),
            video_rx,
            video_sink: link.video_sink.clone(),
            need_key: link.need_key.clone(),
        };
        self.rt.spawn(run(id, invite, identity, display_name, first_join, rx, voice, emit));
        (tx, link)
    }
}

/// Erro do host que não adianta tentar de novo.
fn is_fatal(code: ErrorCode) -> bool {
    matches!(code, ErrorCode::Banned | ErrorCode::InvalidInvite | ErrorCode::UnsupportedVersion | ErrorCode::AuthFailed)
}

/// Texto para quem foi expulso ou banido.
pub fn removed_reason(m: &ServerMsg) -> Option<String> {
    match m {
        ServerMsg::Removed { banned: false, .. } => Some("Você foi expulso deste servidor.".into()),
        ServerMsg::Removed { banned: true, reason: Some(r) } => {
            Some(format!("Você foi banido deste servidor. Motivo: {r}"))
        }
        ServerMsg::Removed { banned: true, reason: None } => Some("Você foi banido deste servidor.".into()),
        _ => None,
    }
}

/// Mensagem amigável para um erro de conexão. `addr` = para onde tentei (`ip:porta`).
pub fn describe(e: &anyhow::Error, addr: &str) -> String {
    if let Some(se) = e.downcast_ref::<ServerError>() {
        return match se.code {
            ErrorCode::Banned => "Você foi banido deste servidor.".into(),
            ErrorCode::InvalidInvite => "Convite inválido, expirado ou esgotado.".into(),
            ErrorCode::UnsupportedVersion => format!("Versão incompatível: {}", se.message),
            _ => se.message.clone(),
        };
    }
    let text = format!("{e:#}");
    if text.contains("fingerprint") {
        "O host não é quem o convite diz (fingerprint diferente). Conexão recusada por segurança.".into()
    } else if text.contains("não respondeu") || text.contains("timed out") {
        let local = addr.starts_with("127.") || addr.starts_with("[::1]");
        if local {
            format!("O servidor deste PC ({addr}) não respondeu. Ele está ligado?")
        } else {
            format!(
                "O host ({addr}) não respondeu. Ele está ligado? A porta está liberada? \
                 Pela internet, o roteador do host precisa abrir a porta (UPnP) ou vocês usam o Tailscale."
            )
        }
    } else {
        format!("Não consegui conectar em {addr}: {text}")
    }
}

/// `ip:porta` do convite, para mostrar nos erros.
fn invite_addr(i: &Invite) -> String {
    if i.host.contains(':') { format!("[{}]:{}", i.host, i.port) } else { format!("{}:{}", i.host, i.port) }
}

struct VoiceIo {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    sink: Arc<std::sync::Mutex<Option<crate::voice::Incoming>>>,
    video_rx: mpsc::Receiver<Vec<u8>>,
    video_sink: Arc<std::sync::Mutex<Option<crate::screen::VideoIncoming>>>,
    need_key: Arc<std::sync::atomic::AtomicBool>,
}

#[allow(clippy::too_many_arguments)]
async fn run(
    id: u64,
    invite: Invite,
    identity: Identity,
    name: String,
    mut first_join: bool,
    mut cmd_rx: mpsc::UnboundedReceiver<ClientMsg>,
    mut voice: VoiceIo,
    emit: Emit,
) {
    let mut attempt = 0usize;
    loop {
        if cmd_rx.is_closed() {
            return;
        }
        emit(id, NetEvent::Connecting);
        match Session::connect(&invite, &identity, &name).await {
            Ok(session) => {
                first_join = false;
                attempt = 0;
                let (welcome, conn, mut send, mut recv, endpoint) = session.split();
                let text_channels: Vec<i64> =
                    welcome.channels.iter().filter(|c| c.kind == ChannelKind::Text).map(|c| c.id).collect();
                emit(id, NetEvent::Welcome(Box::new(welcome)));

                let mut ok = true;
                for channel_id in text_channels {
                    let req = ClientMsg::FetchHistory { channel_id, before: None, limit: HISTORY_ON_CONNECT };
                    if write_frame(&mut send, &req).await.is_err() {
                        ok = false;
                        break;
                    }
                }

                // Leitura numa tarefa própria (ler um frame não pode ser interrompido no meio)
                let emit_r = emit.clone();
                // Devolve `Some(motivo)` se fomos tirados do servidor (não adianta reconectar).
                let mut reader = tokio::spawn(async move {
                    while let Ok(Some(m)) = read_frame::<ServerMsg>(&mut recv).await {
                        // Imagem do chat: guarda e faz a miniatura fora da interface
                        if let ServerMsg::Image { id: img, jpeg: Some(jpeg) } = m {
                            let emit_i = emit_r.clone();
                            tokio::task::spawn_blocking(move || match crate::images::store(&jpeg) {
                                Ok(_) => emit_i(id, NetEvent::ImageReady(img)),
                                Err(e) => crate::errlog::note(format!("Imagem recebida inválida: {e:#}")),
                            });
                            continue;
                        }
                        let removed = removed_reason(&m);
                        emit_r(id, NetEvent::Msg(m));
                        if removed.is_some() {
                            return removed;
                        }
                    }
                    None
                });

                // Pacotes de voz que chegam: direto para o motor de áudio (sem passar pela interface)
                let voice_reader = {
                    let (conn, sink) = (conn.clone(), voice.sink.clone());
                    tokio::spawn(async move {
                        while let Ok(d) = conn.read_datagram().await {
                            if let Some((author, seq, opus)) = voice_packet::parse_relayed(&d) {
                                let f = sink.lock().unwrap().clone();
                                if let Some(f) = f {
                                    f(author, seq, opus);
                                }
                            }
                        }
                    })
                };

                // Quadros de tela que chegam (uma stream por quadro)
                let video_reader = {
                    let (conn, sink) = (conn.clone(), voice.video_sink.clone());
                    tokio::spawn(async move {
                        while let Ok(d) = npc_common::client::read_video(&conn).await {
                            if let Some((author, key, h264)) = video_packet::parse_relayed(&d) {
                                let f = sink.lock().unwrap().clone();
                                if let Some(f) = f {
                                    f(author, key, h264);
                                }
                            }
                        }
                    })
                };
                let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));

                let reason = if !ok {
                    "falha ao enviar".to_string()
                } else {
                    loop {
                        tokio::select! {
                            Some(pkt) = voice.rx.recv() => {
                                let _ = conn.send_datagram(pkt.into());
                            }
                            Some(frame) = voice.video_rx.recv() => {
                                use std::sync::atomic::Ordering;
                                // Internet lenta: pula e pede um quadro completo
                                if in_flight.load(Ordering::Relaxed) >= VIDEO_IN_FLIGHT {
                                    voice.need_key.store(true, Ordering::Relaxed);
                                    continue;
                                }
                                in_flight.fetch_add(1, Ordering::Relaxed);
                                let (conn, in_flight, need_key) = (conn.clone(), in_flight.clone(), voice.need_key.clone());
                                tokio::spawn(async move {
                                    if npc_common::client::send_video(&conn, &frame).await.is_err() {
                                        need_key.store(true, Ordering::Relaxed);
                                    }
                                    in_flight.fetch_sub(1, Ordering::Relaxed);
                                });
                            }
                            r = &mut reader => {
                                if let Ok(Some(why)) = r {
                                    conn.close(0u32.into(), b"removido");
                                    emit(id, NetEvent::Fatal(why));
                                    return;
                                }
                                break "conexão perdida".to_string()
                            }
                            cmd = cmd_rx.recv() => match cmd {
                                Some(c) => {
                                    if write_frame(&mut send, &c).await.is_err() {
                                        break "falha ao enviar".to_string();
                                    }
                                }
                                None => {
                                    // A interface largou o canal: desconectar de vez.
                                    reader.abort();
                                    conn.close(0u32.into(), b"tchau");
                                    endpoint.wait_idle().await;
                                    return;
                                }
                            },
                        }
                    }
                };
                reader.abort();
                voice_reader.abort();
                video_reader.abort();
                conn.close(0u32.into(), b"reconectando");
                drop(endpoint);
                emit(id, NetEvent::Disconnected(reason));
            }
            Err(e) => {
                let msg = describe(&e, &invite_addr(&invite));
                if first_join {
                    emit(id, NetEvent::JoinFailed(msg));
                    return;
                }
                if e.downcast_ref::<ServerError>().is_some_and(|se| is_fatal(se.code)) {
                    emit(id, NetEvent::Fatal(msg));
                    return;
                }
                emit(id, NetEvent::Disconnected(msg));
            }
        }

        // Espera antes de tentar de novo (ou sai, se a interface desistiu)
        let wait = Duration::from_secs(BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)]);
        attempt += 1;
        let deadline = tokio::time::sleep(wait);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                cmd = cmd_rx.recv() => if cmd.is_none() { return },   // comandos offline são descartados
                Some(_) = voice.rx.recv() => {}                        // voz sem conexão: descarta
                Some(_) = voice.video_rx.recv() => {}
            }
        }
    }
}
