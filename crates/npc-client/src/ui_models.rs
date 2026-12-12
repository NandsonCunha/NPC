//! Conversão do estado (`AppData`) para os modelos que a interface (Slint) mostra.

use npc_client::data::{AppData, ConnStatus, ServerConn};
use npc_common::protocol::ChannelKind;
use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel};

use crate::util::{color_for, format_time, initials};
use crate::{AppState, AppWindow, ChannelItem, MemberItem, MessageItem, RoleItem, ServerItem, VoiceParticipant};
use npc_common::protocol::perm;

thread_local! {
    /// Ícones já decodificados, por servidor (só decodifica de novo se o PNG mudar).
    static ICONS: std::cell::RefCell<std::collections::HashMap<u64, (Vec<u8>, slint::Image)>> = Default::default();
}

/// Ícone do servidor como imagem da interface (PNG → RGBA).
pub fn server_icon(s: &ServerConn) -> Option<slint::Image> {
    let png = s.info.icon.as_ref()?;
    ICONS.with(|c| {
        let mut c = c.borrow_mut();
        if let Some((bytes, img)) = c.get(&s.id)
            && bytes == png
        {
            return Some(img.clone());
        }
        let rgba = image::load_from_memory(png).ok()?.to_rgba8();
        let buf =
            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
        let img = slint::Image::from_rgba8(buf);
        c.insert(s.id, (png.clone(), img.clone()));
        Some(img)
    })
}

thread_local! {
    /// Fotos de perfil já decodificadas, por identificador.
    static AVATARS: std::cell::RefCell<std::collections::HashMap<[u8; 8], slint::Image>> = Default::default();
}

/// Foto de perfil como imagem da interface (`None` = sem foto ou ainda não baixou).
pub fn avatar_image(id: Option<[u8; 8]>) -> Option<slint::Image> {
    let id = id?;
    AVATARS.with(|c| {
        if let Some(img) = c.borrow().get(&id) {
            return Some(img.clone());
        }
        let png = npc_client::avatars::load(&id)?;
        let rgba = image::load_from_memory(&png).ok()?.to_rgba8();
        let buf =
            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
        let img = slint::Image::from_rgba8(buf);
        c.borrow_mut().insert(id, img.clone());
        Some(img)
    })
}

thread_local! {
    /// Miniaturas das imagens do chat já decodificadas (limitado, para não gastar memória).
    static THUMBS: std::cell::RefCell<std::collections::HashMap<[u8; 8], slint::Image>> = Default::default();
}

fn jpeg_image(bytes: &[u8]) -> Option<slint::Image> {
    let rgba = image::load_from_memory(bytes).ok()?.to_rgba8();
    let buf =
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
    Some(slint::Image::from_rgba8(buf))
}

/// Miniatura de uma imagem do chat (`None` = ainda não está neste PC).
fn thumb_image(id: &[u8; 8]) -> Option<slint::Image> {
    THUMBS.with(|c| {
        if let Some(img) = c.borrow().get(id) {
            return Some(img.clone());
        }
        let img = jpeg_image(&npc_client::images::load_thumb(id)?)?;
        let mut c = c.borrow_mut();
        if c.len() >= 150 {
            c.clear();
        }
        c.insert(*id, img.clone());
        Some(img)
    })
}

/// Prévia da imagem escolhida para enviar.
pub fn preview_image(jpeg: &[u8]) -> Option<slint::Image> {
    jpeg_image(jpeg)
}

/// A imagem inteira, para abrir grande: `(imagem, largura, altura)`.
pub fn full_image(id: &[u8; 8]) -> Option<(slint::Image, u32, u32)> {
    let img = jpeg_image(&npc_client::images::load(id)?)?;
    let s = img.size();
    Some((img, s.width, s.height))
}

/// Nome mostrado de um membro (eu com o meu nome local).
pub fn display_name(s: &ServerConn, id: i64, me: &Me) -> Option<String> {
    if s.me.as_ref().is_some_and(|u| u.id == id) {
        return Some(me.name.to_string());
    }
    s.member(id).map(|u| u.display_name.clone())
}

fn rgb_color(c: u32) -> Color {
    Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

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
    /// Minha foto (identificador), deste PC.
    pub avatar: Option<[u8; 8]>,
}

fn server_item(s: &ServerConn) -> ServerItem {
    ServerItem {
        name: s.name.as_str().into(),
        description: s.description.as_str().into(),
        initials: initials(&s.name).into(),
        color: color_for(&npc_common::PublicKey(s.invite.fingerprint)),
        online: s.members.iter().filter(|m| m.online).count() as i32,
        unread: !s.muted && s.any_unread(),
        // Menção avisa mesmo com o servidor silenciado
        mentioned: s.any_mentioned(),
        status: s.status.key().into(),
        has_icon: s.info.icon.is_some(),
        icon: server_icon(s).unwrap_or_default(),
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
            mentioned: s.current_channel != Some(c.id) && s.mentioned(c.id),
            connected: s.voice.iter().filter(|v| v.channel_id == c.id).count() as i32,
        })
        .collect()
}

fn member_items(s: &ServerConn, me: &Me) -> Vec<MemberItem> {
    let my_id = s.me.as_ref().map(|u| u.id);
    let owner = s.i_am_owner();
    let sees_muted = s.can(perm::MUTE_MEMBERS);
    let mut list: Vec<MemberItem> = s
        .members
        .iter()
        .map(|m| {
            let mine = Some(m.id) == my_id;
            let name = if mine { me.name } else { m.display_name.as_str() };
            let (can_mute, can_kick, can_ban) = (
                s.can_moderate(m.id, perm::MUTE_MEMBERS),
                s.can_moderate(m.id, perm::KICK),
                s.can_moderate(m.id, perm::BAN),
            );
            let can_roles = owner && !mine && !s.info.roles.is_empty();
            // Cargo mostrado: o primeiro que a pessoa tem (na ordem do servidor)
            let role = s.info.roles.iter().find(|r| m.roles.contains(&r.id));
            let picture = avatar_image(if mine { me.avatar } else { m.avatar });
            MemberItem {
                has_picture: picture.is_some(),
                picture: picture.unwrap_or_default(),
                id: m.id as i32,
                can_moderate: can_mute || can_kick || can_ban || can_roles,
                can_mute,
                can_kick,
                can_ban,
                can_roles,
                role_flags: model(s.info.roles.iter().map(|r| m.roles.contains(&r.id)).collect()),
                role_color: match role {
                    _ if m.is_owner => crate::util::rgb(0x73daca),
                    Some(r) => rgb_color(r.color),
                    None => crate::util::rgb(0x73daca),
                },
                muted: sees_muted && m.muted_until.is_some_and(|t| t > chrono::Local::now().timestamp_millis()),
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
                role: if m.is_owner { "Dono".into() } else { role.map(|r| r.name.as_str()).unwrap_or("").into() },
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
    let Some(msgs) = s.messages.get(&channel) else { return vec![] };
    let mut out = Vec::with_capacity(msgs.len());
    let mut prev: Option<(i64, i64)> = None; // (autor, horário)
    let mut missing = vec![];
    for m in msgs {
        let Some(text) = &m.content else { continue };
        let mine = Some(m.author_id) == my_id;
        let (name, color, avatar) = if mine {
            (me.name.to_string(), me.color, me.avatar)
        } else {
            match s.member(m.author_id) {
                Some(u) => (u.display_name.clone(), color_for(&u.public_key), u.avatar),
                // Saiu ou foi expulso: as mensagens antigas continuam
                None => ("Ex-membro".to_string(), crate::util::rgb(0x565f89), None),
            }
        };
        let picture = avatar_image(avatar);
        let grouped = prev.is_some_and(|(a, t)| a == m.author_id && m.created_at - t < GROUP_WINDOW_MS);
        let (image_state, image) = match &m.image {
            None => ("", None),
            Some(i) if s.images_gone.contains(&i.id) => ("gone", None),
            Some(i) => match thumb_image(&i.id) {
                Some(img) => ("ok", Some(img)),
                None => {
                    missing.push(i.id);
                    ("loading", None)
                }
            },
        };
        out.push(MessageItem {
            mentions_me: s.mentions_me(m),
            image_state: image_state.into(),
            image: image.unwrap_or_default(),
            image_w: m.image.map(|i| i.width as i32).unwrap_or(0),
            image_h: m.image.map(|i| i.height as i32).unwrap_or(0),
            image_key: m.image.map(|i| hex::encode(i.id)).unwrap_or_default().into(),
            id: m.id as i32,
            can_edit: mine,
            can_delete: mine || s.can(perm::MANAGE_MESSAGES),
            hidden: m.hidden && s.can(perm::MUTE_MEMBERS),
            author: name.as_str().into(),
            initials: initials(&name).into(),
            color,
            text: npc_client::mentions::decode(text, |id| display_name(s, id, me)).into(),
            time: format_time(m.created_at).into(),
            mine,
            grouped,
            edited: m.edited_at.is_some(),
            has_picture: picture.is_some(),
            picture: picture.unwrap_or_default(),
        });
        prev = Some((m.author_id, m.created_at));
    }
    // Só baixa as imagens do canal que está aberto
    s.request_images(&missing);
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
    let mut out: Vec<VoiceParticipant> = s
        .voice
        .iter()
        .filter(|v| v.channel_id == channel)
        .map(|v| {
            let mine = Some(v.user_id) == my_id;
            let (name, color, key, avatar) = if mine {
                (me.name.to_string(), me.color, String::new(), me.avatar)
            } else {
                match s.member(v.user_id) {
                    Some(u) => (u.display_name.clone(), color_for(&u.public_key), u.public_key.to_hex(), u.avatar),
                    None => ("Alguém".to_string(), crate::util::rgb(0x565f89), String::new(), None),
                }
            };
            let picture = avatar_image(avatar);
            let (volume, local_muted) = if mine { (1.0, false) } else { prefs.get(&key) };
            VoiceParticipant {
                id: v.user_id as i32,
                forced: v.forced,
                volume,
                local_muted,
                can_moderate: !mine && s.can_moderate(v.user_id, perm::VOICE_MODERATE),
                initials: initials(&name).into(),
                name: name.into(),
                color,
                speaking: if mine { me_speaking } else { speaking.contains(&v.user_id) },
                muted: v.muted,
                me: mine,
                sharing: v.sharing,
                viewer_count: if v.sharing { viewer_ids(s, channel, v.user_id).count() as i32 } else { 0 },
                viewers: if v.sharing { share_viewers(s, channel, v.user_id).into() } else { SharedString::new() },
                has_picture: picture.is_some(),
                picture: picture.unwrap_or_default(),
            }
        })
        .collect();
    out.sort_by_key(|p| (!p.me, p.name.to_lowercase()));
    out
}

fn viewer_ids(s: &ServerConn, channel: i64, author: i64) -> impl Iterator<Item = i64> + '_ {
    s.voice
        .iter()
        .filter(move |v| v.channel_id == channel && v.watching == Some(author) && v.user_id != author)
        .map(|v| v.user_id)
}

/// Quem da call está assistindo a tela de `author`: "Ana, Lucas" ("" = ninguém).
pub fn share_viewers(s: &ServerConn, channel: i64, author: i64) -> String {
    let my_id = s.me.as_ref().map(|u| u.id);
    let mut names: Vec<String> = viewer_ids(s, channel, author)
        .map(|id| {
            if Some(id) == my_id {
                "você".to_string()
            } else {
                s.member(id).map(|u| u.display_name.clone()).unwrap_or_else(|| "Alguém".into())
            }
        })
        .collect();
    names.sort_by_key(|n| (n != "você", n.to_lowercase()));
    names.join(", ")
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
    app.set_server_muted(s.muted);
    app.set_can_invite(s.can(perm::INVITE));
    app.set_can_ban(s.can(perm::BAN));

    app.set_can_manage_server(s.can(perm::MANAGE_SERVER));
    app.set_can_manage_channels(s.can(perm::MANAGE_CHANNELS));
    app.set_server_has_icon(s.info.icon.is_some());
    app.set_server_icon(server_icon(s).unwrap_or_default());
    app.set_roles(model(
        s.info
            .roles
            .iter()
            .map(|r| RoleItem {
                id: r.id as i32,
                name: r.name.as_str().into(),
                color: rgb_color(r.color),
                perms: r.permissions as i32,
            })
            .collect(),
    ));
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
