//! Conexão do cliente com um host: QUIC + handshake de identidade.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::identity::Identity;
use crate::net::{self, Invite, read_frame, write_frame};
use crate::protocol::{ClientMsg, PROTOCOL_VERSION, ServerError, ServerMsg, Welcome, auth_payload};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Uma sessão autenticada com um host.
pub struct Session {
    pub welcome: Welcome,
    pub connection: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    _endpoint: quinn::Endpoint,
}

impl Session {
    /// Conecta no host do convite e prova a identidade.
    pub async fn connect(invite: &Invite, identity: &Identity, display_name: &str) -> Result<Self> {
        let addr = invite.resolve().await?;
        let endpoint = net::client_endpoint(invite.fingerprint)?;
        let connection = tokio::time::timeout(HANDSHAKE_TIMEOUT, endpoint.connect(addr, net::SERVER_NAME)?)
            .await
            .map_err(|_| anyhow!("o host {addr} não respondeu (está online? a porta está aberta?)"))?
            .with_context(|| format!("não consegui conectar em {addr}"))?;
        let (mut send, mut recv) = connection.open_bi().await?;

        let handshake = async {
            write_frame(
                &mut send,
                &ClientMsg::Hello {
                    version: PROTOCOL_VERSION,
                    public_key: identity.public_key(),
                    invite: (!invite.code.is_empty()).then(|| invite.code.clone()),
                },
            )
            .await?;
            let nonce = match read_frame::<ServerMsg>(&mut recv).await? {
                Some(ServerMsg::Challenge { nonce }) => nonce,
                Some(ServerMsg::Error { code, message }) => return Err(ServerError { code, message }.into()),
                Some(other) => bail!("resposta inesperada do host: {other:?}"),
                None => bail!("o host fechou a conexão"),
            };
            let signature = identity.sign(&auth_payload(&invite.fingerprint, &nonce));
            write_frame(&mut send, &ClientMsg::Auth { signature, display_name: display_name.to_string() }).await?;
            match read_frame::<ServerMsg>(&mut recv).await? {
                Some(ServerMsg::Welcome(w)) => Ok(*w),
                Some(ServerMsg::Error { code, message }) => Err(ServerError { code, message }.into()),
                Some(other) => bail!("resposta inesperada do host: {other:?}"),
                None => bail!("o host fechou a conexão"),
            }
        };
        let welcome = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
            .await
            .map_err(|_| anyhow!("o host demorou demais para responder"))??;

        Ok(Self { welcome, connection, send, recv, _endpoint: endpoint })
    }

    pub async fn send(&mut self, msg: &ClientMsg) -> Result<()> {
        write_frame(&mut self.send, msg).await
    }

    /// Próxima mensagem do host. `Ok(None)` = conexão encerrada.
    pub async fn recv(&mut self) -> Result<Option<ServerMsg>> {
        read_frame(&mut self.recv).await
    }

    /// Separa em metades de envio e recebimento (para usar em tarefas diferentes).
    pub fn split(self) -> (Welcome, quinn::Connection, quinn::SendStream, quinn::RecvStream, quinn::Endpoint) {
        (self.welcome, self.connection, self.send, self.recv, self._endpoint)
    }

    /// Envia um pacote de voz (datagrama).
    pub fn send_datagram(&self, data: Vec<u8>) -> Result<()> {
        self.connection.send_datagram(data.into())?;
        Ok(())
    }

    pub async fn read_datagram(&self) -> Result<Vec<u8>> {
        Ok(self.connection.read_datagram().await?.to_vec())
    }

    /// Envia um quadro de vídeo (uma stream própria).
    pub async fn send_video(&self, data: &[u8]) -> Result<()> {
        send_video(&self.connection, data).await
    }

    /// Próximo quadro de vídeo que o host repassou.
    pub async fn read_video(&self) -> Result<Vec<u8>> {
        read_video(&self.connection).await
    }

    pub fn close(&self) {
        self.connection.close(0u32.into(), b"tchau");
    }
}

/// Envia um quadro de vídeo numa stream unidirecional nova.
pub async fn send_video(conn: &quinn::Connection, data: &[u8]) -> Result<()> {
    let mut s = conn.open_uni().await?;
    s.write_all(data).await?;
    s.finish()?;
    Ok(())
}

/// Espera o próximo quadro de vídeo (uma stream unidirecional inteira).
pub async fn read_video(conn: &quinn::Connection) -> Result<Vec<u8>> {
    let mut s = conn.accept_uni().await?;
    Ok(s.read_to_end(crate::protocol::video_packet::MAX_FRAME + 16).await?)
}
