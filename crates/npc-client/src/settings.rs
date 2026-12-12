//! Configurações do servidor: geral, ícone, canais, cargos, convites, pausar o host e backup.

use std::cell::RefCell;
use std::rc::Rc;

use npc_client::data::{ConnStatus, ServerConn, delete_host_dir, new_host_dir};
use npc_common::Invite;
use npc_common::protocol::{ChannelKind, ClientMsg, InviteInfo, perm};
use slint::{ComponentHandle, SharedString};

use crate::ui_models::model;
use crate::{AppState, AppWindow, Ctx, InviteItem, current, redraw, start_hosting};

/// Lado do ícone guardado no servidor (o protocolo aceita até 64 KB).
const ICON_SIZE: u32 = 128;

/// Dias de "guardar mensagens" de cada opção da tela (0 = para sempre).
const RETENTION: [Option<u32>; 4] = [None, Some(365), Some(180), Some(30)];

fn retention_index(days: Option<u32>) -> i32 {
    match days {
        None => 0,
        Some(d) if d >= 365 => 1,
        Some(d) if d >= 180 => 2,
        Some(_) => 3,
    }
}

/// Copia as configurações do servidor para os campos da página.
pub fn load_fields(app: &AppState, s: &ServerConn) {
    app.set_settings_name(s.info.name.as_str().into());
    app.set_settings_description(s.info.description.as_str().into());
    app.set_settings_locked(s.info.locked);
    app.set_settings_everyone_invite(s.info.everyone_can_invite);
    app.set_settings_retention(retention_index(s.info.retention_days));
}

/// Aba que abre primeiro: a primeira que eu posso ver.
fn first_tab(s: &ServerConn) -> &'static str {
    if s.can(perm::MANAGE_SERVER) {
        "geral"
    } else if s.can(perm::MANAGE_CHANNELS) {
        "canais"
    } else {
        "voce"
    }
}

/// O host deste servidor está pausado (é deste PC mas não está rodando)?
pub fn is_paused(c: &Ctx, s: &ServerConn) -> bool {
    s.hosted.is_some() && !c.hosts.contains_key(&s.id)
}

/// Mostra "pausado" no lugar de "tentando de novo" para os hosts parados de propósito.
pub fn mark_paused(c: &mut Ctx) {
    let paused: Vec<u64> = c.data.servers.iter().filter(|s| is_paused(c, s)).map(|s| s.id).collect();
    for s in c.data.servers.iter_mut().filter(|s| paused.contains(&s.id)) {
        s.status = ConnStatus::Offline("Servidor pausado. Ligue de novo em Configurações → Hospedagem.".into());
        for m in &mut s.members {
            m.online = false;
        }
        s.voice.clear();
    }
}

/// Situação do host para a aba "Hospedagem".
pub fn show_host(app: &AppState, c: &Ctx, s: &ServerConn) {
    app.set_host_paused(is_paused(c, s));
    app.set_host_detail(match c.hosts.get(&s.id) {
        Some(r) => format!("Porta {} · {}", r.local_addr.port(), r.firewall_status().text()).into(),
        None => "Ninguém consegue entrar enquanto estiver pausado.".into(),
    });
}

pub fn invite_items(list: &[InviteInfo]) -> Vec<InviteItem> {
    let now = chrono::Local::now().timestamp_millis();
    list.iter()
        .map(|i| InviteItem {
            code: i.code.as_str().into(),
            by: i.created_by.clone().unwrap_or_default().into(),
            uses: match i.max_uses {
                Some(max) => format!("{} / {max} usos", i.uses),
                None if i.uses == 1 => "1 uso".to_string(),
                None => format!("{} usos", i.uses),
            }
            .into(),
            expires: match i.expires_at {
                None => "não vence".into(),
                Some(t) => {
                    let h = ((t - now).max(0) + 3_599_999) / 3_600_000;
                    if h <= 24 { format!("vence em {h} h") } else { format!("vence em {} dias", (h + 23) / 24) }.into()
                }
            },
        })
        .collect()
}

/// Lê uma imagem qualquer e devolve um PNG quadrado de 128×128 (corta o excesso no meio).
fn icon_png(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let img = image::load_from_memory(bytes)?;
    let img = img.resize_to_fill(ICON_SIZE, ICON_SIZE, image::imageops::FilterType::Lanczos3);
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)?;
    let out = out.into_inner();
    anyhow::ensure!(out.len() <= npc_common::protocol::MAX_ICON_BYTES, "imagem grande demais");
    Ok(out)
}

pub fn install(ui: &AppWindow, ctx: &Rc<RefCell<Ctx>>) {
    let app = ui.global::<AppState>();

    // Manda um comando do servidor aberto (ou avisa por que não deu).
    let send = {
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move |msg: ClientMsg| {
            let ui = ui.unwrap();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui, &mut c) else { return };
            if c.demo {
                ui.global::<AppState>().set_toast("No modo demonstração as configurações não são salvas.".into());
            } else if !c.data.servers[idx].send(msg) {
                ui.global::<AppState>().set_toast("Sem conexão com o servidor.".into());
            }
        }
    };

    app.on_open_settings({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui, &mut c) else { return };
            let s = &c.data.servers[idx];
            load_fields(&app, s);
            show_host(&app, &c, s);
            app.set_settings_tab(first_tab(s).into());
            app.set_invites(model(vec![]));
            app.set_page("settings".into());
        }
    });

    app.on_save_server_settings({
        let (ui, send) = (ui.as_weak(), send.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let name = app.get_settings_name().trim().to_string();
            if name.is_empty() {
                app.set_toast("O servidor precisa de um nome.".into());
                return;
            }
            send(ClientMsg::UpdateServer {
                name,
                description: app.get_settings_description().trim().to_string(),
                locked: app.get_settings_locked(),
                everyone_can_invite: app.get_settings_everyone_invite(),
                retention_days: RETENTION[app.get_settings_retention().clamp(0, 3) as usize],
            });
            app.set_toast("Configurações salvas".into());
        }
    });

    app.on_pick_icon({
        let (ui, send) = (ui.as_weak(), send.clone());
        move || {
            let (ui, send) = (ui.clone(), send.clone());
            // O seletor roda sem travar a janela
            let _ = slint::spawn_local(async move {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .set_title("Ícone do servidor")
                    .add_filter("Imagens", &["png", "jpg", "jpeg", "webp", "gif"])
                    .pick_file()
                    .await
                else {
                    return;
                };
                let bytes = file.read().await;
                let Some(ui) = ui.upgrade() else { return };
                match icon_png(&bytes) {
                    Ok(png) => send(ClientMsg::SetServerIcon { png: Some(png) }),
                    Err(e) => crate::show_error(&ui.global::<AppState>(), format!("Não consegui abrir a imagem: {e}")),
                }
            });
        }
    });

    app.on_remove_icon({
        let send = send.clone();
        move || send(ClientMsg::SetServerIcon { png: None })
    });

    // ---------- Canais ----------
    app.on_create_channel({
        let send = send.clone();
        move |name, kind| {
            let name = name.trim().to_string();
            if !name.is_empty() {
                let kind = if kind == "voice" { ChannelKind::Voice } else { ChannelKind::Text };
                send(ClientMsg::CreateChannel { name, kind });
            }
        }
    });
    app.on_rename_channel({
        let send = send.clone();
        move |id, name| {
            let name = name.trim().to_string();
            if !name.is_empty() {
                send(ClientMsg::RenameChannel { channel_id: id as i64, name });
            }
        }
    });
    app.on_delete_channel({
        let send = send.clone();
        move |id| send(ClientMsg::DeleteChannel { channel_id: id as i64 })
    });
    app.on_move_channel({
        let (ui, ctx, send) = (ui.as_weak(), ctx.clone(), send.clone());
        move |id, dir| {
            let ui = ui.unwrap();
            let ids = {
                let mut c = ctx.borrow_mut();
                let Some(idx) = current(&ui, &mut c) else { return };
                let chans = &c.data.servers[idx].channels;
                let Some(kind) = chans.iter().find(|c| c.id == id as i64).map(|c| c.kind) else { return };
                // Troca de lugar com o vizinho do mesmo tipo (texto e voz são listas separadas)
                let mut ids: Vec<i64> = chans.iter().map(|c| c.id).collect();
                let same: Vec<usize> =
                    chans.iter().enumerate().filter(|(_, c)| c.kind == kind).map(|(i, _)| i).collect();
                let Some(pos) = same.iter().position(|&i| ids[i] == id as i64) else { return };
                let Some(&other) = same.get((pos as i32 + dir.signum()) as usize) else { return };
                ids.swap(same[pos], other);
                ids
            };
            send(ClientMsg::ReorderChannels { ids });
        }
    });

    // ---------- Cargos ----------
    app.on_create_role({
        let send = send.clone();
        move |name| {
            let name = name.trim().to_string();
            if !name.is_empty() {
                // Começa com o básico de um moderador: silenciar, expulsar e mutar na call
                send(ClientMsg::CreateRole {
                    name,
                    color: 0x7aa2f7,
                    permissions: perm::MUTE_MEMBERS | perm::KICK | perm::VOICE_MODERATE,
                });
            }
        }
    });
    app.on_update_role({
        let send = send.clone();
        move |id, name, color, perms| {
            let name = name.trim().to_string();
            if name.is_empty() {
                return;
            }
            let rgb = ((color.red() as u32) << 16) | ((color.green() as u32) << 8) | color.blue() as u32;
            send(ClientMsg::UpdateRole { role_id: id as i64, name, color: rgb, permissions: perms as u32 & perm::ALL });
        }
    });
    app.on_delete_role({
        let send = send.clone();
        move |id| send(ClientMsg::DeleteRole { role_id: id as i64 })
    });
    app.on_set_member_role({
        let (ui, ctx, send) = (ui.as_weak(), ctx.clone(), send.clone());
        move |user, role, on| {
            let ui = ui.unwrap();
            let roles = {
                let mut c = ctx.borrow_mut();
                let Some(idx) = current(&ui, &mut c) else { return };
                let Some(m) = c.data.servers[idx].member(user as i64) else { return };
                let mut roles = m.roles.clone();
                roles.retain(|r| *r != role as i64);
                if on {
                    roles.push(role as i64);
                }
                roles
            };
            send(ClientMsg::SetMemberRoles { user_id: user as i64, roles });
        }
    });

    // ---------- Convites ----------
    app.on_list_invites({
        let (ui, send) = (ui.as_weak(), send.clone());
        move || {
            ui.unwrap().global::<AppState>().set_invites_loading(true);
            send(ClientMsg::ListInvites);
        }
    });
    app.on_set_everyone_invite({
        let (ui, ctx, send) = (ui.as_weak(), ctx.clone(), send.clone());
        move |on| {
            let ui = ui.unwrap();
            let msg = {
                let mut c = ctx.borrow_mut();
                let Some(idx) = current(&ui, &mut c) else { return };
                // Muda só isto: o resto vai como está no servidor
                let i = &c.data.servers[idx].info;
                ClientMsg::UpdateServer {
                    name: i.name.clone(),
                    description: i.description.clone(),
                    locked: i.locked,
                    everyone_can_invite: on,
                    retention_days: i.retention_days,
                }
            };
            ui.global::<AppState>().set_settings_everyone_invite(on);
            send(msg);
        }
    });
    app.on_toggle_server_mute({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui, &mut c) else { return };
            let s = &mut c.data.servers[idx];
            s.muted = !s.muted;
            let muted = s.muted;
            c.save_list();
            ui.global::<AppState>()
                .set_toast(if muted { "Servidor silenciado" } else { "Servidor não está mais silenciado" }.into());
            redraw(&ui, &c);
        }
    });
    app.on_revoke_invite({
        let send = send.clone();
        move |code| send(ClientMsg::RevokeInvite { code: code.to_string() })
    });

    // ---------- Hospedagem ----------
    app.on_toggle_host_pause({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui = ui.unwrap();
            let app = ui.global::<AppState>();
            let mut c = ctx.borrow_mut();
            let Some(idx) = current(&ui, &mut c) else { return };
            let (id, Some(dir)) = (c.data.servers[idx].id, c.data.servers[idx].hosted.clone()) else { return };
            if c.demo {
                app.set_toast("No modo demonstração não há servidor de verdade.".into());
                return;
            }
            if c.hosts.contains_key(&id) {
                // Pausar: sai da call (se for aqui), desconecta e desliga o host
                if app.get_voice_server() == idx as i32 {
                    drop(c);
                    app.invoke_leave_voice();
                    c = ctx.borrow_mut();
                }
                let s = &mut c.data.servers[idx];
                s.tx = None;
                s.voice_link = None;
                c.stop_host(id);
                mark_paused(&mut c);
                app.set_toast("Servidor pausado".into());
            } else {
                let port = c.data.servers[idx].invite.port;
                match c.start_host(id, &dir, port) {
                    Ok(p) => {
                        if p != port {
                            c.data.servers[idx].invite.port = p;
                            c.save_list();
                            app.set_toast(
                                format!("Servidor ligado na porta {p} (a {port} estava ocupada): gere convites novos.")
                                    .into(),
                            );
                        } else {
                            app.set_toast("Servidor ligado".into());
                        }
                        c.connect(idx, false);
                    }
                    Err(e) => crate::show_error(&app, format!("Não consegui ligar o servidor: {e:#}")),
                }
            }
            let s = &c.data.servers[idx];
            show_host(&app, &c, s);
            redraw(&ui, &c);
        }
    });

    app.on_export_backup({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let ui_s = ui.unwrap();
            let app = ui_s.global::<AppState>();
            let bytes = {
                let mut c = ctx.borrow_mut();
                let Some(idx) = current(&ui_s, &mut c) else { return };
                let s = &c.data.servers[idx];
                let (Some(dir), Some(running), Some(net)) = (s.hosted.clone(), c.hosts.get(&s.id), &c.net) else {
                    app.set_toast("Ligue o servidor para exportar o backup.".into());
                    return;
                };
                let name = s.name.clone();
                match net.block_on(npc_host::backup::export(&running.hub.db, &dir)) {
                    Ok(b) => (b, name),
                    Err(e) => {
                        crate::show_error(&app, format!("Não consegui gerar o backup: {e:#}"));
                        return;
                    }
                }
            };
            let (bytes, name) = bytes;
            let file_name = format!(
                "{}-{}.npcbackup",
                name.chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect::<String>(),
                chrono::Local::now().format("%Y-%m-%d")
            );
            let ui = ui.clone();
            let _ = slint::spawn_local(async move {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .set_title("Salvar backup do servidor")
                    .set_file_name(&file_name)
                    .add_filter("Backup do NPC", &["npcbackup"])
                    .save_file()
                    .await
                else {
                    return;
                };
                let result = npc_common::identity::write_private(file.path(), &bytes);
                let Some(ui) = ui.upgrade() else { return };
                ui.global::<AppState>().set_toast(match result {
                    Ok(()) => "Backup salvo. Guarde em lugar seguro: ele tem a chave do servidor.".into(),
                    Err(e) => format!("Não consegui salvar o backup: {e:#}").into(),
                });
            });
        }
    });

    app.on_restore_backup({
        let (ui, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let (ui, ctx) = (ui.clone(), ctx.clone());
            if ctx.borrow().demo {
                ui.unwrap()
                    .global::<AppState>()
                    .set_join_error("No modo demonstração o app não cria servidores.".into());
                return;
            }
            let _ = slint::spawn_local(async move {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .set_title("Restaurar backup do servidor")
                    .add_filter("Backup do NPC", &["npcbackup"])
                    .pick_file()
                    .await
                else {
                    return;
                };
                let bytes = file.read().await;
                let Some(ui) = ui.upgrade() else { return };
                if let Err(e) = restore(&ui, &mut ctx.borrow_mut(), &bytes) {
                    ui.global::<AppState>().set_join_error(format!("{e:#}").into());
                }
            });
        }
    });
}

/// Restaura um backup numa pasta nova, liga o host e entra como dono.
fn restore(ui: &AppWindow, c: &mut Ctx, bytes: &[u8]) -> anyhow::Result<()> {
    let app = ui.global::<AppState>();
    let me = c.identity.lock().unwrap().as_ref().map(|i| i.public_key()).ok_or_else(|| anyhow::anyhow!("sem conta"))?;
    c.data.can_host_another().map_err(|e| anyhow::anyhow!(e))?;
    let net = c.net.as_ref().ok_or_else(|| anyhow::anyhow!("rede indisponível"))?;
    let dir = new_host_dir();
    let undo = |e: anyhow::Error| {
        let _ = delete_host_dir(&dir);
        e
    };
    let info = net.block_on(npc_host::backup::restore(bytes, &dir)).map_err(|e| {
        let _ = delete_host_dir(&dir);
        anyhow::anyhow!("Backup inválido: {e:#}")
    })?;
    if info.owner != me {
        return Err(undo(anyhow::anyhow!(
            "Este backup é de outra conta. Entre com a conta do dono de {} para restaurar.",
            info.server_name
        )));
    }
    let running = net.block_on(start_hosting(&dir, 0)).map_err(undo)?;
    if c.data.find_by_fingerprint(&running.fingerprint).is_some() {
        net.block_on(running.shutdown());
        return Err(undo(anyhow::anyhow!("{} já está na sua lista de servidores.", info.server_name)));
    }
    let id = c.data.new_id();
    let invite = Invite {
        host: "127.0.0.1".into(),
        port: running.local_addr.port(),
        code: String::new(),
        fingerprint: running.fingerprint,
    };
    c.hosts.insert(id, running);
    let mut s = ServerConn::new(id, invite, info.server_name);
    s.joining = true;
    s.hosted = Some(dir);
    c.data.servers.push(s);
    let idx = c.data.servers.len() - 1;
    c.connect(idx, true);
    app.set_join_busy(true);
    app.set_join_error(SharedString::new());
    redraw(ui, c);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icone_vira_png_128() {
        let mut src = image::RgbaImage::new(300, 200);
        for (x, _, p) in src.enumerate_pixels_mut() {
            *p = image::Rgba([x as u8, 80, 160, 255]);
        }
        let mut jpg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(src).to_rgb8().write_to(&mut jpg, image::ImageFormat::Jpeg).unwrap();
        let png = icon_png(&jpg.into_inner()).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        let back = image::load_from_memory(&png).unwrap();
        assert_eq!((back.width(), back.height()), (128, 128));
        assert!(icon_png(b"isso nao e imagem").is_err());
    }

    #[test]
    fn tempo_de_guardar() {
        for (i, d) in RETENTION.iter().enumerate() {
            assert_eq!(retention_index(*d), i as i32);
        }
        assert_eq!(retention_index(Some(90)), 3);
    }
}
