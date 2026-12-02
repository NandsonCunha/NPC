//! A camada de rede do app contra um host real (QUIC no 127.0.0.1).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use npc_client::data::{ConnStatus, ServerConn};
use npc_client::net::{Emit, Net, NetEvent};
use npc_common::protocol::{ClientMsg, ErrorCode, ServerMsg};
use npc_common::{Identity, Invite};

/// Junta os eventos de um servidor e aplica no estado, como a interface faz.
struct Probe {
    events: Arc<Mutex<Vec<NetEvent>>>,
    /// Respostas que a interface trata à parte (convite criado, erros).
    replies: std::cell::RefCell<Vec<ServerMsg>>,
}

impl Probe {
    fn new() -> (Self, Emit) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let e = events.clone();
        (Self { events, replies: Default::default() }, Arc::new(move |_id, ev| e.lock().unwrap().push(ev)))
    }
    /// Aplica os eventos até `cond` ficar verdadeira (ou falha em 20 s).
    fn until(&self, s: &mut ServerConn, what: &str, cond: impl Fn(&ServerConn) -> bool) {
        let t = Instant::now();
        loop {
            for ev in self.events.lock().unwrap().drain(..) {
                if let NetEvent::Msg(m @ (ServerMsg::InviteCreated { .. } | ServerMsg::Error { .. })) = &ev {
                    self.replies.borrow_mut().push(m.clone());
                }
                s.apply(ev);
            }
            if cond(s) {
                return;
            }
            // Folga maior que o tempo-limite de conexão do app (10 s)
            assert!(t.elapsed() < Duration::from_secs(20), "esperando: {what} (status: {:?})", s.status);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn host_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap()
}

#[test]
fn conversa_entre_dois_clientes_e_reconexao() {
    let rt = host_rt();
    let dir = tempfile::tempdir().unwrap();
    let owner = Identity::generate();
    let (port, fp, code) = rt.block_on(async {
        npc_host::init(dir.path(), "Os Brabos", "", &owner.public_key()).await.unwrap();
        let r = npc_host::start(dir.path(), "127.0.0.1:0".parse().unwrap()).await.unwrap();
        let code = npc_host::db::create_invite(&r.hub.db, None, None, None).await.unwrap();
        let out = (r.local_addr.port(), r.fingerprint, code);
        // Mantém o host rodando até o fim do teste
        std::mem::forget(r);
        out
    });
    let invite = Invite { host: "127.0.0.1".into(), port, code, fingerprint: fp };
    let net = Net::new().unwrap();

    // Dono e Lucas conectam
    let (p1, e1) = Probe::new();
    let mut a = ServerConn::new(1, invite.clone(), "?".into());
    a.tx = Some(net.connect(1, invite.clone(), owner.clone(), "Marina".into(), true, e1));
    p1.until(&mut a, "dono online", |s| s.online());
    assert_eq!(a.name, "Os Brabos");

    let lucas = Identity::generate();
    let (p2, e2) = Probe::new();
    let mut b = ServerConn::new(2, invite.clone(), "?".into());
    b.tx = Some(net.connect(2, invite.clone(), lucas, "Lucas".into(), true, e2));
    p2.until(&mut b, "lucas online", |s| s.online());
    p1.until(&mut a, "dono vê o Lucas", |s| s.members.iter().any(|m| m.display_name == "Lucas" && m.online));

    // Lucas manda mensagem → dono recebe e conta como não lida
    let geral = b.first_text_channel().unwrap();
    assert!(b.send(ClientMsg::SendMessage { channel_id: geral, content: "bora jogar?".into() }));
    p1.until(&mut a, "dono recebe", |s| s.messages.get(&geral).is_some_and(|v| v.len() == 1));
    assert_eq!(a.unread(geral), 1);
    assert!(a.mark_read(geral));
    assert_eq!(a.unread(geral), 0);

    // Lucas desconecta (drop do canal) → dono vê offline
    let lucas_id = b.me.as_ref().unwrap().id;
    b.tx = None;
    p1.until(&mut a, "Lucas offline", |s| s.member(lucas_id).is_some_and(|m| !m.online));

    // Convite inválido na primeira entrada → JoinFailed, sem tentar de novo
    let (p3, e3) = Probe::new();
    let mut bad_inv = invite.clone();
    bad_inv.code = "NAOEXISTE".into();
    let mut c = ServerConn::new(3, bad_inv.clone(), "?".into());
    c.tx = Some(net.connect(3, bad_inv, Identity::generate(), "Intruso".into(), true, e3));
    p3.until(&mut c, "convite recusado", |s| matches!(s.status, ConnStatus::Failed(_)));
    assert!(c.status.detail().contains("Convite inválido"), "{:?}", c.status);

    // Host offline na primeira entrada → JoinFailed com mensagem clara
    let (p4, e4) = Probe::new();
    let dead = Invite { host: "127.0.0.1".into(), port: 1, code: "X".into(), fingerprint: fp };
    let mut d = ServerConn::new(4, dead.clone(), "?".into());
    d.tx = Some(net.connect(4, dead, Identity::generate(), "Bia".into(), true, e4));
    p4.until(&mut d, "host offline", |s| matches!(s.status, ConnStatus::Failed(_)));
}

#[test]
fn reconecta_quando_o_host_volta() {
    let rt = host_rt();
    let dir = tempfile::tempdir().unwrap();
    let owner = Identity::generate();
    rt.block_on(npc_host::init(dir.path(), "Teste", "", &owner.public_key())).unwrap();
    let r = rt.block_on(npc_host::start(dir.path(), "127.0.0.1:0".parse().unwrap())).unwrap();
    let addr = r.local_addr;
    let invite =
        Invite { host: "127.0.0.1".into(), port: addr.port(), code: String::new(), fingerprint: r.fingerprint };

    let net = Net::new().unwrap();
    let (p, e) = Probe::new();
    let mut s = ServerConn::new(1, invite.clone(), "?".into());
    s.tx = Some(net.connect(1, invite, owner, "Marina".into(), true, e));
    p.until(&mut s, "online", |s| s.online());

    // Host cai
    rt.block_on(r.shutdown());
    p.until(&mut s, "offline", |s| matches!(s.status, ConnStatus::Offline(_)));

    // Host volta na mesma porta → o cliente reconecta sozinho
    let r2 = rt.block_on(npc_host::start(dir.path(), addr)).unwrap();
    p.until(&mut s, "reconectou", |s| s.online());
    let geral = s.first_text_channel().unwrap();
    assert!(s.send(ClientMsg::SendMessage { channel_id: geral, content: "voltei".into() }));
    p.until(&mut s, "mensagem após reconectar", |s| {
        s.messages.get(&geral).is_some_and(|v| v.iter().any(|m| m.content.as_deref() == Some("voltei")))
    });
    rt.block_on(r2.shutdown());
}

/// O caminho do botão "Criar servidor": host embutido, dono entra sem convite,
/// convite gerado pelo app, amigo entra, editar e apagar.
#[test]
fn servidor_criado_pelo_app_convite_editar_apagar() {
    let net = Net::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let owner = Identity::generate();
    let fp = net.block_on(npc_host::init(dir.path(), "Meu Servidor", "", &owner.public_key())).unwrap();
    let running = net.block_on(npc_host::start_on_free_port(dir.path(), 0)).unwrap();
    let port = running.local_addr.port();

    // Dono: 127.0.0.1, sem código
    let local = Invite { host: "127.0.0.1".into(), port, code: String::new(), fingerprint: fp };
    let (p1, e1) = Probe::new();
    let mut a = ServerConn::new(1, local.clone(), "?".into());
    a.tx = Some(net.connect(1, local, owner, "Marina".into(), true, e1));
    p1.until(&mut a, "dono online", |s| s.online());
    assert!(a.i_am_owner());

    // Convite pelo app (expira em 7 dias)
    assert!(a.send(ClientMsg::CreateInvite { max_uses: None, expires_in_hours: Some(168) }));
    p1.until(&mut a, "convite criado", |_| {
        p1.replies.borrow().iter().any(|m| matches!(m, ServerMsg::InviteCreated { .. }))
    });
    let code = p1
        .replies
        .borrow()
        .iter()
        .find_map(|m| match m {
            ServerMsg::InviteCreated { code } => Some(code.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(code.len(), 8);

    // Amigo entra com o convite
    let invite = Invite { host: "127.0.0.1".into(), port, code, fingerprint: fp };
    let (p2, e2) = Probe::new();
    let mut b = ServerConn::new(2, invite.clone(), "?".into());
    b.tx = Some(net.connect(2, invite, Identity::generate(), "Lucas".into(), true, e2));
    p2.until(&mut b, "amigo online", |s| s.online());
    assert!(!b.i_am_owner());
    let geral = b.first_text_channel().unwrap();

    // Dono escreve e edita
    assert!(a.send(ClientMsg::SendMessage { channel_id: geral, content: "bem-vindos".into() }));
    p2.until(&mut b, "amigo recebe", |s| s.messages.get(&geral).is_some_and(|v| v.len() == 1));
    let mid = b.messages[&geral][0].id;
    assert!(a.send(ClientMsg::EditMessage { message_id: mid, content: "bem-vindos ao NPC".into() }));
    p2.until(&mut b, "amigo vê a edição", |s| {
        s.messages[&geral][0].content.as_deref() == Some("bem-vindos ao NPC")
            && s.messages[&geral][0].edited_at.is_some()
    });

    // Amigo não pode apagar a mensagem do dono
    assert!(b.send(ClientMsg::DeleteMessage { message_id: mid }));
    p2.until(&mut b, "recusado", |_| {
        p2.replies.borrow().iter().any(|m| matches!(m, ServerMsg::Error { code: ErrorCode::Forbidden, .. }))
    });

    // Dono apaga a mensagem do amigo (moderação)
    assert!(b.send(ClientMsg::SendMessage { channel_id: geral, content: "spam".into() }));
    p1.until(&mut a, "dono recebe", |s| s.messages.get(&geral).is_some_and(|v| v.len() == 2));
    let spam = a.messages[&geral][1].id;
    assert!(a.send(ClientMsg::DeleteMessage { message_id: spam }));
    p2.until(&mut b, "spam sumiu", |s| s.messages[&geral].len() == 1);

    // Convite com limite inválido é recusado
    assert!(a.send(ClientMsg::CreateInvite { max_uses: Some(0), expires_in_hours: None }));
    p1.until(&mut a, "limite inválido", |_| {
        p1.replies.borrow().iter().any(|m| matches!(m, ServerMsg::Error { code: ErrorCode::InvalidInput, .. }))
    });

    // Dono expulsa o amigo: o app do amigo para de vez (não fica tentando reconectar)
    let lucas_id = b.me.as_ref().unwrap().id;
    assert!(a.send(ClientMsg::Kick { user_id: lucas_id }));
    p2.until(&mut b, "amigo expulso", |s| matches!(s.status, ConnStatus::Failed(_)));
    assert!(b.status.detail().contains("expulso"), "{:?}", b.status);
    p1.until(&mut a, "dono vê o amigo sumir", |s| s.member(lucas_id).is_none());
    std::thread::sleep(Duration::from_millis(1500));
    p2.until(&mut b, "continua parado", |s| matches!(s.status, ConnStatus::Failed(_)));

    net.block_on(running.shutdown());
}

#[test]
fn audio_passa_pelo_host_entre_dois_clientes() {
    use npc_common::protocol::{ChannelKind, voice_packet};
    let rt = host_rt();
    let dir = tempfile::tempdir().unwrap();
    let owner = Identity::generate();
    let (port, fp, code) = rt.block_on(async {
        npc_host::init(dir.path(), "Call", "", &owner.public_key()).await.unwrap();
        let r = npc_host::start(dir.path(), "127.0.0.1:0".parse().unwrap()).await.unwrap();
        let code = npc_host::db::create_invite(&r.hub.db, None, None, None).await.unwrap();
        let out = (r.local_addr.port(), r.fingerprint, code);
        std::mem::forget(r);
        out
    });
    let invite = Invite { host: "127.0.0.1".into(), port, code, fingerprint: fp };
    let net = Net::new().unwrap();

    let (p1, e1) = Probe::new();
    let mut a = ServerConn::new(1, invite.clone(), "?".into());
    let (tx, link_a) = net.connect_with_voice(1, invite.clone(), owner, "Marina".into(), true, e1);
    a.tx = Some(tx);
    p1.until(&mut a, "dono online", |s| s.online());

    let (p2, e2) = Probe::new();
    let mut b = ServerConn::new(2, invite.clone(), "?".into());
    let (tx, link_b) = net.connect_with_voice(2, invite, Identity::generate(), "Lucas".into(), true, e2);
    b.tx = Some(tx);
    p2.until(&mut b, "lucas online", |s| s.online());

    // O Lucas recebe pelo "sink", como o motor de áudio receberia
    type Got = Arc<Mutex<Vec<(i64, u16, Vec<u8>)>>>;
    let got: Got = Arc::default();
    let g = got.clone();
    *link_b.sink.lock().unwrap() = Some(Arc::new(move |author, seq, opus: &[u8]| {
        g.lock().unwrap().push((author, seq, opus.to_vec()));
    }));

    let voz = a.channels.iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;
    a.send(ClientMsg::JoinVoice { channel_id: voz });
    b.send(ClientMsg::JoinVoice { channel_id: voz });
    p1.until(&mut a, "os dois na call", |s| s.voice.len() == 2);
    p2.until(&mut b, "lucas vê os dois", |s| s.voice.len() == 2);

    let owner_id = a.me.as_ref().unwrap().id;
    let t = Instant::now();
    while got.lock().unwrap().is_empty() {
        link_a.out.send(voice_packet::client(5, b"ola")).unwrap();
        assert!(t.elapsed() < Duration::from_secs(5), "o áudio não chegou");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(got.lock().unwrap()[0], (owner_id, 5, b"ola".to_vec()));

    // Sair da call atualiza todo mundo
    a.send(ClientMsg::LeaveVoice);
    p2.until(&mut b, "dono saiu da call", |s| s.voice.len() == 1);
}
