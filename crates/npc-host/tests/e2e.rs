//! Teste de ponta a ponta: host real + clientes reais conectando por QUIC no 127.0.0.1.

use std::time::Duration;

use npc_common::client::Session;
use npc_common::protocol::*;
use npc_common::{Identity, Invite};
use npc_host::db;

struct Setup {
    _dir: tempfile::TempDir,
    running: npc_host::Running,
    owner: Identity,
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let owner = Identity::generate();
    npc_host::init(dir.path(), "Os Brabos", "Jogatina", &owner.public_key()).await.unwrap();
    let running = npc_host::start(dir.path(), "127.0.0.1:0".parse().unwrap()).await.unwrap();
    Setup { _dir: dir, running, owner }
}

impl Setup {
    async fn invite(&self, uses: Option<i64>, expires_at: Option<i64>) -> Invite {
        let code = db::create_invite(&self.running.hub.db, None, uses, expires_at).await.unwrap();
        npc_host::invite("127.0.0.1", self.running.local_addr.port(), &code, self.running.fingerprint)
    }
    fn no_code(&self) -> Invite {
        npc_host::invite("127.0.0.1", self.running.local_addr.port(), "", self.running.fingerprint)
    }
}

fn code_of(e: &anyhow::Error) -> Option<ErrorCode> {
    e.downcast_ref::<ServerError>().map(|s| s.code)
}

/// Espera a próxima mensagem que satisfaz `pred`, ignorando as outras (ex.: Presence).
async fn expect<F: Fn(&ServerMsg) -> bool>(s: &mut Session, pred: F) -> ServerMsg {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let m = s.recv().await.unwrap().expect("conexão fechou");
            if pred(&m) {
                return m;
            }
        }
    })
    .await
    .expect("mensagem esperada não chegou")
}

#[tokio::test]
async fn fluxo_completo_de_texto() {
    let t = setup().await;

    // Dono entra sem convite
    let mut owner = Session::connect(&t.no_code(), &t.owner, "Marina").await.unwrap();
    assert!(owner.welcome.me.is_owner);
    assert_eq!(owner.welcome.server.name, "Os Brabos");
    let geral = owner.welcome.channels.iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;
    let voz = owner.welcome.channels.iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;

    // Lucas entra com convite de 1 uso
    let invite = t.invite(Some(1), None).await;
    let lucas_id = Identity::generate();
    let mut lucas = Session::connect(&invite, &lucas_id, "  Lucas  ").await.unwrap();
    assert_eq!(lucas.welcome.me.display_name, "Lucas", "nome é limpo");
    assert!(!lucas.welcome.me.is_owner);
    assert_eq!(lucas.welcome.members.len(), 2);
    assert!(lucas.welcome.members.iter().all(|m| m.online));

    // Dono fica sabendo que o Lucas entrou
    expect(&mut owner, |m| matches!(m, ServerMsg::MemberJoined(u) if u.display_name == "Lucas")).await;

    // Convite de 1 uso já esgotou
    let e = Session::connect(&invite, &Identity::generate(), "Rafa").await.err().unwrap();
    assert_eq!(code_of(&e), Some(ErrorCode::InvalidInvite));

    // Lucas manda mensagem → os dois recebem
    lucas.send(&ClientMsg::SendMessage { channel_id: geral, content: "bora jogar?".into() }).await.unwrap();
    let ServerMsg::MessageCreated(m) = expect(&mut owner, |m| matches!(m, ServerMsg::MessageCreated(_))).await else {
        unreachable!()
    };
    assert_eq!(m.content.as_deref(), Some("bora jogar?"));
    assert_eq!(m.author_id, lucas.welcome.me.id);
    expect(&mut lucas, |x| matches!(x, ServerMsg::MessageCreated(y) if y.id == m.id)).await;

    // Validações de mensagem
    lucas.send(&ClientMsg::SendMessage { channel_id: geral, content: "   ".into() }).await.unwrap();
    expect(&mut lucas, |x| matches!(x, ServerMsg::Error { code: ErrorCode::InvalidInput, .. })).await;
    lucas
        .send(&ClientMsg::SendMessage { channel_id: geral, content: "x".repeat(MAX_MESSAGE_CHARS + 1) })
        .await
        .unwrap();
    expect(&mut lucas, |x| matches!(x, ServerMsg::Error { code: ErrorCode::InvalidInput, .. })).await;
    lucas.send(&ClientMsg::SendMessage { channel_id: voz, content: "oi".into() }).await.unwrap();
    expect(&mut lucas, |x| matches!(x, ServerMsg::Error { code: ErrorCode::NotFound, .. })).await;

    // Dono NÃO pode editar mensagem do Lucas
    owner.send(&ClientMsg::EditMessage { message_id: m.id, content: "hackeado".into() }).await.unwrap();
    expect(&mut owner, |x| matches!(x, ServerMsg::Error { code: ErrorCode::Forbidden, .. })).await;

    // Lucas edita a própria
    lucas.send(&ClientMsg::EditMessage { message_id: m.id, content: "bora jogar hoje?".into() }).await.unwrap();
    let ServerMsg::MessageEdited(e) = expect(&mut owner, |x| matches!(x, ServerMsg::MessageEdited(_))).await else {
        unreachable!()
    };
    assert_eq!(e.content.as_deref(), Some("bora jogar hoje?"));
    assert!(e.edited_at.is_some());

    // Histórico
    for i in 0..5 {
        owner.send(&ClientMsg::SendMessage { channel_id: geral, content: format!("msg {i}") }).await.unwrap();
    }
    for _ in 0..5 {
        expect(&mut lucas, |x| matches!(x, ServerMsg::MessageCreated(_))).await;
    }
    lucas.send(&ClientMsg::FetchHistory { channel_id: geral, before: None, limit: 3 }).await.unwrap();
    let ServerMsg::History { messages, has_more, .. } =
        expect(&mut lucas, |x| matches!(x, ServerMsg::History { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(messages.iter().map(|m| m.content.clone().unwrap()).collect::<Vec<_>>(), ["msg 2", "msg 3", "msg 4"]);
    assert!(has_more);
    lucas.send(&ClientMsg::FetchHistory { channel_id: geral, before: Some(messages[0].id), limit: 10 }).await.unwrap();
    let ServerMsg::History { messages: older, has_more, .. } =
        expect(&mut lucas, |x| matches!(x, ServerMsg::History { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(older.len(), 3);
    assert_eq!(older[0].content.as_deref(), Some("bora jogar hoje?"));
    assert!(!has_more);

    // Lucas NÃO pode apagar mensagem do dono; o dono pode apagar a do Lucas
    let owner_msg = older[1].id;
    lucas.send(&ClientMsg::DeleteMessage { message_id: owner_msg }).await.unwrap();
    expect(&mut lucas, |x| matches!(x, ServerMsg::Error { code: ErrorCode::Forbidden, .. })).await;
    owner.send(&ClientMsg::DeleteMessage { message_id: m.id }).await.unwrap();
    expect(&mut lucas, |x| matches!(x, ServerMsg::MessageDeleted { message_id, .. } if *message_id == m.id)).await;
    let gone = db::message(&t.running.hub.db, m.id).await.unwrap().unwrap();
    assert_eq!(gone.content, None, "o texto some de verdade do banco");

    // Lucas sai → dono recebe presença offline
    lucas.close();
    let lid = lucas.welcome.me.id;
    expect(&mut owner, |x| matches!(x, ServerMsg::Presence { user_id, online: false } if *user_id == lid)).await;

    // Lucas volta SEM convite válido (já é membro) e as não lidas foram salvas
    let mut lucas = Session::connect(&t.no_code(), &lucas_id, "Lucas").await.unwrap();
    assert_eq!(lucas.welcome.members.len(), 2);
    let rs = lucas.welcome.read_states.iter().find(|r| r.channel_id == geral).unwrap();
    assert_eq!(rs.last_read_message_id, m.id, "marcou como lida a própria mensagem");
    lucas.send(&ClientMsg::Ping).await.unwrap();
    expect(&mut lucas, |x| matches!(x, ServerMsg::Pong)).await;

    t.running.shutdown().await;
}

#[tokio::test]
async fn acessos_negados() {
    let t = setup().await;

    // Sem convite e sem ser membro
    let e = Session::connect(&t.no_code(), &Identity::generate(), "Intruso").await.err().unwrap();
    assert_eq!(code_of(&e), Some(ErrorCode::InvalidInvite));

    // Convite inexistente
    let mut fake = t.no_code();
    fake.code = "NAOEXISTE".into();
    let e = Session::connect(&fake, &Identity::generate(), "Intruso").await.err().unwrap();
    assert_eq!(code_of(&e), Some(ErrorCode::InvalidInvite));

    // Convite expirado
    let expired = t.invite(None, Some(db::now_ms() - 1000)).await;
    let e = Session::connect(&expired, &Identity::generate(), "Atrasado").await.err().unwrap();
    assert_eq!(code_of(&e), Some(ErrorCode::InvalidInvite));

    // Banido, mesmo com convite válido
    let gui = Identity::generate();
    db::ban(&t.running.hub.db, &gui.public_key(), None, Some("chato")).await.unwrap();
    let ok_invite = t.invite(None, None).await;
    let e = Session::connect(&ok_invite, &gui, "Gui").await.err().unwrap();
    assert_eq!(code_of(&e), Some(ErrorCode::Banned));

    // Fingerprint errado no convite (host falso / man-in-the-middle) → nem conecta
    let mut wrong = ok_invite.clone();
    wrong.fingerprint[0] ^= 0xFF;
    let e = Session::connect(&wrong, &Identity::generate(), "Bia").await.err().unwrap();
    assert!(code_of(&e).is_none(), "falha no TLS, antes de falar com o host: {e:#}");

    // Com o convite certo, funciona
    assert!(Session::connect(&ok_invite, &Identity::generate(), "Bia").await.is_ok());

    t.running.shutdown().await;
}

#[tokio::test]
async fn limite_de_mensagens_por_segundo() {
    let t = setup().await;
    let mut owner = Session::connect(&t.no_code(), &t.owner, "Marina").await.unwrap();
    let geral = owner.welcome.channels[0].id;
    for i in 0..30 {
        owner.send(&ClientMsg::SendMessage { channel_id: geral, content: format!("spam {i}") }).await.unwrap();
    }
    expect(&mut owner, |x| matches!(x, ServerMsg::Error { code: ErrorCode::RateLimited, .. })).await;
    t.running.shutdown().await;
}

#[tokio::test]
async fn expulsar_banir_sair_e_desbanir() {
    let t = setup().await;
    let inv = t.invite(None, None).await;
    let mut owner = Session::connect(&t.no_code(), &t.owner, "Marina").await.unwrap();

    let lucas = Identity::generate();
    let bia = Identity::generate();
    let rafa = Identity::generate();
    let mut l = Session::connect(&inv, &lucas, "Lucas").await.unwrap();
    let mut b = Session::connect(&inv, &bia, "Bia").await.unwrap();
    let mut r = Session::connect(&inv, &rafa, "Rafa").await.unwrap();
    let lucas_id = l.welcome.me.id;
    let bia_id = b.welcome.me.id;
    let rafa_id = r.welcome.me.id;
    let geral = l.welcome.channels.iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;
    l.send(&ClientMsg::SendMessage { channel_id: geral, content: "oi".into() }).await.unwrap();

    // Membro comum não pode expulsar
    b.send(&ClientMsg::Kick { user_id: lucas_id }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::Error { code: ErrorCode::Forbidden, .. })).await;
    // O dono não pode ser expulso
    owner.send(&ClientMsg::Kick { user_id: owner.welcome.me.id }).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::Error { code: ErrorCode::Forbidden, .. })).await;

    // Expulsar: Lucas é avisado, os outros veem ele sumir
    owner.send(&ClientMsg::Kick { user_id: lucas_id }).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::Removed { banned: false, .. })).await;
    expect(&mut b, |m| *m == ServerMsg::MemberRemoved { user_id: lucas_id }).await;
    // Sem convite não volta; com convite volta (mesmo usuário, mensagens antigas continuam dele)
    let e = Session::connect(&t.no_code(), &lucas, "Lucas").await.err().expect("devia recusar");
    assert_eq!(code_of(&e), Some(ErrorCode::InvalidInvite));
    let l2 = Session::connect(&inv, &lucas, "Lucas").await.unwrap();
    assert_eq!(l2.welcome.me.id, lucas_id);
    drop(l2);

    // Banir com motivo: não volta nem com convite
    owner.send(&ClientMsg::Ban { user_id: bia_id, reason: Some("  spam  ".into()) }).await.unwrap();
    let m = expect(&mut b, |m| matches!(m, ServerMsg::Removed { .. })).await;
    assert_eq!(m, ServerMsg::Removed { banned: true, reason: Some("spam".into()) });
    let e = Session::connect(&inv, &bia, "Bia").await.err().expect("devia recusar");
    assert_eq!(code_of(&e), Some(ErrorCode::Banned));

    // Lista de banidos e desbanir
    owner.send(&ClientMsg::ListBans).await.unwrap();
    let ServerMsg::Bans(list) = expect(&mut owner, |m| matches!(m, ServerMsg::Bans(_))).await else { unreachable!() };
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].display_name, "Bia");
    owner.send(&ClientMsg::Unban { public_key: bia.public_key() }).await.unwrap();
    let ServerMsg::Bans(list) = expect(&mut owner, |m| matches!(m, ServerMsg::Bans(_))).await else { unreachable!() };
    assert!(list.is_empty());
    drop(Session::connect(&inv, &bia, "Bia").await.unwrap());

    // Sair por conta própria: some da lista; o dono não pode sair
    r.send(&ClientMsg::Leave).await.unwrap();
    expect(&mut owner, |m| *m == ServerMsg::MemberRemoved { user_id: rafa_id }).await;
    let members: Vec<i64> = db::members(&t.running.hub.db).await.unwrap().iter().map(|u| u.id).collect();
    assert!(!members.contains(&rafa_id));
    owner.send(&ClientMsg::Leave).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::Error { code: ErrorCode::Forbidden, .. })).await;

    t.running.shutdown().await;
}

#[tokio::test]
async fn silenciar_esconde_as_mensagens_dos_outros() {
    let t = setup().await;
    let inv = t.invite(None, None).await;
    let mut owner = Session::connect(&t.no_code(), &t.owner, "Marina").await.unwrap();
    let mut l = Session::connect(&inv, &Identity::generate(), "Lucas").await.unwrap();
    let bia = Identity::generate();
    let mut b = Session::connect(&inv, &bia, "Bia").await.unwrap();
    let lucas_id = l.welcome.me.id;
    let geral = l.welcome.channels.iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;

    // Só o dono silencia
    b.send(&ClientMsg::Mute { user_id: lucas_id, minutes: 60 }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::Error { code: ErrorCode::Forbidden, .. })).await;

    // Dono silencia por 1 h: só o dono fica sabendo
    owner.send(&ClientMsg::Mute { user_id: lucas_id, minutes: 60 }).await.unwrap();
    let ServerMsg::MemberUpdated(u) = expect(&mut owner, |m| matches!(m, ServerMsg::MemberUpdated(_))).await else {
        unreachable!()
    };
    assert!(u.muted_until.is_some());

    // Lucas escreve: ele e o dono veem (oculta), a Bia não
    l.send(&ClientMsg::SendMessage { channel_id: geral, content: "ninguém me ouve?".into() }).await.unwrap();
    let ServerMsg::MessageCreated(m) = expect(&mut l, |m| matches!(m, ServerMsg::MessageCreated(_))).await else {
        unreachable!()
    };
    assert!(m.hidden);
    expect(&mut owner, |x| matches!(x, ServerMsg::MessageCreated(y) if y.id == m.id)).await;
    b.send(&ClientMsg::SendMessage { channel_id: geral, content: "oi".into() }).await.unwrap();
    // A primeira mensagem que a Bia recebe é a dela mesma (a do Lucas não chegou)
    let ServerMsg::MessageCreated(first) = expect(&mut b, |m| matches!(m, ServerMsg::MessageCreated(_))).await else {
        unreachable!()
    };
    assert_eq!(first.content.as_deref(), Some("oi"));

    // Histórico e "última mensagem do canal" também escondem
    b.send(&ClientMsg::FetchHistory { channel_id: geral, before: None, limit: 50 }).await.unwrap();
    let ServerMsg::History { messages, .. } = expect(&mut b, |m| matches!(m, ServerMsg::History { .. })).await else {
        unreachable!()
    };
    assert!(messages.iter().all(|x| !x.hidden));
    let hidden_last = db::channels(&t.running.hub.db, b.welcome.me.id, false).await.unwrap();
    assert!(hidden_last.iter().all(|c| c.last_message_id != m.id));
    owner.send(&ClientMsg::FetchHistory { channel_id: geral, before: None, limit: 50 }).await.unwrap();
    let ServerMsg::History { messages, .. } = expect(&mut owner, |m| matches!(m, ServerMsg::History { .. })).await
    else {
        unreachable!()
    };
    assert!(messages.iter().any(|x| x.hidden));

    // A Bia, entrando de novo, não fica sabendo do silêncio
    drop(b);
    let b2 = Session::connect(&inv, &bia, "Bia").await.unwrap();
    assert!(b2.welcome.members.iter().all(|u| u.muted_until.is_none()));

    // Tirar o silêncio: volta ao normal
    owner.send(&ClientMsg::Mute { user_id: lucas_id, minutes: 0 }).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::MemberUpdated(u) if u.muted_until.is_none())).await;
    l.send(&ClientMsg::SendMessage { channel_id: geral, content: "voltei".into() }).await.unwrap();
    let ServerMsg::MessageCreated(m) = expect(&mut l, |m| matches!(m, ServerMsg::MessageCreated(_))).await else {
        unreachable!()
    };
    assert!(!m.hidden);

    t.running.shutdown().await;
}

#[tokio::test]
async fn voz_repassa_so_para_o_mesmo_canal() {
    let t = setup().await;
    let inv = t.invite(None, None).await;
    let mut owner = Session::connect(&t.no_code(), &t.owner, "Marina").await.unwrap();
    let mut l = Session::connect(&inv, &Identity::generate(), "Lucas").await.unwrap();
    let mut b = Session::connect(&inv, &Identity::generate(), "Bia").await.unwrap();
    let voz = owner.welcome.channels.iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;
    let geral = owner.welcome.channels.iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;
    let owner_id = owner.welcome.me.id;

    // Canal de texto não serve para voz
    owner.send(&ClientMsg::JoinVoice { channel_id: geral }).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::Error { code: ErrorCode::NotFound, .. })).await;

    // Dono e Lucas entram; todo mundo (até a Bia, fora da call) vê quem está lá
    owner.send(&ClientMsg::JoinVoice { channel_id: voz }).await.unwrap();
    l.send(&ClientMsg::JoinVoice { channel_id: voz }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::VoiceStates(v) if v.len() == 2)).await;

    // Áudio do dono chega no Lucas (com o autor), e não na Bia
    owner.send_datagram(voice_packet::client(1, b"opus-falso")).unwrap();
    let d = tokio::time::timeout(Duration::from_secs(3), l.read_datagram()).await.unwrap().unwrap();
    assert_eq!(voice_packet::parse_relayed(&d), Some((owner_id, 1, &b"opus-falso"[..])));
    assert!(tokio::time::timeout(Duration::from_millis(300), b.read_datagram()).await.is_err());

    // Mutado: o host nem repassa
    owner.send(&ClientMsg::VoiceFlags { muted: true, deafened: false }).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::VoiceStates(v) if v.iter().any(|x| x.muted))).await;
    owner.send_datagram(voice_packet::client(2, b"x")).unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(300), l.read_datagram()).await.is_err());

    // Quem desconecta sai da call
    drop(l);
    expect(&mut owner, |m| matches!(m, ServerMsg::VoiceStates(v) if v.len() == 1)).await;

    // Quem entra depois já recebe a lista no Welcome
    let late = Session::connect(&inv, &Identity::generate(), "Rafa").await.unwrap();
    assert_eq!(late.welcome.voice.len(), 1);

    t.running.shutdown().await;
}

#[tokio::test]
async fn admin_muta_e_tira_da_call() {
    let t = setup().await;
    let inv = t.invite(None, None).await;
    let mut owner = Session::connect(&t.no_code(), &t.owner, "Marina").await.unwrap();
    let mut l = Session::connect(&inv, &Identity::generate(), "Lucas").await.unwrap();
    let voz = owner.welcome.channels.iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;
    let lucas_id = l.welcome.me.id;

    owner.send(&ClientMsg::JoinVoice { channel_id: voz }).await.unwrap();
    l.send(&ClientMsg::JoinVoice { channel_id: voz }).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::VoiceStates(v) if v.len() == 2)).await;

    // Quem não é dono não pode
    l.send(&ClientMsg::VoiceDisconnect { user_id: owner.welcome.me.id }).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::Error { code: ErrorCode::Forbidden, .. })).await;

    // Dono muta o Lucas: o áudio dele para de chegar, e ele não consegue se desmutar
    owner.send(&ClientMsg::VoiceForceMute { user_id: lucas_id, muted: true }).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::VoiceStates(v) if v.iter().any(|x| x.user_id == lucas_id && x.forced)))
        .await;
    l.send(&ClientMsg::VoiceFlags { muted: false, deafened: false }).await.unwrap();
    l.send_datagram(voice_packet::client(1, b"oi")).unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(300), owner.read_datagram()).await.is_err());

    // Sair e voltar não tira o mudo do admin
    l.send(&ClientMsg::LeaveVoice).await.unwrap();
    l.send(&ClientMsg::JoinVoice { channel_id: voz }).await.unwrap();
    expect(
        &mut owner,
        |m| matches!(m, ServerMsg::VoiceStates(v) if v.iter().any(|x| x.user_id == lucas_id && x.forced)),
    )
    .await;

    // Desconectar da call
    owner.send(&ClientMsg::VoiceDisconnect { user_id: lucas_id }).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::VoiceStates(v) if v.len() == 1 && v[0].user_id != lucas_id)).await;

    t.running.shutdown().await;
}

#[tokio::test]
async fn configuracoes_cargos_canais_e_trancar() {
    use npc_common::protocol::perm;
    let t = setup().await;
    let inv = t.invite(None, None).await;
    let mut owner = Session::connect(&t.no_code(), &t.owner, "Marina").await.unwrap();
    let mut l = Session::connect(&inv, &Identity::generate(), "Lucas").await.unwrap();
    let mut b = Session::connect(&inv, &Identity::generate(), "Bia").await.unwrap();
    let (lucas, bia) = (l.welcome.me.id, b.welcome.me.id);

    // Sem cargo, o Lucas não muda nada
    l.send(&ClientMsg::CreateChannel { name: "x".into(), kind: ChannelKind::Text }).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::Error { code: ErrorCode::Forbidden, .. })).await;

    // Dono cria o cargo Moderador e dá para o Lucas
    owner
        .send(&ClientMsg::CreateRole {
            name: "Moderador".into(),
            color: 0x7aa2f7,
            permissions: perm::KICK | perm::MANAGE_CHANNELS,
        })
        .await
        .unwrap();
    let role = expect(&mut l, |m| matches!(m, ServerMsg::ServerUpdated(s) if s.roles.len() == 1)).await;
    let ServerMsg::ServerUpdated(info) = role else { unreachable!() };
    owner.send(&ClientMsg::SetMemberRoles { user_id: lucas, roles: vec![info.roles[0].id] }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::MemberUpdated(u) if u.id == lucas && u.roles.len() == 1)).await;

    // Agora ele cria canal (nome de texto vira "jogos-hoje"), reordena e apaga
    l.send(&ClientMsg::CreateChannel { name: "Jogos Hoje".into(), kind: ChannelKind::Text }).await.unwrap();
    let chans =
        expect(&mut b, |m| matches!(m, ServerMsg::ChannelsUpdated(c) if c.iter().any(|c| c.name == "jogos-hoje")))
            .await;
    let ServerMsg::ChannelsUpdated(chans) = chans else { unreachable!() };
    let novo = chans.iter().find(|c| c.name == "jogos-hoje").unwrap().id;
    let mut ids: Vec<i64> = chans.iter().map(|c| c.id).collect();
    ids.retain(|i| *i != novo);
    ids.insert(0, novo);
    l.send(&ClientMsg::ReorderChannels { ids }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::ChannelsUpdated(c) if c[0].id == novo)).await;
    l.send(&ClientMsg::DeleteChannel { channel_id: novo }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::ChannelsUpdated(c) if !c.iter().any(|c| c.id == novo))).await;

    // Moderador expulsa quem não tem cargo, mas não mexe com o dono
    l.send(&ClientMsg::Kick { user_id: owner.welcome.me.id }).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::Error { code: ErrorCode::Forbidden, .. })).await;
    // Bia não pode convidar se "todos podem convidar" estiver desligado
    owner
        .send(&ClientMsg::UpdateServer {
            name: "Os Brabos".into(),
            description: "nova".into(),
            locked: false,
            everyone_can_invite: false,
            retention_days: None,
        })
        .await
        .unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::ServerUpdated(s) if !s.everyone_can_invite && s.description == "nova"))
        .await;
    b.send(&ClientMsg::CreateInvite { max_uses: None, expires_in_hours: None }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::Error { code: ErrorCode::Forbidden, .. })).await;
    l.send(&ClientMsg::Kick { user_id: bia }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::Removed { banned: false, .. })).await;

    // Convites ativos: listar e cancelar
    owner.send(&ClientMsg::ListInvites).await.unwrap();
    let list = expect(&mut owner, |m| matches!(m, ServerMsg::Invites(_))).await;
    let ServerMsg::Invites(list) = list else { unreachable!() };
    assert!(!list.is_empty());
    owner.send(&ClientMsg::RevokeInvite { code: inv.code.clone() }).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::Invites(l) if !l.iter().any(|i| i.code == inv.code))).await;

    // Trancado: ninguém novo entra, nem com convite válido
    let inv2 = t.invite(None, None).await;
    owner
        .send(&ClientMsg::UpdateServer {
            name: "Os Brabos".into(),
            description: String::new(),
            locked: true,
            everyone_can_invite: true,
            retention_days: Some(30),
        })
        .await
        .unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::ServerUpdated(s) if s.locked && s.retention_days == Some(30))).await;
    let e = Session::connect(&inv2, &Identity::generate(), "Rafa").await.err().expect("trancado");
    assert!(e.to_string().contains("trancado"), "{e}");

    // Ícone: só PNG
    owner.send(&ClientMsg::SetServerIcon { png: Some(b"nao-e-png".to_vec()) }).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::Error { code: ErrorCode::InvalidInput, .. })).await;

    t.running.shutdown().await;
}

#[tokio::test]
async fn tela_compartilhada_so_para_quem_assiste() {
    let t = setup().await;
    let inv = t.invite(None, None).await;
    let mut owner = Session::connect(&t.no_code(), &t.owner, "Marina").await.unwrap();
    let mut l = Session::connect(&inv, &Identity::generate(), "Lucas").await.unwrap();
    let mut b = Session::connect(&inv, &Identity::generate(), "Bia").await.unwrap();
    let voz = owner.welcome.channels.iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;
    let owner_id = owner.welcome.me.id;

    // Fora da call não compartilha
    owner.send(&ClientMsg::StartShare).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::Error { code: ErrorCode::InvalidInput, .. })).await;

    for s in [&mut owner, &mut l, &mut b] {
        s.send(&ClientMsg::JoinVoice { channel_id: voz }).await.unwrap();
    }
    owner.send(&ClientMsg::StartShare).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::VoiceStates(v) if v.iter().any(|x| x.user_id == owner_id && x.sharing)))
        .await;

    // Lucas assiste: o dono recebe o pedido de quadro completo
    l.send(&ClientMsg::WatchShare { user_id: Some(owner_id) }).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::KeyframeNeeded)).await;
    // ...e todo mundo vê que o Lucas está assistindo
    let lucas = l.welcome.me.id;
    expect(&mut owner, |m| {
        matches!(m, ServerMsg::VoiceStates(v) if v.iter().any(|x| x.user_id == lucas && x.watching == Some(owner_id)))
    })
    .await;

    // Quadro parcial antes do completo não chega (não daria para decodificar)
    owner.send_video(&video_packet::client(false, b"parcial")).await.unwrap();
    owner.send_video(&video_packet::client(true, b"completo")).await.unwrap();
    let d = tokio::time::timeout(Duration::from_secs(3), l.read_video()).await.unwrap().unwrap();
    assert_eq!(video_packet::parse_relayed(&d), Some((owner_id, true, &b"completo"[..])));
    owner.send_video(&video_packet::client(false, b"depois")).await.unwrap();
    let d = tokio::time::timeout(Duration::from_secs(3), l.read_video()).await.unwrap().unwrap();
    assert_eq!(video_packet::parse_relayed(&d), Some((owner_id, false, &b"depois"[..])));

    // A Bia está na call mas não assiste: não recebe nada
    assert!(tokio::time::timeout(Duration::from_millis(300), b.read_video()).await.is_err());

    // Parou de compartilhar: nada mais passa, e não dá para assistir
    owner.send(&ClientMsg::StopShare).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::VoiceStates(v) if v.iter().all(|x| !x.sharing))).await;
    owner.send_video(&video_packet::client(true, b"tarde")).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(300), l.read_video()).await.is_err());
    b.send(&ClientMsg::WatchShare { user_id: Some(owner_id) }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::Error { code: ErrorCode::NotFound, .. })).await;

    t.running.shutdown().await;
}

/// Dois servidores no mesmo PC: cada um na sua porta, e cada convite chega no servidor certo.
#[tokio::test]
async fn dois_servidores_no_mesmo_pc() {
    let owner = Identity::generate();
    let (d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    npc_host::init(d1.path(), "Primeiro", "", &owner.public_key()).await.unwrap();
    npc_host::init(d2.path(), "Segundo", "", &owner.public_key()).await.unwrap();
    let r1 = npc_host::start_on_free_port(d1.path(), 0).await.unwrap();
    let r2 = npc_host::start_on_free_port(d2.path(), 0).await.unwrap();
    assert_ne!(r1.local_addr.port(), r2.local_addr.port());
    for (r, name) in [(&r1, "Primeiro"), (&r2, "Segundo")] {
        let inv = npc_host::invite("127.0.0.1", r.local_addr.port(), "", r.fingerprint);
        let s = Session::connect(&inv, &owner, "Dono").await.unwrap();
        assert_eq!(s.welcome.server.name, name);
    }
    r2.shutdown().await;
    // O primeiro continua de pé depois que o segundo desliga
    let inv = npc_host::invite("127.0.0.1", r1.local_addr.port(), "", r1.fingerprint);
    Session::connect(&inv, &owner, "Dono").await.unwrap();
    r1.shutdown().await;
}

#[tokio::test]
async fn expulso_volta_sem_cargo() {
    let t = setup().await;
    let inv = t.invite(None, None).await;
    let mut owner = Session::connect(&t.no_code(), &t.owner, "Marina").await.unwrap();
    let lucas = Identity::generate();
    let mut l = Session::connect(&inv, &lucas, "Lucas").await.unwrap();
    let lucas_id = l.welcome.me.id;

    // Lucas vira moderador
    owner.send(&ClientMsg::CreateRole { name: "Mod".into(), color: 0, permissions: perm::KICK }).await.unwrap();
    let ServerMsg::ServerUpdated(info) = expect(&mut owner, |m| matches!(m, ServerMsg::ServerUpdated(_))).await else {
        unreachable!()
    };
    let role = info.roles[0].id;
    owner.send(&ClientMsg::SetMemberRoles { user_id: lucas_id, roles: vec![role] }).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::MemberUpdated(u) if u.roles == vec![role])).await;

    // Expulso e volta com convite: mesmo usuário, mas sem o cargo
    owner.send(&ClientMsg::Kick { user_id: lucas_id }).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::Removed { .. })).await;
    let l2 = Session::connect(&inv, &lucas, "Lucas").await.unwrap();
    assert_eq!(l2.welcome.me.id, lucas_id);
    assert!(l2.welcome.me.roles.is_empty(), "voltou com cargo: {:?}", l2.welcome.me.roles);

    t.running.shutdown().await;
}

#[tokio::test]
async fn foto_de_perfil_chega_para_os_outros() {
    let t = setup().await;
    let inv = t.invite(None, None).await;
    let mut l = Session::connect(&inv, &Identity::generate(), "Lucas").await.unwrap();
    let mut b = Session::connect(&inv, &Identity::generate(), "Bia").await.unwrap();
    let lucas_id = l.welcome.me.id;
    assert!(l.welcome.me.avatar.is_none());

    // Não aceita o que não é PNG
    l.send(&ClientMsg::SetAvatar { png: Some(b"isso nao e png".to_vec()) }).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::Error { code: ErrorCode::InvalidInput, .. })).await;

    // Lucas põe uma foto: a Bia recebe o identificador e baixa a foto
    let png = b"\x89PNG\r\n\x1a\nfoto do lucas".to_vec();
    let id = npc_common::protocol::avatar_id(&png);
    l.send(&ClientMsg::SetAvatar { png: Some(png.clone()) }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::MemberUpdated(u) if u.id == lucas_id && u.avatar == Some(id))).await;
    b.send(&ClientMsg::FetchAvatars { user_ids: vec![lucas_id, lucas_id, 9999] }).await.unwrap();
    let ServerMsg::Avatar { user_id, png: got } = expect(&mut b, |m| matches!(m, ServerMsg::Avatar { .. })).await
    else {
        unreachable!()
    };
    assert_eq!((user_id, got), (lucas_id, Some(png)));

    // Quem entra depois já vê o identificador na lista de membros
    let r = Session::connect(&inv, &Identity::generate(), "Rafa").await.unwrap();
    assert_eq!(r.welcome.members.iter().find(|u| u.id == lucas_id).unwrap().avatar, Some(id));

    // Tirar a foto
    l.send(&ClientMsg::SetAvatar { png: None }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::MemberUpdated(u) if u.id == lucas_id && u.avatar.is_none())).await;

    t.running.shutdown().await;
}

#[tokio::test]
async fn imagem_no_chat_chega_e_respeita_limites() {
    let t = setup().await;
    let inv = t.invite(None, None).await;
    let mut l = Session::connect(&inv, &Identity::generate(), "Lucas").await.unwrap();
    let mut b = Session::connect(&inv, &Identity::generate(), "Bia").await.unwrap();
    let geral = l.welcome.channels.iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;
    let jpeg = |n: u8| [&[0xFF, 0xD8, 0xFF][..], &[n; 100]].concat();

    // Não é JPEG, ou tamanho absurdo: recusa
    let bad = ClientMsg::SendImage {
        channel_id: geral,
        content: String::new(),
        jpeg: b"png?".to_vec(),
        width: 10,
        height: 10,
    };
    l.send(&bad).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::Error { code: ErrorCode::InvalidInput, .. })).await;
    let huge =
        ClientMsg::SendImage { channel_id: geral, content: String::new(), jpeg: jpeg(1), width: 5000, height: 10 };
    l.send(&huge).await.unwrap();
    expect(&mut l, |m| matches!(m, ServerMsg::Error { code: ErrorCode::InvalidInput, .. })).await;

    // Imagem sem texto: a Bia recebe a mensagem e baixa a imagem
    let img = jpeg(7);
    let id = npc_common::protocol::image_id(&img);
    l.send(&ClientMsg::SendImage {
        channel_id: geral,
        content: String::new(),
        jpeg: img.clone(),
        width: 640,
        height: 480,
    })
    .await
    .unwrap();
    let ServerMsg::MessageCreated(m) = expect(&mut b, |m| matches!(m, ServerMsg::MessageCreated(_))).await else {
        unreachable!()
    };
    assert_eq!(m.image, Some(npc_common::protocol::ImageRef { id, width: 640, height: 480 }));
    assert_eq!(m.content.as_deref(), Some(""));
    b.send(&ClientMsg::FetchImages { ids: vec![id] }).await.unwrap();
    let ServerMsg::Image { jpeg: got, .. } = expect(&mut b, |m| matches!(m, ServerMsg::Image { .. })).await else {
        unreachable!()
    };
    assert_eq!(got, Some(img));

    // Apagou a mensagem: a imagem some do host também
    l.send(&ClientMsg::DeleteMessage { message_id: m.id }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::MessageDeleted { .. })).await;
    b.send(&ClientMsg::FetchImages { ids: vec![id] }).await.unwrap();
    expect(&mut b, |m| matches!(m, ServerMsg::Image { jpeg: None, .. })).await;

    // Limite de espaço: as mais antigas saem primeiro
    let db = &t.running.hub.db;
    for n in 0..3u8 {
        db::store_image(db, &[n; 8], &[n; 1000]).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    db::prune_images(db, 2000).await.unwrap();
    assert!(db::image(db, &[0; 8]).await.unwrap().is_none());
    assert!(db::image(db, &[2; 8]).await.unwrap().is_some());

    t.running.shutdown().await;
}

#[tokio::test]
async fn silenciado_nao_burla_editando_mensagem_antiga() {
    let t = setup().await;
    let inv = t.invite(None, None).await;
    let mut owner = Session::connect(&t.no_code(), &t.owner, "Marina").await.unwrap();
    let mut l = Session::connect(&inv, &Identity::generate(), "Lucas").await.unwrap();
    let mut b = Session::connect(&inv, &Identity::generate(), "Bia").await.unwrap();
    let lucas_id = l.welcome.me.id;
    let geral = l.welcome.channels.iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;

    // Mensagem normal, antes do silêncio: todos veem
    l.send(&ClientMsg::SendMessage { channel_id: geral, content: "oi".into() }).await.unwrap();
    let ServerMsg::MessageCreated(m) = expect(&mut b, |m| matches!(m, ServerMsg::MessageCreated(_))).await else {
        unreachable!()
    };
    assert!(!m.hidden);

    owner.send(&ClientMsg::Mute { user_id: lucas_id, minutes: 60 }).await.unwrap();
    expect(&mut owner, |m| matches!(m, ServerMsg::MemberUpdated(u) if u.muted_until.is_some())).await;

    // Silenciado edita a mensagem antiga: a Bia não recebe o texto novo (a mensagem some para ela)
    l.send(&ClientMsg::EditMessage { message_id: m.id, content: "burlei o silêncio".into() }).await.unwrap();
    let got = expect(&mut b, |x| {
        matches!(x, ServerMsg::MessageEdited(y) if y.id == m.id)
            || matches!(x, ServerMsg::MessageDeleted { message_id, .. } if *message_id == m.id)
    })
    .await;
    assert_eq!(got, ServerMsg::MessageDeleted { channel_id: geral, message_id: m.id });
    // O autor e o dono veem a edição (oculta)
    expect(&mut l, |x| matches!(x, ServerMsg::MessageEdited(y) if y.id == m.id && y.hidden)).await;
    expect(&mut owner, |x| matches!(x, ServerMsg::MessageEdited(y) if y.id == m.id && y.hidden)).await;
    // E o histórico da Bia não traz a mensagem
    b.send(&ClientMsg::FetchHistory { channel_id: geral, before: None, limit: 50 }).await.unwrap();
    let ServerMsg::History { messages, .. } = expect(&mut b, |x| matches!(x, ServerMsg::History { .. })).await else {
        unreachable!()
    };
    assert!(messages.iter().all(|x| x.id != m.id));

    t.running.shutdown().await;
}
