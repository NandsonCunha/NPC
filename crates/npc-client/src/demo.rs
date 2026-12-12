//! Modo demonstração (`NPC_DEMO` / `NPC_SNAPSHOT`): servidores fictícios, sem rede.
//! Usa as mesmas estruturas dos servidores reais, então a interface é a mesma.

use npc_client::data::{AppData, ServerConn};
use npc_client::net::NetEvent;
use npc_common::Invite;
use npc_common::protocol::{Channel, ChannelKind, Message, ServerInfo, ServerMsg, User, Welcome};

fn user(id: i64, name: &str, online: bool, owner: bool) -> User {
    // Chave fixa por nome, para a cor do avatar não mudar entre execuções
    let mut k = [0u8; 32];
    for (i, b) in name.bytes().enumerate() {
        k[i % 32] ^= b.wrapping_mul(31).wrapping_add(i as u8);
    }
    User {
        id,
        public_key: npc_common::PublicKey(k),
        display_name: name.into(),
        online,
        is_owner: owner,
        muted_until: None,
        // Lucas é moderador nos exemplos
        roles: if name == "Lucas" { vec![1] } else { vec![] },
        avatar: None,
    }
}

fn ch(id: i64, name: &str, kind: ChannelKind) -> Channel {
    Channel { id, name: name.into(), kind, position: id, last_message_id: 0 }
}

/// Mensagens de hoje, em minutos a partir das 19h.
fn msgs(channel: i64, list: &[(i64, &str, i64)], first_id: i64) -> Vec<Message> {
    let today = chrono::Local::now().date_naive().and_hms_opt(19, 0, 0).unwrap();
    let base = today.and_local_timezone(chrono::Local).single().map(|t| t.timestamp_millis()).unwrap_or(0);
    list.iter()
        .enumerate()
        .map(|(i, (author, text, minute))| Message {
            id: first_id + i as i64,
            channel_id: channel,
            author_id: *author,
            content: Some((*text).into()),
            created_at: base + minute * 60_000,
            edited_at: None,
            hidden: false,
            image: None,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)] // só monta dados de exemplo
fn server(
    data: &mut AppData,
    name: &str,
    desc: &str,
    me: User,
    members: Vec<User>,
    channels: Vec<Channel>,
    history: Vec<(i64, Vec<Message>)>,
    read: Vec<(i64, i64)>,
) {
    let id = data.new_id();
    let invite = Invite { host: "demo".into(), port: 0, code: String::new(), fingerprint: [id as u8; 32] };
    let members_muted: Vec<i64> = members.iter().filter(|u| u.muted_until.is_some()).map(|u| u.id).collect();
    let mut s = ServerConn::new(id, invite, name.into());
    s.apply(NetEvent::Welcome(Box::new(Welcome {
        me,
        server: ServerInfo {
            name: name.into(),
            description: desc.into(),
            everyone_can_invite: true,
            roles: vec![npc_common::protocol::Role {
                id: 1,
                name: "Moderador".into(),
                color: 0x7aa2f7,
                permissions: npc_common::protocol::perm::KICK
                    | npc_common::protocol::perm::MUTE_MEMBERS
                    | npc_common::protocol::perm::VOICE_MODERATE,
            }],
            ..Default::default()
        },
        channels,
        members,
        read_states: read
            .into_iter()
            .map(|(c, m)| npc_common::protocol::ReadState { channel_id: c, last_read_message_id: m })
            .collect(),
        voice: vec![],
    })));
    for (channel_id, mut messages) in history {
        // Mensagem de quem está silenciado sai oculta
        for m in &mut messages {
            m.hidden = members_muted.contains(&m.author_id);
        }
        s.apply(NetEvent::Msg(ServerMsg::History { channel_id, messages, has_more: false }));
    }
    if name == "Os Brabos" {
        s.info.icon = Some(demo_icon());
    }
    data.servers.push(s);
}

/// Ícone de exemplo (degradê com um losango), para mostrar servidores com foto.
fn demo_icon() -> Vec<u8> {
    let img = image::RgbaImage::from_fn(128, 128, |x, y| {
        let d = (x as i32 - 64).abs() + (y as i32 - 64).abs();
        if d < 34 {
            image::Rgba([255, 255, 255, 235])
        } else {
            image::Rgba([(122 + x / 2) as u8, (90 + y / 3) as u8, 247, 255])
        }
    });
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img).write_to(&mut out, image::ImageFormat::Png).expect("png");
    out.into_inner()
}

pub fn build(my_name: &str) -> AppData {
    let mut data = AppData::default();
    let me = |owner| user(1, my_name, true, owner);

    server(
        &mut data,
        "Os Brabos",
        "Jogatina de toda sexta 🎮",
        me(true),
        vec![
            me(true),
            user(2, "Lucas", true, false),
            user(3, "Bia", true, false),
            // Rafa está silenciado: a última mensagem dele só os admins veem
            User {
                muted_until: Some(chrono::Local::now().timestamp_millis() + 3_600_000),
                ..user(4, "Rafa", true, false)
            },
            user(5, "Gui", false, false),
            user(6, "Carol", false, false),
        ],
        vec![
            ch(10, "geral", ChannelKind::Text),
            ch(11, "clipes", ChannelKind::Text),
            ch(12, "Voz1", ChannelKind::Voice),
            ch(13, "Voz2", ChannelKind::Voice),
        ],
        vec![
            (
                10,
                msgs(
                    10,
                    &[
                        (2, "bora jogar hoje?", 2),
                        (2, "tô livre depois das 21h", 2),
                        (3, "eu topo! qual jogo?", 5),
                        (1, "pode ser o de sempre, abro o servidor às 21h", 7),
                        (1, "testando o NPC, inclusive 👀", 7),
                        (4, "ficou leve demais, nem parece que tá aberto", 10),
                        (3, "<@1> você vem hoje né? chama o <@2> também", 12),
                    ],
                    1,
                ),
            ),
            (11, msgs(11, &[(3, "olha essa jogada de ontem kkkk", 1), (2, "KKKKK", 2), (4, "absurdo", 3)], 20)),
        ],
        vec![(10, 6)],
    );

    server(
        &mut data,
        "Minecraft da Galera",
        "Servidor survival 1.21",
        me(false),
        vec![user(5, "Gui", false, true), me(false), user(4, "Rafa", true, false)],
        vec![
            ch(20, "avisos", ChannelKind::Text),
            ch(21, "construções", ChannelKind::Text),
            ch(22, "Mineração", ChannelKind::Voice),
        ],
        vec![(20, msgs(20, &[(5, "backup do mundo feito ✅", 0)], 1))],
        vec![(20, 1)],
    );

    server(
        &mut data,
        "Faculdade",
        "Grupo do TCC",
        me(false),
        vec![user(6, "Carol", false, true), me(false)],
        vec![ch(30, "tcc", ChannelKind::Text), ch(31, "Reunião", ChannelKind::Voice)],
        vec![(30, msgs(30, &[(6, "reunião amanhã às 14h?", 0), (1, "fechado", 5)], 1))],
        vec![(30, 2)],
    );

    data
}
