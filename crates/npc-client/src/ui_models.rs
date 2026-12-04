//! Conversão do estado (`AppData`) para os modelos que a interface (Slint) mostra.

use npc_client::data::{AppData, ConnStatus, ServerConn};
use npc_common::protocol::ChannelKind;
use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel};

use crate::util::{color_for, format_time, initials};
use crate::{AppState, AppWindow, ChannelItem, MemberItem, MessageItem, ServerItem, VoiceParticipant};

/// Mensagens seguidas da mesma pessoa, com menos de 5 min entre elas, ficam agrupadas.
const GROUP_WINDOW_MS: i64 = 5 * 60_000;

pub fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

/// Informações minhas que a interface usa para me desenhar.
pub struct Me<'a> {
    pub name: &'a str,
    pub color: Color,
    pub status: &'a str,
}

fn server_item(s: &ServerConn) -> ServerItem {
    ServerItem {
        name: s.name.as_str().into(),
        description: s.description.as_str().into(),
        initials: initials(&s.name).into(),
        color: color_for(&npc_common::PublicKey(s.invite.fingerprint)),
        online: s.members.iter().filter(|m| m.online).count() as i32,
        unread: s.any_unread(),
        status: s.status.key().into(),
    }
}

fn channel_items(s: &ServerConn, kind: ChannelKind) -> Vec<ChannelItem> {
    s.channels
        .iter()
        .filter(|c| c.kind == kind)
        .map(|c| ChannelItem {
            id: c.id as i32,
            name: c.name.as_str().into(),
            kind: if kind == ChannelKind::Voice { "voice" } else { "text" }.into(),
            // O canal aberto não mostra contador
            unread: if s.current_channel == Some(c.id) { 0 } else { s.unread(c.id) },
            connected: s.voice.iter().filter(|v| v.channel_id == c.id).count() as i32,
        })
        .collect()
}

fn member_items(s: &ServerConn, me: &Me) -> Vec<MemberItem> {
    let my_id = s.me.as_ref().map(|u| u.id);
    let owner = s.i_am_owner();
    let mut list: Vec<MemberItem> = s
        .members
        .iter()
        .map(|m| {
            let mine = Some(m.id) == my_id;
            let name = if mine { me.name } else { m.display_name.as_str() };
            MemberItem {
                id: m.id as i32,
                can_moderate: owner && !mine && !m.is_owner,
                muted: owner && m.muted_until.is_some_and(|t| t > chrono::Local::now().timestamp_millis()),
                name: name.into(),
                initials: initials(name).into(),
                color: if mine { me.color } else { color_for(&m.public_key) },
                status: if !m.online {
                    "offline".into()
                } else if mine {
                    me.status.into()
                } else {
                    "online".into()
                },
                role: if m.is_owner { "Dono" } else { "" }.into(),
                in_voice: s.voice.iter().any(|v| v.user_id == m.id),
            }
        })
        .collect();
    // Online primeiro, depois por nome
    list.sort_by_key(|m| (m.status == "offline", m.name.to_lowercase()));
    list
}

fn message_items(s: &ServerConn, channel: i64, me: &Me) -> Vec<MessageItem> {
    let my_id = s.me.as_ref().map(|u| u.id);
    let owner = s.i_am_owner();
    let Some(msgs) = s.messages.get(&channel) else { return vec![] };
    let mut out = Vec::with_capacity(msgs.len());
    let mut prev: Option<(i64, i64)> = None; // (autor, horário)
    for m in msgs {
        let Some(text) = &m.content else { continue };
        let mine = Some(m.author_id) == my_id;
        let (name, color) = if mine {
            (me.name.to_string(), me.color)
        } else {
            match s.member(m.author_id) {
                Some(u) => (u.display_name.clone(), color_for(&u.public_key)),
                // Saiu ou foi expulso: as mensagens antigas continuam
                None => ("Ex-membro".to_string(), crate::util::rgb(0x565f89)),
            }
        };
        let grouped = prev.is_some_and(|(a, t)| a == m.author_id && m.created_at - t < GROUP_WINDOW_MS);
        out.push(MessageItem {
            id: m.id as i32,
            can_edit: mine,
            can_delete: mine || owner,
            hidden: m.hidden && owner,
            author: name.as_str().into(),
            initials: initials(&name).into(),
            color,
            text: text.as_str().into(),
            time: format_time(m.created_at).into(),
            mine,
            grouped,
            edited: m.edited_at.is_some(),
        });
        prev = Some((m.author_id, m.created_at));
    }
    out
}

/// Quem está no canal de voz `channel`. Eu primeiro, com o meu nome/cor locais.
pub fn voice_participants(
    s: &ServerConn,
    channel: i64,
    me: &Me,
    speaking: &[i64],
    me_speaking: bool,
    prefs: &npc_client::data::VoicePrefs,
) -> Vec<VoiceParticipant> {
    let my_id = s.me.as_ref().map(|u| u.id);
    let owner = s.i_am_owner();
    let mut out: Vec<VoiceParticipant> = s
        .voice
        .iter()
        .filter(|v| v.channel_id == channel)
        .map(|v| {
            let mine = Some(v.user_id) == my_id;
            let (name, color, key) = if mine {
                (me.name.to_string(), me.color, String::new())
            } else {
                match s.member(v.user_id) {
                    Some(u) => (u.display_name.clone(), color_for(&u.public_key), u.public_key.to_hex()),
                    None => ("Alguém".to_string(), crate::util::rgb(0x565f89), String::new()),
                }
            };
            let (volume, local_muted) = if mine { (1.0, false) } else { prefs.get(&key) };
            VoiceParticipant {
                id: v.user_id as i32,
                forced: v.forced,
                volume,
                local_muted,
                can_moderate: owner && !mine,
                initials: initials(&name).into(),
                name: name.into(),
                color,
                speaking: if mine { me_speaking } else { speaking.contains(&v.user_id) },
                muted: v.muted,
                me: mine,
            }
        })
        .collect();
    out.sort_by_key(|p| (!p.me, p.name.to_lowercase()));
    out
}

/// Redesenha tudo o que depende do estado.
pub fn refresh(ui: &AppWindow, data: &AppData, me: &Me) {
    let app = ui.global::<AppState>();
    app.set_servers(model(data.servers.iter().map(server_item).collect()));

    let cur = app.get_current_server();
    let Some(s) = (cur >= 0).then(|| data.servers.get(cur as usize)).flatten() else {
        if cur >= 0 {
            app.set_current_server(-1);
            app.set_page("home".into());
        }
        return;
    };
    app.set_text_channels(model(channel_items(s, ChannelKind::Text)));
    app.set_voice_channels(model(channel_items(s, ChannelKind::Voice)));
    app.set_members(model(member_items(s, me)));
    app.set_server_hosted(s.hosted.is_some());
    app.set_server_owner(s.i_am_owner());
    app.set_server_status(s.status.key().into());
    app.set_server_status_detail(s.status.detail().into());

    match s.current_channel {
        Some(ch) => {
            let name = s.channels.iter().find(|c| c.id == ch).map(|c| c.name.as_str()).unwrap_or("");
            app.set_current_channel(ch as i32);
            app.set_channel_name(name.into());
            app.set_has_more(s.has_more.get(&ch).copied().unwrap_or(false));
            app.set_messages(model(message_items(s, ch, me)));
        }
        None => {
            app.set_current_channel(-1);
            app.set_channel_name(SharedString::new());
            app.set_has_more(false);
            app.set_messages(model(vec![]));
        }
    }
    if matches!(s.status, ConnStatus::Failed(_)) && app.get_server_status_detail().is_empty() {
        app.set_server_status_detail("Erro de conexão".into());
    }
}
